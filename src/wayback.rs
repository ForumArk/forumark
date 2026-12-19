//! Import a forum from the Internet Archive's Wayback Machine.
//!
//! Two steps, both resumable:
//! 1. `list`: ask the CDX API which thread and forum pages were captured, keeping the
//!    newest successful capture of each page (`wayback_queue` table).
//! 2. `fetch`: download each queued capture in its raw, un-rewritten form (`id_`),
//!    parse it and save it. Raw HTML is optionally kept gzipped on disk, so the
//!    archive can be re-parsed later without downloading it again.
//!
//! The fetcher is deliberately gentle: a few workers, a delay between requests,
//! and exponential backoff when the Archive is busy or offline.

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::model::Capture;
use crate::parse::{Software, parse_page};
use crate::store::Store;
use crate::urls::{id_after, normalize_path, page_number};

const CDX: &str = "https://web.archive.org/cdx/search/cdx";
pub const USER_AGENT: &str = concat!("ForumArk/", env!("CARGO_PKG_VERSION"), " (forum preservation; +https://github.com/ForumArk/forumark)");

pub fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wayback_queue (
            key         TEXT PRIMARY KEY,   -- normalized page key, e.g. /threads/123/page-2
            url         TEXT NOT NULL,      -- original URL as captured
            timestamp   TEXT NOT NULL,      -- newest successful capture
            status      TEXT,               -- NULL = pending, ok, skipped, error:<msg>
            attempts    INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS wayback_pending ON wayback_queue(status);
        CREATE TABLE IF NOT EXISTS wayback_resume (
            prefix TEXT PRIMARY KEY,
            resume_key TEXT,
            done INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    // Added in 0.6: the date cutoff a prefix was listed with (NULL = none).
    let has_until = conn
        .prepare("SELECT 1 FROM pragma_table_info('wayback_resume') WHERE name = 'until_ts'")?
        .exists([])?;
    if !has_until {
        conn.execute_batch("ALTER TABLE wayback_resume ADD COLUMN until_ts TEXT;")?;
    }
    Ok(())
}

/// Check a `--until` value: a Wayback timestamp prefix of 4 to 14 digits (YYYY, YYYYMMDD,
/// YYYYMMDDhhmmss…). Dashes are allowed for convenience (2016-05-31).
pub fn parse_until(s: &str) -> Result<String> {
    let digits: String = s.chars().filter(|c| *c != '-').collect();
    if !(4..=14).contains(&digits.len()) || !digits.chars().all(|c| c.is_ascii_digit()) {
        bail!("--until must be a date like 20160531 (YYYYMMDD), got {s:?}");
    }
    Ok(digits)
}

/// True if a 14-digit capture timestamp falls on or before the cutoff. A short cutoff
/// covers its whole period: 20160531 includes every capture made on May 31, 2016.
pub fn within_until(ts: &str, until: Option<&str>) -> bool {
    match until {
        None => true,
        Some(u) => ts.get(..u.len()).is_some_and(|head| head <= u),
    }
}

/// Where listing of `prefix` stands: (resume key, finished). A prefix remembers the cutoff it
/// was listed with, and resuming it with a different one is refused, because the half that
/// was already read would follow other rules than the rest.
pub fn resume_state(conn: &Connection, prefix: &str, until: Option<&str>) -> Result<(Option<String>, bool)> {
    let row: Option<(Option<String>, bool, Option<String>)> = conn
        .query_row("SELECT resume_key, done, until_ts FROM wayback_resume WHERE prefix = ?1", [prefix], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?))
        })
        .optional()?;
    let Some((resume, done, stored)) = row else { return Ok((None, false)) };
    if stored.as_deref() != until {
        let show = |u: Option<&str>| u.map_or("no cutoff".to_string(), |u| format!("--until {u}"));
        bail!(
            "{prefix} was listed with {} before; this run uses {}. Use the same cutoff to resume, \
             or start over with a new database",
            show(stored.as_deref()),
            show(until)
        );
    }
    Ok((resume, done))
}

fn cdx_list_url(prefix: &str, batch: u32, resume: Option<&str>, until: Option<&str>) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(CDX)?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("url", prefix)
            .append_pair("matchType", "prefix")
            .append_pair("filter", "statuscode:200")
            .append_pair("filter", "mimetype:text/html")
            .append_pair("fl", "timestamp,original")
            .append_pair("limit", &batch.to_string())
            .append_pair("showResumeKey", "true");
        if let Some(u) = until {
            q.append_pair("to", u);
        }
        if let Some(k) = resume {
            q.append_pair("resumeKey", k);
        }
    }
    Ok(url)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A CDX resume key is "<urlkey> <timestamp>", zlib-compressed and base64-encoded. When the
/// urlkey is a junk address with a very long path, return a key just past every address that
/// shares its short start (path segments up to ~80 characters, then "~", which sorts after
/// letters, digits and "/"), so listing carries on with the next real page.
pub fn skip_resume_key(key: &str) -> Option<String> {
    use std::io::{Read, Write};
    let raw = b64_decode(key)?;
    let mut text = String::new();
    flate2::read::ZlibDecoder::new(&raw[..]).read_to_string(&mut text).ok()?;
    let urlkey = text.rsplit_once(' ').map(|(u, _)| u).unwrap_or(&text);
    let (host, path) = urlkey.split_once(")/")?;
    let mut kept = String::new();
    for seg in path.split('/') {
        if !kept.is_empty() && kept.len() + seg.len() > 80 {
            break;
        }
        if !kept.is_empty() {
            kept.push('/');
        }
        kept.push_str(seg);
        if kept.len() > 80 {
            break;
        }
    }
    if kept.len() >= path.len() {
        return None; // nothing long to skip
    }
    let skip = format!("{host})/{kept}~ 00000000000000");
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(skip.as_bytes()).ok()?;
    Some(b64_encode(&enc.finish().ok()?))
}

/// Key a captured URL by the page it shows, so slug changes, http/https,
/// `index.php?` style and tracking parameters all collapse into one entry.
/// Returns `None` for URLs that are not plain thread or forum pages.
pub fn capture_key(url: &str) -> Option<String> {
    let raw = crate::urls::strip_wayback(url);
    if let Some(key) = phpbb_capture_key(raw) {
        return key;
    }
    if let Some(key) = smf_capture_key(raw) {
        return key;
    }
    if let Some(key) = ipb_capture_key(raw) {
        return key;
    }
    if let Some(key) = vanilla_capture_key(raw) {
        return key;
    }
    if let Some(key) = discourse_capture_key(raw) {
        return key;
    }
    if let Some(key) = vb_capture_key(raw) {
        return key;
    }
    // Real query strings (not the XenForo 1 `index.php?route` form) mean filtered
    // or sorted listings, reply forms, etc. Skip them.
    let after_host = raw.split("://").nth(1).unwrap_or(raw);
    if let Some((before, query)) = after_host.split_once('?') {
        if !before.ends_with("index.php") {
            return None;
        }
        // XenForo 1: index.php?threads/x.1/page-2&foo=bar → extra params mean a variant page.
        if query.contains('&') && !query.split('&').skip(1).all(|p| p.is_empty() || p.starts_with("utm_")) {
            return None;
        }
    }
    let path = normalize_path(raw);
    for route in ["threads", "forums"] {
        let Some(id) = id_after(&path, route) else { continue };
        // Accept only `/route/slug.id/` and `/route/slug.id/page-N`.
        let start = path.find(&format!("/{route}/"))? + route.len() + 2;
        let rest: Vec<&str> = path[start..].split('/').filter(|s| !s.is_empty()).collect();
        let ok = match rest.len() {
            1 => true,
            2 => rest[1].starts_with("page-") && rest[1][5..].parse::<u32>().is_ok(),
            _ => false,
        };
        if !ok {
            return None;
        }
        let page = page_number(&path);
        return Some(if page > 1 { format!("/{route}/{id}/page-{page}") } else { format!("/{route}/{id}") });
    }
    None
}

/// Vanilla keys: `/threads/<d>[/page-N]`, `/forums/<category number>[/page-N]`, `/posts/<comment>`.
/// `None` if not a Vanilla address; `Some(None)` for variants we skip (query strings).
fn vanilla_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{VanillaLink, vanilla_link};
    let link = vanilla_link(raw)?;
    let after_host = raw.split("://").nth(1).unwrap_or(raw);
    if let Some((_, query)) = after_host.split('#').next().unwrap_or("").split_once('?') {
        if !query.split('&').all(|p| p.is_empty() || p.starts_with("utm_")) {
            return Some(None);
        }
    }
    Some(Some(match link {
        VanillaLink::Discussion { id, page } if page > 1 => format!("/threads/{id}/page-{page}"),
        VanillaLink::Discussion { id, .. } => format!("/threads/{id}"),
        VanillaLink::Comment { id } => format!("/posts/{id}"),
        VanillaLink::Category { id, page } if page > 1 => format!("/forums/{id}/page-{page}"),
        VanillaLink::Category { id, .. } => format!("/forums/{id}"),
    }))
}

/// Discourse keys: `/threads/<t>[/page-N]`, `/forums/<c>[/page-N]`, `/posts/<topic×100000+n>`.
/// `None` if not a Discourse address; `Some(None)` for variants we skip (other sort orders, filters).
fn discourse_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{DiscourseLink, discourse_link, discourse_post_id};
    let link = discourse_link(raw)?;
    let query = raw.split('#').next().unwrap_or("").split_once('?').map_or("", |(_, q)| q);
    if !query.split('&').filter(|kv| !kv.is_empty()).all(|kv| kv.starts_with("page=") || kv.starts_with("utm_") || kv == "_escaped_fragment_=") {
        return Some(None);
    }
    Some(Some(match link {
        DiscourseLink::Topic { id, page } if page > 1 => format!("/threads/{id}/page-{page}"),
        DiscourseLink::Topic { id, .. } => format!("/threads/{id}"),
        DiscourseLink::Post { topic, number } => format!("/posts/{}", discourse_post_id(topic, number)),
        DiscourseLink::Category { id, page } if page > 1 => format!("/forums/{id}/page-{page}"),
        DiscourseLink::Category { id, .. } => format!("/forums/{id}"),
    }))
}

/// vBulletin keys: `/threads/<t>[/page-N]`, `/forums/<f>[/page-N]`, `/posts/<p>`.
/// `None` if not a vBulletin address; `Some(None)` for variants we skip (sorted or filtered
/// listings, printable and single-post views, "go to new post" redirects, ...).
fn vb_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{VbLink, vb_link};
    let link = vb_link(raw)?;
    let lower = raw.to_ascii_lowercase();
    if lower.contains("showpost.php") {
        return Some(None);
    }
    let query = raw.split('#').next().unwrap_or("").split_once('?').map_or("", |(_, q)| q);
    let ok = |kv: &str| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let k = k.to_ascii_lowercase();
        match k.as_str() {
            "t" | "threadid" | "p" | "postid" | "f" | "forumid" | "page" | "pagenumber" | "s" | "highlight" => true,
            "pp" | "daysprune" | "order" | "sort" => v.is_empty() || k == "daysprune" && v == "-1",
            _ => v.is_empty() || k.starts_with("utm_"), // vB 4 basic: `?12-title/page2`
        }
    };
    if !query.replace("&amp;", "&").split('&').filter(|kv| !kv.is_empty()).all(ok) {
        return Some(None);
    }
    Some(match link {
        VbLink::Thread { id, page } if page > 1 => Some(format!("/threads/{id}/page-{page}")),
        VbLink::Thread { id, .. } => Some(format!("/threads/{id}")),
        VbLink::Post { id } => Some(format!("/posts/{id}")),
        VbLink::Forum { id, page } if page > 1 => Some(format!("/forums/{id}/page-{page}")),
        VbLink::Forum { id, .. } => Some(format!("/forums/{id}")),
        VbLink::Member { .. } => None,
    })
}

/// phpBB keys: `/threads/<t>[/start-N]`, `/forums/<f>[/start-N]`, `/posts/<p>`.
/// Returns `None` if the URL isn't a phpBB page at all, `Some(None)` for phpBB
/// pages we skip (sorted, printed, filtered or reply-form variants).
fn phpbb_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{PhpbbLink, phpbb_link, query_params};
    let link = phpbb_link(raw)?;
    let params = query_params(raw);
    let ok_param = |k: &str, v: &str| match k {
        "t" | "f" | "p" | "start" | "sid" | "highlight" | "hilit" => true,
        "postdays" | "topicdays" | "st" => v == "0",
        "postorder" => v == "asc",
        "sk" => v == "t",
        "sd" => v == "a" || v == "d" && raw.contains("viewforum"),
        "utm_source" | "utm_medium" | "utm_campaign" => true,
        _ => false,
    };
    if !params.iter().all(|(k, v)| ok_param(k, v)) {
        return Some(None);
    }
    let with_start = |route: &str, id: i64, start: u32| {
        if start > 0 { format!("/{route}/{id}/start-{start}") } else { format!("/{route}/{id}") }
    };
    let has_post = params.iter().any(|(k, v)| k == "p" && v.parse::<i64>().is_ok());
    Some(match link {
        // `viewtopic.php?t=1&p=55` shows the page holding post 55, whatever `start` says.
        PhpbbLink::Topic { .. } if has_post => {
            let p = params.iter().rev().find(|(k, _)| k == "p").and_then(|(_, v)| v.parse::<i64>().ok())?;
            Some(format!("/posts/{p}"))
        }
        PhpbbLink::Topic { id, start } => Some(with_start("threads", id, start)),
        PhpbbLink::Post { id } => Some(format!("/posts/{id}")),
        PhpbbLink::Forum { id, start } => Some(with_start("forums", id, start)),
        PhpbbLink::Member { .. } => None,
    })
}

/// SMF keys, same shapes as phpBB. `None` = not an SMF address; `Some(None)` = an
/// SMF variant we skip (print view, "all posts", next/previous, sorted lists, ...).
fn smf_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{SmfLink, smf_link, smf_params};
    let params = smf_params(raw)?;
    if !params.iter().any(|(k, _)| k == "topic" || k == "board" || k == "msg") {
        return None;
    }
    let ok = |k: &str| matches!(k, "topic" | "board" | "msg" | "phpsessid" | "topicseen" | "") || k.starts_with("utm_");
    if !params.iter().all(|(k, _)| ok(k)) {
        return Some(None);
    }
    let with_start = |route: &str, id: i64, start: u32| {
        if start > 0 { format!("/{route}/{id}/start-{start}") } else { format!("/{route}/{id}") }
    };
    Some(match smf_link(raw) {
        Some(SmfLink::Topic { id, start }) => Some(with_start("threads", id, start)),
        Some(SmfLink::Post { id }) => Some(format!("/posts/{id}")),
        Some(SmfLink::Board { id, start }) => Some(with_start("forums", id, start)),
        _ => None,
    })
}

/// IPB keys, same shapes as phpBB (`/threads/<t>[/page-N|/start-N]`, `/forums/<f>…`,
/// `/posts/<p>`). `None` = not an IPB address; `Some(None)` = an IPB variant we skip
/// (sorted or filtered lists, previews, report/share forms, print view, ...).
fn ipb_capture_key(raw: &str) -> Option<Option<String>> {
    use crate::urls::{IpbLink, ipb_link, ipb_parts};
    let link = ipb_link(raw)?;
    let parts = ipb_parts(raw)?;
    let ok = |k: &str, v: &str| match k {
        "page" | "st" | "p" | "pid" | "comment" | "showtopic" | "showforum" | "t" | "f" | "s" => true,
        "act" => matches!(v.to_ascii_lowercase().as_str(), "st" | "sf"),
        "do" => v.eq_ignore_ascii_case("findComment"),
        "view" => v.eq_ignore_ascii_case("findpost"),
        "tab" => v == "comments",
        "mode" => v == "linear",
        // IPB 3 board pages link their own defaults.
        "prune_day" => v == "100",
        "sort_by" => v == "Z-A",
        "sort_key" => v == "last_post",
        "topicfilter" => v == "all",
        k => k.starts_with("utm_"),
    };
    if !parts.params.iter().all(|(k, v)| ok(k, v)) {
        return Some(None);
    }
    let key = |route: &str, id: i64, page: u32, start: u32| {
        if page > 1 {
            format!("/{route}/{id}/page-{page}")
        } else if start > 0 {
            format!("/{route}/{id}/start-{start}")
        } else {
            format!("/{route}/{id}")
        }
    };
    Some(match link {
        IpbLink::Topic { id, page, start } => Some(key("threads", id, page, start)),
        IpbLink::Forum { id, page, start } => Some(key("forums", id, page, start)),
        IpbLink::Post { id } => Some(format!("/posts/{id}")),
        IpbLink::Member { .. } => None,
    })
}

fn client(timeout_secs: u64) -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(timeout_secs))
        .build()?)
}

/// GET with retries and exponential backoff for "busy/offline" answers.
fn get_with_retry(client: &reqwest::blocking::Client, url: &str, tries: u32) -> Result<(u16, String)> {
    let mut wait = Duration::from_secs(5);
    let mut last_err = anyhow::anyhow!("no attempt made");
    for attempt in 0..tries {
        if attempt > 0 {
            thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(300));
        }
        match client.get(url).send() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let bytes = resp.bytes().map(|b| b.to_vec()).unwrap_or_default();
                let body = crate::urls::decode_html(&bytes, content_type.as_deref());
                // The Archive answers "Temporarily Offline" pages with various codes.
                let offline = body.contains("<title>Internet Archive: Temporarily Offline</title>");
                if status == 429 || status >= 500 || offline {
                    last_err = anyhow::anyhow!("HTTP {status}{}", if offline { " (Archive offline)" } else { "" });
                    continue;
                }
                return Ok((status, body));
            }
            Err(e) => last_err = e.into(),
        }
    }
    Err(last_err)
}

/// URL prefixes (scheme-less) that hold thread and forum pages.
///
/// `host` may include the board's folder, e.g. `example.com/phpBB2` for a phpBB
/// board that lives in a sub-folder.
pub fn default_prefixes(host: &str, software: Software) -> Vec<String> {
    let host = host.trim_end_matches('/');
    let xenforo = [
        format!("{host}/threads/"),
        format!("{host}/forums/"),
        format!("{host}/index.php?threads/"),
        format!("{host}/index.php?forums/"),
    ];
    let phpbb = [format!("{host}/viewtopic.php"), format!("{host}/viewforum.php")];
    let smf = [
        format!("{host}/index.php?topic="),
        format!("{host}/index.php?board="),
        format!("{host}/index.php/topic,"),
        format!("{host}/index.php/board,"),
    ];
    let ipb = [
        format!("{host}/topic/"),
        format!("{host}/forum/"),
        format!("{host}/index.php?showtopic="),
        format!("{host}/index.php?showforum="),
        format!("{host}/index.php?/topic/"),
        format!("{host}/index.php?/forum/"),
        format!("{host}/?showtopic="),
        format!("{host}/?showforum="),
    ];
    let vanilla = [format!("{host}/discussion/"), format!("{host}/categories/")];
    let discourse = [format!("{host}/t/"), format!("{host}/c/")];
    // vBSEO forums (addresses like /10-board/12-title.html) need --prefix with the board folders.
    let vbulletin = [format!("{host}/showthread.php"), format!("{host}/forumdisplay.php"), format!("{host}/threads/"), format!("{host}/forums/")];
    match software {
        Software::Vanilla => vanilla.to_vec(),
        Software::Vbulletin => vbulletin.to_vec(),
        Software::Discourse => discourse.to_vec(),
        Software::Xenforo => xenforo.to_vec(),
        Software::Phpbb => phpbb.to_vec(),
        Software::Smf => smf.to_vec(),
        Software::Ipb => ipb.to_vec(),
        Software::Auto => xenforo.into_iter().chain(phpbb).chain(smf).chain(ipb).chain(vanilla).chain(vbulletin).chain(discourse).collect(),
    }
}

#[derive(Debug, Default)]
pub struct ListReport {
    pub rows_seen: u64,
    pub pages_queued: u64,
}

/// Step 1: list captures through the CDX API (resumable per prefix). With `until`, captures
/// made after that date are ignored (for domains that were taken over by spam after the forum died).
pub fn list(
    store: &mut Store,
    prefixes: &[String],
    batch: u32,
    until: Option<&str>,
    mut progress: impl FnMut(&str, u64),
) -> Result<ListReport> {
    ensure_schema(store.conn())?;
    let http = client(180)?;
    let mut report = ListReport::default();
    for prefix in prefixes {
        let (mut resume, done) = resume_state(store.conn(), prefix, until)?;
        if done {
            continue;
        }
        loop {
            let url = cdx_list_url(prefix, batch, resume.as_deref(), until)?;
            let (status, body) = get_with_retry(&http, url.as_str(), 8)?;
            if status == 400 {
                // A junk address with an endless path (a crawler trap) makes the resume key
                // so long that CDX refuses it: continue just past that address instead.
                if let Some(skip) = resume.as_deref().and_then(skip_resume_key) {
                    if Some(skip.as_str()) != resume.as_deref() {
                        eprintln!("{prefix}: CDX refused the resume key (junk address); skipping past it");
                        resume = Some(skip);
                        continue;
                    }
                }
            }
            if status != 200 {
                bail!("CDX returned HTTP {status} for {prefix}");
            }
            // Lines of "timestamp original", then optionally a blank line and the resume key.
            let mut next_resume = None;
            let mut lines = body.lines().peekable();
            let tx = store.conn_mut().transaction()?;
            while let Some(line) = lines.next() {
                if line.trim().is_empty() {
                    next_resume = lines.next().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    break;
                }
                let Some((ts, orig)) = line.split_once(' ') else { continue };
                report.rows_seen += 1;
                if !within_until(ts, until) {
                    continue; // CDX already applies `to`; this is a safety net
                }
                let Some(key) = capture_key(orig) else { continue };
                let changed = tx.execute(
                    "INSERT INTO wayback_queue (key, url, timestamp) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET url = excluded.url, timestamp = excluded.timestamp,
                         status = CASE WHEN wayback_queue.status = 'ok' THEN NULL ELSE wayback_queue.status END
                     WHERE excluded.timestamp > wayback_queue.timestamp",
                    params![key, orig, ts],
                )?;
                report.pages_queued += changed as u64;
            }
            let finished = next_resume.is_none();
            tx.execute(
                "INSERT INTO wayback_resume (prefix, resume_key, done, until_ts) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(prefix) DO UPDATE SET resume_key = excluded.resume_key, done = excluded.done,
                     until_ts = excluded.until_ts",
                params![prefix, next_resume, finished as i64, until],
            )?;
            tx.commit()?;
            progress(prefix, report.rows_seen);
            if finished {
                break;
            }
            resume = next_resume;
        }
    }
    Ok(report)
}

pub struct FetchOptions {
    pub workers: usize,
    /// Pause per worker between requests.
    pub delay: Duration,
    /// Stop after this many pages (for trial runs).
    pub limit: Option<usize>,
    /// Keep raw HTML here (gzipped), keyed like the queue.
    pub raw_dir: Option<PathBuf>,
    /// Also retry pages that failed before.
    pub retry_errors: bool,
    /// Only fetch keys starting with this, e.g. `/threads/`.
    pub only: Option<String>,
}

#[derive(Debug, Default)]
pub struct FetchReport {
    pub ok: usize,
    pub skipped: usize,
    pub errors: usize,
}

struct Job {
    key: String,
    url: String,
    timestamp: String,
}

/// Step 2: download, parse and save queued captures.
pub fn fetch(store: &mut Store, opts: &FetchOptions, mut progress: impl FnMut(&FetchReport, usize)) -> Result<FetchReport> {
    ensure_schema(store.conn())?;
    let mut where_clause =
        if opts.retry_errors { "(status IS NULL OR status LIKE 'error:%')" } else { "status IS NULL" }.to_string();
    if let Some(only) = &opts.only {
        // Keys are generated by `capture_key`, so they never contain quotes.
        anyhow::ensure!(!only.contains('\''), "invalid --only value");
        where_clause.push_str(&format!(" AND key LIKE '{only}%'"));
    }
    let mut jobs: Vec<Job> = store
        .conn()
        .prepare(&format!(
            // Forum listings first (they build the board tree), then threads in ID order,
            // then phpBB post links (most of which turn out to be on pages we already have).
            "SELECT key, url, timestamp FROM wayback_queue WHERE {where_clause}
              ORDER BY CASE WHEN key LIKE '/forums/%' THEN 0 WHEN key LIKE '/threads/%' THEN 1 ELSE 2 END, key"
        ))?
        .query_map([], |r| Ok(Job { key: r.get(0)?, url: r.get(1)?, timestamp: r.get(2)? }))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(n) = opts.limit {
        jobs.truncate(n);
    }
    let total = jobs.len();
    if let Some(dir) = &opts.raw_dir {
        fs::create_dir_all(dir)?;
    }

    // phpBB `viewtopic.php?p=N` captures show a page of some topic. Skip the ones
    // whose post we already have (usually from a plain topic-page capture).
    let known_posts: Arc<Mutex<HashSet<i64>>> = Arc::new(Mutex::new(HashSet::new()));
    if jobs.iter().any(|j| j.key.starts_with("/posts/")) {
        let mut set = known_posts.lock().unwrap();
        for id in store.conn().prepare("SELECT id FROM posts")?.query_map([], |r| r.get::<_, i64>(0))? {
            set.insert(id?);
        }
    }

    // Date cut-offs per listed prefix, for finding other copies of a page that fails.
    let cutoffs: Arc<Vec<(String, Option<String>)>> = Arc::new(
        store
            .conn()
            .prepare("SELECT prefix, until_ts FROM wayback_resume")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
            .collect::<rusqlite::Result<_>>()?,
    );

    let queue = Arc::new(Mutex::new(jobs.into_iter()));
    // `None` = not downloaded because we already have that post.
    let (tx, rx) = mpsc::channel::<(Job, Option<Result<(u16, String)>>)>();
    let mut handles = Vec::new();
    for _ in 0..opts.workers.max(1) {
        let queue = Arc::clone(&queue);
        let known_posts = Arc::clone(&known_posts);
        let cutoffs = Arc::clone(&cutoffs);
        let tx = tx.clone();
        let delay = opts.delay;
        handles.push(thread::spawn(move || -> Result<()> {
            let http = client(120)?;
            loop {
                let next = queue.lock().unwrap().next();
                let Some(mut job) = next else { break };
                let post_id = job.key.strip_prefix("/posts/").and_then(|p| p.parse::<i64>().ok());
                if post_id.is_some_and(|p| known_posts.lock().unwrap().contains(&p)) {
                    if tx.send((job, None)).is_err() {
                        break;
                    }
                    continue;
                }
                let url = format!("https://web.archive.org/web/{}id_/{}", job.timestamp, job.url);
                let mut res = get_with_retry(&http, &url, 6);
                if !matches!(res, Ok((200, _))) {
                    // The Wayback Machine sometimes lists a copy it can no longer load (its own
                    // 404 page) or that errors. Try other copies of the same page.
                    let until = cutoff_for(&cutoffs, &job.url);
                    if let Some((ts, orig, found)) = older_copy(&http, &job, until.as_deref()) {
                        job.timestamp = ts;
                        job.url = orig;
                        res = Ok(found);
                    }
                }
                if tx.send((job, Some(res))).is_err() {
                    break;
                }
                thread::sleep(delay);
            }
            Ok(())
        }));
    }
    drop(tx);

    let mut report = FetchReport::default();
    for (job, res) in rx {
        let status = match res {
            None => {
                report.skipped += 1;
                "skipped:have-post".to_string()
            }
            Some(Ok((200, html))) => {
                if let Some(dir) = &opts.raw_dir {
                    save_raw(dir, &job, &html)?;
                }
                match parse_page(&html, &job.url, Software::Auto) {
                    Ok(Some(page)) => {
                        let cap = Capture { url: job.url.clone(), captured_at: job.timestamp.clone(), source: "wayback".into() };
                        store.save(&page, &cap)?;
                        if let crate::model::Page::Thread(t) = &page {
                            known_posts.lock().unwrap().extend(t.posts.iter().map(|p| p.id));
                        }
                        report.ok += 1;
                        "ok".to_string()
                    }
                    Ok(None) => {
                        report.skipped += 1;
                        "skipped".to_string()
                    }
                    Err(e) => {
                        report.errors += 1;
                        format!("error:parse {e}")
                    }
                }
            }
            Some(Ok((code, _))) => {
                report.errors += 1;
                format!("error:HTTP {code}")
            }
            Some(Err(e)) => {
                report.errors += 1;
                format!("error:{e}")
            }
        };
        store.conn().execute(
            "UPDATE wayback_queue SET status = ?1, attempts = attempts + 1, url = ?3, timestamp = ?4 WHERE key = ?2",
            params![status, job.key, job.url, job.timestamp],
        )?;
        progress(&report, total);
    }
    for h in handles {
        h.join().map_err(|_| anyhow::anyhow!("worker panicked"))??;
    }
    Ok(report)
}

#[derive(Debug, Default)]
pub struct ReparseReport {
    pub ok: usize,
    pub skipped: usize,
    pub errors: usize,
    /// Downloaded pages with no raw copy on disk (left as they were).
    pub missing: usize,
}

/// Parse downloaded pages again from their raw copies (after a parser fix), without
/// downloading anything. Covers every page that was downloaded (`ok`, `skipped`, parse errors).
pub fn reparse(store: &mut Store, raw_dir: &std::path::Path, mut progress: impl FnMut(&ReparseReport, usize)) -> Result<ReparseReport> {
    ensure_schema(store.conn())?;
    let jobs: Vec<Job> = store
        .conn()
        .prepare(
            "SELECT key, url, timestamp FROM wayback_queue
              WHERE status IN ('ok', 'skipped') OR status LIKE 'error:parse%'
              ORDER BY CASE WHEN key LIKE '/forums/%' THEN 0 WHEN key LIKE '/threads/%' THEN 1 ELSE 2 END, key",
        )?
        .query_map([], |r| Ok(Job { key: r.get(0)?, url: r.get(1)?, timestamp: r.get(2)? }))?
        .collect::<rusqlite::Result<_>>()?;
    let total = jobs.len();
    let mut report = ReparseReport::default();
    for job in jobs {
        let path = raw_dir.join(raw_name(&job));
        let Ok(file) = fs::File::open(&path) else {
            report.missing += 1;
            progress(&report, total);
            continue;
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(file), &mut bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        // Raw copies are saved as UTF-8 (already decoded when downloaded).
        let html = String::from_utf8_lossy(&bytes).into_owned();
        let status = match parse_page(&html, &job.url, Software::Auto) {
            Ok(Some(page)) => {
                let cap = Capture { url: job.url.clone(), captured_at: job.timestamp.clone(), source: "wayback".into() };
                store.save(&page, &cap)?;
                report.ok += 1;
                "ok".to_string()
            }
            Ok(None) => {
                report.skipped += 1;
                "skipped".to_string()
            }
            Err(e) => {
                report.errors += 1;
                format!("error:parse {e}")
            }
        };
        store.conn().execute("UPDATE wayback_queue SET status = ?1 WHERE key = ?2", params![status, job.key])?;
        progress(&report, total);
    }
    Ok(report)
}

fn raw_name(job: &Job) -> String {
    format!("{}_{}.html.gz", job.key.trim_start_matches('/').replace('/', "_"), job.timestamp)
}

/// Scheme-less, `www.`-less, port-less form of a URL, for comparing with listing prefixes.
fn bare_url(url: &str) -> String {
    let u = url.split_once("://").map_or(url, |x| x.1);
    let u = u.strip_prefix("www.").unwrap_or(u);
    match u.split_once('/') {
        Some((host, rest)) => format!("{}/{rest}", host.split(':').next().unwrap_or(host)),
        None => u.split(':').next().unwrap_or(u).to_string(),
    }
}

/// The `--until` cut-off of the listing prefix a URL came from (longest match).
fn cutoff_for(cutoffs: &[(String, Option<String>)], url: &str) -> Option<String> {
    let bare = bare_url(url);
    cutoffs
        .iter()
        .filter(|(p, _)| bare.starts_with(&bare_url(p)))
        .max_by_key(|(p, _)| p.len())
        .and_then(|(_, u)| u.clone())
}

/// CDX lookups for other copies of `job`'s page: the exact address, plus, for "friendly"
/// paths (`/topic/12-title/`, `/threads/x.1/`), every address under that path, since
/// `?page=2`, `?tab=comments` or `page-2` variants can be the same page. Script addresses
/// (`viewtopic.php`, `index.php`, `/?showtopic=`) only get the exact lookup.
fn alternative_lookups(job: &Job) -> Vec<(String, &'static str)> {
    let bare = bare_url(&job.url);
    let mut out = vec![(bare.clone(), "exact")];
    let (path_part, _) = bare.split_once('?').unwrap_or((&bare, ""));
    let path = path_part.split_once('/').map_or("", |x| x.1);
    let friendly = !path.is_empty() && !path.contains(".php");
    if friendly {
        // Up to the content segment (`topic/12-title/`), so page variants are included.
        let segs: Vec<&str> = path_part.split('/').collect();
        let cut = segs
            .iter()
            .position(|s| matches!(*s, "topic" | "forum" | "threads" | "forums"))
            .map_or(segs.len(), |i| (i + 2).min(segs.len()));
        let base = segs[..cut].join("/");
        let base = if base.ends_with('/') { base } else { format!("{base}/") };
        if base != bare {
            out.push((base, "prefix"));
        }
    }
    out
}

/// Pick other captures of the same page (same queue key), newest first, and download the
/// first one that loads. Returns (timestamp, original URL, (status, body)).
fn older_copy(http: &reqwest::blocking::Client, job: &Job, until: Option<&str>) -> Option<(String, String, (u16, String))> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    for (url, match_type) in alternative_lookups(job) {
        let Ok(mut q) = reqwest::Url::parse(CDX) else { return None };
        q.query_pairs_mut()
            .append_pair("url", &url)
            .append_pair("matchType", match_type)
            .append_pair("filter", "statuscode:200")
            .append_pair("filter", "mimetype:text/html")
            .append_pair("fl", "timestamp,original")
            .append_pair("limit", "2000");
        if let Some(u) = until {
            q.query_pairs_mut().append_pair("to", u);
        }
        let Ok((200, body)) = get_with_retry(http, q.as_str(), 6) else { continue };
        for line in body.lines() {
            let Some((ts, orig)) = line.trim().split_once(' ') else { continue };
            if ts == job.timestamp || !within_until(ts, until) || capture_key(orig).as_deref() != Some(job.key.as_str()) {
                continue;
            }
            if !candidates.iter().any(|(t, o)| t == ts && o == orig) {
                candidates.push((ts.to_string(), orig.to_string()));
            }
        }
    }
    // Newest first, but skip other copies from the same crawl day as the failed one:
    // they usually sit in the same damaged storage block.
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let day = &job.timestamp[..job.timestamp.len().min(8)];
    let (other_days, same_day): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|(t, _)| !t.starts_with(day));
    for (ts, orig) in other_days.into_iter().take(4).chain(same_day.into_iter().take(1)) {
        let url = format!("https://web.archive.org/web/{ts}id_/{orig}");
        if let Ok((200, body)) = get_with_retry(http, &url, 3) {
            return Some((ts, orig, (200, body)));
        }
        thread::sleep(Duration::from_millis(500));
    }
    None
}

fn save_raw(dir: &std::path::Path, job: &Job, html: &str) -> Result<()> {
    let name = raw_name(job);
    let path = dir.join(name);
    let file = fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    // First line records the original URL so the file can be re-imported on its own.
    writeln!(gz, "<!-- forumark-source: {} {} -->", job.url, job.timestamp)?;
    gz.write_all(html.as_bytes())?;
    gz.finish()?;
    Ok(())
}

/// Queue status counts, for progress display.
pub fn queue_status(conn: &Connection) -> Result<Vec<(String, i64)>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(
        "SELECT CASE WHEN status IS NULL THEN 'pending' WHEN status LIKE 'error:%' THEN 'error' ELSE status END s,
                COUNT(*) FROM wayback_queue GROUP BY s ORDER BY s",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn until_cutoff() {
        assert_eq!(parse_until("20160531").unwrap(), "20160531");
        assert_eq!(parse_until("2016-05-31").unwrap(), "20160531");
        assert!(parse_until("31-05-2016x").is_err());
        assert!(parse_until("201").is_err());
        assert!(within_until("20160531235959", Some("20160531")));
        assert!(!within_until("20160601000000", Some("20160531")));
        assert!(within_until("20990101000000", None));
        let url = cdx_list_url("f.com/threads/", 10, Some("k"), Some("20160531")).unwrap();
        assert!(url.as_str().contains("to=20160531"), "{url}");
        assert!(!cdx_list_url("f.com/threads/", 10, None, None).unwrap().as_str().contains("to="));
    }

    #[test]
    fn until_is_remembered_per_prefix() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.conn();
        // A database made before 0.6 has no until_ts column yet.
        conn.execute_batch(
            "CREATE TABLE wayback_resume (prefix TEXT PRIMARY KEY, resume_key TEXT, done INTEGER NOT NULL DEFAULT 0);
             INSERT INTO wayback_resume VALUES ('old.com/', 'r1', 0);",
        )
        .unwrap();
        ensure_schema(conn).unwrap();
        ensure_schema(conn).unwrap(); // running it twice is fine
        assert_eq!(resume_state(conn, "old.com/", None).unwrap(), (Some("r1".into()), false));
        assert!(resume_state(conn, "old.com/", Some("2016")).is_err());
        conn.execute("INSERT INTO wayback_resume VALUES ('spam.com/', 'r2', 0, '20160531')", []).unwrap();
        assert_eq!(resume_state(conn, "spam.com/", Some("20160531")).unwrap(), (Some("r2".into()), false));
        let err = resume_state(conn, "spam.com/", None).unwrap_err().to_string();
        assert!(err.contains("--until 20160531"), "{err}");
        assert!(resume_state(conn, "spam.com/", Some("20170101")).is_err());
        assert_eq!(resume_state(conn, "new.com/", Some("2016")).unwrap(), (None, false));
    }

    #[test]
    fn keys() {
        assert_eq!(capture_key("https://f.com/threads/a-b.95474/").as_deref(), Some("/threads/95474"));
        assert_eq!(capture_key("http://f.com/threads/renamed.95474/page-3").as_deref(), Some("/threads/95474/page-3"));
        assert_eq!(capture_key("http://f.com/index.php?threads/a.9/page-2").as_deref(), Some("/threads/9/page-2"));
        assert_eq!(capture_key("http://f.com/forums/plugins.12/page-4").as_deref(), Some("/forums/12/page-4"));
        assert_eq!(capture_key("https://f.com/threads/a.1/post-55"), None);
        assert_eq!(capture_key("https://f.com/threads/a.1/reply"), None);
        assert_eq!(capture_key("https://f.com/forums/a.12/?prefix_id=3"), None);
        assert_eq!(capture_key("https://f.com/threads/a.1/page-2?foo=1"), None);
        assert_eq!(capture_key("https://f.com/members/bob.1/"), None);
        assert_eq!(capture_key("https://f.com/threads/a.1/page-1").as_deref(), Some("/threads/1"));
    }

    #[test]
    fn phpbb_keys() {
        assert_eq!(capture_key("http://f.com:80/phpBB/viewtopic.php?t=200004").as_deref(), Some("/threads/200004"));
        assert_eq!(
            capture_key("http://f.com/phpBB/viewtopic.php?t=9&postdays=0&postorder=asc&start=15").as_deref(),
            Some("/threads/9/start-15")
        );
        assert_eq!(
            capture_key("https://f.com/community/viewtopic.php?f=1&t=427852&p=6418955&sid=2fb6").as_deref(),
            Some("/posts/6418955")
        );
        assert_eq!(capture_key("https://f.com/viewtopic.php?p=55#p55").as_deref(), Some("/posts/55"));
        assert_eq!(capture_key("https://f.com/viewforum.php?f=3&start=50").as_deref(), Some("/forums/3/start-50"));
        assert_eq!(capture_key("https://f.com/viewtopic.php?t=9&view=print"), None);
        assert_eq!(capture_key("https://f.com/viewtopic.php?t=9&postorder=desc"), None);
        assert_eq!(capture_key("https://f.com/viewtopic.php"), None);
        assert_eq!(capture_key("https://f.com/memberlist.php?mode=viewprofile&u=3"), None);
    }

    #[test]
    fn fallback_lookups() {
        let job = |url: &str, key: &str| Job { key: key.into(), url: url.into(), timestamp: "20220514042452".into() };
        let j = job("https://www.f.com/topic/10654-learning-skills/?tab=comments", "/threads/10654");
        assert_eq!(
            alternative_lookups(&j),
            vec![("f.com/topic/10654-learning-skills/?tab=comments".to_string(), "exact"), ("f.com/topic/10654-learning-skills/".to_string(), "prefix")]
        );
        let j = job("http://www.f.com:80/topic/5-x/page-3", "/threads/5/page-3");
        assert_eq!(alternative_lookups(&j)[1], ("f.com/topic/5-x/".to_string(), "prefix"));
        let j = job("https://f.com/forum/viewtopic.php?t=5", "/threads/5");
        assert_eq!(alternative_lookups(&j), vec![("f.com/forum/viewtopic.php?t=5".to_string(), "exact")]);
        let j = job("http://f.com:80/?showtopic=139&st=40", "/threads/139/start-40");
        assert_eq!(alternative_lookups(&j).len(), 1);
        let cut = vec![("rpgmakercentral.com/topic/".to_string(), Some("20231231".to_string())), ("rpgmakervxace.net/topic/".to_string(), Some("20171231".to_string()))];
        assert_eq!(cutoff_for(&cut, "http://www.rpgmakervxace.net:80/topic/1-x/").as_deref(), Some("20171231"));
        assert_eq!(cutoff_for(&cut, "https://www.rpgmakercentral.com/topic/1-x/").as_deref(), Some("20231231"));
        assert_eq!(cutoff_for(&cut, "https://other.example/topic/1-x/"), None);
    }

    #[test]
    fn ipb_keys() {
        assert_eq!(capture_key("http://www.f.com:80/topic/2200-greetings/").as_deref(), Some("/threads/2200"));
        assert_eq!(capture_key("http://f.com/topic/21276-x/page-5").as_deref(), Some("/threads/21276/page-5"));
        assert_eq!(capture_key("https://f.com/topic/14302-x/?page=7").as_deref(), Some("/threads/14302/page-7"));
        assert_eq!(capture_key("https://f.com/topic/14302-x/?page=7&tab=comments").as_deref(), Some("/threads/14302/page-7"));
        assert_eq!(capture_key("http://f.com/topic/1-x/page__st__40").as_deref(), Some("/threads/1/start-40"));
        assert_eq!(capture_key("http://f.com/topic/1-x/page__pid__9#entry9").as_deref(), Some("/posts/9"));
        assert_eq!(capture_key("https://f.com/topic/1-x/?preview=1").as_deref(), None);
        assert_eq!(capture_key("https://f.com/topic/1-x/?do=email&comment=5").as_deref(), None);
        assert_eq!(capture_key("https://f.com/topic/1-x/?do=reportComment&comment=5").as_deref(), None);
        assert_eq!(capture_key("http://f.com:80/?showtopic=139&st=40").as_deref(), Some("/threads/139/start-40"));
        assert_eq!(capture_key("http://f.com/index.php?showtopic=139&mode=threaded").as_deref(), None);
        assert_eq!(capture_key("http://f.com/index.php?showforum=12&prune_day=100&sort_by=Z-A&sort_key=last_post&topicfilter=all&st=30").as_deref(), Some("/forums/12/start-30"));
        assert_eq!(capture_key("http://f.com/forum/10-general/?sort_key=views").as_deref(), None);
        assert_eq!(capture_key("http://f.com/forum/10-general/page-12").as_deref(), Some("/forums/10/page-12"));
        assert_eq!(capture_key("https://f.com/profile/7-bob/").as_deref(), None);
        // Other software keeps its keys.
        assert_eq!(capture_key("https://f.com/threads/a.12/page-2").as_deref(), Some("/threads/12/page-2"));
        assert_eq!(capture_key("https://f.com/forum/viewtopic.php?t=5").as_deref(), Some("/threads/5"));
    }

    #[test]
    fn smf_keys() {
        assert_eq!(capture_key("https://f.com/index.php?topic=4.0").as_deref(), Some("/threads/4"));
        assert_eq!(capture_key("https://f.com/index.php?topic=4.25").as_deref(), Some("/threads/4/start-25"));
        assert_eq!(capture_key("http://f.com:80/index.php/topic,20005.0.html").as_deref(), Some("/threads/20005"));
        assert_eq!(capture_key("http://f.com:80/index.php?topic=20005.msg253566").as_deref(), Some("/posts/253566"));
        assert_eq!(capture_key("https://f.com/forum/index.php?board=100.0").as_deref(), Some("/forums/100"));
        assert_eq!(capture_key("https://f.com/index.php?board=1").as_deref(), Some("/forums/1"));
        assert_eq!(capture_key("https://f.com/index.php?topic=4.0;all"), None);
        assert_eq!(capture_key("https://f.com/index.php?topic=10015.0;prev_next=next"), None);
        assert_eq!(capture_key("http://f.com/index.php/topic,20005.0/prev_next,prev.html"), None);
        assert_eq!(capture_key("https://f.com/index.php?action=printpage;topic=4.0"), None);
        assert_eq!(capture_key("https://f.com/index.php?topic=4.new"), None);
        assert_eq!(capture_key("https://f.com/index.php?threads/a.9/page-2").as_deref(), Some("/threads/9/page-2"));
    }

    #[test]
    fn skips_junk_resume_keys() {
        use std::io::{Read, Write};
        let junk = format!("com,arcgames,forum)/startrekonline/discussion/1138754/{} 20250608204543", "tags,%20a%20direct%20link=/".repeat(300));
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(junk.as_bytes()).unwrap();
        let key = super::b64_encode(&enc.finish().unwrap());
        let skip = super::skip_resume_key(&key).unwrap();
        let mut text = String::new();
        flate2::read::ZlibDecoder::new(&super::b64_decode(&skip).unwrap()[..]).read_to_string(&mut text).unwrap();
        // Skips the junk address family only (every repeat starts with the same short path).
        assert_eq!(text, "com,arcgames,forum)/startrekonline/discussion/1138754/tags,%20a%20direct%20link=~ 00000000000000");
        // The real key from Dec 19 decodes too (standard base64 with zlib header "eJ").
        assert!(super::b64_decode("eJxLzs/VSSxKTk/MTS3WScsvKs3V1C8uSSwqKUrNzs/LycxL1U/JLE4uLS7OzM/TNzQ0tjA3NVUwQAEAXWUWIQ==").is_some());
        // A normal key has nothing to skip.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"com,example)/threads/12 20200101000000").unwrap();
        assert!(super::skip_resume_key(&super::b64_encode(&enc.finish().unwrap())).is_none());
    }
}
