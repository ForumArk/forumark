//! Import a Vanilla forum collected through its public API (`/api/v2/categories`,
//! `/discussions`, `/comments`, `/polls`), as fans do before a forum closes.
//!
//! The layout of the files doesn't matter: every record is recognised by its own fields.
//! Read are JSON files (one record, a list, or one of either per line) and SQLite files (any
//! table with a column of such JSON), plain or compressed with gzip or zstd.
//!
//! Ids and pages match what the Vanilla parser makes of the forum's own pages
//! (`parse::vanilla`): opening post = 10^12 + discussion number, 30 replies per page in order
//! of date, boards numbered by their address name. So Wayback captures of the same forum fill
//! in what a collection lacks and the two merge cleanly.
//!
//! Everything goes through a temporary SQLite file first, because replies can come in any
//! order and don't fit in memory for a big forum. When a record appears twice, the last one
//! read counts, so later deliveries can simply be added to the folder.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params, types::ValueRef};
use scraper::Html;
use serde_json::Value;

use crate::model::{Forum, Post, ThreadPage, User};
use crate::parse::xenforo::visible_text;
use crate::urls::{VANILLA_FIRST_POST, VanillaLink, vanilla_base_path, vanilla_link};

/// Replies per page (Vanilla's default; checked against captures of the ESO forums).
pub const PER_PAGE: usize = 30;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub categories: u64,
    pub discussions: u64,
    pub comments: u64,
    pub polls: u64,
    /// "Moved: ..." signposts to another discussion, left out.
    pub moved: u64,
    /// JSON values that are none of these.
    pub other: u64,
    /// Lines, cells or files that couldn't be read as JSON.
    pub unreadable: u64,
    /// Records without a rendered `body`.
    pub no_body: u64,
    /// Discussions of other communities (languages), by community folder.
    pub other_communities: BTreeMap<String, u64>,
    /// Replies whose discussion isn't in the collection.
    pub orphans: u64,
    /// Discussions with fewer replies than the forum counted, and how many are missing.
    pub incomplete: u64,
    pub missing_replies: u64,
}

#[derive(Clone)]
struct Category {
    title: String,
    path: Option<String>,
    parent: Option<i64>,
}

/// A collection being imported: staged records plus the report.
pub struct Collection {
    db: Connection,
    db_path: PathBuf,
    pub report: Report,
}

impl Drop for Collection {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.db_path);
    }
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// The folder a community lives in: `en` for `/en/discussion/12/title`, "" when there is none.
fn community_of(url: &str) -> String {
    let path = url.split_once("://").map_or(url, |(_, r)| r.split_once('/').map_or("", |(_, p)| p));
    let mut seg = path.trim_start_matches('/').split('/');
    match seg.next() {
        Some("discussion") | Some("categories") | None => String::new(),
        Some(s) => s.to_string(),
    }
}

impl Collection {
    /// `staging` is a temporary file; it is removed again at the end.
    pub fn new(staging: &Path) -> Result<Self> {
        let _ = fs::remove_file(staging);
        let db = Connection::open(staging).with_context(|| format!("creating {}", staging.display()))?;
        db.execute_batch(
            "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA cache_size = -200000;
             CREATE TABLE categories (id INTEGER PRIMARY KEY, title TEXT, url TEXT, parent INTEGER);
             CREATE TABLE discussions (id INTEGER PRIMARY KEY, category INTEGER, title TEXT, url TEXT, date TEXT,
                                       user_id INTEGER, user TEXT, body TEXT, replies INTEGER);
             CREATE TABLE comments (id INTEGER PRIMARY KEY, discussion INTEGER NOT NULL, date TEXT,
                                    user_id INTEGER, user TEXT, body TEXT);
             CREATE TABLE polls (discussion INTEGER PRIMARY KEY, html TEXT NOT NULL);
             BEGIN;",
        )?;
        Ok(Self { db, db_path: staging.to_path_buf(), report: Report::default() })
    }

    /// Read a file, or every file in a folder (in name order, so later deliveries win).
    pub fn read(&mut self, path: &Path) -> Result<()> {
        if path.is_dir() {
            let mut entries: Vec<_> =
                fs::read_dir(path).with_context(|| format!("reading {}", path.display()))?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<_>>()?;
            entries.sort();
            for e in entries {
                self.read(&e)?;
            }
            return Ok(());
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let is = |ends: &[&str]| ends.iter().any(|e| name.ends_with(e));
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut head = [0u8; 16];
        let n = file.read(&mut head)?;
        file.rewind()?;
        eprintln!("reading {}", path.display());
        if head[..n].starts_with(b"SQLite format 3") {
            return self.read_sqlite(path);
        }
        // Checksums, readme files, attachments and the like.
        if !is(&[".json", ".jsonl", ".ndjson", ".gz", ".zst"]) || is(&[".tar.gz", ".tar.zst"]) {
            eprintln!("  skipped: not JSON or SQLite (unpack .tar, .zip and .7z files first)");
            return Ok(());
        }
        self.read_json(BufReader::with_capacity(1 << 20, decompress(file, &head[..n])?)).with_context(|| format!("reading {}", path.display()))
    }

    /// One JSON value per line, or the whole file as one value.
    fn read_json(&mut self, mut r: impl BufRead) -> Result<()> {
        let mut line = Vec::new();
        while r.read_until(b'\n', &mut line)? > 0 {
            if !line.iter().all(u8::is_ascii_whitespace) {
                match serde_json::from_slice::<Value>(&line) {
                    Ok(v) => self.add(v)?,
                    // A pretty-printed file: the value goes on after this line.
                    Err(e) if e.is_eof() => {
                        r.read_to_end(&mut line)?;
                        match serde_json::from_slice::<Value>(&line) {
                            Ok(v) => self.add(v)?,
                            Err(_) => self.report.unreadable += 1,
                        }
                    }
                    Err(_) => self.report.unreadable += 1,
                }
            }
            line.clear();
        }
        Ok(())
    }

    fn read_sqlite(&mut self, path: &Path) -> Result<()> {
        let src = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tables: Vec<String> = src
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for t in tables {
            let mut q = src.prepare(&format!("SELECT * FROM \"{}\"", t.replace('"', "\"\"")))?;
            let columns = q.column_count();
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                for c in 0..columns {
                    let (ValueRef::Text(raw) | ValueRef::Blob(raw)) = row.get_ref(c)? else { continue };
                    let json = if raw.starts_with(&[0x1f, 0x8b]) || raw.starts_with(&ZSTD) {
                        let mut out = Vec::new();
                        if decompress(raw, raw)?.read_to_end(&mut out).is_err() {
                            self.report.unreadable += 1;
                            continue;
                        }
                        out
                    } else if raw.starts_with(b"{") || raw.starts_with(b"[") {
                        raw.to_vec()
                    } else {
                        continue;
                    };
                    match serde_json::from_slice(&json) {
                        Ok(v) => self.add(v)?,
                        Err(_) => self.report.unreadable += 1,
                    }
                }
            }
        }
        Ok(())
    }

    /// Add one API record, or every record in a list.
    pub fn add(&mut self, v: Value) -> Result<()> {
        if let Value::Array(list) = v {
            return list.into_iter().try_for_each(|x| self.add(x));
        }
        if let (Some(_), Some(discussion), Some(html)) = (int(&v["pollID"]), int(&v["discussionID"]), poll_html(&v)) {
            self.db.prepare_cached("INSERT OR REPLACE INTO polls VALUES (?1, ?2)")?.execute(params![discussion, html])?;
            return Ok(());
        }
        if v["type"] == "redirect" {
            self.report.moved += 1;
            return Ok(());
        }
        let (comment, discussion, category) = (int(&v["commentID"]), int(&v["discussionID"]), int(&v["categoryID"]));
        let user = || {
            let id = int(&v["insertUserID"]).or_else(|| int(&v["insertUser"]["userID"])).filter(|n| *n > 0);
            (id, text(&v["insertUser"], "name").trim().to_string())
        };
        if comment.is_some() || (discussion.is_some() && v["name"].is_string()) {
            if !v["body"].is_string() {
                self.report.no_body += 1;
            }
        }
        match (comment, discussion, category) {
            (Some(id), Some(discussion), _) => {
                let (user_id, name) = user();
                self.db
                    .prepare_cached("INSERT OR REPLACE INTO comments VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
                    .execute(params![id, discussion, text(&v, "dateInserted"), user_id, name, text(&v, "body")])?;
            }
            (None, Some(id), _) if v["name"].is_string() => {
                let (user_id, name) = user();
                let url = v["canonicalUrl"].as_str().or(v["url"].as_str()).unwrap_or_default();
                self.db
                    .prepare_cached("INSERT OR REPLACE INTO discussions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?
                    .execute(params![id, category, crate::parse::vanilla::undo_double_escape(text(&v, "name")), url, text(&v, "dateInserted"), user_id, name, text(&v, "body"), int(&v["countComments"])])?;
            }
            (None, None, Some(id)) if v["urlcode"].is_string() || v["parentCategoryID"].is_number() => {
                self.db
                    .prepare_cached("INSERT OR REPLACE INTO categories VALUES (?1, ?2, ?3, ?4)")?
                    .execute(params![id, text(&v, "name"), text(&v, "url"), int(&v["parentCategoryID"]).filter(|p| *p > 0)])?;
                // Category trees hold their boards inside.
                if let Some(children) = v.get("children").filter(|c| c.is_array()) {
                    self.add(children.clone())?;
                }
            }
            _ => self.report.other += 1,
        }
        Ok(())
    }

    /// Calls `f` with the pages of each discussion in `community` (`en`; "" = the forum has none).
    pub fn for_each_thread(&mut self, community: &str, mut f: impl FnMut(Vec<ThreadPage>) -> Result<()>) -> Result<()> {
        eprintln!("sorting replies");
        self.db.execute_batch("COMMIT; CREATE INDEX comments_discussion ON comments(discussion, date, id);")?;
        let count = |sql: &str| self.db.query_row(sql, [], |r| r.get::<_, i64>(0)).map(|n| n as u64);
        self.report.categories = count("SELECT COUNT(*) FROM categories")?;
        self.report.discussions = count("SELECT COUNT(*) FROM discussions")?;
        self.report.comments = count("SELECT COUNT(*) FROM comments")?;
        self.report.polls = count("SELECT COUNT(*) FROM polls")?;
        self.report.orphans = count("SELECT COUNT(*) FROM comments WHERE discussion NOT IN (SELECT id FROM discussions)")?;

        let categories: HashMap<i64, Category> = self
            .db
            .prepare("SELECT id, title, url, parent FROM categories")?
            .query_map([], |r| {
                let url: String = r.get(2)?;
                Ok((r.get(0)?, Category { title: r.get::<_, String>(1)?.trim().to_string(), path: vanilla_base_path(&url), parent: r.get(3)? }))
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut threads = self.db.prepare("SELECT id, category, title, url, date, user_id, user, body || COALESCE(html, ''), replies
               FROM discussions LEFT JOIN polls ON discussion = id ORDER BY id")?;
        let mut comments = self.db.prepare("SELECT id, date, user_id, user, body FROM comments WHERE discussion = ?1 ORDER BY date, id")?;
        let mut rows = threads.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let url: String = r.get(3)?;
            let found = community_of(&url);
            if found != community {
                *self.report.other_communities.entry(found).or_default() += 1;
                continue;
            }
            let Some(path) = vanilla_base_path(&url) else {
                self.report.unreadable += 1;
                continue;
            };
            let mut posts = vec![post(VANILLA_FIRST_POST + id, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)];
            for c in comments.query_map([id], |c| Ok(post(c.get(0)?, c.get(1)?, c.get(2)?, c.get(3)?, c.get(4)?)))? {
                posts.push(c?);
            }
            let missing = r.get::<_, Option<i64>>(8)?.unwrap_or(0) - (posts.len() as i64 - 1);
            if missing > 0 {
                self.report.incomplete += 1;
                self.report.missing_replies += missing as u64;
            }
            let title: String = r.get(2)?;
            let forums = r.get::<_, Option<i64>>(1)?.map(|c| trail(&categories, c)).unwrap_or_default();
            f(pages(id, title.trim(), &path, forums, posts))?;
        }
        Ok(())
    }
}

/// A poll's choices and results, shown under the opening post. Who voted for what (the API
/// lists that too) is left out on purpose.
fn poll_html(v: &Value) -> Option<String> {
    let mut options: Vec<&Value> = v["pollOption"].as_array()?.iter().collect();
    options.sort_by_key(|o| int(&o["sort"]));
    let votes = |o: &Value| int(&o["countVotes"]).unwrap_or(0).max(0);
    let total: i64 = options.iter().map(|o| votes(o)).sum();
    let count = |n: i64| if n == 1 { "1 vote".to_string() } else { format!("{n} votes") };
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut out = format!("<div class=\"poll\"><p><b>Poll: {}</b> ({})</p><ul>", esc(text(v, "name")), count(total));
    for o in options {
        let share = (votes(o) * 100).checked_div(total).unwrap_or(0);
        out.push_str(&format!("<li>{}: {share}% ({})</li>", esc(&visible_text(Html::parse_fragment(text(o, "body")).root_element())), count(votes(o))));
    }
    out.push_str("</ul></div>");
    Some(out)
}

const ZSTD: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Undo gzip or zstd compression, told by the first bytes.
fn decompress<'a>(r: impl Read + 'a, head: &[u8]) -> Result<Box<dyn Read + 'a>> {
    Ok(if head.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::MultiGzDecoder::new(r))
    } else if head.starts_with(&ZSTD) {
        Box::new(ZstdFrames { decoder: None, source: Some(Peek { r, buf: [0; 4], len: 0, pos: 0 }) })
    } else {
        Box::new(r)
    })
}

/// A zstd file can be several compressed frames in a row (files joined with `cat`, or written
/// in parallel). The decoder stops after one; this goes on until the end of the file.
struct ZstdFrames<R: Read> {
    decoder: Option<ruzstd::decoding::StreamingDecoder<Peek<R>, ruzstd::decoding::FrameDecoder>>,
    source: Option<Peek<R>>,
}

/// A reader that can look at the next four bytes first.
struct Peek<R> {
    r: R,
    buf: [u8; 4],
    len: usize,
    pos: usize,
}

impl<R: Read> Peek<R> {
    /// The next four bytes (fewer at the end of the file).
    fn peek(&mut self) -> std::io::Result<&[u8]> {
        self.buf.copy_within(self.pos..self.len, 0);
        self.len -= self.pos;
        self.pos = 0;
        while self.len < 4 {
            match self.r.read(&mut self.buf[self.len..])? {
                0 => break,
                n => self.len += n,
            }
        }
        Ok(&self.buf[..self.len])
    }
}

impl<R: Read> Read for Peek<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.len {
            let n = out.len().min(self.len - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.r.read(out)
    }
}

impl<R: Read> Read for ZstdFrames<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(d) = &mut self.decoder {
                let n = d.read(out)?;
                if n > 0 {
                    return Ok(n);
                }
                self.source = self.decoder.take().map(|d| d.into_inner());
            }
            let Some(mut src) = self.source.take() else { return Ok(0) };
            let magic = src.peek()?.to_vec();
            if magic.is_empty() {
                return Ok(0);
            }
            // Frames with extra information instead of data (0x184D2A50 to 0x184D2A5F): skip.
            if magic.len() == 4 && magic[0] & 0xf0 == 0x50 && magic[1..] == [0x2a, 0x4d, 0x18] {
                let mut head = [0u8; 8];
                src.read_exact(&mut head)?;
                let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
                std::io::copy(&mut (&mut src).take(size), &mut std::io::sink())?;
                self.source = Some(src);
                continue;
            }
            self.decoder = Some(ruzstd::decoding::StreamingDecoder::new_with_max_window_size(src, 1 << 31).map_err(std::io::Error::other)?);
        }
    }
}

fn post(id: i64, date: String, user_id: Option<i64>, name: String, body: String) -> Post {
    Post {
        id,
        author: User { id: user_id, name: if name.is_empty() { "Guest".into() } else { name } },
        posted_at: DateTime::parse_from_rfc3339(&date).ok().map(|d| d.with_timezone(&Utc).to_rfc3339()),
        body_text: visible_text(Html::parse_fragment(&body).root_element()),
        body_html: body.trim().to_string(),
        attachments: Vec::new(),
    }
}

/// Boards above a discussion, outermost first. The community itself has no board address
/// (`/en/categories`), which ends the trail just like on the forum's pages.
fn trail(categories: &HashMap<i64, Category>, id: i64) -> Vec<Forum> {
    let mut chain: Vec<Forum> = Vec::new();
    let mut cur = categories.get(&id);
    while let Some(c) = cur {
        let Some(path) = &c.path else { break };
        let Some(VanillaLink::Category { id, .. }) = vanilla_link(path) else { break };
        if chain.iter().any(|f| f.id == id) {
            break; // bad data could form a circle
        }
        chain.push(Forum { id, title: c.title.clone(), path: path.clone(), parent_id: None });
        cur = c.parent.and_then(|p| categories.get(&p));
    }
    chain.reverse();
    for i in 1..chain.len() {
        chain[i].parent_id = Some(chain[i - 1].id);
    }
    chain
}

fn pages(thread_id: i64, title: &str, path: &str, forums: Vec<Forum>, mut posts: Vec<Post>) -> Vec<ThreadPage> {
    let total_pages = (posts.len() - 1).div_ceil(PER_PAGE).max(1) as u32;
    let title = if title.is_empty() { format!("Discussion {thread_id}") } else { title.to_string() };
    (1..=total_pages)
        .map(|page| {
            // Page 1 also has the opening post.
            let n = if page == 1 { PER_PAGE + 1 } else { PER_PAGE };
            let rest = posts.split_off(n.min(posts.len()));
            let here = std::mem::replace(&mut posts, rest);
            ThreadPage { thread_id, title: title.clone(), path: path.to_string(), forums: forums.clone(), page, total_pages, posts: here }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::urls::vanilla_category_id;
    use std::io::Write;

    const CATEGORIES: &str = r#"[{"categoryID":327,"name":"English","urlcode":"en","parentCategoryID":null,"url":"https://f.example/en/categories","children":[
        {"categoryID":331,"name":"General","urlcode":"general","parentCategoryID":327,"url":"https://f.example/en/categories/general","children":[]},
        {"categoryID":314,"name":"General Discussion","urlcode":"general-discussion","parentCategoryID":331,"url":"https://f.example/en/categories/general-discussion"}]}]"#;

    fn discussion(id: i64, lang: &str, replies: i64) -> String {
        format!(
            r#"{{"discussionID":{id},"name":"Add-ons &amp; more","body":"Please <b>state</b> why.","categoryID":314,"dateInserted":"2014-05-21T23:51:26+00:00","insertUserID":46,"insertUser":{{"userID":46,"name":"opener"}},"countComments":{replies},"url":"https://f.example/{lang}/discussion/{id}/add-ons-more"}}"#
        )
    }

    fn comment(id: i64, discussion: i64, minute: i64) -> String {
        format!(
            r#"{{"commentID":{id},"discussionID":{discussion},"name":"Re: Add-ons","categoryID":314,"body":"Reply {id}<br/>end","dateInserted":"2014-05-22T01:{minute:02}:00+00:00","insertUserID":0,"insertUser":{{"userID":0,"name":""}}}}"#
        )
    }

    fn threads(c: &mut Collection, community: &str) -> Vec<Vec<ThreadPage>> {
        let mut all = Vec::new();
        c.for_each_thread(community, |p| Ok(all.push(p))).unwrap();
        all
    }

    #[test]
    fn jsonl_folder_becomes_pages_like_the_forum() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir(&data).unwrap();
        // Pretty-printed list, gzip lines, plain lines with junk, and a file that isn't data.
        fs::write(data.join("categories.json"), CATEGORIES).unwrap();
        let mut gz = flate2::write::GzEncoder::new(File::create(data.join("discussions.jsonl.gz")).unwrap(), flate2::Compression::fast());
        writeln!(gz, "{}\n{}", discussion(12, "en", 36), discussion(13, "de", 0)).unwrap();
        gz.finish().unwrap();
        // 35 replies, newest first; one of them twice; one of an unknown discussion.
        let mut lines: Vec<String> = (0..35).rev().map(|n| comment(900 + n, 12, n)).collect();
        lines.extend([comment(905, 12, 5), comment(990, 77, 1), "{broken".into(), r#"{"userID":1}"#.into(), String::new()]);
        fs::write(data.join("comments.jsonl"), lines.join("\n")).unwrap();
        fs::write(data.join("SHA256SUMS"), "abc").unwrap();

        let staging = dir.path().join("staging.db");
        let mut c = Collection::new(&staging).unwrap();
        c.read(&data).unwrap();
        let all = threads(&mut c, "en");
        assert_eq!(all.len(), 1);
        let p = &all[0];
        assert_eq!(p.iter().map(|p| (p.page, p.total_pages, p.posts.len())).collect::<Vec<_>>(), [(1, 2, 31), (2, 2, 5)]);
        assert_eq!((p[0].title.as_str(), p[0].path.as_str()), ("Add-ons & more", "/en/discussion/12/add-ons-more"));
        let trail: Vec<_> = p[0].forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str(), f.parent_id)).collect();
        let (g, d) = (vanilla_category_id("general"), vanilla_category_id("general-discussion"));
        assert_eq!(trail, [(g, "General", "/en/categories/general", None), (d, "General Discussion", "/en/categories/general-discussion", Some(g))]);
        let first = &p[0].posts[0];
        assert_eq!((first.id, first.author.id, first.author.name.as_str(), first.body_text.trim()), (VANILLA_FIRST_POST + 12, Some(46), "opener", "Please state why."));
        assert_eq!(first.posted_at.as_deref(), Some("2014-05-21T23:51:26+00:00"));
        assert_eq!((p[0].posts[1].id, p[1].posts[4].id), (900, 934), "in order of date");
        assert_eq!((p[1].posts[0].author.id, p[1].posts[0].author.name.as_str()), (None, "Guest"));
        assert_eq!(
            c.report,
            Report {
                categories: 3,
                discussions: 2,
                comments: 36,
                other: 1,
                unreadable: 1,
                other_communities: [("de".to_string(), 1)].into(),
                orphans: 1,
                incomplete: 1,
                missing_replies: 1,
                ..Default::default()
            }
        );
        drop(c);
        assert!(!staging.exists());
    }

    #[test]
    fn polls_shown_without_voters_and_moved_signposts_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Collection::new(&dir.path().join("staging.db")).unwrap();
        let mut json = |s: &str| c.add(serde_json::from_str(s).unwrap()).unwrap();
        json(&discussion(12, "en", 0));
        json(r#"{"pollID":7,"name":"Which <class>?","discussionID":12,"categoryID":314,"pollOption":[
            {"pollOptionID":2,"body":"Templar","sort":2,"countVotes":1,"votedUsers":[{"userID":5,"name":"secretvoter"}]},
            {"pollOptionID":1,"body":"Sorcerer &amp; pets","sort":1,"countVotes":2,"votedUsers":[]}]}"#);
        json(r#"{"discussionID":13,"type":"redirect","name":"Moved: x","body":"moved","categoryID":314,"url":"https://f.example/en/discussion/13/moved-x"}"#);
        let all = threads(&mut c, "en");
        assert_eq!((all.len(), c.report.polls, c.report.moved, c.report.other), (1, 1, 1, 0));
        let p = &all[0][0].posts[0];
        assert!(p.body_html.ends_with("<div class=\"poll\"><p><b>Poll: Which &lt;class&gt;?</b> (3 votes)</p><ul><li>Sorcerer &amp; pets: 66% (2 votes)</li><li>Templar: 33% (1 vote)</li></ul></div>"), "{}", p.body_html);
        assert!(!p.body_html.contains("secretvoter"));
    }

    #[test]
    fn sqlite_with_raw_api_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.sqlite");
        let src = Connection::open(&path).unwrap();
        src.execute_batch("CREATE TABLE responses (url TEXT, sha256 TEXT, answer BLOB);").unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        write!(gz, "[{},{}]", comment(901, 12, 1), comment(900, 12, 0)).unwrap();
        let mut put = src.prepare("INSERT INTO responses VALUES ('u', 'h', ?1)").unwrap();
        put.execute([gz.finish().unwrap()]).unwrap();
        put.execute([discussion(12, "en", 2)]).unwrap();
        put.execute([CATEGORIES]).unwrap();
        drop(put);
        drop(src);
        let mut c = Collection::new(&dir.path().join("staging.db")).unwrap();
        c.read(&path).unwrap();
        let all = threads(&mut c, "en");
        assert_eq!(all[0][0].posts.iter().map(|p| p.id).collect::<Vec<_>>(), [VANILLA_FIRST_POST + 12, 900, 901]);
        assert_eq!((c.report.unreadable, c.report.other, c.report.incomplete), (0, 0, 0));
    }

    #[test]
    fn zstd_files_with_several_frames() {
        let frame = |t: &str| ruzstd::encoding::compress_to_vec(t.as_bytes(), ruzstd::encoding::CompressionLevel::Fastest);
        let mut data = frame("first line\n");
        data.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]); // extra information
        data.extend(frame(&"second line\n".repeat(5000)));
        let mut out = String::new();
        decompress(&data[..], &data).unwrap().read_to_string(&mut out).unwrap();
        assert_eq!(out, format!("first line\n{}", "second line\n".repeat(5000)));
        // Cut off halfway: an error, not a shorter file.
        assert!(decompress(&data[..data.len() - 5], &data).unwrap().read_to_string(&mut String::new()).is_err());
    }

    #[test]
    fn community_folder() {
        assert_eq!(community_of("https://f.example/en/discussion/1/a"), "en");
        assert_eq!(community_of("https://f.example/discussion/1/a"), "");
    }
}
