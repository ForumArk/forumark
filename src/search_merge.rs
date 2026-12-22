//! One search index out of many parts.
//!
//! Pagefind needs a whole index in memory while building it, so big archives are indexed in
//! parts. Until Dec 2026 the browser loaded and searched every part, which made a first search
//! slower with every part: each has its own page list and needs its own word file per search
//! word. Here the finished parts are merged on disk, word by word, into a single index in
//! Pagefind's own format; memory use stays far below that of building one part.
//!
//! Three more savings, none of which change what is found (page lengths are rounded a little):
//! * Pages are numbered board by board, thread by thread. Neighbouring pages use the same words,
//!   so the lists of page numbers compress better.
//! * Pages and word files get short running names (`en_<build>12`) instead of random ones. The
//!   build code is made from the content, so a name never means something else after a rebuild.
//! * With running names the page list hardly holds information. The browser gets a small
//!   `.fa_meta` file and rebuilds Pagefind's `.pf_meta` from it (`patch_loader`). The normal
//!   `.pf_meta` is written too: an older cached script still finds everything it needs.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use minicbor::{Decode, Encode};
use rayon::prelude::*;
use serde_json::json;

const SIGNATURE: &[u8] = b"pagefind_dcd";
/// Entries (pages + positions) per word file, as in Pagefind.
const WORD_FILE: usize = 20_000;
/// Word files compressed at a time.
const BATCH: usize = 64;

/// The most common English words: large lists that hardly affect the order of results. Searches
/// with at least two other words leave them out (`lighten_searches` in site.rs).
pub const COMMON_WORDS: [&str; 38] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "do", "for", "from", "had", "has", "have", "i", "if",
    "in", "is", "it", "me", "my", "not", "of", "on", "or", "so", "that", "the", "they", "this", "to", "was", "we",
    "were", "with", "you", "your",
];

/// More very common words, and bits of HTML that forums left in their text. With COMMON_WORDS
/// they get a word file of their own (if their list is long), so nobody loads them for a
/// neighbouring word: "tonight" without "to", "box" without "br".
const OWN_FILE: [&str; 34] = [
    "about", "all", "amp", "any", "br", "can", "color", "div", "font", "get", "he", "just", "know", "like", "more",
    "nbsp", "no", "now", "one", "our", "out", "quot", "size", "some", "span", "than", "their", "them", "there",
    "time", "up", "what", "will", "would",
];

// Pagefind 1.6's file formats (pagefind/src/index/*.rs).
#[derive(Encode, Decode)]
struct WordIndex {
    #[n(0)]
    words: Vec<PackedWord>,
}

#[derive(Encode, Decode, Clone, Debug, PartialEq)]
struct PackedWord {
    #[n(0)]
    word: String,
    #[n(1)]
    pages: Vec<PackedPage>,
    #[n(2)]
    variants: Vec<PackedVariant>,
}

#[derive(Encode, Decode, Clone, Debug, PartialEq)]
struct PackedVariant {
    #[n(0)]
    form: String,
    #[n(1)]
    pages: Vec<PackedPage>,
}

#[derive(Encode, Decode, Clone, Debug, PartialEq)]
struct PackedPage {
    /// In a file: the difference with the page before it.
    #[n(0)]
    page: u32,
    #[n(1)]
    locs: Vec<i32>,
    #[n(2)]
    meta_locs: Vec<i32>,
}

#[derive(Encode, Decode)]
struct MetaIndex {
    #[n(0)]
    version: String,
    #[n(1)]
    pages: Vec<MetaPage>,
    #[n(2)]
    chunks: Vec<MetaChunk>,
    #[n(3)]
    filters: Vec<MetaFilter>,
    #[n(4)]
    sorts: Vec<MetaSort>,
    #[n(5)]
    fields: Vec<String>,
}

#[derive(Encode, Decode)]
struct MetaPage {
    #[n(0)]
    hash: String,
    #[n(1)]
    words: u32,
    #[n(2)]
    group: String,
}

#[derive(Encode, Decode, Clone, Debug, PartialEq)]
struct MetaChunk {
    #[n(0)]
    from: String,
    #[n(1)]
    to: String,
    #[n(2)]
    hash: String,
}

#[derive(Encode, Decode)]
struct MetaFilter {
    #[n(0)]
    filter: String,
    #[n(1)]
    hash: String,
}

#[derive(Encode, Decode)]
struct MetaSort {
    #[n(0)]
    sort: String,
    #[n(1)]
    pages: Vec<u32>,
}

#[derive(Encode, Decode)]
struct FilterIndex {
    #[n(0)]
    filter: String,
    #[n(1)]
    values: Vec<FilterValue>,
}

#[derive(Encode, Decode)]
struct FilterValue {
    #[n(0)]
    value: String,
    #[n(1)]
    pages: Vec<u32>,
}

fn read<T: for<'b> Decode<'b, ()>>(file: &Path) -> Result<T> {
    let mut raw = Vec::new();
    let f = fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    GzDecoder::new(std::io::BufReader::new(f)).read_to_end(&mut raw)?;
    let body = raw.strip_prefix(SIGNATURE).ok_or_else(|| anyhow!("{} is not a Pagefind file", file.display()))?;
    minicbor::decode(body).map_err(|e| anyhow!("{}: {e} (Pagefind's format changed?)", file.display()))
}

fn gz(body: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(SIGNATURE)?;
    enc.write_all(body)?;
    Ok(enc.finish()?)
}

fn cbor<T: Encode<()>>(value: &T) -> Result<Vec<u8>> {
    minicbor::to_vec(value).map_err(|e| anyhow!("encoding search index: {e}"))
}

/// FNV-1a, to give each build its own file names.
struct Fnv(u64);

impl Fnv {
    fn add(&mut self, data: &[u8]) {
        for b in data {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }

    fn code(&self) -> String {
        base36(self.0 % 36u64.pow(7), 7)
    }
}

fn base36(mut n: u64, width: usize) -> String {
    let mut s = Vec::new();
    while n > 0 || s.len() < width.max(1) {
        s.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8_lossy(&s).into_owned()
}

/// Page lengths only steer the ranking a little (longer pages count each hit for less), so four
/// significant bits are plenty (at most 6% off; Lucene does the same) and take half the space.
fn rough_length(words: u32) -> u32 {
    if words < 16 {
        return words;
    }
    let shift = 28 - words.leading_zeros();
    ((words as u64 + (1 << shift >> 1)) >> shift << shift) as u32
}

/// The numbers in an address, for sorting: thread, then page within the thread.
fn numbers(url: &str) -> Vec<u64> {
    url.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
}

/// A page's address, from the start of its fragment file.
fn fragment_url(file: &Path) -> Result<String> {
    let mut start = Vec::new();
    GzDecoder::new(fs::File::open(file).with_context(|| format!("opening {}", file.display()))?).take(2_000).read_to_end(&mut start)?;
    let text = String::from_utf8_lossy(&start);
    let url = text.split_once("\"url\":\"").and_then(|(_, r)| r.split_once('"')).map(|(u, _)| u.to_string());
    url.ok_or_else(|| anyhow!("{}: no address (Pagefind's format changed?)", file.display()))
}

struct Part {
    dir: PathBuf,
    chunks: std::vec::IntoIter<MetaChunk>,
    words: std::iter::Peekable<std::vec::IntoIter<PackedWord>>,
    /// Page number in this part -> page number in the merged index.
    renumber: Vec<u32>,
    /// The same for title/other fields.
    fields: Vec<i32>,
}

impl Part {
    /// The next word, loading the next word file when needed.
    fn peek(&mut self) -> Result<Option<&str>> {
        while self.words.peek().is_none() {
            let Some(c) = self.chunks.next() else { return Ok(None) };
            let file: WordIndex = read(&self.dir.join(format!("index/{}.pf_index", c.hash)))?;
            self.words = file.words.into_iter().peekable();
        }
        Ok(self.words.peek().map(|w| w.word.as_str()))
    }

    fn renumbered(&self, pages: Vec<PackedPage>) -> Vec<PackedPage> {
        let mut page = 0;
        pages
            .into_iter()
            .map(|mut p| {
                page += p.page;
                p.page = self.renumber[page as usize];
                // Negative numbers switch to field -n - 1; the others are positions.
                for l in p.meta_locs.iter_mut().filter(|l| **l < 0) {
                    *l = -self.fields[(-*l - 1) as usize] - 1;
                }
                p
            })
            .collect()
    }
}

fn entries(w: &PackedWord) -> usize {
    let pages = w.pages.iter().chain(w.variants.iter().flat_map(|v| &v.pages));
    pages.map(|p| p.locs.len() + p.meta_locs.len() + 1).sum::<usize>() + w.variants.len()
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count()
}

/// Cuts the sorted words into word files. Pagefind looks up one file per search term, also for
/// the start of a word ("batt"), so files are cut where neighbouring words differ early.
struct Cutter {
    limit: usize,
    pending: Vec<(PackedWord, usize)>,
    size: usize,
}

impl Cutter {
    fn push(&mut self, word: PackedWord, out: &mut Vec<Vec<PackedWord>>) {
        while self.size >= self.limit {
            let (mut best, mut best_prefix, mut sum) = (self.pending.len(), usize::MAX, 0);
            for (i, (w, size)) in self.pending.iter().enumerate() {
                sum += size;
                let next = self.pending.get(i + 1).map_or(&word.word, |(n, _)| &n.word);
                let prefix = common_prefix(&w.word, next);
                if sum * 2 >= self.limit && prefix <= best_prefix {
                    (best, best_prefix) = (i + 1, prefix);
                }
            }
            self.cut(best, out);
        }
        let size = entries(&word);
        if size > self.limit && own_file(&word.word) {
            self.cut(self.pending.len(), out);
            out.push(vec![word]);
            return;
        }
        self.size += size;
        self.pending.push((word, size));
    }

    fn cut(&mut self, count: usize, out: &mut Vec<Vec<PackedWord>>) {
        let words: Vec<PackedWord> = self.pending.drain(..count).map(|(w, size)| {
            self.size -= size;
            w
        }).collect();
        if !words.is_empty() {
            out.push(words);
        }
    }
}

/// First and last word of a word file; `alone`: it holds one word that has a file of its own.
struct Range {
    from: String,
    to: String,
    alone: bool,
}

fn own_file(word: &str) -> bool {
    COMMON_WORDS.contains(&word) || OWN_FILE.contains(&word)
}

/// Which file holds which words, with the borders cut short as Pagefind does it. Pagefind cuts
/// search terms to the length of a border before comparing, so a file that ends with "to" is
/// also loaded for "tonight"; "to!" (never in a word) avoids that for files with one word.
fn trim_ranges(chunks: &mut [Range]) {
    for i in 1..chunks.len() {
        let (to, from) = (chunks[i - 1].to.clone(), chunks[i].from.clone());
        let keep = common_prefix(&to, &from) + 1;
        let short_to: String = to.chars().take(keep).collect();
        if short_to >= chunks[i - 1].from {
            chunks[i - 1].to = short_to;
        }
        chunks[i].from = from.chars().take(keep).collect();
    }
    for c in chunks.iter_mut().filter(|c| c.alone) {
        c.to.push('!');
    }
}

fn delta(pages: &mut [PackedPage]) {
    let mut last = 0;
    for p in pages {
        (p.page, last) = (p.page - last, p.page);
    }
}

/// `[1, 2, 3, 7]` as runs: `[start, length, ...]`, each start counted from the last run's end.
fn runs(pages: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut end = 0;
    for &p in pages {
        match out.last_mut() {
            Some(len) if p == end => *len += 1,
            _ => out.extend([p - end, 1]),
        }
        end = p + 1;
    }
    out
}

/// Merge the index parts in `parts` (made by Pagefind, all in English) into one in `dest`.
/// The parts' files are moved or left behind; the caller removes the folders. Returns the name
/// of the page list (`pagefind.<name>.fa_meta`), empty if there was nothing to index.
pub fn merge_parts(parts: &[PathBuf], dest: &Path) -> Result<String> {
    merge_with(parts, dest, WORD_FILE)
}

fn merge_with(parts: &[PathBuf], dest: &Path, word_file: usize) -> Result<String> {
    fs::create_dir_all(dest.join("index"))?;
    fs::create_dir_all(dest.join("fragment"))?;
    fs::create_dir_all(dest.join("filter"))?;
    let first = parts.first().ok_or_else(|| anyhow!("no search index parts"))?;
    for entry in fs::read_dir(first)? {
        let p = entry?.path();
        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if p.is_file() && !name.ends_with(".pf_meta") {
            fs::rename(&p, dest.join(&name))?;
        }
    }

    // Parts whose pages hold no words at all have no page list.
    let mut metas: Vec<(PathBuf, MetaIndex)> = Vec::new();
    for dir in parts {
        for entry in fs::read_dir(dir)? {
            let p = entry?.path();
            if p.extension().is_some_and(|e| e == "pf_meta") {
                metas.push((dir.clone(), read(&p)?));
            }
        }
    }
    let Some(version) = metas.first().map(|(_, m)| m.version.clone()) else { return Ok(String::new()) };
    if metas.iter().any(|(_, m)| !m.sorts.is_empty()) {
        bail!("search index parts with sort orders can't be merged");
    }
    let mut fields: Vec<String> = metas.iter().flat_map(|(_, m)| m.fields.clone()).collect();
    fields.sort();
    fields.dedup();

    // Boards (Pagefind "filters") by name, then value: (part, page) lists.
    let mut filters: BTreeMap<String, BTreeMap<String, Vec<(usize, u32)>>> = BTreeMap::new();
    for (part, (dir, meta)) in metas.iter().enumerate() {
        for f in &meta.filters {
            let file: FilterIndex = read(&dir.join(format!("filter/{}.pf_filter", f.hash)))?;
            let values = filters.entry(file.filter).or_default();
            for v in file.values {
                values.entry(v.value).or_default().extend(v.pages.into_iter().map(|p| (part, p)));
            }
        }
    }

    // New page numbers: by board, thread, page.
    let mut board: Vec<Vec<u32>> = metas.iter().map(|(_, m)| vec![u32::MAX; m.pages.len()]).collect();
    if let Some(values) = filters.values().next() {
        for (i, pages) in values.values().enumerate() {
            for &(part, p) in pages {
                let b = &mut board[part][p as usize];
                *b = (*b).min(i as u32);
            }
        }
    }
    let ids: Vec<(usize, usize)> = metas.iter().enumerate().flat_map(|(i, (_, m))| (0..m.pages.len()).map(move |p| (i, p))).collect();
    let mut order: Vec<_> = ids
        .into_par_iter()
        .map(|(part, p)| {
            let (dir, meta) = &metas[part];
            let url = fragment_url(&dir.join(format!("fragment/{}.pf_fragment", meta.pages[p].hash)))?;
            Ok((board[part][p], numbers(&url), url, part, p))
        })
        .collect::<Result<_>>()?;
    order.par_sort();
    let mut renumber: Vec<Vec<u32>> = metas.iter().map(|(_, m)| vec![0; m.pages.len()]).collect();
    let mut build = Fnv(0xcbf29ce484222325);
    build.add(env!("CARGO_PKG_VERSION").as_bytes());
    for (n, (_, _, _, part, p)) in order.iter().enumerate() {
        renumber[*part][*p] = n as u32;
        build.add(metas[*part].1.pages[*p].hash.as_bytes());
    }

    let mut sources: Vec<Part> = Vec::new();
    for ((dir, meta), renumber) in metas.iter_mut().zip(renumber) {
        let map = |f: &String| fields.iter().position(|g| g == f).unwrap_or(0) as i32;
        sources.push(Part {
            dir: dir.clone(),
            chunks: std::mem::take(&mut meta.chunks).into_iter(),
            words: Vec::new().into_iter().peekable(),
            renumber,
            fields: meta.fields.iter().map(map).collect(),
        });
    }

    // Word files, written under a running number first: their final name needs the build code.
    let mut ranges: Vec<Range> = Vec::new();
    let mut cutter = Cutter { limit: word_file, pending: Vec::new(), size: 0 };
    let mut ready: Vec<Vec<PackedWord>> = Vec::new();
    loop {
        let mut word: Option<String> = None;
        for s in &mut sources {
            if let Some(w) = s.peek()? && word.as_deref().is_none_or(|b| w < b) {
                word = Some(w.to_string());
            }
        }
        if let Some(word) = &word {
            let mut merged = PackedWord { word: word.clone(), pages: Vec::new(), variants: Vec::new() };
            for s in &mut sources {
                let Some(w) = s.words.next_if(|w| w.word == *word) else { continue };
                merged.pages.extend(s.renumbered(w.pages));
                for v in w.variants {
                    let pages = s.renumbered(v.pages);
                    match merged.variants.iter_mut().find(|m| m.form == v.form) {
                        Some(m) => m.pages.extend(pages),
                        None => merged.variants.push(PackedVariant { form: v.form, pages }),
                    }
                }
            }
            merged.pages.sort_unstable_by_key(|p| p.page);
            merged.variants.sort_by(|a, b| a.form.cmp(&b.form));
            for v in &mut merged.variants {
                v.pages.sort_unstable_by_key(|p| p.page);
            }
            cutter.push(merged, &mut ready);
        } else {
            cutter.cut(cutter.pending.len(), &mut ready);
        }
        if ready.len() >= BATCH || word.is_none() {
            let files: Vec<(Range, Vec<u8>)> = std::mem::take(&mut ready)
                .into_par_iter()
                .map(|mut words| {
                    for w in &mut words {
                        delta(&mut w.pages);
                        w.variants.iter_mut().for_each(|v| delta(&mut v.pages));
                    }
                    let end = |w: Option<&PackedWord>| w.map(|w| w.word.clone()).unwrap_or_default();
                    let (from, to) = (end(words.first()), end(words.last()));
                    let range = Range { alone: words.len() == 1 && own_file(&from), from, to };
                    Ok((range, gz(&cbor(&WordIndex { words })?)?))
                })
                .collect::<Result<_>>()?;
            for (range, data) in files {
                build.add(&data);
                fs::write(dest.join(format!("index/{}.tmp", ranges.len())), data)?;
                ranges.push(range);
            }
        }
        if word.is_none() {
            break;
        }
    }
    trim_ranges(&mut ranges);

    let prefix = format!("en_{}", build.code());
    let mut chunks: Vec<MetaChunk> = Vec::new();
    for (i, r) in ranges.into_iter().enumerate() {
        let hash = format!("{prefix}{}", base36(i as u64, 1));
        fs::rename(dest.join(format!("index/{i}.tmp")), dest.join(format!("index/{hash}.pf_index")))?;
        chunks.push(MetaChunk { from: r.from, to: r.to, hash });
    }
    let pages: Vec<MetaPage> = order
        .par_iter()
        .enumerate()
        .map(|(n, (_, _, _, part, p))| {
            let (dir, meta) = &metas[*part];
            let old = &meta.pages[*p];
            let hash = format!("{prefix}{}", base36(n as u64, 1));
            fs::rename(dir.join(format!("fragment/{}.pf_fragment", old.hash)), dest.join(format!("fragment/{hash}.pf_fragment")))?;
            Ok(MetaPage { hash, words: rough_length(old.words), group: String::new() })
        })
        .collect::<Result<_>>()?;

    let mut meta_filters = Vec::new();
    let mut boards = Vec::new();
    let mut small = true;
    for (i, (filter, values)) in filters.into_iter().enumerate() {
        let hash = format!("{prefix}{}", base36(i as u64, 1));
        let values: Vec<FilterValue> = values
            .into_iter()
            .map(|(value, pages)| {
                let mut pages: Vec<u32> = pages.into_iter().map(|(part, p)| sources[part].renumber[p as usize]).collect();
                pages.sort_unstable();
                FilterValue { value, pages }
            })
            .collect();
        boards.push((filter.clone(), values.iter().map(|v| (v.value.clone(), runs(&v.pages))).collect::<Vec<_>>()));
        let listed: usize = values.iter().map(|v| v.pages.len()).sum();
        fs::write(dest.join(format!("filter/{hash}.pf_filter")), gz(&cbor(&FilterIndex { filter: filter.clone(), values })?)?)?;
        meta_filters.push(MetaFilter { filter, hash });
        if i > 0 || listed != pages.len() {
            boards.clear(); // not one board per page: Pagefind's own lists are used
            small = false;
        }
    }

    // The small page list: a JSON header, then one byte per page (its place in `lengths`).
    let mut lengths: Vec<u32> = pages.iter().map(|p| p.words).collect();
    lengths.sort_unstable();
    lengths.dedup();
    let page_bytes: Vec<u8> = pages.iter().map(|p| lengths.binary_search(&p.words).unwrap_or(0) as u8).collect();
    let header = json!({
        "version": version, "prefix": prefix, "lengths": lengths, "fields": fields, "boards": boards.first(),
        "words": chunks.iter().flat_map(|c| [&c.from, &c.to]).collect::<Vec<_>>(),
    });
    if small {
        let header = serde_json::to_vec(&header)?;
        let mut list = (header.len() as u32).to_le_bytes().to_vec();
        list.extend(header);
        list.extend(page_bytes);
        fs::write(dest.join(format!("pagefind.{prefix}.fa_meta")), gz(&list)?)?;
    }

    let page_count = pages.len();
    let meta = MetaIndex { version, pages, chunks, filters: meta_filters, sorts: Vec::new(), fields };
    fs::write(dest.join(format!("pagefind.{prefix}.pf_meta")), gz(&cbor(&meta)?)?)?;

    let entry_file = dest.join("pagefind-entry.json");
    let mut entry: serde_json::Value = serde_json::from_slice(&fs::read(&entry_file)?)?;
    entry["languages"] = json!({ "en": { "hash": prefix, "wasm": "en", "page_count": page_count } });
    fs::write(&entry_file, serde_json::to_vec(&entry)?)?;
    Ok(prefix)
}

/// Teach Pagefind's script (`pagefind.js` or `pagefind-worker.js`) to read the small page list
/// (without that file it does what it always did), to count and filter boards fast, and to load its WebAssembly once when a page
/// searches several archives. Returns None if the code isn't found.
pub fn patch_loader(js: &str) -> Option<String> {
    const META: &str = "async loadMeta(index){try{";
    const META_NEW: &str = concat!(
        "async loadMeta(index){",
        "try{const r=await this.throttledFetch(`${this.basePath}pagefind.${index}.fa_meta`);",
        "this.searchMeta=this.__faMeta(this.decompress(new Uint8Array(await r.arrayBuffer()),\"search page list\"));return;}",
        "catch(e){console.warn(`Forum Ark: small page list not used: ${e}`);}try{"
    );
    const HELPERS: &str = concat!(
        // Rebuilds Pagefind's page list (CBOR) and notes the board of every page.
        "__faMeta(d){const n=new DataView(d.buffer,d.byteOffset).getUint32(0,true),h=JSON.parse(this.decoder.decode(d.subarray(4,4+n))),p=d.subarray(4+n);",
        "let b=new Uint8Array(1<<16),e=0;const te=new TextEncoder();",
        "const need=(k)=>{if(e+k>b.length){const c=new Uint8Array((e+k)*2);c.set(b);b=c;}};",
        "const num=(t,v)=>{need(5);t<<=5;if(v<24){b[e++]=t|v;}else if(v<256){b[e++]=t|24;b[e++]=v;}",
        "else if(v<65536){b[e++]=t|25;b[e++]=v>>8;b[e++]=v&255;}",
        "else{b[e++]=t|26;b[e++]=v>>>24;b[e++]=v>>16&255;b[e++]=v>>8&255;b[e++]=v&255;}};",
        "const str=(s)=>{const u=te.encode(s);num(3,u.length);need(u.length);b.set(u,e);e+=u.length;};",
        "const ascii=(s)=>{num(3,s.length);need(s.length);for(let i=0;i<s.length;i++)b[e++]=s.charCodeAt(i);};",
        "num(4,6);str(h.version);num(4,p.length);",
        "for(let i=0;i<p.length;i++){num(4,3);ascii(h.prefix+i.toString(36));num(0,h.lengths[p[i]]);num(3,0);}",
        "num(4,h.words.length/2);for(let i=0;i<h.words.length;i+=2){num(4,3);str(h.words[i]);str(h.words[i+1]);ascii(h.prefix+(i/2).toString(36));}",
        "num(4,0);num(4,0);num(4,h.fields.length);h.fields.forEach(str);",
        "if(h.boards){const[name,values]=h.boards,of=new Uint32Array(p.length);",
        "values.forEach(([,r],v)=>{let q=0;for(let i=0;i<r.length;i+=2){q+=r[i];of.fill(v,q,q+=r[i+1]);}});",
        "this.__faBoard={name,of,values:values.map((v)=>v[0]),skip:h.prefix.length};}",
        "return b.slice(0,e);}",
        // Exact searches ("apple watch"): Pagefind compares all pages of the words with each other,
        // seconds for common words. Here each word is searched on its own and the places are put
        // side by side. A place counts when the whole word matched, not only its start: Pagefind
        // scores those weight x weight x 0.889, and lower for a start. No place at all means the
        // word is in a picture's description.
        "__faSearch(ptr,term,original,filters,sort,exact,marks){const words=term.split(\" \"),forms=original.split(\" \");",
        "if(!this.__faBoard||!exact||words.length<2)return this.backend.search(ptr,term,original,filters,sort,exact,marks);",
        "let r,at;for(let i=0;i<words.length;i++){r=JSON.parse(this.backend.search(ptr,words[i],forms[i]??words[i],filters,sort,false,marks));",
        "const next=new Map();for(const x of r.results){const from=at&&at.get(x.p);if(at&&!from)continue;const l=x.l.filter((l)=>l.s>.88*l.w*l.w&&(!from||from.has(l.l-1))).map((l)=>[l.l,[...(from?from.get(l.l-1):[]),l]]);",
        "if(l.length||!x.l.length&&!(from&&from.size))next.set(x.p,new Map(l));}at=next;}",
        "r.results=[...at].map(([p,l])=>({p,g:\"\",s:1,l:[...l.values()].flat()}));r.unfiltered_total=r.results.length;return JSON.stringify(r);}",
        // Pages per board among `pages` (page numbers), as Pagefind reports them.
        "__faCount(pages){const{name,of,values}=this.__faBoard,n=new Uint32Array(values.length);for(const p of pages)n[of[p]]++;",
        "return{[name]:Object.fromEntries(values.map((v,i)=>[v,n[i]]))};}",
        // The board filter: Pagefind compares every result with every page of every board, which
        // takes 15 seconds for a common word in 260,000 pages; this looks each result up.
        "__faFilter(r,filters,all){if(!this.__faBoard)return r;const{name,of,values,skip}=this.__faBoard,page=(x)=>parseInt(x.p.slice(skip),36);",
        "const want=[].concat(JSON.parse(filters)[name]??[]);",
        "const results=want.length?r.results.filter((x)=>want.every((w)=>values[of[page(x)]]===w)):r.results;",
        "return{...r,results,filtered_counts:this.__faCount(results.map(page)),total_counts:this.__faCount(all?[]:r.results.map(page))};}"
    );
    const SEARCH: &str = "let result=this.backend.search(ptr,term,originalTerm,filter_list,sort_list,";
    const SEARCH_NEW: &str = "let result=this.__faSearch(ptr,term,originalTerm,this.__faBoard?\"{}\":filter_list,sort_list,";
    const RESULT: &str = "query_term_idfs}=JSON.parse(result);";
    const RESULT_NEW: &str = "query_term_idfs}=this.__faFilter(JSON.parse(result),filter_list,filter_only);";
    const TOTALS: &str = "let results=this.backend.filters(ptr);";
    const TOTALS_NEW: &str = "if(this.__faBoard)return this.__faCount(this.__faBoard.of.keys());let results=this.backend.filters(ptr);";
    const WASM: &str = "async loadWasm(language){try{";
    const WASM_NEW: &str = concat!(
        "async loadWasm(language){const all=this.backend.__fa||(this.backend.__fa={});",
        "try{this.wasm=await(all[language]||(all[language]=this.__faWasm(language)));}catch(e){delete all[language];throw e;}}",
        "async __faWasm(language){try{"
    );
    const WASM_SET: &str = "this.wasm=await this.backend({";
    const WASM_SET_NEW: &str = "return await this.backend({";
    if js.contains("__faMeta") {
        return Some(js.to_string());
    }
    let meta_new = format!("{HELPERS}{META_NEW}");
    let changes = [(META, meta_new.as_str()), (SEARCH, SEARCH_NEW), (RESULT, RESULT_NEW), (TOTALS, TOTALS_NEW), (WASM_SET, WASM_SET_NEW), (WASM, WASM_NEW)];
    let mut out = js.to_string();
    for (old, new) in changes {
        if out.matches(old).count() != 1 {
            return None;
        }
        out = out.replacen(old, new, 1);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(word: &str, pages: u32) -> PackedWord {
        let pages = (0..pages).map(|page| PackedPage { page, locs: vec![1], meta_locs: vec![] }).collect();
        PackedWord { word: word.into(), pages, variants: vec![] }
    }

    #[test]
    fn page_lengths_keep_four_bits() {
        for n in 0..16 {
            assert_eq!(rough_length(n), n);
        }
        for n in 16..100_000u32 {
            let r = rough_length(n);
            assert!(n.abs_diff(r) * 16 <= n, "{n} -> {r}");
            assert_eq!(rough_length(r), r);
        }
        // One byte per page is enough, whatever the lengths.
        let mut all: Vec<u32> = (0..2_000_000).map(rough_length).collect();
        all.dedup();
        assert!(all.len() < 200);
    }

    #[test]
    fn runs_of_pages() {
        assert_eq!(runs(&[1, 2, 3, 7]), [1, 3, 3, 1]);
        assert_eq!(runs(&[0, 1]), [0, 2]);
        assert_eq!(runs(&[]), [0u32; 0]);
    }

    #[test]
    fn word_files_are_cut_where_words_differ_early() {
        let mut cutter = Cutter { limit: 20, pending: Vec::new(), size: 0 };
        let mut files = Vec::new();
        for w in [word("apple", 3), word("bat", 4), word("batter", 4), word("battery", 4), word("the", 30), word("theme", 2)] {
            cutter.push(w, &mut files);
        }
        cutter.cut(cutter.pending.len(), &mut files);
        let names: Vec<Vec<&str>> = files.iter().map(|f| f.iter().map(|w| w.word.as_str()).collect()).collect();
        assert_eq!(names, [vec!["apple", "bat"], vec!["batter", "battery"], vec!["the"], vec!["theme"]]);
    }

    #[test]
    fn borders_are_cut_short_but_not_into_a_common_word() {
        let range = |from: &str, to: &str, alone| Range { from: from.into(), to: to.into(), alone };
        let mut r = [range("apple", "battery", false), range("to", "to", true), range("tobacco", "toz", false), range("tuna", "zoo", false)];
        trim_ranges(&mut r);
        let short: Vec<(&str, &str)> = r.iter().map(|r| (r.from.as_str(), r.to.as_str())).collect();
        assert_eq!(short, [("apple", "b"), ("t", "to!"), ("tob", "toz"), ("tu", "zoo")]);
    }

    /// Every word with its pages (by address), whatever the page numbers are.
    fn contents(dir: &Path) -> BTreeMap<String, Vec<(String, Vec<i32>, Vec<i32>, String)>> {
        let file = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|e| e == "pf_meta")).unwrap();
        let meta: MetaIndex = read(&file).unwrap();
        let urls: Vec<String> = meta.pages.iter().map(|p| fragment_url(&dir.join(format!("fragment/{}.pf_fragment", p.hash))).unwrap()).collect();
        let mut all = BTreeMap::new();
        for c in &meta.chunks {
            let index: WordIndex = read(&dir.join(format!("index/{}.pf_index", c.hash))).unwrap();
            for w in index.words {
                let mut list = Vec::new();
                let forms = std::iter::once((String::new(), w.pages)).chain(w.variants.into_iter().map(|v| (v.form, v.pages)));
                for (form, pages) in forms {
                    let mut n = 0;
                    for p in pages {
                        n += p.page;
                        list.push((urls[n as usize].clone(), p.locs, p.meta_locs, form.clone()));
                    }
                }
                list.sort();
                assert!(all.insert(w.word, list).is_none());
            }
        }
        all
    }

    #[test]
    fn merged_parts_equal_one_big_index() {
        use pagefind::api::PagefindIndex;
        use pagefind::options::PagefindServiceConfig;
        let tmp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let index = |name: &str, pages: std::ops::Range<usize>| {
            let dir = tmp.path().join(name);
            rt.block_on(async {
                let mut index = PagefindIndex::new(Some(PagefindServiceConfig::builder().force_language("en".to_string()).build())).unwrap();
                for n in pages {
                    // Only one page has a picture: the parts know different "meta" fields.
                    let img = if n == 7 { "<img src=/a.png alt=diagram>" } else { "" };
                    let html = format!(
                        "<html lang=en><body data-pagefind-body><span data-pagefind-filter=board>Board {}</span><h1>Thread {n} café</h1>{img}<p>battle system cafe number{} {}</p></body></html>",
                        n % 3, n % 5, "again ".repeat(n)
                    );
                    index.add_html_file(None, Some(format!("/threads/{}/", 100 - n)), html).await.unwrap();
                }
                index.write_files(Some(dir.to_string_lossy().into_owned())).await.unwrap();
            });
            dir
        };
        let whole = index("whole", 0..20);
        let parts = [index("a", 0..6), index("b", 6..9), index("c", 9..20)];
        let dest = tmp.path().join("merged");
        let hash = merge_with(&parts, &dest, 40).unwrap();
        assert!(fs::read_dir(dest.join("index")).unwrap().count() > 3);
        assert_eq!(contents(&whole), contents(&dest));

        // The pages of a board follow each other, in thread order.
        let meta: MetaIndex = read(&dest.join(format!("pagefind.{hash}.pf_meta"))).unwrap();
        let filter: FilterIndex = read(&dest.join(format!("filter/{}.pf_filter", meta.filters[0].hash))).unwrap();
        assert_eq!(filter.values.iter().map(|v| runs(&v.pages)).collect::<Vec<_>>(), [vec![0, 7], vec![7, 7], vec![14, 6]]);
        assert_eq!(fragment_url(&dest.join(format!("fragment/{hash}0.pf_fragment"))).unwrap(), "/threads/82/");
        let entry = fs::read_to_string(dest.join("pagefind-entry.json")).unwrap();
        assert!(entry.contains(&format!("\"hash\":\"{hash}\"")) && entry.contains("\"page_count\":20"), "{entry}");
    }
}
