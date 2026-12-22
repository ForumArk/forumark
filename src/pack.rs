//! Packs: a whole built archive in one file.
//!
//! A built site is one file (plus a folder) per page: millions of files for a big forum,
//! which can run a server's disk out of inodes long before it runs out of space. A pack is
//! a single SQLite database with one row per file, text files gzip-compressed, so a web
//! server can answer each request with one indexed lookup and send the compressed bytes
//! as they are (`Content-Encoding: gzip`).
//!
//! Format `forumark-pack-1`:
//! * `meta(key, value)`: `format`, `created` (UTC), `files`.
//! * `files(path, data, gzip, etag)`: `path` relative to the site folder with `/`
//!   (`threads/12/page-2/index.html`), `gzip` = 1 when `data` is gzip-compressed by the pack
//!   (serve with `Content-Encoding: gzip`), 0 when stored as is (pictures, Pagefind's own
//!   already-compressed index files). `etag` is a short content hash, quoted, for caching.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use rayon::prelude::*;
use rusqlite::{Connection, params};

pub const FORMAT: &str = "forumark-pack-1";

#[derive(Debug, Default)]
pub struct PackReport {
    pub files: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// Files worth compressing; everything else (pictures, Pagefind's `pf_*` files, which are
/// gzip already) is stored as is.
fn compressible(path: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "html" | "htm" | "css" | "js" | "mjs" | "json" | "xml" | "svg" | "txt" | "map")
}

/// FNV-1a 64-bit: plenty for telling versions of one file apart (not for security).
fn etag(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("\"{h:016x}-{:x}\"", data.len())
}

/// The first 10 digits of a file's ETag, for `file.css?v=…` links: a web server that knows the
/// pack can tell that such an address always means these exact bytes.
pub fn content_version(data: &[u8]) -> String {
    etag(data)[1..11].to_string()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            walk(&entry.path(), out)?;
        } else if ty.is_file() {
            out.push(entry.path());
        }
    }
    Ok(())
}

struct Row {
    path: String,
    data: Vec<u8>,
    gzip: bool,
    etag: String,
    raw_len: usize,
}

fn read_row(dir: &Path, file: &Path) -> Result<Row> {
    let path = file.strip_prefix(dir)?.to_string_lossy().replace('\\', "/");
    let raw = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let (raw_len, etag) = (raw.len(), etag(&raw));
    if compressible(&path) && raw_len > 200 {
        let mut enc = GzEncoder::new(Vec::with_capacity(raw_len / 3), Compression::new(9));
        enc.write_all(&raw)?;
        let z = enc.finish()?;
        if z.len() < raw_len {
            return Ok(Row { path, data: z, gzip: true, etag, raw_len });
        }
    }
    Ok(Row { path, data: raw, gzip: false, etag, raw_len })
}

/// Pack every file under `dir` into a new pack at `out` (written next to it, then renamed,
/// so a half-written pack never takes the place of a good one).
pub fn pack_dir(dir: &Path, out: &Path) -> Result<PackReport> {
    if !dir.join("index.html").is_file() {
        bail!("{} has no index.html: not a built site", dir.display());
    }
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    files.sort();

    let tmp = out.with_extension("pack.tmp");
    let _ = fs::remove_file(&tmp);
    let mut conn = Connection::open(&tmp)?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA page_size = 4096;
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE files (path TEXT PRIMARY KEY, data BLOB NOT NULL, gzip INTEGER NOT NULL, etag TEXT NOT NULL);",
    )?;
    let mut report = PackReport::default();
    let tx = conn.transaction()?;
    {
        let mut ins = tx.prepare("INSERT INTO files (path, data, gzip, etag) VALUES (?1, ?2, ?3, ?4)")?;
        // Reading and compressing is spread over all cores; rows go in one by one, in order.
        for batch in files.chunks(2_000) {
            let rows: Vec<Row> = batch.par_iter().map(|f| read_row(dir, f)).collect::<Result<_>>()?;
            for r in rows {
                report.bytes_in += r.raw_len as u64;
                report.bytes_out += r.data.len() as u64;
                ins.execute(params![r.path, r.data, r.gzip as i64, r.etag])?;
                report.files += 1;
            }
        }
    }
    tx.execute("INSERT INTO meta VALUES ('format', ?1)", [FORMAT])?;
    tx.execute("INSERT INTO meta VALUES ('created', ?1)", [chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()])?;
    tx.execute("INSERT INTO meta VALUES ('files', ?1)", [report.files.to_string()])?;
    tx.commit()?;
    conn.execute_batch("ANALYZE;")?;
    drop(conn);
    fs::rename(&tmp, out).with_context(|| format!("renaming to {}", out.display()))?;
    Ok(report)
}

/// Read one file back out of a pack, uncompressed (`None` if the pack doesn't have it).
pub fn read_file(pack: &Path, path: &str) -> Result<Option<Vec<u8>>> {
    let conn = Connection::open_with_flags(pack, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let row: Option<(Vec<u8>, i64)> = conn
        .query_row("SELECT data, gzip FROM files WHERE path = ?1", [path], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    Ok(match row {
        None => None,
        Some((data, 0)) => Some(data),
        Some((data, _)) => {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&data[..]), &mut out)?;
            Some(out)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        fs::create_dir_all(site.join("threads/12/page-2")).unwrap();
        fs::create_dir_all(site.join("pagefind")).unwrap();
        let page = "<!doctype html><title>t</title>".to_string() + &"<p>Hello archive</p>".repeat(100);
        fs::write(site.join("index.html"), &page).unwrap();
        fs::write(site.join("threads/12/page-2/index.html"), &page).unwrap();
        fs::write(site.join("pagefind/x.pf_fragment"), [0x1f, 0x8b, 1, 2, 3]).unwrap();
        let out = dir.path().join("a.pack");
        let r = pack_dir(&site, &out).unwrap();
        assert_eq!(r.files, 3);
        assert!(r.bytes_out < r.bytes_in);
        assert_eq!(read_file(&out, "threads/12/page-2/index.html").unwrap().unwrap(), page.as_bytes());
        assert_eq!(read_file(&out, "pagefind/x.pf_fragment").unwrap().unwrap(), [0x1f, 0x8b, 1, 2, 3]);
        assert!(read_file(&out, "nope.html").unwrap().is_none());
        let conn = Connection::open(&out).unwrap();
        let gz: Vec<(String, i64)> =
            conn.prepare("SELECT path, gzip FROM files ORDER BY path").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(gz, [("index.html".into(), 1), ("pagefind/x.pf_fragment".into(), 0), ("threads/12/page-2/index.html".into(), 1)]);
        assert!(!dir.path().join("a.pack.tmp").exists());
    }
}
