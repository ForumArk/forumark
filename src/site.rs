//! Static site builder: archive database → plain HTML pages + Pagefind search index.
//!
//! Output layout (all under `out/`, served at `base`):
//! ```text
//! index.html                      board index
//! forums/<id>/[page-N/]index.html thread listings (categories use categories/<id>/)
//! threads/<id>/[page-N/]index.html
//! members/<id>/index.html
//! search/index.html
//! <collection>/[<board id>/]index.html   curated A–Z lists (optional)
//! sitemap.xml, sitemap-N.xml      for search engines (with --public-url)
//! assets/style.css
//! assets/page.js
//! pagefind/                       search index + UI
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime};
use minijinja::{Environment, Value, context};
use rayon::prelude::*;

fn v<T: Serialize>(x: T) -> Value {
    Value::from(minijinja::value::Serde(x))
}
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::json;

use crate::tidy::fix_text;
use crate::quotes::Seen;
use crate::removals::{Applied, Removals, hide_emails, scrub_names};
use crate::sanitize::{KnownPages, LinkContext, clean_post_html, local_href};
use crate::search_merge::{COMMON_WORDS, merge_parts, patch_loader};
use crate::store::Store;

/// Post text for descriptions and structured data. Databases made before 0.9.0 can hold
/// text from <script>/<style> inside a post (XenForo 2's lightbox phrases); re-read those.
fn post_text(body_html: &str, text: String) -> String {
    let lower = body_html.to_ascii_lowercase();
    if lower.contains("<script") || lower.contains("<style") {
        crate::parse::xenforo::visible_text(scraper::Html::parse_fragment(body_html).root_element())
    } else {
        text
    }
}

pub struct BuildOptions {
    pub out_dir: PathBuf,
    /// URL prefix the archive is served under; must start and end with `/`.
    pub base: String,
    pub title: String,
    /// Original forum origin, e.g. `https://forums.rpgmakerweb.com`.
    pub origin: String,
    pub contact: String,
    /// Optional links shown in the footer: your removal policy, privacy policy and about page.
    pub removal_url: Option<String>,
    pub privacy_url: Option<String>,
    pub about_url: Option<String>,
    /// Home page of the whole site (header + footer link back to it).
    pub home_url: Option<String>,
    /// "About this forum" text (an HTML fragment: history, closure, where people went).
    /// When set, the archive gets an `about/` page with this text plus its own numbers.
    pub about_page: Option<String>,
    /// Short notice shown in the footer of every page.
    pub notice: String,
    pub threads_per_page: usize,
    /// Skip building the search index (faster, for tests and previews).
    pub skip_search: bool,
    /// Thread pages indexed at a time. Pagefind keeps a whole index in memory while
    /// building it (about 270 KB per RPG Maker thread page), so big forums are indexed
    /// in parts that `search_merge` joins into one index.
    pub search_chunk: usize,
    /// Public address of the site, scheme and host only (e.g. `https://thecodelair.com`).
    /// Enables canonical links, structured data for search engines and `sitemap.xml`.
    pub public_url: Option<String>,
    /// Curated A–Z lists of threads from chosen boards, e.g. "Plugins & Scripts".
    pub collections: Vec<Collection>,
    /// Another, more complete archive of the same forum: (name, address). When set,
    /// the archive's front page and its "not preserved" pages point visitors there.
    pub see_also: Option<(String, String)>,
    /// Other host names the forum was served under; links to them count as forum links.
    pub also_hosts: Vec<String>,
    /// Removal requests: content left out of the site (see `removals`).
    pub removals: Removals,
    /// Name of the whole website, added to page titles and link previews.
    pub site_name: Option<String>,
    /// Absolute URL of the link-preview picture (og:image).
    pub og_image: Option<String>,
}

/// A curated list of boards, shown as one A–Z page per board.
#[derive(Debug, Clone)]
pub struct Collection {
    pub slug: String,
    pub title: String,
    /// Board ids in display order, each with an optional display name.
    pub groups: Vec<(i64, Option<String>)>,
}

/// Paths the archive itself uses; a collection can't take them.
const RESERVED: [&str; 8] = ["threads", "forums", "categories", "members", "search", "settings", "assets", "sitemap"];

impl Collection {
    /// Parse `slug|Title|12=Display name,34,56`: board ids, optionally with a name.
    pub fn parse(spec: &str) -> Result<Self> {
        let mut parts = spec.splitn(3, '|');
        let slug = parts.next().unwrap_or("").trim().to_string();
        let title = parts.next().unwrap_or("").trim().to_string();
        let list = parts.next().unwrap_or("").trim();
        anyhow::ensure!(
            !slug.is_empty() && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "collection name must be lowercase letters, digits or '-': {spec}"
        );
        anyhow::ensure!(
            !RESERVED.contains(&slug.as_str()) && !slug.starts_with("pagefind"),
            "collection name '{slug}' is used by the archive itself"
        );
        anyhow::ensure!(!title.is_empty() && !list.is_empty(), "collection needs name|Title|board ids: {spec}");
        let mut groups = Vec::new();
        for item in list.split(',') {
            let (id, label) = match item.split_once('=') {
                Some((i, l)) => (i, Some(l.trim().to_string()).filter(|l| !l.is_empty())),
                None => (item, None),
            };
            let id = id.trim().parse::<i64>().with_context(|| format!("bad board id '{id}' in {spec}"))?;
            groups.push((id, label));
        }
        Ok(Collection { slug, title, groups })
    }
}

/// Search-engine details for one page.
#[derive(Default)]
struct PageMeta {
    description: Option<String>,
    noindex: bool,
    /// Newest post date on the page (RFC 3339), for the sitemap.
    lastmod: Option<String>,
    /// JSON-LD structured data, already serialized.
    jsonld: Option<String>,
}

/// Plain-text excerpt of at most `max` characters, cut at a word boundary.
fn snippet(text: &str, max: usize) -> String {
    // XenForo's quote toggle is part of the stored text of older imports.
    let text = text.replace("Click to expand...", " ");
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max {
        return t;
    }
    let cut: String = t.chars().take(max).collect();
    match cut.rfind(' ') {
        Some(i) if i > max / 2 => format!("{}…", &cut[..i]),
        _ => format!("{cut}…"),
    }
}

/// A thread too short to be worth a search engine's time: one page and either a single post
/// under 80 words (no replies: often an automatic news teaser or a deal) or under 40 words in
/// all. Google judges a site by its average page, so these stay on the site and in its own
/// search but get `noindex` and are left out of the sitemap (Dec 2026 core update).
fn thin_thread<'a>(pages: u32, texts: impl Iterator<Item = &'a str>) -> bool {
    if pages > 1 {
        return false;
    }
    let (mut posts, mut words) = (0usize, 0usize);
    for t in texts {
        posts += 1;
        words += t.split_whitespace().count();
    }
    posts > 0 && ((posts == 1 && words < 80) || words < 40)
}

/// One post as thread metadata needs it.
struct PostText {
    id: i64,
    author: String,
    /// The author's member page, relative to the archive (`members/12/`).
    author_dir: Option<String>,
    date: Option<String>,
    text: String,
}

/// A stored date as schema.org wants it. Dates stored with a timezone are kept; forums that
/// showed times without one (phpBB, Assembler Games) give only the day, since guessing a
/// timezone could be hours off and Google warns about times without one.
fn schema_date(d: &str) -> Option<String> {
    // After "YYYY-MM-DDThh:mm:ss" and any fraction of a second: Z, +hh:mm or -hh:mm.
    let tz = d.get(19..).is_some_and(|rest| matches!(rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit()).chars().next(), Some('Z' | '+' | '-')));
    match (tz, d.get(..10)) {
        (true, _) => Some(d.to_string()),
        (false, Some(day)) if day.as_bytes().get(4) == Some(&b'-') => Some(day.to_string()),
        _ => None,
    }
}

/// Text for a search-result description: drops code banners like `//=====`
/// and the "Code:" labels XenForo puts above code blocks.
fn description_text(text: &str) -> String {
    text.split_whitespace()
        .filter(|w| *w != "Code:" && *w != "JavaScript:" && *w != "Ruby:")
        .filter(|w| {
            // A "word" that is mostly repeated punctuation is decoration, not content.
            let punct = w.chars().filter(|c| !c.is_alphanumeric()).count();
            !(punct >= 4 && punct * 4 >= w.chars().count() * 3)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Serialize JSON-LD so it is safe inside a `<script>` element.
fn json_for_script(value: &serde_json::Value) -> String {
    value.to_string().replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026")
}

/// Sort key for titles: ignore leading tags like `[MZ]` or `(MV)` and punctuation.
fn title_sort_key(title: &str) -> String {
    let mut t = title.trim();
    loop {
        let stripped = if let Some(rest) = t.strip_prefix('[') {
            rest.split_once(']').map(|(_, r)| r)
        } else if let Some(rest) = t.strip_prefix('(') {
            rest.split_once(')').map(|(_, r)| r)
        } else {
            None
        };
        match stripped {
            Some(r) => t = r.trim_start(),
            None => break,
        }
    }
    let key = t.trim_start_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    if key.is_empty() {
        // The whole title was a tag, e.g. "(removed)": sort by the tag's text.
        title.trim_start_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
    } else {
        key
    }
}

#[derive(Debug, Default)]
pub struct BuildReport {
    pub pages: usize,
    pub thread_pages: usize,
    pub missing_thread_pages: usize,
    /// Short one-page threads kept out of search engines (`thin_thread`).
    pub thin_threads: usize,
    pub search_pages_indexed: usize,
    pub sitemap_urls: usize,
}

#[derive(Serialize)]
struct Site<'a> {
    title: &'a str,
    base: &'a str,
    origin: &'a str,
    contact: &'a str,
    notice: &'a str,
    removal_url: Option<&'a str>,
    privacy_url: Option<&'a str>,
    about_url: Option<&'a str>,
    home_url: Option<&'a str>,
    has_about_page: bool,
    project_url: &'static str,
    see_also_name: Option<&'a str>,
    see_also_url: Option<&'a str>,
    site_name: Option<&'a str>,
    og_image: Option<&'a str>,
    /// Start of the file's content hash (the same as its ETag in a pack): browsers may keep
    /// `style.css?v=…` for good, because a changed file gets a new address.
    css_version: &'static str,
    js_version: &'static str,
}

const STYLE_CSS: &str = include_str!("../templates/style.css");
const PAGE_JS: &str = include_str!("../templates/page.js");
static CSS_VERSION: LazyLock<String> = LazyLock::new(|| crate::pack::content_version(STYLE_CSS.as_bytes()));
static JS_VERSION: LazyLock<String> = LazyLock::new(|| crate::pack::content_version(PAGE_JS.as_bytes()));

#[derive(Serialize, Clone)]
struct Crumb {
    title: String,
    href: String,
}

#[derive(Serialize)]
struct PagerLink {
    num: u32,
    href: String,
    current: bool,
    gap: bool,
}

#[derive(Serialize)]
struct Pager {
    current: u32,
    total: u32,
    links: Vec<PagerLink>,
    /// For "jump to page": page 1's address and the others' with `{n}` for the number.
    first: String,
    pattern: String,
    /// "Previous" / "Next" addresses (empty on the first / last page).
    prev: String,
    next: String,
}

fn pager(current: u32, total: u32, href: impl Fn(u32) -> String) -> Pager {
    let mut links = Vec::new();
    let mut last_shown = 0;
    for n in 1..=total {
        let show = n == 1 || n == total || n.abs_diff(current) <= 2;
        if !show {
            continue;
        }
        if last_shown != 0 && n > last_shown + 1 {
            links.push(PagerLink { num: 0, href: String::new(), current: false, gap: true });
        }
        links.push(PagerLink { num: n, href: href(n), current: n == current, gap: false });
        last_shown = n;
    }
    // A number that can't occur in an id or path, swapped for the `{n}` placeholder.
    let pattern = href(987_654_321).replace("987654321", "{n}");
    let prev = if current > 1 { href(current - 1) } else { String::new() };
    let next = if current < total { href(current + 1) } else { String::new() };
    Pager { current, total, links, first: href(1), pattern, prev, next }
}

/// Human date from the stored RFC 3339 / naive timestamp.
pub fn display_date(s: Option<&str>) -> String {
    let Some(s) = s else { return String::new() };
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return d.format("%b %-d, %Y %H:%M").to_string();
    }
    if let Ok(d) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        // Some old forums only show the day; don't invent a time for those.
        if s.ends_with("T00:00:00") {
            return d.format("%b %-d, %Y").to_string();
        }
        return d.format("%b %-d, %Y %H:%M").to_string();
    }
    s.to_string()
}

#[derive(Clone)]
struct ForumRow {
    id: i64,
    title: String,
    path: String,
    parent_id: Option<i64>,
}

impl ForumRow {
    /// XenForo categories are containers, linked as `categories/<id>/`.
    fn route(&self) -> &'static str {
        if self.path.starts_with("/categories/") { "categories" } else { "forums" }
    }
}

#[derive(Serialize)]
struct PopularThread {
    title: String,
    href: String,
    board: String,
    size: String,
}

/// Boards of forum games, role-play games and spam, where threads grow huge by counting
/// or one-word posts.
fn is_game_board(title: &str) -> bool {
    let t = title.to_lowercase();
    ["forum game", "fun and games", "fun & games", "anarchy", "spam", "mafia", "word game", "post game"]
        .iter()
        .any(|k| t.contains(k))
}

/// Forum games in ordinary boards ("The last post wins!") and adult threads: kept in the
/// archive, but not put forward on the home page.
fn is_game_or_nsfw_thread(title: &str) -> bool {
    let t = title.to_lowercase();
    ["forum game", "last post", "count to", "word association", "take a word", "nsfw", "18+"]
        .iter()
        .any(|k| t.contains(k))
}

/// "PC", "Xbox 360", "PC/Mac – EU": says nothing without the board above it.
fn is_platform_name(title: &str) -> bool {
    let t = title.to_lowercase();
    let mut words = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).peekable();
    words.peek().is_some()
        && words.all(|w| {
            ["pc", "mac", "windows", "xbox", "playstation", "ps2", "ps3", "ps4", "ps5", "wii", "switch", "console", "360", "one", "2", "3", "4", "5", "na", "eu"]
                .contains(&w)
        })
}

/// "V - Skyrim / Skyrim Special Edition" -> "Skyrim", for in front of another board's name.
fn short_board_title(title: &str) -> &str {
    let t = title.split(" / ").next().unwrap_or(title).trim();
    match t.split_once(" - ") {
        Some((n, rest)) if !n.is_empty() && n.chars().all(|c| "IVX".contains(c)) => rest.trim(),
        _ => t,
    }
}

/// 12345 -> "12,345".
fn group_digits(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

#[derive(Serialize)]
struct ForumLink {
    title: String,
    href: String,
    threads: i64,
}

/// Escape text for HTML element content and quoted attributes. Unlike
/// minijinja's default this leaves `/` alone, which keeps URLs readable and
/// pages smaller (`/` needs no escaping in either context).
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The about text is written by the archive's owner, but still goes through a strict
/// sanitizer: headings, paragraphs, lists, emphasis and links only.
fn about_html(text: &str) -> String {
    let tags: HashSet<&str> =
        ["h2", "h3", "p", "ul", "ol", "li", "a", "strong", "em", "br", "blockquote"].into_iter().collect();
    ammonia::Builder::default()
        .tags(tags)
        .link_rel(Some("noopener"))
        .url_schemes(["http", "https", "mailto"].into_iter().collect())
        .clean(text)
        .to_string()
}

fn env() -> Result<Environment<'static>> {
    let mut env = Environment::new();
    env.set_formatter(|out, _state, value| {
        if value.is_safe() || value.is_undefined() || value.is_none() {
            if !value.is_undefined() && !value.is_none() {
                write!(out, "{value}")?;
            }
        } else {
            out.write_str(&escape_html(&value.to_string()))?;
        }
        Ok(())
    });
    env.add_filter("num", group_digits);
    env.add_template("base.html", include_str!("../templates/base.html"))?;
    env.add_template("macros.html", include_str!("../templates/macros.html"))?;
    env.add_template("index.html", include_str!("../templates/index.html"))?;
    env.add_template("forum.html", include_str!("../templates/forum.html"))?;
    env.add_template("thread.html", include_str!("../templates/thread.html"))?;
    env.add_template("member.html", include_str!("../templates/member.html"))?;
    env.add_template("search.html", include_str!("../templates/search.html"))?;
    env.add_template("about.html", include_str!("../templates/about.html"))?;
    env.add_template("settings.html", include_str!("../templates/settings.html"))?;
    env.add_template("collection.html", include_str!("../templates/collection.html"))?;
    env.add_template("collection_group.html", include_str!("../templates/collection_group.html"))?;
    Ok(env)
}

fn write_page(out: &Path, rel_dir: &str, html: &str) -> Result<()> {
    let dir = out.join(rel_dir.trim_matches('/'));
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("index.html"), html).with_context(|| format!("writing {}", dir.display()))
}

/// Everything needed to render a page, without the database: shared by all render threads.
struct Renderer<'a> {
    opts: &'a BuildOptions,
    env: Environment<'static>,
    links: LinkContext,
    forums: HashMap<i64, ForumRow>,
    thread_counts: HashMap<i64, i64>,
    /// Names to take out of quotes and mentions (removal requests).
    scrub: Vec<String>,
}

/// The build itself: reads the database (one thread) and hands batches to the renderer.
struct Builder<'a> {
    conn: &'a Connection,
    /// Removal requests in effect on `conn` for this build.
    _removals: Applied<'a>,
    r: Renderer<'a>,
    report: BuildReport,
    /// Indexable pages for the sitemap: absolute URL and last modification.
    sitemap: Vec<(String, Option<String>)>,
    /// Collection cards for the archive's front page.
    collection_cards: Vec<CollectionCard>,
}

#[derive(Serialize, Clone)]
struct CollectionCard {
    title: String,
    href: String,
    threads: usize,
    groups: Vec<String>,
}

impl<'a> std::ops::Deref for Builder<'a> {
    type Target = Renderer<'a>;
    fn deref(&self) -> &Renderer<'a> {
        &self.r
    }
}

/// A sitemap line: absolute address and last modification.
type SitemapEntry = (String, Option<String>);

/// One post as stored: id, page, author id, author, date, html, text.
type PostRow = (i64, u32, Option<i64>, String, Option<String>, String, String);

/// A thread as read from the database, ready to be rendered on any thread.
struct RawThread {
    id: i64,
    title: String,
    path: String,
    forum_id: Option<i64>,
    total_pages: u32,
    /// (post id, file name, path)
    attachments: Vec<(i64, String, String)>,
    posts: Vec<PostRow>,
}

/// What rendering one thread adds to the build report.
#[derive(Default)]
struct ThreadOut {
    pages: usize,
    missing: usize,
    thin: bool,
    sitemap: Vec<SitemapEntry>,
}

/// Posts read before a batch is rendered: enough to keep every core busy, small enough
/// that memory stays flat however big the forum is.
const BATCH_POSTS: usize = 20_000;
/// Threads (or members) per batch at most.
const BATCH_ITEMS: usize = 5_000;

impl<'a> Renderer<'a> {
    /// Absolute URL of an archive page, when `--public-url` is set.
    fn canonical(&self, rel_dir: &str) -> Option<String> {
        let rel = rel_dir.trim_matches('/');
        self.opts.public_url.as_ref().map(|u| {
            let slash = if rel.is_empty() { "" } else { "/" };
            format!("{}{}{rel}{slash}", u.trim_end_matches('/'), self.opts.base)
        })
    }

    fn site(&self) -> Site<'a> {
        Site {
            title: &self.opts.title,
            base: &self.opts.base,
            origin: &self.opts.origin,
            contact: &self.opts.contact,
            notice: &self.opts.notice,
            removal_url: self.opts.removal_url.as_deref(),
            privacy_url: self.opts.privacy_url.as_deref(),
            about_url: self.opts.about_url.as_deref(),
            home_url: self.opts.home_url.as_deref(),
            has_about_page: self.opts.about_page.is_some(),
            project_url: crate::PROJECT_URL,
            see_also_name: self.opts.see_also.as_ref().map(|s| s.0.as_str()),
            see_also_url: self.opts.see_also.as_ref().map(|s| s.1.as_str()),
            site_name: self.opts.site_name.as_deref(),
            og_image: self.opts.og_image.as_deref(),
            css_version: CSS_VERSION.as_str(),
            js_version: JS_VERSION.as_str(),
        }
    }

    fn forum_href(&self, f: &ForumRow, page: u32) -> String {
        local_href(&self.opts.base, f.route(), f.id, page)
    }

    /// Breadcrumbs for a forum, outermost first (including the forum itself).
    fn forum_chain(&self, id: i64) -> Vec<Crumb> {
        let mut chain = Vec::new();
        let mut cur = self.forums.get(&id);
        let mut guard = 0;
        while let Some(f) = cur {
            chain.push(Crumb { title: f.title.clone(), href: self.forum_href(f, 1) });
            cur = f.parent_id.and_then(|p| self.forums.get(&p));
            guard += 1;
            if guard > 32 {
                break; // defensive: bad data could form a cycle
            }
        }
        chain.reverse();
        chain
    }

    fn children(&self, parent: Option<i64>) -> Vec<&ForumRow> {
        let mut v: Vec<_> = self.forums.values().filter(|f| f.parent_id == parent).collect();
        v.sort_by_key(|f| f.id);
        v
    }

    fn subtree_thread_count(&self, id: i64) -> i64 {
        let own = self.thread_counts.get(&id).copied().unwrap_or(0);
        own + self.children(Some(id)).iter().map(|c| self.subtree_thread_count(c.id)).sum::<i64>()
    }

    fn forum_link(&self, f: &ForumRow) -> ForumLink {
        ForumLink { title: f.title.clone(), href: self.forum_href(f, 1), threads: self.subtree_thread_count(f.id) }
    }

    /// The boards directly under one that have threads, for lists. Empty ones are left out there,
    /// but keep their page: old links and breadcrumbs point to it.
    fn saved_children(&self, parent: i64) -> Vec<ForumLink> {
        self.children(Some(parent)).iter().map(|c| self.forum_link(c)).filter(|l| l.threads > 0).collect()
    }

    /// A board's name for where it stands alone: "PC" becomes "Skyrim › PC" if the forum has more
    /// boards called that. Above it stands the game or section (two levels up) if that tells
    /// them apart, otherwise the nearest board above that does.
    fn clear_board_title(&self, f: &ForumRow) -> String {
        let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
        let above = |f: &ForumRow| -> Vec<&ForumRow> {
            std::iter::successors(f.parent_id.and_then(|p| self.forums.get(&p)), |f| f.parent_id.and_then(|p| self.forums.get(&p)))
                .take(32)
                .collect()
        };
        let twins: Vec<&ForumRow> = self.forums.values().filter(|o| o.id != f.id && same(&o.title, &f.title) && self.subtree_thread_count(o.id) > 0).collect();
        if twins.is_empty() && !is_platform_name(&f.title) {
            return f.title.clone();
        }
        let chain = above(f);
        let twin_chains: Vec<Vec<i64>> = twins.iter().map(|t| above(t).iter().map(|a| a.id).collect()).collect();
        let order = [1, 0].into_iter().chain(2..chain.len());
        // For a platform the game is enough, even if the game has two boards for it.
        let platform = is_platform_name(&f.title);
        let best = order.filter_map(|i| Some((i, chain.get(i)?))).find(|(i, a)| {
            !same(&a.title, &f.title)
                && (platform && *i == 1 || !twin_chains.iter().any(|c| c.contains(&a.id)))
                && self.forums.values().filter(|o| same(&o.title, &a.title)).count() == 1
        });
        match best {
            Some((_, a)) => format!("{} › {}", short_board_title(&a.title), f.title),
            None => f.title.clone(),
        }
    }

    /// The link-preview title: the page's `<title>` (already escaped) without the site name,
    /// which previews show separately as og:site_name.
    fn og_title(&self, html: &str) -> String {
        let title = html
            .split_once("<title>")
            .and_then(|(_, rest)| rest.split_once("</title>"))
            .map(|(t, _)| t)
            .unwrap_or("");
        match &self.opts.site_name {
            Some(name) => title.strip_suffix(&format!(" · {}", escape_html(name))).unwrap_or(title).to_string(),
            None => title.to_string(),
        }
    }

    /// Render and write one page. Returns its sitemap entry if search engines may list it.
    fn write(&self, tpl: &str, rel_dir: &str, ctx: minijinja::Value, meta: PageMeta) -> Result<Option<SitemapEntry>> {
        let canonical = self.canonical(rel_dir);
        let page = context! {
            description => meta.description,
            noindex => meta.noindex,
            canonical => canonical.clone(),
            jsonld => meta.jsonld.map(Value::from_safe_string),
        };
        let mut html = self.env.get_template(tpl)?.render(context! { page => page, ..ctx })?;
        if html.contains("__OG_TITLE__") {
            html = html.replacen("__OG_TITLE__", &self.og_title(&html), 1);
        }
        write_page(&self.opts.out_dir, rel_dir, &html)?;
        Ok(canonical.filter(|_| !meta.noindex).map(|url| (url, meta.lastmod)))
    }
}

impl<'a> Builder<'a> {
    fn render(&mut self, tpl: &str, rel_dir: &str, ctx: minijinja::Value, meta: PageMeta) -> Result<()> {
        let entry = self.r.write(tpl, rel_dir, ctx, meta)?;
        self.report.pages += 1;
        self.sitemap.extend(entry);
        Ok(())
    }

    /// The "About this forum" page: the owner's text, then what this archive holds.
    fn build_about(&mut self) -> Result<()> {
        let Some(text) = &self.opts.about_page else { return Ok(()) };
        let body = about_html(text);
        let stats = Store::stats_of(self.conn)?;
        let (first, last): (Option<String>, Option<String>) = self.conn.query_row(
            "SELECT MIN(posted_at), MAX(posted_at) FROM posts
             WHERE posted_at GLOB '[12][0-9][0-9][0-9]-[01][0-9]-*'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let month = |d: Option<String>| {
            d.and_then(|d| chrono::NaiveDate::parse_from_str(d.get(..10)?, "%Y-%m-%d").ok())
                .map(|d| d.format("%B %Y").to_string())
        };
        let name = self.opts.title.trim_end_matches(" Archive").to_string();
        let description = format!(
            "About the {name}: its history, how it closed and what this archive of {} threads holds.",
            group_digits(stats.threads)
        );
        let ctx = context! {
            site => v(self.site()),
            crumbs => v(vec![Crumb { title: "About this forum".into(), href: format!("{}about/", self.opts.base) }]),
            body => Value::from_safe_string(body),
            stats => v(context! { threads => group_digits(stats.threads), posts => group_digits(stats.posts), users => group_digits(stats.users) }),
            // No Wayback copies at all: a backup somebody made of the whole forum.
            from_backup => self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM captures) AND NOT EXISTS (SELECT 1 FROM captures WHERE source = 'wayback')", [], |r| r.get::<_, bool>(0))?,
            first_post => month(first),
            last_post => month(last),
        };
        self.render("about.html", "about", ctx, PageMeta { description: Some(description), ..Default::default() })
    }

    fn build_index(&mut self) -> Result<()> {
        #[derive(Serialize)]
        struct Category {
            title: String,
            /// The board's own page, if it has threads besides the boards below it.
            href: Option<String>,
            forums: Vec<ForumLink>,
        }
        let mut categories = Vec::new();
        let mut loose = Vec::new();
        for root in self.children(None) {
            let kids = self.saved_children(root.id);
            if !kids.is_empty() {
                let own = self.thread_counts.get(&root.id).is_some_and(|n| *n > 0);
                categories.push(Category { title: root.title.clone(), href: own.then(|| self.forum_href(root, 1)), forums: kids });
            } else if self.subtree_thread_count(root.id) > 0 {
                loose.push(self.forum_link(root));
            }
        }
        if !loose.is_empty() {
            categories.push(Category { title: "Other boards".into(), href: None, forums: loose });
        }
        let stats = Store::stats_of(self.conn)?;
        let description = format!(
            "Read-only archive of the {}: {} threads and {} posts, searchable, with no account needed.",
            self.opts.title.trim_end_matches(" Archive"),
            group_digits(stats.threads),
            group_digits(stats.posts)
        );
        let ctx = context! {
            site => v(self.site()),
            crumbs => v(Vec::<Crumb>::new()),
            categories => v(categories),
            collections => v(self.collection_cards.clone()),
            stats => v(context! { threads => group_digits(stats.threads), posts => group_digits(stats.posts), users => group_digits(stats.users) }),
            popular => v(self.popular_threads(10)?),
        };
        self.render("index.html", "", ctx, PageMeta { description: Some(description), ..Default::default() })
    }

    /// "Popular threads" for the archive home page: the longest discussions (there are no
    /// view counts in old captures), at most two per board, leaving out forum-game and spam
    /// boards whose huge counting threads would otherwise fill the list.
    fn popular_threads(&self, n: usize) -> Result<Vec<PopularThread>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.forum_id, t.total_pages, COUNT(p.id), COUNT(DISTINCT p.page)
               FROM threads t JOIN posts p ON p.thread_id = t.id
              GROUP BY t.id
             HAVING MIN(p.page) = 1
              ORDER BY t.total_pages DESC, COUNT(p.id) DESC, t.id
              LIMIT 3000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, fix_text(r.get::<_, String>(1)?), r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?))
        })?;
        let mut per_board: HashMap<Option<i64>, usize> = HashMap::new();
        let mut out = Vec::new();
        for row in rows {
            let (id, title, forum_id, total_pages, posts, pages_kept) = row?;
            let total_pages = self.pages_of(id).map_or(total_pages, i64::from);
            if posts < 10 {
                break;
            }
            let chain: Vec<&ForumRow> = std::iter::successors(forum_id.and_then(|f| self.forums.get(&f)), |f| {
                f.parent_id.and_then(|p| self.forums.get(&p))
            })
            .collect();
            if chain.iter().any(|f| is_game_board(&f.title)) || is_game_or_nsfw_thread(&title) {
                continue;
            }
            let seen = per_board.entry(forum_id).or_default();
            if *seen >= 2 {
                continue;
            }
            *seen += 1;
            let size = if pages_kept >= total_pages {
                format!("{} replies", group_digits(posts - 1))
            } else {
                format!("{} pages", group_digits(total_pages))
            };
            out.push(PopularThread {
                title,
                href: local_href(&self.opts.base, "threads", id, 1),
                board: chain.first().map(|f| self.clear_board_title(f)).unwrap_or_default(),
                size,
            });
            if out.len() == n {
                break;
            }
        }
        // A short list says little; tiny archives simply show their boards.
        if out.len() < 3 {
            out.clear();
        }
        Ok(out)
    }

    fn build_forums(&mut self) -> Result<()> {
        #[derive(Serialize)]
        struct Row {
            title: String,
            href: String,
            author: String,
            posts: i64,
            last: String,
        }
        let mut ids: Vec<i64> = self.forums.keys().copied().collect();
        ids.sort_unstable();
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.path, COALESCE(t.author_name, ''), COUNT(p.id) AS n, MAX(p.posted_at) AS last
               FROM threads t LEFT JOIN posts p ON p.thread_id = t.id
              WHERE t.forum_id = ?1
              GROUP BY t.id
              ORDER BY last IS NULL, last DESC, t.id DESC",
        )?;
        for id in ids {
            let f = self.forums[&id].clone();
            let rows: Vec<Row> = stmt
                .query_map([id], |r| {
                    let tid: i64 = r.get(0)?;
                    let path: String = r.get(2)?;
                    let n: i64 = r.get(4)?;
                    let last: Option<String> = r.get(5)?;
                    // Threads only seen in listings have no archived posts: send readers to Wayback.
                    let href = if n > 0 {
                        local_href(&self.opts.base, "threads", tid, 1)
                    } else {
                        self.links.wayback(&self.links.original(&path), false)
                    };
                    Ok(Row { title: fix_text(r.get(1)?), href, author: hide_emails(&r.get::<_, String>(3)?), posts: n, last: display_date(last.as_deref()) })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let subforums = self.saved_children(id);
            let nothing_saved = rows.is_empty() && subforums.is_empty();
            let original = self.links.wayback(&self.links.original(&f.path), false);
            let per = self.opts.threads_per_page.max(1);
            let total = rows.len().div_ceil(per).max(1) as u32;
            let mut chunks: Vec<&[Row]> = rows.chunks(per).collect();
            if chunks.is_empty() {
                chunks.push(&[]);
            }
            let mut crumbs = self.forum_chain(id);
            crumbs.pop();
            for (i, chunk) in chunks.into_iter().enumerate() {
                let page = i as u32 + 1;
                let base = self.opts.base.clone();
                let route = f.route();
                let p = pager(page, total, |n| local_href(&base, route, id, n));
                let ctx = context! {
                    site => v(self.site()),
                    crumbs => v(crumbs.clone()),
                    forum => v(context! { title => f.title.clone(), original => original.clone() }),
                    subforums => v(if page == 1 { subforums.iter().collect::<Vec<_>>() } else { vec![] }),
                    threads => v(chunk),
                    pager => v(p),
                };
                let dir = self.forum_href(&f, page).trim_start_matches(&self.opts.base).to_string();
                let description = format!("Archived threads from the {} board of the {}.", f.title, self.opts.title);
                self.render("forum.html", &dir, ctx, PageMeta { description: Some(description), noindex: nothing_saved, ..Default::default() })?;
            }
        }
        Ok(())
    }

    /// How many pages a thread gets (see `emptied_pages` for why that can be fewer than it once had).
    fn pages_of(&self, thread: i64) -> Option<u32> {
        self.links.known.as_ref()?.threads.get(&thread).copied()
    }

    fn build_threads(&mut self) -> Result<()> {
        let threads: Vec<(i64, String, String, Option<i64>, u32)> = self
            .conn
            .prepare(
                "SELECT t.id, t.title, t.path, t.forum_id, t.total_pages FROM threads t
                  WHERE EXISTS (SELECT 1 FROM posts p WHERE p.thread_id = t.id) ORDER BY t.id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let conn = self.conn;
        let mut posts_stmt = conn.prepare(
            "SELECT id, page, author_id, author_name, posted_at, body_html, body_text FROM posts
              WHERE thread_id = ?1 ORDER BY page, position, id",
        )?;
        let mut att_stmt =
            conn.prepare("SELECT post_id, filename, path FROM attachments WHERE post_id IN (SELECT id FROM posts WHERE thread_id = ?1)")?;

        let mut batch: Vec<RawThread> = Vec::new();
        let mut waiting = 0;
        for (id, title, path, forum_id, total_pages) in threads {
            let total_pages = self.pages_of(id).unwrap_or(total_pages);
            let attachments = att_stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            let posts: Vec<PostRow> = posts_stmt
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
                .collect::<rusqlite::Result<_>>()?;
            waiting += posts.len();
            batch.push(RawThread { id, title: fix_text(title), path, forum_id, total_pages, attachments, posts });
            if waiting >= BATCH_POSTS || batch.len() >= BATCH_ITEMS {
                self.render_threads(std::mem::take(&mut batch))?;
                waiting = 0;
            }
        }
        self.render_threads(batch)
    }

    /// Render a batch of threads on all cores; results are added in thread order.
    fn render_threads(&mut self, batch: Vec<RawThread>) -> Result<()> {
        let r = &self.r;
        let done: Vec<ThreadOut> = batch.into_par_iter().map(|t| r.render_thread(t)).collect::<Result<_>>()?;
        for t in done {
            self.report.pages += t.pages;
            self.report.thread_pages += t.pages;
            self.report.missing_thread_pages += t.missing;
            self.report.thin_threads += t.thin as usize;
            self.sitemap.extend(t.sitemap);
        }
        Ok(())
    }
}

impl<'a> Renderer<'a> {
    fn render_thread(&self, thread: RawThread) -> Result<ThreadOut> {
        #[derive(Serialize)]
        struct AttachmentView {
            filename: String,
            href: String,
        }
        #[derive(Serialize)]
        struct PostView {
            id: i64,
            author: String,
            author_href: Option<String>,
            date: String,
            body: String,
            attachments: Vec<AttachmentView>,
        }

        let RawThread { id: tid, title, path, forum_id, total_pages, attachments, posts } = thread;
        let mut atts: HashMap<i64, Vec<AttachmentView>> = HashMap::new();
        for (pid, filename, apath) in attachments {
            let href = self.links.wayback(&self.links.original(&apath), false);
            atts.entry(pid).or_default().push(AttachmentView { filename, href });
        }
        let mut by_page: BTreeMap<u32, Vec<PostView>> = BTreeMap::new();
        // Plain text, author and date per post, for descriptions and structured data.
        let mut text_by_page: BTreeMap<u32, Vec<PostText>> = BTreeMap::new();
        let mut seen = Seen::default();
        for (pid, page, author_id, author, posted_at, body, text) in posts {
            let (body, text) = (fix_text(body), fix_text(text));
            // Email addresses people wrote in posts are hidden, and removed members' names
            // are taken out of quotes.
            let text = scrub_names(&hide_emails(&post_text(&body, text)), &self.scrub);
            let author = hide_emails(&author);
            let body = scrub_names(&hide_emails(&clean_post_html(&body, &self.links)), &self.scrub);
            let body = seen.mark(&body);
            seen.add(&text);
            text_by_page.entry(page).or_default().push(PostText {
                id: pid,
                author: author.clone(),
                author_dir: author_id.map(|u| local_href("", "members", u, 1)),
                date: posted_at.clone(),
                text,
            });
            by_page.entry(page).or_default().push(PostView {
                id: pid,
                author,
                author_href: author_id.map(|u| local_href(&self.opts.base, "members", u, 1)),
                date: display_date(posted_at.as_deref()),
                body,
                attachments: atts.remove(&pid).unwrap_or_default(),
            });
        }
        // "12 replies, 2014–2016": tells a searcher what kind of page this is before they click.
        let summary = {
            let posts: usize = text_by_page.values().map(Vec::len).sum();
            let years: Vec<&str> = text_by_page.values().flatten().filter_map(|p| p.date.as_deref()).filter(|d| d.len() >= 4).map(|d| &d[..4]).collect();
            let span = match (years.iter().min(), years.iter().max()) {
                (Some(a), Some(b)) if a != b => format!("{a}–{b}"),
                (Some(a), _) => a.to_string(),
                _ => String::new(),
            };
            // With pages missing the preserved posts undercount the replies: say how long
            // the thread was instead.
            let complete = text_by_page.len() as u32 >= total_pages.max(1);
            let replies = match (complete, posts.saturating_sub(1)) {
                (false, _) => format!("{} pages", group_digits(total_pages.max(1).into())),
                (true, 0) => String::new(),
                (true, 1) => "1 reply".to_string(),
                (true, n) => format!("{} replies", group_digits(n as i64)),
            };
            [replies, span].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ")
        };
        let max_page = by_page.keys().copied().max().unwrap_or(1);
        let saved: std::collections::BTreeSet<u32> = by_page.keys().copied().collect();
        let total = total_pages.max(max_page).max(1);
        let thin = thin_thread(total, text_by_page.values().flatten().map(|p| p.text.as_str()));
        let crumbs = forum_id.map(|f| self.forum_chain(f)).unwrap_or_default();
        let forum_title = crumbs.last().map(|c| c.title.clone()).unwrap_or_default();
        let original_thread = self.links.original(&path);

        let mut out = ThreadOut { thin, ..Default::default() };
        for page in 1..=total {
            let posts = by_page.remove(&page).unwrap_or_default();
            let missing = if posts.is_empty() {
                out.missing += 1;
                let orig = self.links.original_page(&original_thread, page);
                Some(self.links.wayback(&orig, false))
            } else {
                None
            };
            let base = self.opts.base.clone();
            // From a page that wasn't preserved: where the thread goes on (or else where it stopped).
            let saved_page = missing.as_ref().and_then(|_| {
                let later = saved.range(page..).next();
                let n = *later.or_else(|| saved.range(..page).next_back())?;
                Some(context! { page => n, href => local_href(&base, "threads", tid, n), later => later.is_some() })
            });
            let p = pager(page, total, |n| local_href(&base, "threads", tid, n));
            let ctx = context! {
                site => v(self.site()),
                crumbs => v(crumbs.clone()),
                thread => v(context! { title => title.clone(), forum => forum_title.clone(), original => original_thread.clone() }),
                images => posts.iter().any(|p| p.body.contains("<img ")),
                posts => v(posts),
                missing => v(missing),
                saved_page => v(saved_page),
                pager => v(p),
            };
            let dir = local_href("", "threads", tid, page);
            let texts = text_by_page.remove(&page).unwrap_or_default();
            let mut meta = self.thread_meta(&title, &original_thread, &dir, page, &texts, &summary);
            if thin {
                meta = PageMeta { noindex: true, ..Default::default() };
            }
            out.sitemap.extend(self.write("thread.html", &dir, ctx, meta)?);
            out.pages += 1;
        }
        Ok(out)
    }

    /// Description, sitemap date and structured data for one thread page.
    /// `texts` holds each post on the page; `summary` is e.g. "12 replies, 2014–2016".
    fn thread_meta(&self, title: &str, original: &str, dir: &str, page: u32, texts: &[PostText], summary: &str) -> PageMeta {
        let Some(first) = texts.first() else {
            // "Not preserved" pages have nothing to offer a search engine.
            return PageMeta { noindex: true, ..Default::default() };
        };
        let description = {
            let lead = if summary.is_empty() { String::new() } else { format!("{summary} · ") };
            let s = snippet(&description_text(&first.text), 155usize.saturating_sub(lead.chars().count()).max(60));
            if s.chars().count() < 40 { format!("{lead}{title}: archived thread from the {}.", self.opts.title) } else { format!("{lead}{s}") }
        };
        let lastmod = texts.iter().filter_map(|p| p.date.clone()).max();
        // Google reads forum threads from schema.org DiscussionForumPosting markup. It asks for a
        // url per author (their member page) and per comment, and dates with a timezone.
        let jsonld = match (page, self.canonical(dir)) {
            (1, Some(url)) => {
                let person = |p: &PostText| {
                    let mut o = json!({ "@type": "Person", "name": p.author });
                    if let Some(u) = p.author_dir.as_deref().and_then(|d| self.canonical(d)) {
                        o["url"] = json!(u);
                    }
                    o
                };
                let dated = |mut o: serde_json::Value, p: &PostText| {
                    if let Some(d) = p.date.as_deref().and_then(schema_date) {
                        o["datePublished"] = json!(d);
                    }
                    o
                };
                let comments: Vec<_> = texts
                    .iter()
                    .skip(1)
                    .take(30)
                    .map(|p| {
                        let c = json!({ "@type": "Comment", "url": format!("{url}#post-{}", p.id), "author": person(p), "text": snippet(&p.text, 500) });
                        dated(c, p)
                    })
                    .collect();
                let post = json!({
                    "@context": "https://schema.org",
                    "@type": "DiscussionForumPosting",
                    "headline": title,
                    "url": url,
                    "author": person(first),
                    "text": snippet(&first.text, 1500),
                    "isBasedOn": original,
                    "comment": comments,
                });
                Some(json_for_script(&dated(post, first)))
            }
            _ => None,
        };
        PageMeta { description: Some(description), noindex: false, lastmod, jsonld }
    }

}

impl<'a> Builder<'a> {
    /// Curated A–Z lists: `<slug>/` lists the boards, `<slug>/<board id>/` their threads.
    fn build_collections(&mut self) -> Result<()> {
        #[derive(Serialize)]
        struct Row {
            title: String,
            href: String,
            archived: bool,
            author: String,
            started: String,
            replies: i64,
        }
        #[derive(Serialize)]
        struct GroupLink {
            title: String,
            href: String,
            threads: usize,
        }
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.title, t.path, COALESCE(t.author_name, ''), COUNT(p.id), MIN(p.posted_at)
               FROM threads t LEFT JOIN posts p ON p.thread_id = t.id
              WHERE t.forum_id = ?1
              GROUP BY t.id",
        )?;
        let collections = self.opts.collections.clone();
        for c in &collections {
            let home = format!("{}{}/", self.opts.base, c.slug);
            let crumbs = vec![Crumb { title: c.title.clone(), href: home.clone() }];
            let mut groups = Vec::new();
            for (fid, label) in &c.groups {
                let Some(forum) = self.forums.get(fid).cloned() else {
                    eprintln!("note: collection '{}': board {fid} is not in the archive, skipped", c.slug);
                    continue;
                };
                let name = label.clone().unwrap_or_else(|| forum.title.clone());
                let mut rows: Vec<(String, Row)> = stmt
                    .query_map([fid], |r| {
                        let tid: i64 = r.get(0)?;
                        let title: String = fix_text(r.get(1)?);
                        let path: String = r.get(2)?;
                        let n: i64 = r.get(4)?;
                        let started: Option<String> = r.get(5)?;
                        Ok((tid, title, path, r.get::<_, String>(3)?, n, started))
                    })?
                    .map(|r| {
                        r.map(|(tid, title, path, author, n, started)| {
                            let href = if n > 0 {
                                local_href(&self.opts.base, "threads", tid, 1)
                            } else {
                                self.links.wayback(&self.links.original(&path), false)
                            };
                            let day = display_date(started.as_deref()).rsplit_once(' ').map(|(d, _)| d.to_string());
                            (
                                title_sort_key(&title),
                                Row {
                                    title,
                                    href,
                                    archived: n > 0,
                                    author: hide_emails(&author),
                                    started: day.unwrap_or_default(),
                                    replies: (n - 1).max(0),
                                },
                            )
                        })
                    })
                    .collect::<rusqlite::Result<_>>()?;
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                let rows: Vec<Row> = rows.into_iter().map(|(_, r)| r).collect();
                let dir = format!("{}/{fid}", c.slug);
                let href = format!("{}{dir}/", self.opts.base);
                let count = rows.len();
                let ctx = context! {
                    site => v(self.site()),
                    crumbs => v(&crumbs),
                    collection => v(context! { title => c.title.clone(), href => home.clone() }),
                    group => v(context! { title => name.clone(), board => self.forum_href(&forum, 1) }),
                    threads => v(rows),
                };
                let description = format!("A–Z list of all {} {name} threads in the {}.", group_digits(count as i64), self.opts.title);
                self.render("collection_group.html", &dir, ctx, PageMeta { description: Some(description), ..Default::default() })?;
                groups.push(GroupLink { title: name, href, threads: count });
            }
            let total: usize = groups.iter().map(|g| g.threads).sum();
            self.collection_cards.push(CollectionCard {
                title: c.title.clone(),
                href: home.clone(),
                threads: total,
                groups: groups.iter().map(|g| g.title.clone()).collect(),
            });
            let ctx = context! {
                site => v(self.site()),
                crumbs => v(Vec::<Crumb>::new()),
                collection => v(context! { title => c.title.clone(), threads => total }),
                groups => v(groups),
            };
            let description = format!("{}: {} threads from the {}, listed A–Z.", c.title, group_digits(total as i64), self.opts.title);
            self.render("collection.html", &c.slug, ctx, PageMeta { description: Some(description), ..Default::default() })?;
        }
        Ok(())
    }

    fn build_members(&mut self) -> Result<()> {
        #[derive(Serialize)]
        struct Row {
            title: String,
            href: String,
            posts: i64,
        }
        let users: Vec<(i64, String)> = self
            .conn
            .prepare("SELECT id, name FROM users ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let conn = self.conn;
        let mut stmt = conn.prepare(
            // `main.posts` keeps the author index usable when removal views are active.
            "SELECT t.id, t.title, COUNT(*) FROM posts p JOIN threads t ON t.id = p.thread_id
              WHERE p.id IN (SELECT id FROM main.posts WHERE author_id = ?1) AND p.author_id = ?1
              GROUP BY t.id ORDER BY MAX(p.posted_at) DESC",
        )?;
        type Member = (i64, String, Vec<Row>);
        fn render_members(b: &mut Builder, batch: Vec<Member>) -> Result<()> {
            let (r, n) = (&b.r, batch.len());
            batch.into_par_iter().try_for_each(|(uid, name, threads)| {
                let total: i64 = threads.iter().map(|t| t.posts).sum();
                let ctx = context! {
                    site => v(r.site()),
                    crumbs => v(Vec::<Crumb>::new()),
                    member => v(context! { name => hide_emails(&name), posts => total }),
                    threads => v(threads),
                };
                // Member pages stay out of search engines: they are about people, not topics.
                let meta = PageMeta { noindex: true, ..Default::default() };
                r.write("member.html", &local_href("", "members", uid, 1), ctx, meta).map(drop)
            })?;
            b.report.pages += n;
            Ok(())
        }
        let mut batch: Vec<Member> = Vec::new();
        let mut waiting = 0;
        for (uid, name) in users {
            let threads: Vec<Row> = stmt
                .query_map(params![uid], |r| {
                    Ok(Row { href: local_href(&self.opts.base, "threads", r.get(0)?, 1), title: fix_text(r.get(1)?), posts: r.get(2)? })
                })?
                .collect::<rusqlite::Result<_>>()?;
            waiting += threads.len();
            batch.push((uid, name, threads));
            if waiting >= BATCH_POSTS || batch.len() >= BATCH_ITEMS {
                render_members(self, std::mem::take(&mut batch))?;
                waiting = 0;
            }
        }
        render_members(self, batch)
    }
}

/// Build the whole site from the archive database.
/// Thread pages that were read but hold no posts now. A forum that later put more posts on a
/// page moved the last ones forward: a newer copy of page 1 then has everything, and the old
/// last page isn't "not preserved", it no longer exists.
fn emptied_pages(conn: &Connection) -> Result<HashSet<(i64, u32)>> {
    let mut out = HashSet::new();
    if conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'wayback_queue'", [], |r| r.get::<_, i64>(0))? == 0 {
        return Ok(out);
    }
    let mut stmt = conn.prepare("SELECT key FROM wayback_queue WHERE status = 'ok' AND key LIKE '/threads/%/page-%'")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let key = r.get_ref(0)?.as_str()?;
        if let Some((id, page)) = key["/threads/".len()..].split_once("/page-") {
            if let (Ok(id), Ok(page)) = (id.parse(), page.parse()) {
                out.insert((id, page));
            }
        }
    }
    Ok(out)
}

pub fn build(store: &Store, opts: &BuildOptions) -> Result<BuildReport> {
    anyhow::ensure!(opts.base.starts_with('/') && opts.base.ends_with('/'), "--base must start and end with '/'");
    let conn = store.conn();
    fs::create_dir_all(&opts.out_dir)?;
    // From here on every query sees the archive with removal requests applied.
    let removals = opts.removals.apply(conn)?;

    let forums: HashMap<i64, ForumRow> = conn
        .prepare("SELECT id, title, path, parent_id FROM forums")?
        .query_map([], |r| Ok(ForumRow { id: r.get(0)?, title: fix_text(r.get(1)?), path: r.get(2)?, parent_id: r.get(3)? }))?
        .map(|r| r.map(|f| (f.id, f)))
        .collect::<rusqlite::Result<_>>()?;
    let thread_counts: HashMap<i64, i64> = conn
        .prepare("SELECT forum_id, COUNT(*) FROM threads WHERE forum_id IS NOT NULL GROUP BY forum_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    // Everything we will build a page for, so links inside posts can tell
    // archived pages from ones that only the Wayback Machine might have.
    let mut known = KnownPages::default();
    let emptied = emptied_pages(conn)?;
    for row in conn
        .prepare("SELECT t.id, t.total_pages, MAX(p.page) FROM threads t JOIN posts p ON p.thread_id = t.id GROUP BY t.id")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?)))?
    {
        let (id, mut pages, with_posts) = row?;
        while pages > with_posts && emptied.contains(&(id, pages)) {
            pages -= 1;
        }
        known.threads.insert(id, pages.max(with_posts).max(1));
    }
    known.forums = forums.values().map(|f| (f.id, f.route())).collect();
    for row in conn.prepare("SELECT id FROM users")?.query_map([], |r| r.get::<_, i64>(0))? {
        known.members.insert(row?);
    }
    for row in conn.prepare("SELECT id, thread_id, page FROM posts")?.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, u32>(2)?))
    })? {
        let (id, thread, page) = row?;
        known.posts.insert(id, (thread, page));
    }
    // Posts per page: the fullest first page of any multi-page thread.
    known.per_page = conn
        .query_row(
            "SELECT COALESCE(MAX(n), 0) FROM (SELECT COUNT(*) AS n FROM posts p JOIN threads t ON t.id = p.thread_id
               WHERE p.page = 1 AND t.total_pages > 1 GROUP BY p.thread_id)",
            [],
            |r| r.get::<_, u32>(0),
        )
        .unwrap_or(0);

    // phpBB, SMF and vBulletin boards often live in a folder (`/forum/viewtopic.php`): take it from the threads.
    let board_dir: String = conn
        .query_row(
            "SELECT CASE WHEN instr(path, 'viewtopic.php') > 0 THEN substr(path, 1, instr(path, 'viewtopic.php') - 1)
                         WHEN instr(path, 'showthread.php') > 0 THEN substr(path, 1, instr(path, 'showthread.php') - 1)
                         ELSE substr(path, 1, instr(path, 'index.php?topic=') - 1) END AS d FROM threads
              WHERE path LIKE '%viewtopic.php%' OR path LIKE '%index.php?topic=%' OR path LIKE '%showthread.php%'
              GROUP BY d ORDER BY COUNT(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "/".to_string());

    let mut b = Builder {
        conn,
        r: Renderer {
            opts,
            env: env()?,
            links: LinkContext {
                origin: opts.origin.trim_end_matches('/').to_string(),
                base: opts.base.clone(),
                known: Some(std::sync::Arc::new(known)),
                board_dir,
                also_hosts: opts.also_hosts.clone(),
            },
            forums,
            thread_counts,
            scrub: removals.names().to_vec(),
        },
        _removals: removals,
        report: BuildReport::default(),
        sitemap: Vec::new(),
        collection_cards: Vec::new(),
    };

    b.build_collections()?;
    b.build_index()?;
    b.build_about()?;
    b.build_forums()?;
    b.build_threads()?;
    b.build_members()?;
    let mut search_hash = String::new();
    if !opts.skip_search {
        let files = thread_page_files(&opts.out_dir)?;
        (b.report.search_pages_indexed, search_hash) = build_search_index(&opts.out_dir, &files, opts.search_chunk)?;
    }
    let ctx = context! { site => v(b.site()), crumbs => v(Vec::<Crumb>::new()), search_hash => v(search_hash) };
    b.render("search.html", "search", ctx, PageMeta { noindex: true, ..Default::default() })?;
    let ctx = context! { site => v(b.site()), crumbs => v(Vec::<Crumb>::new()) };
    b.render("settings.html", "settings", ctx, PageMeta { noindex: true, ..Default::default() })?;

    let assets = opts.out_dir.join("assets");
    fs::create_dir_all(&assets)?;
    fs::write(assets.join("style.css"), STYLE_CSS)?;
    fs::write(assets.join("page.js"), PAGE_JS)?;
    fs::write(assets.join("favicon.svg"), include_str!("../templates/favicon.svg"))?;

    if let Some(public) = &opts.public_url {
        b.report.sitemap_urls = write_sitemaps(&opts.out_dir, public, &opts.base, &b.sitemap)?;
    }
    Ok(b.report)
}

/// Most URLs allowed per sitemap file is 50,000; stay well under.
const SITEMAP_CHUNK: usize = 40_000;

/// Write `sitemap-N.xml` files and a `sitemap.xml` index pointing at them.
fn write_sitemaps(out: &Path, public: &str, base: &str, entries: &[(String, Option<String>)]) -> Result<usize> {
    let xml = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let root = format!("{}{base}", public.trim_end_matches('/'));
    let mut index = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    for (i, chunk) in entries.chunks(SITEMAP_CHUNK).enumerate() {
        let name = format!("sitemap-{}.xml", i + 1);
        let mut body = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
        for (url, lastmod) in chunk {
            body.push_str("<url><loc>");
            body.push_str(&xml(url));
            body.push_str("</loc>");
            // Dates are stored as RFC 3339; the sitemap only needs the day.
            if let Some(day) = lastmod.as_deref().filter(|d| d.len() >= 10).map(|d| &d[..10]) {
                body.push_str(&format!("<lastmod>{day}</lastmod>"));
            }
            body.push_str("</url>\n");
        }
        body.push_str("</urlset>\n");
        fs::write(out.join(&name), body)?;
        index.push_str(&format!("<sitemap><loc>{}</loc></sitemap>\n", xml(&format!("{root}{name}"))));
    }
    index.push_str("</sitemapindex>\n");
    fs::write(out.join("sitemap.xml"), index)?;
    Ok(entries.len())
}

/// Every generated thread page (`threads/**/index.html`), in a stable order.
fn thread_page_files(out: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let p = entry?.path();
            if p.is_dir() {
                walk(&p, found)?;
            } else if p.file_name().is_some_and(|n| n == "index.html") {
                found.push(p);
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(&out.join("threads"), &mut found)?;
    found.sort();
    Ok(found)
}

/// Temporary folder (inside the site being built) with one search index part's pages.
const STAGING: &str = ".search-part";
/// Temporary folder with the finished index parts, until they are merged.
const PARTS: &str = ".search-parts";

/// Fill `dir` with `pages` under their own relative paths: hard links, or copies where the
/// file system has none.
fn stage(out: &Path, pages: &[PathBuf], dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?; // left by a build that was stopped
    }
    pages.par_iter().try_for_each(|page| {
        let to = dir.join(page.strip_prefix(out)?);
        fs::create_dir_all(to.parent().unwrap_or(dir))?;
        if fs::hard_link(page, &to).is_err() {
            fs::copy(page, &to)?;
        }
        Ok(())
    })
}

/// Index thread pages with Pagefind, `chunk` pages at a time so memory is released in
/// between, then merge the parts into one index in `pagefind/`. Returns the number of pages
/// added and the name of the finished page list.
fn build_search_index(out: &Path, files: &[PathBuf], chunk: usize) -> Result<(usize, String)> {
    use pagefind::api::PagefindIndex;
    use pagefind::options::PagefindServiceConfig;

    // Left by an earlier build (before Dec 2026 the site itself had parts: `pagefind-N/`).
    for entry in fs::read_dir(out)? {
        let p = entry?.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() && (name == "pagefind" || name.starts_with("pagefind-") || name == PARTS) {
            fs::remove_dir_all(&p)?;
        }
    }

    // Only pages with saved posts are marked for the index. Pagefind would skip the others too,
    // except in a part without a single marked page: there it takes every page, menus and all.
    let marked: Vec<Option<&PathBuf>> = files
        .par_iter()
        .map(|f| Ok(fs::read_to_string(f)?.contains("data-pagefind-body").then_some(f)))
        .collect::<Result<_>>()?;
    let marked: Vec<PathBuf> = marked.into_iter().flatten().cloned().collect();

    let rt = tokio::runtime::Runtime::new()?;
    let mut parts = Vec::new();
    // At least one part, for Pagefind's scripts: an archive without posts still has a search page.
    let chunks: Vec<&[PathBuf]> = if marked.is_empty() { vec![&[]] } else { marked.chunks(chunk.max(1)).collect() };
    for pages in chunks {
        let part = out.join(PARTS).join(parts.len().to_string());
        rt.block_on(async {
            let config = PagefindServiceConfig::builder().force_language("en".to_string()).build();
            let mut index = PagefindIndex::new(Some(config))?;
            // Pagefind reads a folder on all cores; pages added one by one are compared with
            // every page before them. So each part gets a temporary folder of links to its pages.
            let staging = out.join(STAGING);
            stage(out, pages, &staging)?;
            fs::create_dir_all(&staging)?;
            index.add_directory(staging.to_string_lossy().to_string(), None).await?;
            fs::remove_dir_all(&staging)?;
            index.write_files(Some(part.to_string_lossy().to_string())).await?;
            anyhow::Ok(())
        })?;
        parts.push(part);
    }
    let dir = out.join("pagefind");
    let hash = merge_parts(&parts, &dir)?;
    fs::remove_dir_all(out.join(PARTS))?;

    patch(&dir.join("pagefind.js"), "searches are slower and nonsense searches show results", |js| lighten_searches(&patch_loader(js)?))?;
    patch(&dir.join("pagefind-worker.js"), "searches are slower", patch_loader)?;
    Ok((marked.len(), hash))
}

/// Change one of Pagefind's scripts; if Pagefind's code changed, leave it and say what is lost.
fn patch(file: &Path, lost: &str, change: impl Fn(&str) -> Option<String>) -> Result<()> {
    match change(&fs::read_to_string(file)?) {
        Some(fixed) => fs::write(file, fixed)?,
        None => eprintln!("warning: {} not patched (Pagefind changed?): {lost}", file.display()),
    }
    Ok(())
}

/// Three changes to `search`/`debouncedSearch`/`preload` in pagefind.js:
/// * Only real matches: when no indexed word starts with a search term, Pagefind 1.6 searches
///   for the longest indexed word the term *starts with* instead ("yanfly" -> "ya", "zzzqqq" ->
///   "zzz"), so nonsense finds unrelated pages. If, in the best result, a term (3+ letters) only
///   matched a word much shorter than itself (under 60% of it), it counts as "no results"
///   ("working" may match "work": 4+ letters and at most three fewer is fine).
/// * That check needs the best result's text; the other four the page shows first are fetched
///   along with it instead of after it.
/// * "how to reset the iphone": the most common words have by far the largest lists and hardly
///   change the order of the results, so they are left out next to two or more other words.
///   Exact searches ("in quotes") keep every word.
///
/// Returns None if the code isn't found.
fn lighten_searches(js: &str) -> Option<String> {
    const OLD_S: &str = r#"var search=async(term,options2)=>{init_pagefind();return await pagefind.search(term,options2);};"#;
    const OLD_D: &str = r#"var debouncedSearch=async(term,options2,debounceTimeoutMs=300)=>{init_pagefind();return await pagefind.debouncedSearch(term,options2,debounceTimeoutMs);};"#;
    const OLD_P: &str = r#"var preload=async(term,options2)=>{init_pagefind();return await pagefind.preload(term,options2);};"#;
    const HELPER: &str = r#"var __faNorm=(w)=>String(w||'').toLowerCase().replace(/[^\p{L}\p{N}]/gu,'');var __faOnlyReal=async(term,r)=>{if(!r||!r.results||!r.results.length)return r;r.results.slice(1,5).forEach(x=>x.data().catch(()=>{}));const terms=String(term||'').split(/\s+/).map(__faNorm).filter(t=>t.length>=3);if(!terms.length)return r;let d;try{d=await r.results[0].data();}catch(e){return r;}const words=String(d.content||'').split(/\s+/);const hit=(d.locations||[]).map(i=>__faNorm(words[i]));const real=(t)=>{const p=t.slice(0,Math.max(3,Math.ceil(t.length*0.6)));return hit.some(w=>w.startsWith(p)||(t.startsWith(w)&&(w.length>=p.length||(w.length>3&&t.length-w.length<4))));};if(terms.every(real))return r;return{...r,results:[],unfilteredResultCount:0};};var __faLight=(term)=>{if(typeof term!=='string'||term.includes('"'))return term;const keep=term.split(/\s+/).filter(w=>w&&!__faCommon.has(w.toLowerCase()));return keep.length>1?keep.join(' '):term;};"#;
    const NEW_S: &str = r#"var search=async(term,options2)=>{init_pagefind();term=__faLight(term);return await __faOnlyReal(term,await pagefind.search(term,options2));};"#;
    const NEW_D: &str = r#"var debouncedSearch=async(term,options2,debounceTimeoutMs=300)=>{init_pagefind();term=__faLight(term);return await __faOnlyReal(term,await pagefind.debouncedSearch(term,options2,debounceTimeoutMs));};"#;
    const NEW_P: &str = r#"var preload=async(term,options2)=>{init_pagefind();return await pagefind.preload(__faLight(term),options2);};"#;
    // The same for `createInstance`, which the search across all archives uses.
    const OLD_I: &str = r#"search:(term,options2={})=>wrapper.search(term,options2),"#;
    const NEW_I: &str = r#"search:async(term,options2={})=>{term=__faLight(term);return await __faOnlyReal(term,await wrapper.search(term,options2));},"#;
    let common = format!("var __faCommon=new Set({});", serde_json::to_string(COMMON_WORDS.as_slice()).ok()?);
    [OLD_S, OLD_D, OLD_P, OLD_I].iter().all(|s| js.matches(s).count() == 1).then(|| {
        js.replacen(OLD_S, &format!("{common}{HELPER}{NEW_S}"), 1).replacen(OLD_D, NEW_D, 1).replacen(OLD_P, NEW_P, 1).replacen(OLD_I, NEW_I, 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thin_threads_are_short_one_page_threads() {
        let words = |n: usize| vec!["word"; n].join(" ");
        let (w30, w60, w100) = (words(30), words(60), words(100));
        // A lone short post (a news teaser) is thin; a lone long one is not.
        assert!(thin_thread(1, [w60.as_str()].into_iter()));
        assert!(!thin_thread(1, [w100.as_str()].into_iter()));
        // Replies count: two posts are fine unless both are tiny.
        assert!(!thin_thread(1, [w30.as_str(), w30.as_str()].into_iter()));
        assert!(thin_thread(1, ["thanks", "bump"].into_iter()));
        // Longer threads and threads with nothing preserved are never "thin".
        assert!(!thin_thread(2, [w30.as_str()].into_iter()));
        assert!(!thin_thread(1, std::iter::empty()));
    }

    #[test]
    fn search_index_is_one_folder_with_patched_scripts() {
        let dir = std::env::temp_dir().join(format!("fa-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut files = Vec::new();
        for t in 1..=3 {
            let d = dir.join(format!("threads/{t}"));
            fs::create_dir_all(&d).unwrap();
            let f = d.join("index.html");
            fs::write(&f, format!("<html lang=en><body><article data-pagefind-body><h1>Thread {t}</h1><p>battle system</p></article></body></html>")).unwrap();
            files.push(f);
        }
        let (pages, hash) = build_search_index(&dir, &files, 1).unwrap();
        assert_eq!(pages, 3);
        for ext in ["fa_meta", "pf_meta"] {
            assert!(dir.join(format!("pagefind/pagefind.{hash}.{ext}")).is_file());
        }
        let read = |f: &str| fs::read_to_string(dir.join("pagefind").join(f)).unwrap();
        assert!(read("pagefind-entry.json").contains(&hash));
        let js = read("pagefind.js");
        for part in ["__faOnlyReal(term,await pagefind.search(", "pagefind.preload(__faLight(term)", "this.__faMeta(", "this.__faFilter(JSON.parse(result)", ".fa_meta", "this.__faWasm(language)", "await wrapper.search(term,options2));}"] {
            assert!(js.contains(part), "a pagefind.js patch no longer applies: {part}");
        }
        assert!(read("pagefind-worker.js").contains("this.__faMeta("), "the pagefind-worker.js patch no longer applies");
        for gone in ["pagefind-1", STAGING, PARTS] {
            assert!(!dir.join(gone).exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn board_names_for_labels() {
        for t in ["PC", "Xbox 360", "PC/Mac – EU", "PlayStation 4"] {
            assert!(is_platform_name(t), "{t}");
        }
        for t in ["Windows XP Professional", "PC & Technical Issues", "General", "", "–"] {
            assert!(!is_platform_name(t), "{t}");
        }
        assert_eq!(short_board_title("V - Skyrim / Skyrim Special Edition"), "Skyrim");
        assert_eq!(short_board_title("Tekken 7 / Tekken 7:FR"), "Tekken 7");
        assert_eq!(short_board_title("The Evil Within - Hardware & Software Issues"), "The Evil Within - Hardware & Software Issues");
    }

    #[test]
    fn pager_has_prev_and_next() {
        let p = pager(1, 3, |n| format!("/t/{n}/"));
        assert_eq!((p.prev.as_str(), p.next.as_str()), ("", "/t/2/"));
        let p = pager(3, 3, |n| format!("/t/{n}/"));
        assert_eq!((p.prev.as_str(), p.next.as_str()), ("/t/2/", ""));
    }

    #[test]
    fn schema_dates_never_guess_a_timezone() {
        assert_eq!(schema_date("2017-08-23T17:46:49+00:00").as_deref(), Some("2017-08-23T17:46:49+00:00"));
        assert_eq!(schema_date("2017-08-23T17:46:49Z").as_deref(), Some("2017-08-23T17:46:49Z"));
        assert_eq!(schema_date("2017-08-23T17:46:49.123-05:00").as_deref(), Some("2017-08-23T17:46:49.123-05:00"));
        assert_eq!(schema_date("2016-09-28T05:04:00").as_deref(), Some("2016-09-28"));
        assert_eq!(schema_date("2016-09-28T05:04:00.500").as_deref(), Some("2016-09-28"));
        assert_eq!(schema_date("2016-09-28").as_deref(), Some("2016-09-28"));
        assert_eq!(schema_date("yesterday"), None);
    }

    #[test]
    fn descriptions_skip_code_banners() {
        let t = "Code: //===================== //DisplacementMaps.js //===================== var Imported = Imported || {};";
        assert_eq!(description_text(t), "//DisplacementMaps.js var Imported = Imported || {};");
        assert_eq!(snippet("one two three four", 9), "one two…");
        assert_eq!(title_sort_key("[MZ] (WIP) Battle Core"), "battle core");
        assert_eq!(title_sort_key("(removed)"), "removed)");
        assert_eq!(title_sort_key("[MoreLoadingScreen]"), "moreloadingscreen]");
    }

    #[test]
    fn titles_are_escaped_but_slashes_kept() {
        let env = env().unwrap();
        let out = env
            .render_str("{{ t }}|<a href=\"{{ h }}\">", context! { t => "<script>x</script>", h => "/a/b?q=\"1\"" })
            .unwrap();
        assert_eq!(out, "&lt;script&gt;x&lt;/script&gt;|<a href=\"/a/b?q=&quot;1&quot;\">");
    }
}

#[cfg(test)]
mod post_text_tests {
    use super::post_text;

    #[test]
    fn rereads_text_when_post_holds_a_script() {
        let html = r#"<p>Hello <b>world</b></p><script type="application/json">{"lightbox_close":"Close"}</script>"#;
        assert_eq!(post_text(html, "Hello world {\"lightbox_close\":\"Close\"}".into()), "Hello world");
        assert_eq!(post_text("<p>Plain</p>", "kept as is".into()), "kept as is");
    }
}
