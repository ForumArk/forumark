//! `forumark serve`: a web server for packs, so anyone can read an archive on their own
//! computer from one file, without the internet and without unpacking anything.
//!
//! It answers archive pages the way the live site does (stored gzip sent as is, ETag and
//! Last-Modified, 304, redirects to the slash address), so the two can be compared page by
//! page. Everything is read-only.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::percent_decode_str;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::pack::{FORMAT, gunzip};

type Reply = Response<Full<Bytes>>;

/// How often to look for new, changed or removed packs.
const RECHECK: Duration = Duration::from_secs(5);
/// SQLite page cache per connection, in KiB (the system keeps the file itself cached).
const CACHE_KIB: i64 = 2048;
/// Sends the reader to a random thread. No archive can have this name (see `valid_slug`).
const RANDOM: &str = "-/random";
/// More visitors than this at once wait for their turn.
const MAX_CONNECTIONS: usize = 1024;

fn content_type(path: &str) -> &'static str {
    match extension(path).to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "svg" => "image/svg+xml",
        "txt" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or("");
    match name.rfind('.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => "",
    }
}

struct Row {
    data: Vec<u8>,
    gzip: bool,
    etag: String,
}

/// What tells one version of a pack file from another.
#[derive(Clone, PartialEq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    id: u64,
}

impl Stamp {
    fn of(file: &Path) -> Result<Self> {
        let m = fs::metadata(file)?;
        #[cfg(unix)]
        let id = std::os::unix::fs::MetadataExt::ino(&m);
        #[cfg(not(unix))]
        let id = 0;
        Ok(Stamp { modified: m.modified()?, len: m.len(), id })
    }
}

struct Pack {
    file: PathBuf,
    stamp: Stamp,
    slug: String,
    title: String,
    modified: DateTime<Utc>,
    /// Open connections nobody is using right now.
    idle: Mutex<Vec<Connection>>,
}

fn connect(file: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.pragma_update(None, "cache_size", -CACHE_KIB)?;
    Ok(conn)
}

impl Pack {
    fn open(file: &Path) -> Result<Self> {
        let stamp = Stamp::of(file)?;
        let conn = connect(file)?;
        let meta = |key: &str| conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get::<_, String>(0)).optional();
        let format = meta("format").context("not a Forum Ark pack")?.unwrap_or_default();
        if format != FORMAT {
            bail!("not a pack this version can read (format {format:?})");
        }
        // The newer of "built on" and the file's own date: a pack edited in place (a removal)
        // keeps its build date and must not be reported as unchanged. Whole seconds, as HTTP.
        let on_disk = DateTime::<Utc>::from(stamp.modified).timestamp();
        let created = meta("created")?.and_then(|c| DateTime::parse_from_rfc3339(&c).ok()).map_or(0, |c| c.timestamp());
        let modified = DateTime::from_timestamp(on_disk.max(created), 0).unwrap_or_default();

        let front = read_row(&conn, "index.html")?.context("the pack has no front page")?;
        let front = if front.gzip { gunzip(&front.data)? } else { front.data };
        let front = String::from_utf8_lossy(&front);
        // The pages link to /<slug>/..., whatever the file is called now ("box2d (1).pack").
        let stem = file.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let slug = slug_of(&front).unwrap_or(stem);
        let title = between(&front, "<title>", "</title>").map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&slug).to_string();
        Ok(Pack { file: file.to_path_buf(), stamp, slug, title, modified, idle: Mutex::new(vec![conn]) })
    }

    /// Where its pages are: `/box2d/`, or `/` for an archive built without a folder of its own.
    fn home(&self) -> String {
        if self.slug.is_empty() { "/".into() } else { format!("/{}/", self.slug) }
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let idle = self.idle.lock().unwrap().pop();
        let conn = match idle {
            Some(c) => c,
            None => connect(&self.file)?,
        };
        let out = f(&conn);
        self.idle.lock().unwrap().push(conn);
        out
    }
}

fn read_row(conn: &Connection, path: &str) -> Result<Option<Row>> {
    let mut q = conn.prepare_cached("SELECT data, gzip, etag FROM files WHERE path = ?1")?;
    Ok(q.query_row([path], |r| Ok(Row { data: r.get(0)?, gzip: r.get::<_, i64>(1)? != 0, etag: r.get(2)? })).optional()?)
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    Some(&text[from..from + text[from..].find(end)?])
}

fn valid_slug(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The folder an archive was built for ("" = none, it was built for `/`), from the stylesheet link on its front page.
fn slug_of(front: &str) -> Option<String> {
    let at = front.find("/assets/style.css")?;
    let slug = front[..at].rsplit(['"', '\'']).next()?.trim_start_matches('/');
    (slug.is_empty() || valid_slug(slug)).then(|| slug.to_string())
}

pub struct Library {
    sources: Vec<PathBuf>,
    /// A site folder's own pages (front page, legal pages), when there is one.
    root: Option<PathBuf>,
    packs: RwLock<BTreeMap<String, Arc<Pack>>>,
    /// Packs that can't be opened, so each is reported once and not tried again until it changes.
    unreadable: Mutex<HashMap<PathBuf, Stamp>>,
}

impl Library {
    pub fn open(paths: &[PathBuf]) -> Result<Self> {
        let mut root = None;
        let mut sources = Vec::new();
        for p in paths {
            if p.is_dir() && root.is_none() && p.join("index.html").is_file() {
                root = Some(p.canonicalize()?);
            }
            if p.join("_packs").is_dir() {
                sources.push(p.join("_packs"));
            } else if p.exists() {
                sources.push(p.clone());
            } else {
                bail!("{} does not exist", p.display());
            }
        }
        let lib = Library { sources, root, packs: RwLock::default(), unreadable: Mutex::default() };
        lib.refresh();
        Ok(lib)
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for s in &self.sources {
            if s.is_dir() {
                let mut found: Vec<_> = fs::read_dir(s)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "pack"))
                    .collect();
                found.sort();
                out.extend(found);
            } else {
                out.push(s.clone());
            }
        }
        out
    }

    /// Open new and changed packs, forget removed ones. A pack that can't be read is reported
    /// and left out; the others keep working.
    fn refresh(&self) {
        let old: Vec<Arc<Pack>> = self.packs.read().unwrap().values().cloned().collect();
        let mut new = BTreeMap::new();
        let mut changed = false;
        for file in self.files() {
            let Ok(stamp) = Stamp::of(&file) else { continue };
            let pack = match old.iter().find(|p| p.file == file && p.stamp == stamp) {
                Some(p) => p.clone(),
                None if self.unreadable.lock().unwrap().get(&file) == Some(&stamp) => continue,
                None => match Pack::open(&file) {
                    Ok(p) => {
                        changed = true;
                        Arc::new(p)
                    }
                    Err(e) => {
                        eprintln!("Skipped {}: {e:#}", file.display());
                        self.unreadable.lock().unwrap().insert(file, stamp);
                        continue;
                    }
                },
            };
            new.entry(pack.slug.clone()).or_insert(pack);
        }
        if changed || new.len() != old.len() {
            *self.packs.write().unwrap() = new;
        }
    }

    /// The answer to one request.
    pub fn answer(&self, method: &Method, target: &str, headers: &HeaderMap) -> Reply {
        let mut r = if method == Method::GET || method == Method::HEAD {
            self.page(target, headers).unwrap_or_else(|e| {
                eprintln!("{target}: {e:#}");
                text(StatusCode::INTERNAL_SERVER_ERROR, "This page could not be read.")
            })
        } else {
            let mut r = text(StatusCode::METHOD_NOT_ALLOWED, "Only reading is possible here.");
            r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            r
        };
        let h = r.headers_mut();
        h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
        h.insert(header::REFERRER_POLICY, HeaderValue::from_static("strict-origin-when-cross-origin"));
        r
    }

    fn page(&self, target: &str, headers: &HeaderMap) -> Result<Reply> {
        let end = target.find(['?', '#']).unwrap_or(target.len());
        let (path, query) = target.split_at(end);
        let Ok(decoded) = percent_decode_str(path).decode_utf8() else { return self.not_found() };
        if !decoded.starts_with('/') || decoded.contains(['\0', '\\']) || decoded.split('/').any(|p| p == "..") {
            return self.not_found();
        }
        let whole = decoded.trim_start_matches('/');
        if whole == RANDOM {
            return self.random_thread();
        }
        let (slug, rest) = whole.split_once('/').map_or((whole, None), |(s, r)| (s, Some(r)));
        let mut pack = self.packs.read().unwrap().get(slug).filter(|p| !p.slug.is_empty()).cloned();
        let mut rest = rest;
        if pack.is_none() && self.root.is_none() {
            pack = self.packs.read().unwrap().get("").cloned();
            rest = Some(whole);
        }
        let Some(pack) = pack else {
            return if whole.is_empty() && self.root.is_none() { self.shelf() } else { self.plain(whole, path, query, headers) };
        };
        let Some(rest) = rest else { return redirect(&format!("/{slug}/{query}")) };

        let mut rel = rest.trim_start_matches('/').to_string();
        if rel.is_empty() || rel.ends_with('/') {
            rel.push_str("index.html");
        }
        let (row, folder) = pack.with(|c| {
            let row = read_row(c, &rel)?;
            let folder = row.is_none() && extension(&rel).is_empty() && read_row(c, &format!("{rel}/index.html"))?.is_some();
            Ok((row, folder))
        })?;
        if folder {
            // One slash in front, so an address like //elsewhere.example can't become a redirect there.
            return redirect(&format!("/{}/{query}", path.trim_start_matches('/')));
        }
        let Some(row) = row else { return self.not_found() };

        // `?v=<start of the ETag>` names exactly these bytes: browsers may keep them for good.
        let fixed = query.strip_prefix("?v=").is_some_and(|v| {
            (8..=16).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit()) && row.etag.trim_start_matches('"').starts_with(v)
        });
        let mut b = Response::builder()
            .header(header::CONTENT_TYPE, content_type(&rel))
            .header(header::ETAG, &row.etag)
            .header(header::LAST_MODIFIED, http_date(pack.modified))
            .header(header::CACHE_CONTROL, if fixed { "public, max-age=31536000, immutable" } else { "public, max-age=0" });
        if row.gzip {
            b = b.header(header::VARY, "Accept-Encoding");
        }
        if not_modified(headers, &row.etag, pack.modified) {
            return Ok(b.status(StatusCode::NOT_MODIFIED).body(Full::default())?);
        }
        let mut body = row.data;
        if row.gzip {
            if accepts_gzip(headers) {
                b = b.header(header::CONTENT_ENCODING, "gzip");
            } else {
                body = gunzip(&body)?;
            }
        }
        Ok(b.body(Full::new(body.into()))?)
    }

    /// A page of the site folder itself, outside the archives.
    fn plain(&self, rel: &str, path: &str, query: &str, headers: &HeaderMap) -> Result<Reply> {
        let Some(root) = &self.root else { return self.not_found() };
        // Whole packs are not pages, and names like ".git" or "C:" are never ours.
        if rel.split('/').any(|p| p.starts_with(['.', '_']) || p.contains(':')) {
            return self.not_found();
        }
        let mut file = root.join(rel);
        if file.is_dir() {
            if !rel.is_empty() && !rel.ends_with('/') {
                return redirect(&format!("/{}/{query}", path.trim_start_matches('/')));
            }
            file.push("index.html");
        }
        let Ok(file) = file.canonicalize() else { return self.not_found() };
        if !file.starts_with(root) || !file.is_file() {
            return self.not_found();
        }
        let data = fs::read(&file)?;
        let etag = crate::pack::etag(&data);
        let modified = DateTime::<Utc>::from(fs::metadata(&file)?.modified()?);
        let b = Response::builder()
            .header(header::CONTENT_TYPE, content_type(&file.to_string_lossy()))
            .header(header::ETAG, &etag)
            .header(header::LAST_MODIFIED, http_date(modified))
            .header(header::CACHE_CONTROL, "public, max-age=0");
        if not_modified(headers, &etag, modified) {
            return Ok(b.status(StatusCode::NOT_MODIFIED).body(Full::default())?);
        }
        Ok(b.body(Full::new(data.into()))?)
    }

    fn not_found(&self) -> Result<Reply> {
        let own = self.root.as_ref().and_then(|r| fs::read(r.join("404.html")).ok());
        let body = own.unwrap_or_else(|| {
            small_page("Page not found", "<p>This page is not in the archive.</p><p><a href=\"/\">Back to the archives</a></p>").into_bytes()
        });
        Ok(html(StatusCode::NOT_FOUND, body))
    }

    /// Any thread that was really saved, from any archive (bigger archives come up more often).
    fn random_thread(&self) -> Result<Reply> {
        let packs: Vec<Arc<Pack>> = self.packs.read().unwrap().values().cloned().collect();
        let total: u64 = packs.iter().map(|p| p.stamp.len).sum();
        for _ in 0..100 {
            let dice = RandomState::new().hash_one(0);
            let mut at = dice % total.max(1);
            let Some(pack) = packs.iter().find(|p| {
                let here = at < p.stamp.len;
                at = at.saturating_sub(p.stamp.len);
                here
            }) else {
                break;
            };
            // A random page among the thread pages, which sit together in the pack.
            let found = pack.with(|c| {
                let row = |q: &str| c.query_row(q, [], |r| r.get::<_, i64>(0)).optional();
                let first = row("SELECT rowid FROM files WHERE path >= 'threads/' ORDER BY path LIMIT 1")?;
                let last = row("SELECT rowid FROM files WHERE path < 'threads0' ORDER BY path DESC LIMIT 1")?;
                let (Some(first), Some(last)) = (first, last) else { return Ok(None) };
                let at = first + ((dice >> 24) % (last - first).unsigned_abs().saturating_add(1)) as i64;
                let path: Option<String> = c.query_row("SELECT path FROM files WHERE rowid = ?1", [at], |r| r.get(0)).optional()?;
                let Some(id) = path.as_deref().and_then(|p| p.strip_prefix("threads/")?.split('/').next()) else { return Ok(None) };
                let Some(row) = read_row(c, &format!("threads/{id}/index.html"))? else { return Ok(None) };
                let page = if row.gzip { gunzip(&row.data)? } else { row.data };
                // Threads that were never saved, or have next to nothing in them, are marked noindex.
                Ok((!String::from_utf8_lossy(&page).contains("noindex")).then(|| format!("{}threads/{id}/", pack.home())))
            })?;
            if let Some(to) = found {
                return Ok(Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, to)
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Full::default())?);
            }
        }
        redirect_home()
    }

    /// The front page when only packs were given: a list of the archives.
    fn shelf(&self) -> Result<Reply> {
        let packs = self.packs.read().unwrap();
        let mut list = String::new();
        for p in packs.values() {
            // The title comes from a page, so it is HTML-escaped already.
            list += &format!("<li><a href=\"{}\">{}</a> <small>{} MB</small></li>", p.home(), p.title.trim_end_matches(" · Forum Ark"), p.stamp.len.div_ceil(1_000_000));
        }
        let body = if list.is_empty() { "<p>No archives here yet: put a .pack file in this folder.</p>".into() } else { format!("<ul>{list}</ul><p><a href=\"/{RANDOM}\">Open a random thread</a></p>") };
        Ok(html(StatusCode::OK, small_page("Your archives", &body).into_bytes()))
    }
}

fn small_page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} - Forum Ark</title><style>:root{{color-scheme:light dark}}body{{font:17px/1.6 system-ui,sans-serif;max-width:40em;margin:2em auto;padding:0 1em;\
         background:light-dark(#eef0f3,#15181e);color:light-dark(#1d2330,#dde2ea)}}a{{color:light-dark(#2a5db0,#7aa7f0)}}li{{margin:.4em 0}}</style></head>\
         <body><main><h1>{title}</h1>{body}</main></body></html>"
    )
}

fn html(status: StatusCode, body: Vec<u8>) -> Reply {
    reply(status, "text/html; charset=utf-8", body.into())
}

fn text(status: StatusCode, body: &'static str) -> Reply {
    reply(status, "text/plain; charset=utf-8", body.into())
}

fn reply(status: StatusCode, kind: &'static str, body: Bytes) -> Reply {
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=0"));
    r
}

fn redirect(to: &str) -> Result<Reply> {
    Ok(Response::builder().status(StatusCode::MOVED_PERMANENTLY).header(header::LOCATION, to).body(Full::default())?)
}

fn redirect_home() -> Result<Reply> {
    Ok(Response::builder().status(StatusCode::FOUND).header(header::LOCATION, "/").body(Full::default())?)
}

fn http_date(d: DateTime<Utc>) -> String {
    d.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn accepts_gzip(h: &HeaderMap) -> bool {
    h.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|e| {
        let mut parts = e.split(';').map(str::trim);
        let name = parts.next().unwrap_or("");
        name.eq_ignore_ascii_case("gzip") && !parts.any(|q| q.strip_prefix("q=").is_some_and(|q| q.parse::<f32>() == Ok(0.0)))
    })
}

/// If-None-Match decides when present (weak comparison), otherwise If-Modified-Since.
fn not_modified(h: &HeaderMap, etag: &str, modified: DateTime<Utc>) -> bool {
    if let Some(v) = h.get(header::IF_NONE_MATCH) {
        return v.to_str().is_ok_and(|v| v.split(',').map(str::trim).any(|t| t == "*" || t.trim_start_matches("W/") == etag));
    }
    h.get(header::IF_MODIFIED_SINCE)
        .and_then(|v| DateTime::parse_from_rfc2822(v.to_str().ok()?).ok())
        .is_some_and(|since| since.timestamp() >= modified.timestamp())
}

async fn listen(lib: Arc<Library>, listener: tokio::net::TcpListener) {
    let places = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let watcher = lib.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECHECK).await;
            let lib = watcher.clone();
            let _ = tokio::task::spawn_blocking(move || lib.refresh()).await;
        }
    });
    loop {
        let place = places.clone().acquire_owned().await.expect("never closed");
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                // Out of file handles, or a visitor who already left: carry on in a moment.
                eprintln!("connection failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let lib = lib.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req: Request<Incoming>| {
                let lib = lib.clone();
                async move {
                    let target = req.uri().path_and_query().map_or("/", |p| p.as_str());
                    Ok::<_, std::convert::Infallible>(lib.answer(req.method(), target, req.headers()))
                }
            });
            // Slow or silent visitors are dropped after two minutes; otherwise they'd keep a place.
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(120))
                .serve_connection(TokioIo::new(stream), service)
                .await;
            drop(place);
        });
    }
}

fn open_browser(url: &str) {
    use std::process::Command;
    let started = if cfg!(target_os = "windows") {
        Command::new("explorer").arg(url).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    if started.is_err() {
        println!("Open this address in your browser: {url}");
    }
}

pub fn run(mut paths: Vec<PathBuf>, addr: SocketAddr, open: bool) -> Result<()> {
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }
    let lib = Arc::new(Library::open(&paths)?);
    {
        let packs = lib.packs.read().unwrap();
        if packs.is_empty() {
            bail!("no archives found: give a .pack file, or a folder with .pack files in it");
        }
        for p in packs.values() {
            println!("{}  ({})", p.title, p.file.display());
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("can't use {addr} (try another --port)"))?;
        let at = listener.local_addr()?;
        let url = format!("http://{at}/");
        println!("\nReady: {url}   (stop with Ctrl+C)");
        if open {
            open_browser(&url);
        }
        listen(lib, listener).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::pack_dir;
    use http_body_util::BodyExt;

    fn site(dir: &Path) -> Library {
        let built = dir.join("built");
        let page = |t: &str| format!("<html><head><title>{t}</title><link rel=\"stylesheet\" href=\"/box/assets/style.css?v=1\"></head>{}</html>", "<p>hello</p>".repeat(50));
        for (p, body) in [("index.html", page("Box &amp; co")), ("threads/12/index.html", page("Twelve")), ("assets/style.css", "body{color:red}".repeat(30))] {
            let f = built.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
        fs::create_dir_all(dir.join("packs")).unwrap();
        pack_dir(&built, &dir.join("packs/box (1).pack")).unwrap();
        Library::open(&[dir.join("packs")]).unwrap()
    }

    fn get(lib: &Library, path: &str, headers: &[(&'static str, &str)]) -> (u16, HeaderMap, Vec<u8>) {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        let (parts, body) = lib.answer(&Method::GET, path, &h).into_parts();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        (parts.status.as_u16(), parts.headers, rt.block_on(body.collect()).unwrap().to_bytes().to_vec())
    }

    #[test]
    fn pages_plain_and_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let lib = site(dir.path());
        let (s, h, plain) = get(&lib, "/box/threads/12/?x=1", &[]);
        assert_eq!((s, h.get("content-encoding")), (200, None));
        assert!(String::from_utf8(plain.clone()).unwrap().contains("Twelve"));
        let (_, h, z) = get(&lib, "/box/threads/12/", &[("accept-encoding", "br, gzip;q=0.8")]);
        assert_eq!(h["content-encoding"], "gzip");
        assert_eq!(gunzip(&z).unwrap(), plain);
        assert_eq!(get(&lib, "/box/threads/12/", &[("accept-encoding", "gzip;q=0")]).1.get("content-encoding"), None);
    }

    #[test]
    fn unchanged_pages_are_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let lib = site(dir.path());
        let (_, h, _) = get(&lib, "/box/", &[]);
        let (tag, date) = (h["etag"].to_str().unwrap(), h["last-modified"].to_str().unwrap());
        for headers in [("if-none-match", format!("\"x\", W/{tag}")), ("if-none-match", "*".into()), ("if-modified-since", date.into())] {
            let (s, _, body) = get(&lib, "/box/", &[(headers.0, &headers.1)]);
            assert_eq!((s, body.len()), (304, 0));
        }
        assert_eq!(get(&lib, "/box/", &[("if-none-match", "\"x\""), ("if-modified-since", date)]).0, 200);
        assert_eq!(get(&lib, "/box/", &[("if-modified-since", "Mon, 01 Jan 2001 00:00:00 GMT")]).0, 200);
    }

    #[test]
    fn versioned_files_are_kept_only_when_the_version_is_right() {
        let dir = tempfile::tempdir().unwrap();
        let lib = site(dir.path());
        let tag = get(&lib, "/box/assets/style.css", &[]).1["etag"].to_str().unwrap()[1..11].to_string();
        assert!(get(&lib, &format!("/box/assets/style.css?v={tag}"), &[]).1["cache-control"].to_str().unwrap().contains("immutable"));
        assert_eq!(get(&lib, "/box/assets/style.css?v=0123456789", &[]).1["cache-control"], "public, max-age=0");
    }

    #[test]
    fn redirects_stay_on_this_site() {
        let dir = tempfile::tempdir().unwrap();
        let lib = site(dir.path());
        assert_eq!(get(&lib, "/box?q=1", &[]).1["location"], "/box/?q=1");
        assert_eq!(get(&lib, "//box/threads/12", &[]).1["location"], "/box/threads/12/");
        for bad in ["/box/../x", "/box/%2e%2e/x", "/box/nope/", "/other/", "/box/%ff"] {
            assert_eq!(get(&lib, bad, &[]).0, 404, "{bad}");
        }
    }

    #[test]
    fn a_site_folder_serves_its_own_pages_but_never_whole_packs() {
        let dir = tempfile::tempdir().unwrap();
        site(dir.path());
        let root = dir.path().join("site");
        fs::create_dir_all(root.join("legal")).unwrap();
        fs::rename(dir.path().join("packs"), root.join("_packs")).unwrap();
        fs::write(root.join("index.html"), "front").unwrap();
        fs::write(root.join("404.html"), "nothing here").unwrap();
        fs::write(root.join("legal/index.html"), "legal").unwrap();
        fs::write(dir.path().join("secret.txt"), "secret").unwrap();
        let lib = Library::open(&[root]).unwrap();
        assert_eq!(get(&lib, "/", &[]).2, b"front");
        assert_eq!(get(&lib, "/legal", &[]).1["location"], "/legal/");
        assert_eq!(get(&lib, "/legal/", &[]).2, b"legal");
        assert_eq!(get(&lib, "/box/", &[]).0, 200);
        for bad in ["/_packs/box%20(1).pack", "/%5fpacks/box%20(1).pack", "/../secret.txt", "/%2e%2e/secret.txt", "/..%2fsecret.txt"] {
            assert_eq!(get(&lib, bad, &[]), (404, get(&lib, bad, &[]).1, b"nothing here".to_vec()), "{bad}");
        }
    }

    #[test]
    fn an_archive_built_for_the_root_is_served_there() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("built");
        fs::create_dir_all(built.join("threads/3")).unwrap();
        fs::write(built.join("index.html"), "<title>Mine</title><link href=\"/assets/style.css\">").unwrap();
        fs::write(built.join("threads/3/index.html"), "three").unwrap();
        let pack = dir.path().join("mine.pack");
        pack_dir(&built, &pack).unwrap();
        let lib = Library::open(&[pack]).unwrap();
        assert!(String::from_utf8(get(&lib, "/", &[]).2).unwrap().contains("Mine"));
        assert_eq!(get(&lib, "/threads/3/", &[]).2, b"three");
        assert_eq!(get(&lib, "/threads/3", &[]).1["location"], "/threads/3/");
        assert_eq!(get(&lib, "/-/random", &[]).1["location"], "/threads/3/");
        assert_eq!(get(&lib, "/nope/", &[]).0, 404);
    }

    #[test]
    fn the_shelf_lists_archives_and_notices_changes() {
        let dir = tempfile::tempdir().unwrap();
        let lib = site(dir.path());
        let list = |lib: &Library| String::from_utf8(get(lib, "/", &[]).2).unwrap();
        assert!(list(&lib).contains("<a href=\"/box/\">Box &amp; co</a>"));
        assert_eq!(get(&lib, "/-/random", &[]).1["location"], "/box/threads/12/");
        fs::write(dir.path().join("packs/broken.pack"), "not a pack").unwrap();
        lib.refresh();
        assert_eq!(get(&lib, "/box/", &[]).0, 200);
        fs::remove_file(dir.path().join("packs/box (1).pack")).unwrap();
        lib.refresh();
        assert!(list(&lib).contains("No archives here yet"));
        assert_eq!(get(&lib, "/box/", &[]).0, 404);
        assert_eq!(get(&lib, "/-/random", &[]).1["location"], "/");
    }
}
