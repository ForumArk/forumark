//! Pack deltas: get a new pack to a server that has the previous one, over a slow line.
//!
//! rsync can't do this well. Pages are gzip-compressed inside a pack, so one changed word in
//! the page footer changes every compressed page, and SQLite numbers its pages, so one page
//! that grows shifts the rest of the file: both resend nearly everything. A delta compares
//! the packs file by file instead. Unchanged files are copied from the old pack; changed ones
//! are sent uncompressed-then-zstd with their old version as the dictionary (the same change
//! on 100,000 pages costs a few bytes per page) and compressed again on the other side with
//! the same code. Without an old pack the same format is simply a much tighter transport:
//! pages are compressed together instead of one by one.
//!
//! The result must be the very same file (SHA-256 of the whole pack), or `apply` fails and
//! leaves everything as it was. A different forumark version there can make different bytes;
//! that is caught by the checksum too.
//!
//! Format `forumark-delta-1`: the magic, a length-prefixed JSON header, then chunks of
//! (u32 lengths: ops, raw payload, compressed payload; the two blobs), and a zero chunk.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::pack::{PackWriter, etag, gunzip, gzip};

const MAGIC: &[u8; 16] = b"forumark-delta-1";
/// Uncompressed bytes per chunk: chunks are compressed as a whole and in parallel.
const CHUNK: usize = 8 << 20;
/// Without old versions as dictionary, more pages together compress better.
const CHUNK_NO_BASE: usize = 24 << 20;
/// No chunk or header may claim more than this (a damaged file must not eat all memory).
const MAX_BLOB: usize = 1 << 30;

#[derive(Debug, Default)]
pub struct DeltaReport {
    pub copied: usize,
    pub sent: usize,
    pub delta_bytes: u64,
    pub pack_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct Header {
    /// SHA-256 of the old pack, if the delta needs one.
    base: Option<String>,
    sha256: String,
    /// Modification time of the new pack in nanoseconds: set on the result too, so a later
    /// rsync sees the same file (size + time) and skips it.
    mtime: u64,
    created: String,
}

/// How the bytes in a pack row follow from the bytes sent.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
enum Enc {
    /// Stored as sent, not marked as gzip.
    Plain,
    /// Compressed by the pack: compress again.
    Gzip,
    /// A file that is itself gzip (Pagefind): compress again, not marked.
    GzipFile,
    /// Marked as gzip, but made by other code: the compressed bytes are sent.
    GzipAsIs,
}

#[derive(Serialize, Deserialize)]
enum Op {
    /// `n` rows from row `row` of the old pack, as they are.
    Copy { row: i64, n: i64 },
    /// A file that is in the old pack under another name.
    Moved { row: i64, path: String },
    /// A new or changed file: `len` bytes of the payload, and the row of its old version.
    Data { path: String, enc: Enc, len: usize, old: Option<i64> },
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn open(pack: &Path) -> Result<Connection> {
    ensure!(pack.is_file(), "no pack at {}", pack.display());
    let conn = Connection::open_with_flags(pack, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let format: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'format'", [], |r| r.get(0))
        .with_context(|| format!("{} is not a pack", pack.display()))?;
    ensure!(format == crate::pack::FORMAT, "{}: unknown pack format {format}", pack.display());
    Ok(conn)
}

struct Stored {
    path: String,
    data: Vec<u8>,
    gzip: bool,
    etag: String,
}

fn row(conn: &Connection, rowid: i64) -> Result<Stored> {
    Ok(conn
        .prepare_cached("SELECT path, data, gzip, etag FROM files WHERE rowid = ?1")?
        .query_row([rowid], |r| Ok(Stored { path: r.get(0)?, data: r.get(1)?, gzip: r.get(2)?, etag: r.get(3)? }))?)
}

/// The dictionary version of an old file: uncompressed where possible.
fn plain(data: Vec<u8>) -> Vec<u8> {
    if data.starts_with(&[0x1f, 0x8b]) { gunzip(&data).unwrap_or(data) } else { data }
}

/// Search index files are named after their contents, so a changed one has a new name. Its old
/// version is the file in the same folder that starts the same (with the same words).
fn likeness(path: &str, data: &[u8]) -> (String, Vec<u8>) {
    let folder = path.rsplit_once('/').map_or("", |(d, _)| d);
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    let mut start = Vec::new();
    if data.starts_with(&[0x1f, 0x8b]) {
        let _ = flate2::read::GzDecoder::new(data).take(24).read_to_end(&mut start);
    } else {
        start.extend(&data[..data.len().min(24)]);
    }
    (format!("{folder}/*.{ext}"), start)
}

/// Bytes to send for a file, and how the other side gets the stored bytes back from them.
fn sendable(gzipped: bool, data: Vec<u8>) -> Result<(Enc, Vec<u8>)> {
    if data.starts_with(&[0x1f, 0x8b])
        && let Ok(raw) = gunzip(&data)
        && gzip(&raw)? == data
    {
        return Ok((if gzipped { Enc::Gzip } else { Enc::GzipFile }, raw));
    }
    Ok((if gzipped { Enc::GzipAsIs } else { Enc::Plain }, data))
}

/// zstd's window must span the dictionary and the payload.
fn window_log(total: usize) -> u32 {
    (usize::BITS - total.max(1).leading_zeros()).clamp(20, 27)
}

fn compress(dict: &[u8], raw: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut enc = zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), level, dict)?;
    enc.window_log(window_log(dict.len() + raw.len()))?;
    enc.long_distance_matching(true)?;
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn decompress(dict: &[u8], z: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let dec = zstd::stream::read::Decoder::with_ref_prefix(z, dict)?;
    dec.take(len as u64 + 1).read_to_end(&mut out)?;
    ensure!(out.len() == len, "damaged delta: a chunk has the wrong size");
    Ok(out)
}

/// A chunk being put together by `diff`: ops plus the rows whose contents it needs.
#[derive(Default)]
struct Plan {
    ops: Vec<Op>,
    /// Row in the new pack for every `Op::Data`, in order.
    data: Vec<i64>,
    size: usize,
}

struct Chunk {
    ops: Vec<u8>,
    raw_len: usize,
    payload: Vec<u8>,
}

/// Write the delta that turns `base` (or nothing) into `pack`.
pub fn diff(base: Option<&Path>, pack: &Path, out: &Path, level: i32) -> Result<DeltaReport> {
    let new = open(pack)?;
    let old = base.map(open).transpose()?;
    let meta = fs::metadata(pack)?;
    let mut report = DeltaReport { pack_bytes: meta.len(), ..Default::default() };

    // What the old pack has: by name, and by contents for files that only moved (search files
    // move to another index part when a page is added or removed before them).
    let mut by_path: HashMap<String, (i64, String)> = HashMap::new();
    let mut by_etag: HashMap<String, i64> = HashMap::new();
    if let Some(old) = &old {
        let mut stmt = old.prepare("SELECT rowid, path, etag FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (id, path, tag): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            by_etag.entry(tag.clone()).or_insert(id);
            by_path.insert(path, (id, tag));
        }
    }
    // Files whose name is gone: possible old versions of files with a new name.
    let mut gone: HashMap<(String, Vec<u8>), i64> = HashMap::new();
    if let Some(old) = &old {
        let mut left: HashMap<&str, i64> = by_path.iter().map(|(p, (id, _))| (p.as_str(), *id)).collect();
        let mut stmt = new.prepare("SELECT path FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            left.remove(r.get_ref(0)?.as_str()?);
        }
        for id in left.into_values() {
            let f = row(old, id)?;
            gone.entry(likeness(&f.path, &f.data)).and_modify(|o| *o = id.min(*o)).or_insert(id);
        }
    }
    let same = |new_row: i64, old_row: i64| -> Result<bool> {
        // The etag is a short hash of the uncompressed file; the stored bytes decide.
        let (a, b) = (row(&new, new_row)?, row(old.as_ref().unwrap(), old_row)?);
        Ok(a.data == b.data && a.gzip == b.gzip && a.etag == b.etag)
    };

    // Decide per file, in pack order.
    let chunk_size = if old.is_some() { CHUNK } else { CHUNK_NO_BASE };
    let mut plans = vec![Plan::default()];
    {
        let mut stmt = new.prepare("SELECT rowid, path, etag FROM files ORDER BY rowid")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (id, path, tag): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let was = by_path.get(&path);
            // (The etag ends with the uncompressed size in hex.)
            let len = tag.trim_matches('"').rsplit('-').next().and_then(|h| usize::from_str_radix(h, 16).ok()).unwrap_or(0);
            let plan = plans.last_mut().unwrap();
            let op = match was {
                Some((o, t)) if *t == tag && same(id, *o)? => {
                    report.copied += 1;
                    if let Some(Op::Copy { row, n }) = plan.ops.last_mut()
                        && *row + *n == *o
                    {
                        *n += 1;
                        continue;
                    }
                    Op::Copy { row: *o, n: 1 }
                }
                _ => match by_etag.get(&tag) {
                    Some(o) if same(id, *o)? => {
                        report.copied += 1;
                        Op::Moved { row: *o, path }
                    }
                    _ => {
                        report.sent += 1;
                        plan.data.push(id);
                        plan.size += len;
                        let was = match was {
                            Some((o, _)) => Some(*o),
                            None if gone.is_empty() => None,
                            None => gone.get(&likeness(&path, &row(&new, id)?.data)).copied(),
                        };
                        Op::Data { path, enc: Enc::Plain, len: 0, old: was }
                    }
                },
            };
            plan.ops.push(op);
            if plan.size >= chunk_size {
                plans.push(Plan::default());
            }
        }
    }
    drop((by_path, by_etag, gone));

    let header = Header {
        base: base.map(sha256_file).transpose()?,
        sha256: sha256_file(pack)?,
        mtime: meta.modified()?.duration_since(SystemTime::UNIX_EPOCH)?.as_nanos() as u64,
        created: new.query_row("SELECT value FROM meta WHERE key = 'created'", [], |r| r.get(0))?,
    };
    let header = serde_json::to_vec(&header)?;
    let tmp = out.with_extension("delta.tmp");
    let mut w = BufWriter::new(File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?);
    w.write_all(MAGIC)?;
    w.write_all(&(header.len() as u32).to_le_bytes())?;
    w.write_all(&header)?;

    // Contents are read by this thread and compressed by the others, a few chunks at a time.
    let at_once = rayon::current_num_threads().clamp(1, 8);
    let mut plans = plans.into_iter().peekable();
    while plans.peek().is_some() {
        let mut batch = Vec::new();
        for plan in plans.by_ref().take(at_once) {
            let mut files = Vec::with_capacity(plan.data.len());
            let mut data = plan.data.iter();
            for op in &plan.ops {
                if let Op::Data { old: o, .. } = op {
                    let was = o.map(|o| row(old.as_ref().unwrap(), o)).transpose()?;
                    files.push((row(&new, *data.next().unwrap())?, was));
                }
            }
            batch.push((plan.ops, files));
        }
        let chunks: Vec<Chunk> = batch
            .into_par_iter()
            .map(|(mut ops, files)| {
                let files: Vec<(Enc, Vec<u8>, Vec<u8>)> = files
                    .into_par_iter()
                    .map(|(f, was)| {
                        let (enc, raw) = sendable(f.gzip, f.data)?;
                        Ok((enc, raw, was.map(|w| plain(w.data)).unwrap_or_default()))
                    })
                    .collect::<Result<_>>()?;
                let (mut raw, mut dict) = (Vec::new(), Vec::new());
                let mut it = files.into_iter();
                for op in &mut ops {
                    if let Op::Data { enc, len, .. } = op {
                        let (e, bytes, was) = it.next().unwrap();
                        (*enc, *len) = (e, bytes.len());
                        raw.extend(bytes);
                        dict.extend(was);
                    }
                }
                Ok(Chunk {
                    ops: zstd::bulk::compress(&serde_json::to_vec(&ops)?, level)?,
                    raw_len: raw.len(),
                    payload: compress(&dict, &raw, level)?,
                })
            })
            .collect::<Result<_>>()?;
        for c in chunks {
            for n in [c.ops.len(), c.raw_len, c.payload.len()] {
                w.write_all(&u32::try_from(n)?.to_le_bytes())?;
            }
            w.write_all(&c.ops)?;
            w.write_all(&c.payload)?;
        }
    }
    w.write_all(&[0; 12])?;
    w.into_inner()?.sync_all()?;
    fs::rename(&tmp, out)?;
    report.delta_bytes = fs::metadata(out)?.len();
    Ok(report)
}

fn read_u32(r: &mut impl Read) -> Result<usize> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).context("the delta file is cut short")?;
    let n = u32::from_le_bytes(b) as usize;
    ensure!(n <= MAX_BLOB, "damaged delta");
    Ok(n)
}

fn read_blob(r: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    r.take(len as u64).read_to_end(&mut b)?;
    ensure!(b.len() == len, "the delta file is cut short");
    Ok(b)
}

/// Make the pack described by `delta` at `out`. `out` is replaced in one step, and only when
/// the result is exactly the pack the delta was made from. `base` is only read.
pub fn apply(base: Option<&Path>, delta: &Path, out: &Path) -> Result<DeltaReport> {
    let mut r = BufReader::new(File::open(delta).with_context(|| format!("opening {}", delta.display()))?);
    let mut magic = [0u8; 16];
    if r.read_exact(&mut magic).is_err() || &magic != MAGIC {
        bail!("{} is not a pack delta", delta.display());
    }
    let len = read_u32(&mut r)?;
    let header: Header = serde_json::from_slice(&read_blob(&mut r, len)?)?;
    let old = match (&header.base, base) {
        (Some(_), None) => bail!("this delta needs the old pack (--base)"),
        (Some(want), Some(b)) => {
            ensure!(sha256_file(b)? == *want, "{} is not the pack this delta was made against", b.display());
            Some(open(b)?)
        }
        (None, _) => None,
    };
    let old_row = |id: i64| row(old.as_ref().context("damaged delta: no old pack")?, id);

    let mut w = PackWriter::create(out)?;
    let made = (|| {
        let mut report = DeltaReport::default();
        let at_once = rayon::current_num_threads().clamp(1, 8);
        let mut done = false;
        while !done {
            // Old versions are read by this thread, the heavy work is shared.
            let mut batch = Vec::new();
            while batch.len() < at_once {
                let (ops_len, raw_len, z_len) = (read_u32(&mut r)?, read_u32(&mut r)?, read_u32(&mut r)?);
                if ops_len == 0 {
                    done = true;
                    break;
                }
                let ops = zstd::stream::decode_all(&read_blob(&mut r, ops_len)?[..])?;
                let ops: Vec<Op> = serde_json::from_slice(&ops)?;
                let payload = read_blob(&mut r, z_len)?;
                let mut was = Vec::new();
                for op in &ops {
                    if let Op::Data { old: Some(o), .. } = op {
                        was.push(old_row(*o)?.data);
                    }
                }
                batch.push((ops, raw_len, payload, was));
            }
            let ready: Vec<(Vec<Op>, Vec<Stored>)> = batch
                .into_par_iter()
                .map(|(ops, raw_len, payload, was)| {
                    let was: Vec<Vec<u8>> = was.into_par_iter().map(plain).collect();
                    let raw = decompress(&was.concat(), &payload, raw_len)?;
                    let mut parts = Vec::new();
                    let mut at = 0usize;
                    for op in &ops {
                        if let Op::Data { path, enc, len, .. } = op {
                            let end = at.checked_add(*len).filter(|e| *e <= raw.len()).context("damaged delta")?;
                            parts.push((path, *enc, &raw[at..end]));
                            at = end;
                        }
                    }
                    let files = parts
                        .into_par_iter()
                        .map(|(path, enc, sent)| {
                            let data = if matches!(enc, Enc::Gzip | Enc::GzipFile) { gzip(sent)? } else { sent.to_vec() };
                            let tag = match enc {
                                Enc::Plain | Enc::Gzip => etag(sent),
                                Enc::GzipFile => etag(&data),
                                Enc::GzipAsIs => etag(&gunzip(sent)?),
                            };
                            Ok(Stored { path: path.clone(), data, gzip: matches!(enc, Enc::Gzip | Enc::GzipAsIs), etag: tag })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok((ops, files))
                })
                .collect::<Result<_>>()?;
            for (ops, files) in ready {
                let mut files = files.into_iter();
                for op in ops {
                    match op {
                        Op::Copy { row, n } => {
                            for id in row..row + n {
                                let f = old_row(id)?;
                                w.insert(&f.path, &f.data, f.gzip, &f.etag)?;
                                report.copied += 1;
                            }
                        }
                        Op::Moved { row, path } => {
                            let f = old_row(row)?;
                            w.insert(&path, &f.data, f.gzip, &f.etag)?;
                            report.copied += 1;
                        }
                        Op::Data { .. } => {
                            let f = files.next().context("damaged delta")?;
                            w.insert(&f.path, &f.data, f.gzip, &f.etag)?;
                            report.sent += 1;
                        }
                    }
                }
            }
        }
        Ok(report)
    })();
    let tmp = out.with_extension("pack.tmp");
    let finished = made.and_then(|mut report| {
        w.finish(&header.created)?;
        let f = File::options().read(true).write(true).open(&tmp)?;
        f.sync_all()?;
        ensure!(sha256_file(&tmp)? == header.sha256, "the result is not the same file (another forumark version?): not used");
        f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(header.mtime))?;
        report.pack_bytes = f.metadata()?.len();
        report.delta_bytes = fs::metadata(delta)?.len();
        fs::rename(&tmp, out).with_context(|| format!("renaming to {}", out.display()))?;
        Ok(report)
    });
    if finished.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    finished
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::pack_dir;
    use std::path::PathBuf;

    fn site(dir: &Path, footer: &str, skip: Option<usize>) {
        for i in 0..300 {
            if skip == Some(i) {
                continue;
            }
            let d = dir.join(format!("threads/{i}"));
            fs::create_dir_all(&d).unwrap();
            let words: String = (0..200).map(|w| format!("<p>word{} in thread {i}</p>", (w * 7919 * (i + 1)) % 10007)).collect();
            fs::write(d.join("index.html"), format!("<!doctype html><title>{i}</title>{words}<footer>{footer}</footer>")).unwrap();
        }
        fs::write(dir.join("index.html"), format!("<!doctype html>home {footer}")).unwrap();
        // One search file compressed as ours, one that isn't really gzip; empty file.
        fs::create_dir_all(dir.join("pagefind")).unwrap();
        fs::write(dir.join("pagefind/a.pf_index"), gzip(footer.repeat(50).as_bytes()).unwrap()).unwrap();
        fs::write(dir.join("pagefind/b.pf_index"), [0x1f, 0x8b, 1, 2, 3]).unwrap();
        fs::write(dir.join("pagefind/empty"), []).unwrap();
        // A search file named after its contents.
        let index: String = (0..3000).map(|w| format!("word{w} ")).collect::<String>() + footer;
        fs::write(dir.join(format!("pagefind/x{}.pf_index", footer.len())), gzip(index.as_bytes()).unwrap()).unwrap();
        // The same contents under a name that depends on the version.
        fs::write(dir.join(format!("pagefind/{}.pf_fragment", footer.len())), vec![7u8; 5000]).unwrap();
    }

    fn pack(root: &Path, name: &str, footer: &str, skip: Option<usize>) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        site(&dir, footer, skip);
        let out = root.join(format!("{name}.pack"));
        pack_dir(&dir, &out).unwrap();
        out
    }

    #[test]
    fn makes_the_same_file_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old = pack(root, "old", "first footer", None);
        let new = pack(root, "new", "another, longer footer", Some(120));
        let old_sha = sha256_file(&old).unwrap();
        let (delta, got) = (root.join("x.delta"), root.join("got.pack"));

        let d = diff(Some(&old), &new, &delta, 12).unwrap();
        assert!(d.delta_bytes * 20 < d.pack_bytes, "{} of {}", d.delta_bytes, d.pack_bytes);
        assert!(d.copied >= 3, "unchanged and moved files are not sent");
        apply(Some(&old), &delta, &got).unwrap();
        assert_eq!(fs::read(&got).unwrap(), fs::read(&new).unwrap());
        assert_eq!(fs::metadata(&got).unwrap().modified().unwrap(), fs::metadata(&new).unwrap().modified().unwrap());
        assert_eq!(sha256_file(&old).unwrap(), old_sha, "the old pack is only read");

        // Without an old pack.
        let d = diff(None, &new, &delta, 12).unwrap();
        assert!(d.delta_bytes < d.pack_bytes);
        apply(None, &delta, &got).unwrap();
        assert_eq!(fs::read(&got).unwrap(), fs::read(&new).unwrap());

        // Nothing changed: next to nothing to send.
        let d = diff(Some(&new), &new, &delta, 12).unwrap();
        assert_eq!(d.sent, 0);
        assert!(d.delta_bytes < 1000);
        apply(Some(&new), &delta, &got).unwrap();
        assert_eq!(fs::read(&got).unwrap(), fs::read(&new).unwrap());
    }

    #[test]
    fn wrong_or_damaged_input_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old = pack(root, "old", "first footer", None);
        let new = pack(root, "new", "another footer", None);
        let delta = root.join("x.delta");
        diff(Some(&old), &new, &delta, 3).unwrap();
        let got = root.join("got.pack");
        fs::write(&got, "live").unwrap();

        assert!(apply(None, &delta, &got).is_err());
        assert!(apply(Some(&new), &delta, &got).is_err());
        let good = fs::read(&delta).unwrap();
        for cut in [0, 10, good.len() / 2, good.len() - 5] {
            fs::write(&delta, &good[..cut]).unwrap();
            assert!(apply(Some(&old), &delta, &got).is_err(), "cut at {cut}");
        }
        for at in [good.len() / 3, good.len() / 2, good.len() - 40] {
            let mut bad = good.clone();
            bad[at] ^= 0x55;
            fs::write(&delta, &bad).unwrap();
            assert!(apply(Some(&old), &delta, &got).is_err(), "flipped byte {at}");
        }
        assert_eq!(fs::read(&got).unwrap(), b"live");
        assert!(!root.join("got.pack.tmp").exists());
    }
}
