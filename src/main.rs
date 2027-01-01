use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use forumark::model::{Capture, Page};
use forumark::parse::{Software, parse_page};
use forumark::store::Store;

/// Building the search index makes hundreds of millions of tiny allocations; the system
/// allocator spends nearly half its time on them.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "forumark", version, about = "Forum Ark: preserve forums as searchable static sites")]
struct Cli {
    /// SQLite archive database.
    #[arg(long, global = true, default_value = "archive.db")]
    db: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Put a built site (or one archive of it) into a single pack file, which a web server
    /// can serve from directly: one file instead of one per page.
    Pack {
        /// The built site folder (the --out of `build`).
        #[arg(long)]
        dir: PathBuf,
        /// The pack file to write, e.g. xkcd.pack.
        #[arg(long)]
        out: PathBuf,
    },
    /// Replace one file inside a pack, in place (e.g. a rewritten about/index.html).
    PackSet {
        /// The pack to change.
        #[arg(long)]
        pack: PathBuf,
        /// The file's path inside the archive, e.g. about/index.html. It must exist already.
        #[arg(long)]
        path: String,
        /// The new contents.
        #[arg(long)]
        file: PathBuf,
    },
    /// Write what is needed to make a pack somewhere else: only the differences with the pack
    /// that is already there (--base), or without --base the whole pack, packed much tighter.
    PackDiff {
        /// The new pack.
        #[arg(long)]
        pack: PathBuf,
        /// The pack the other side has now (must be exactly the same file).
        #[arg(long)]
        base: Option<PathBuf>,
        /// The delta file to write.
        #[arg(long)]
        out: PathBuf,
        /// zstd level (1-19): higher is smaller and slower.
        #[arg(long, default_value_t = 12)]
        level: i32,
    },
    /// Make a pack from a `pack-diff` file. The result is the same file, byte for byte
    /// (checked with SHA-256); otherwise nothing is written and the command fails.
    PackApply {
        #[arg(long)]
        delta: PathBuf,
        /// The pack the delta was made against (never changed).
        #[arg(long)]
        base: Option<PathBuf>,
        /// The pack to write (may replace an existing one).
        #[arg(long)]
        out: PathBuf,
        /// CPU threads to use (0 = all).
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },
    /// Read archives on this computer: a small web server for pack files. Without a path it
    /// uses the packs in the current folder. Works without internet (pictures in posts are
    /// still loaded from the Wayback Machine).
    Serve {
        /// Pack files, a folder with packs, or a whole site folder (with _packs in it).
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Address to listen on. Only this computer can connect by default; 0.0.0.0 opens it
        /// to your whole network.
        #[arg(long, default_value = "127.0.0.1")]
        listen: std::net::IpAddr,
        /// Port (0 = any free one).
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Open the archive in your web browser.
        #[arg(long)]
        open: bool,
    },
    /// Import a forumscraper backup: a folder of JSON files, one per thread (searched recursively).
    ImportForumscraper {
        /// The backup folder.
        dir: PathBuf,
        /// Posts per page on the original forum (vBulletin 5/6 default: 15).
        #[arg(long, default_value_t = 15)]
        per_page: usize,
        /// Breadcrumb entries to leave out at the start (e.g. 2 for "Home" and the site's name).
        #[arg(long, default_value_t = 1)]
        skip_crumbs: usize,
        /// When the backup was made, as YYYYMMDDhhmmss.
        #[arg(long)]
        captured_at: String,
    },
    /// Import a Discourse forum saved as SQLite topic JSON (e.g. the War Thunder forum backup).
    /// Only pages the backup has are filled; a Wayback import of the forum can add the rest.
    ImportDiscourseDb {
        /// The backup's .db file.
        file: PathBuf,
        /// The forum's address, e.g. https://forum.warthunder.com
        #[arg(long)]
        origin: String,
        /// When the backup was made, as YYYYMMDDhhmmss.
        #[arg(long)]
        captured_at: String,
    },
    /// Import a Vanilla forum collected through its public API: JSON (one record or list per
    /// line, or whole files) or SQLite files with categories, discussions and comments.
    ImportVanillaApi {
        /// Files or folders of the collection.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// The forum's address, e.g. https://forums.elderscrollsonline.com
        #[arg(long)]
        origin: String,
        /// Community (language) to import, as in the addresses: `en` for /en/discussion/...
        /// Leave out for forums without such a folder.
        #[arg(long, default_value = "")]
        community: String,
        /// When the collection was made, as YYYYMMDDhhmmss.
        #[arg(long)]
        captured_at: String,
    },
    /// Import saved HTML pages from disk.
    ImportHtml {
        /// HTML files to import.
        files: Vec<PathBuf>,
        /// Original URL of the page. Only valid with a single file; otherwise the
        /// page's canonical link is used.
        #[arg(long)]
        url: Option<String>,
        /// Capture time as YYYYMMDDhhmmss (defaults to the file's modification time).
        #[arg(long)]
        captured_at: Option<String>,
        #[arg(long, value_enum, default_value_t = Software::Auto)]
        software: Software,
    },
    /// Build the static website from the archive.
    Build {
        /// Output directory.
        #[arg(long, default_value = "site")]
        out: PathBuf,
        /// Original forum address, e.g. https://forums.rpgmakerweb.com
        #[arg(long)]
        origin: String,
        /// Archive title shown on every page.
        #[arg(long, default_value = "Forum Archive")]
        title: String,
        /// URL prefix the site is served under (start and end with '/').
        #[arg(long, default_value = "/")]
        base: String,
        /// Your contact address for removal requests (required: people must be able to reach you).
        #[arg(long)]
        contact: String,
        /// Link to your removal / takedown policy page (shown in the footer).
        #[arg(long)]
        removal_url: Option<String>,
        /// Link to your privacy policy page (shown in the footer).
        #[arg(long)]
        privacy_url: Option<String>,
        /// Link to your about page (shown in the footer).
        #[arg(long)]
        about_url: Option<String>,
        /// Home page of the site the archive is part of (e.g. `/`): adds a link back to it
        /// in the header and footer, for visitors who land on a thread from a search engine.
        #[arg(long)]
        home_url: Option<String>,
        /// "About this forum" text: a file with an HTML fragment (headings, paragraphs,
        /// lists, links). Builds an `about/` page with it plus the archive's numbers.
        #[arg(long)]
        about_page: Option<PathBuf>,
        #[arg(long, default_value = "This is an unofficial, read-only archive preserved for the community.")]
        notice: String,
        #[arg(long, default_value_t = 50)]
        threads_per_page: usize,
        /// Skip the search index (faster previews).
        #[arg(long)]
        no_search: bool,
        /// Thread pages indexed at a time (lower = less memory while building; the result is the same).
        #[arg(long, default_value_t = 12000)]
        search_chunk: usize,
        /// Public address of the site, e.g. https://example.org (enables sitemap.xml,
        /// canonical links and structured data for search engines).
        #[arg(long)]
        public_url: Option<String>,
        /// A curated A–Z list: "name|Title|board ids", e.g.
        /// "plugins|Plugins & Scripts|184=MZ plugins,135=MV plugins". Repeatable.
        #[arg(long)]
        collection: Vec<String>,
        /// A more complete archive of the same forum elsewhere: "Name|https://...".
        /// Shown on the archive's front page and on pages that weren't preserved.
        #[arg(long)]
        see_also: Option<String>,
        /// Another host name the same forum was served under, e.g. echochamber.me
        /// (repeatable). Links to it inside posts then point into the archive too.
        #[arg(long)]
        also_host: Vec<String>,
        /// Removal requests to apply: a text file with lines like "thread 123", "post 456",
        /// "user 78", "anonymize 78" or a pasted archive link. Applied on every build.
        #[arg(long)]
        removals: Option<PathBuf>,
        /// Name of the whole website the archive is part of, e.g. "Forum Ark". Added to every
        /// page title ("Thread · Archive · Forum Ark") and to link previews (og:site_name).
        #[arg(long)]
        site_name: Option<String>,
        /// Absolute address of a picture (1200×630 PNG) shown when a page is shared on
        /// Discord, Reddit, WhatsApp, ... Needs --public-url.
        #[arg(long)]
        og_image: Option<String>,
    },
    /// Import from the Internet Archive's Wayback Machine.
    #[command(subcommand)]
    Wayback(WaybackCmd),
    /// Show what the archive contains.
    Stats,
    /// Look for signs of lost or wrongly read posts. Ends with an error when there are more of
    /// them than a normal forum has, so a script can stop before publishing.
    Check,
}

#[derive(Subcommand)]
enum WaybackCmd {
    /// Step 1: list captured thread and forum pages (resumable).
    List {
        /// Forum host, e.g. forums.rpgmakerweb.com. Include the board's folder if it
        /// lives in one, e.g. example.com/phpBB2. Repeatable for a forum that was served
        /// under several host names with the same thread numbers: their pages merge.
        #[arg(long, required = true)]
        host: Vec<String>,
        /// Forum software, to know which addresses hold threads (auto = try all).
        #[arg(long, value_enum, default_value_t = Software::Auto)]
        software: Software,
        /// CDX rows per request.
        #[arg(long, default_value_t = 5000)]
        batch: u32,
        /// Only list these URL prefixes instead of the whole forum (repeatable).
        #[arg(long)]
        prefix: Vec<String>,
        /// Ignore captures made after this date (YYYYMMDD). Use it when the domain was taken
        /// over after the forum died, so spam pages don't replace the real ones.
        #[arg(long)]
        until: Option<String>,
    },
    /// Step 2: download, parse and save queued pages (resumable).
    Fetch {
        #[arg(long, default_value_t = 3)]
        workers: usize,
        /// Delay per worker between requests, in milliseconds.
        #[arg(long, default_value_t = 1000)]
        delay_ms: u64,
        /// Only fetch this many pages (trial runs).
        #[arg(long)]
        limit: Option<usize>,
        /// Keep raw HTML (gzipped) in this folder for later re-parsing.
        #[arg(long)]
        raw_dir: Option<PathBuf>,
        /// Retry pages that failed earlier.
        #[arg(long)]
        retry_errors: bool,
        /// Only fetch pages whose key starts with this, e.g. /threads/ or /forums/
        #[arg(long)]
        only: Option<String>,
    },
    /// Parse downloaded pages again from the raw folder (after a tool update), without
    /// downloading anything. Needs the folder `fetch --raw-dir` saved them in.
    Reparse {
        #[arg(long)]
        raw_dir: PathBuf,
    },
    /// Show how many pages are pending, done, skipped or failed.
    Status,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::ImportForumscraper { dir, per_page, skip_crumbs, captured_at } => {
            anyhow::ensure!(captured_at.len() == 14 && captured_at.bytes().all(|b| b.is_ascii_digit()), "--captured-at must be YYYYMMDDhhmmss");
            let mut store = Store::open(&cli.db)?;
            let (mut threads, mut pages, mut skipped) = (0u64, 0u64, 0u64);
            let mut stack = vec![dir.clone()];
            while let Some(d) = stack.pop() {
                let mut entries: Vec<_> = fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))?.collect::<std::io::Result<_>>()?;
                entries.sort_by_key(|e| e.path());
                for e in entries {
                    let path = e.path();
                    if e.file_type()?.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !matches!(path.extension().and_then(|x| x.to_str()), None | Some("json")) {
                        continue;
                    }
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    match forumark::forumscraper::thread_pages(&text, per_page, skip_crumbs) {
                        Ok(Some((url, tps))) => {
                            for tp in tps {
                                let page_url = if tp.page > 1 { format!("{url}/page{}", tp.page) } else { url.clone() };
                                let cap = Capture { url: page_url, captured_at: captured_at.clone(), source: "forumscraper".into() };
                                store.save(&Page::Thread(tp), &cap)?;
                                pages += 1;
                            }
                            threads += 1;
                            if threads % 1000 == 0 {
                                eprintln!("{threads} threads, {pages} pages");
                            }
                        }
                        Ok(None) | Err(_) => skipped += 1,
                    }
                }
            }
            println!("imported {threads} thread(s) as {pages} page(s); skipped {skipped} file(s)");
        }
        Cmd::ImportDiscourseDb { file, origin, captured_at } => {
            anyhow::ensure!(captured_at.len() == 14 && captured_at.bytes().all(|b| b.is_ascii_digit()), "--captured-at must be YYYYMMDDhhmmss");
            let origin = origin.trim_end_matches('/').to_string();
            let backup = forumark::discourse_db::Backup::open(&file)?;
            let mut store = Store::open(&cli.db)?;
            let (mut threads, mut pages) = (0u64, 0u64);
            let skipped = backup.for_each_topic(|tps| {
                for tp in tps {
                    let url = if tp.page > 1 { format!("{origin}{}?page={}", tp.path, tp.page) } else { format!("{origin}{}", tp.path) };
                    let cap = Capture { url, captured_at: captured_at.clone(), source: "discourse-db".into() };
                    store.save(&Page::Thread(tp), &cap)?;
                    pages += 1;
                }
                threads += 1;
                if threads % 5000 == 0 {
                    eprintln!("{threads} topics, {pages} pages");
                }
                Ok(())
            })?;
            println!("imported {threads} topic(s) as {pages} page(s); skipped {skipped}");
        }
        Cmd::ImportVanillaApi { paths, origin, community, captured_at } => {
            anyhow::ensure!(captured_at.len() == 14 && captured_at.bytes().all(|b| b.is_ascii_digit()), "--captured-at must be YYYYMMDDhhmmss");
            let origin = origin.trim_end_matches('/').to_string();
            let mut store = Store::open(&cli.db)?;
            let mut staging = cli.db.clone().into_os_string();
            staging.push(".staging");
            let mut data = forumark::vanilla_api::Collection::new(staging.as_ref())?;
            for p in &paths {
                data.read(p)?;
            }
            let (mut threads, mut pages, mut posts) = (0u64, 0u64, 0u64);
            data.for_each_thread(community.trim_matches('/'), |tps| {
                for tp in tps {
                    let url = if tp.page > 1 { format!("{origin}{}/p{}", tp.path, tp.page) } else { format!("{origin}{}", tp.path) };
                    let cap = Capture { url, captured_at: captured_at.clone(), source: "vanilla-api".into() };
                    pages += 1;
                    posts += tp.posts.len() as u64;
                    store.save(&Page::Thread(tp), &cap)?;
                }
                threads += 1;
                if threads % 10_000 == 0 {
                    eprintln!("{threads} discussions, {pages} pages, {posts} posts");
                }
                Ok(())
            })?;
            let r = &data.report;
            println!("read {} categories, {} discussions, {} replies, {} polls; left out {} \"moved\" signposts", r.categories, r.discussions, r.comments, r.polls, r.moved);
            println!("imported {threads} discussion(s) as {pages} page(s) with {posts} posts");
            println!("discussions with replies missing: {} ({} replies); replies without their discussion: {}", r.incomplete, r.missing_replies, r.orphans);
            for (c, n) in &r.other_communities {
                println!("left out: {n} discussion(s) in community {c:?}");
            }
            println!("other records: {}; unreadable: {}; without post text: {}", r.other, r.unreadable, r.no_body);
        }
        Cmd::ImportHtml { files, url, captured_at, software } => {
            anyhow::ensure!(url.is_none() || files.len() == 1, "--url can only be used with one file");
            let mut store = Store::open(&cli.db)?;
            let (mut threads, mut forums, mut skipped) = (0, 0, 0);
            for file in &files {
                let bytes = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
                let html = forumark::urls::decode_html(&bytes, None);
                // HTTrack mirrors: original address + save time from its note, real link names.
                let (html, mirrored_url, mirrored_at) = match forumark::urls::undo_httrack(&html) {
                    Some((fixed, u, at)) => (fixed, Some(u), at),
                    None => (html, None, None),
                };
                // Mirrors saved as host/path folders (wget -x, HTTrack "new/" trees): the path is the address.
                let saved_url = forumark::urls::url_from_saved_path(&file.to_string_lossy());
                let page_url = url.clone().or(mirrored_url).or(saved_url).unwrap_or_else(|| file.display().to_string());
                let when = match (&captured_at, mirrored_at) {
                    (Some(t), _) => t.clone(),
                    (None, Some(t)) => t,
                    (None, None) => file_mtime(file)?,
                };
                match parse_page(&html, &page_url, software)? {
                    Some(page) => {
                        match &page {
                            Page::Thread(_) => threads += 1,
                            Page::Forum(_) => forums += 1,
                        }
                        let cap = Capture { url: page_url, captured_at: when, source: "file".into() };
                        store.save(&page, &cap)?;
                    }
                    None => {
                        skipped += 1;
                        eprintln!("skipped (not a thread or forum page): {}", file.display());
                    }
                }
            }
            println!("imported {threads} thread page(s), {forums} forum page(s); skipped {skipped}");
        }
        Cmd::Build { out, origin, title, base, contact, removal_url, privacy_url, about_url, home_url, about_page, notice, threads_per_page, no_search, search_chunk, public_url, collection, see_also, also_host, removals, site_name, og_image } => {
            let collections = collection.iter().map(|c| forumark::site::Collection::parse(c)).collect::<Result<Vec<_>>>()?;
            let store = Store::open(&cli.db)?;
            let opts = forumark::site::BuildOptions {
                out_dir: out.clone(),
                base,
                title,
                origin,
                contact,
                removal_url,
                privacy_url,
                about_url,
                home_url,
                about_page: about_page
                    .map(|p| std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display())))
                    .transpose()?,
                notice,
                threads_per_page,
                skip_search: no_search,
                search_chunk,
                public_url,
                collections,
                see_also: see_also
                    .map(|s| match s.split_once('|') {
                        Some((name, url)) if !name.trim().is_empty() && url.trim().starts_with("http") => {
                            Ok((name.trim().to_string(), url.trim().to_string()))
                        }
                        _ => Err(anyhow::anyhow!("--see-also must look like \"Name|https://...\"")),
                    })
                    .transpose()?,
                also_hosts: also_host,
                site_name,
                og_image,
                removals: match &removals {
                    Some(path) => {
                        let r = forumark::removals::Removals::load(path)?;
                        eprintln!("applying {} removal request(s) from {}", r.count(), path.display());
                        r
                    }
                    None => Default::default(),
                },
            };
            let r = forumark::site::build(&store, &opts)?;
            println!(
                "built {} pages into {} ({} thread pages, {} not preserved, {} short threads kept out of search engines); search indexed {} pages; sitemap {} urls",
                r.pages,
                out.display(),
                r.thread_pages,
                r.missing_thread_pages,
                r.thin_threads,
                r.search_pages_indexed,
                r.sitemap_urls
            );
        }
        Cmd::Wayback(WaybackCmd::List { host, software, batch, prefix, until }) => {
            let until = until.as_deref().map(forumark::wayback::parse_until).transpose()?;
            let mut store = Store::open(&cli.db)?;
            let prefixes = if prefix.is_empty() {
                host.iter().flat_map(|h| forumark::wayback::default_prefixes(h, software)).collect()
            } else {
                prefix
            };
            let r = forumark::wayback::list(&mut store, &prefixes, batch, until.as_deref(), |prefix, rows| {
                eprintln!("{prefix}: {rows} capture rows read so far");
            })?;
            println!("read {} capture rows; {} pages queued or updated", r.rows_seen, r.pages_queued);
        }
        Cmd::Wayback(WaybackCmd::Fetch { workers, delay_ms, limit, raw_dir, retry_errors, only }) => {
            let mut store = Store::open(&cli.db)?;
            let opts = forumark::wayback::FetchOptions {
                workers,
                delay: std::time::Duration::from_millis(delay_ms),
                limit,
                raw_dir,
                retry_errors,
                only,
            };
            let r = forumark::wayback::fetch(&mut store, &opts, |r, total| {
                let done = r.ok + r.skipped + r.errors;
                if done % 25 == 0 || done == total {
                    eprintln!("{done}/{total} pages (ok {}, skipped {}, errors {})", r.ok, r.skipped, r.errors);
                }
            })?;
            println!("fetched: ok {}, skipped {}, errors {}", r.ok, r.skipped, r.errors);
        }
        Cmd::Wayback(WaybackCmd::Reparse { raw_dir }) => {
            let mut store = Store::open(&cli.db)?;
            let r = forumark::wayback::reparse(&mut store, &raw_dir, |r, total| {
                let done = r.ok + r.skipped + r.errors + r.missing;
                if done % 500 == 0 || done == total {
                    eprintln!("{done}/{total} pages (ok {}, skipped {}, errors {}, no raw copy {})", r.ok, r.skipped, r.errors, r.missing);
                }
            })?;
            println!("reparsed: ok {}, skipped {}, errors {}, no raw copy {}", r.ok, r.skipped, r.errors, r.missing);
        }
        Cmd::Wayback(WaybackCmd::Status) => {
            let store = Store::open(&cli.db)?;
            for (status, n) in forumark::wayback::queue_status(store.conn())? {
                println!("{status}: {n}");
            }
        }
        Cmd::Serve { paths, listen, port, open } => forumark::serve::run(paths, (listen, port).into(), open)?,
        Cmd::Pack { dir, out } => {
            let r = forumark::pack::pack_dir(&dir, &out)?;
            println!(
                "packed {} files into {} ({:.1} MB -> {:.1} MB)",
                r.files,
                out.display(),
                r.bytes_in as f64 / 1e6,
                r.bytes_out as f64 / 1e6
            );
        }
        Cmd::PackSet { pack, path, file } => {
            forumark::pack::set_file(&pack, &path, &file)?;
            println!("{}: {path} replaced", pack.display());
        }
        Cmd::Check => {
            let found = forumark::check::check(&cli.db)?;
            let mut problems = 0;
            for f in &found {
                let mark = if f.is_problem() { problems += 1; "PROBLEM" } else if f.count > 0 { "note   " } else { "ok     " };
                print!("{mark} {}: {} of {} ({:.2}%, limit {}%)", f.what, f.count, f.of, f.percent(), f.limit);
                if f.count > 0 {
                    print!(", e.g. thread {}", f.examples.iter().map(i64::to_string).collect::<Vec<_>>().join(", "));
                }
                println!();
            }
            anyhow::ensure!(problems == 0, "{problems} problem(s) found: look at the example threads before publishing");
        }
        Cmd::PackDiff { pack, base, out, level } => {
            let r = forumark::delta::diff(base.as_deref(), &pack, &out, level)?;
            println!(
                "delta {}: {} files unchanged, {} sent; {:.1} MB instead of {:.1} MB",
                out.display(),
                r.copied,
                r.sent,
                r.delta_bytes as f64 / 1e6,
                r.pack_bytes as f64 / 1e6
            );
        }
        Cmd::PackApply { delta, base, out, jobs } => {
            if jobs > 0 {
                rayon::ThreadPoolBuilder::new().num_threads(jobs).build_global()?;
            }
            let r = forumark::delta::apply(base.as_deref(), &delta, &out)?;
            println!("made {}: {} files copied, {} new or changed, checksum ok", out.display(), r.copied, r.sent);
        }
        Cmd::Stats => {
            let s = Store::open(&cli.db)?.stats()?;
            println!(
                "forums: {}\nthreads: {}\nposts: {}\nusers: {}\nattachments: {}\ncaptures: {}",
                s.forums, s.threads, s.posts, s.users, s.attachments, s.captures
            );
        }
    }
    Ok(())
}

fn file_mtime(path: &PathBuf) -> Result<String> {
    let modified = fs::metadata(path)?.modified()?;
    let dt: chrono::DateTime<chrono::Utc> = modified.into();
    Ok(dt.format("%Y%m%d%H%M%S").to_string())
}
