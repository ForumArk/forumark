//! Parser for Vanilla Forums pages (Vanilla 2 and the hosted "Vanilla Cloud" theme):
//!
//! * discussions: `/discussion/12/title[/p2]`, opening post in `div#Discussion_12`,
//!   replies in `li#Comment_N`, text in `div.Message.userContent`
//! * categories (boards): `/categories/name[/p2]`, rows `li#Discussion_N.ItemDiscussion`
//!
//! Sites with several communities keep them in a folder
//! (`forums.bhvr.com/dead-by-daylight/…`); stored paths keep that folder. Discussion
//! numbers can repeat between communities, so archive one community per database.

use anyhow::Result;
use scraper::{ElementRef, Html, Selector};

use crate::model::{Forum, ForumPage, Page, Post, ThreadPage, ThreadSummary, User};
use crate::parse::xenforo::visible_text;
use crate::urls::{VANILLA_FIRST_POST, VanillaLink, strip_wayback, vanilla_base_path, vanilla_link};

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

fn first<'a>(root: ElementRef<'a>, s: &str) -> Option<ElementRef<'a>> {
    root.select(&sel(s)).next()
}

fn id_attr(el: ElementRef, prefix: &str) -> Option<i64> {
    el.value().attr("id")?.strip_prefix(prefix)?.parse().ok()
}

/// Does this document look like a Vanilla page? Markup markers only.
pub fn detect(doc: &Html) -> bool {
    let body_vanilla = first(doc.root_element(), "body")
        .and_then(|b| b.value().attr("class"))
        .is_some_and(|c| c.split_whitespace().any(|c| c == "Vanilla"));
    body_vanilla
        || first(doc.root_element(), "div.MessageList div.Item-Body, li.ItemDiscussion div.ItemContent").is_some()
}

/// Parse one Vanilla page. Returns `Ok(None)` for pages we don't archive.
pub fn parse(html: &str, url: &str) -> Result<Option<Page>> {
    let url = strip_wayback(url);
    let Some(link) = vanilla_link(url) else { return Ok(None) };
    let doc = Html::parse_document(html);
    let root = doc.root_element();
    Ok(match link {
        VanillaLink::Discussion { .. } | VanillaLink::Comment { .. } => parse_discussion(root, url, link).map(Page::Thread),
        VanillaLink::Category { id, .. } => parse_category(root, url, id).map(Page::Forum),
    })
}

// ---------------------------------------------------------------- discussions

fn parse_discussion(root: ElementRef, url: &str, link: VanillaLink) -> Option<ThreadPage> {
    let canonical = first(root, "link[rel=canonical]").and_then(|l| l.value().attr("href"));
    // The discussion: the opening post's box names it; else the address or canonical link.
    let thread_id = first(root, "div.ItemDiscussion[id^=Discussion_], div[id^=Discussion_]")
        .and_then(|d| id_attr(d, "Discussion_"))
        .or(match link {
            VanillaLink::Discussion { id, .. } => Some(id),
            _ => None,
        })
        .or_else(|| match vanilla_link(canonical?)? {
            VanillaLink::Discussion { id, .. } => Some(id),
            _ => None,
        })?;
    // Prefer the canonical address (it has the title slug); fall back to the page's own.
    let path = canonical
        .filter(|c| matches!(vanilla_link(c), Some(VanillaLink::Discussion { id, .. }) if id == thread_id))
        .and_then(vanilla_base_path)
        .or_else(|| match link {
            VanillaLink::Discussion { .. } => vanilla_base_path(url),
            _ => None,
        })?;

    let posts = parse_posts(root, thread_id);
    if posts.is_empty() {
        return None;
    }
    let title = page_title(root)
        .or_else(|| {
            // "<title>Title — Site</title>"
            let t = undo_double_escape(&visible_text(first(root, "title")?));
            Some(t.rsplit_once(" — ").map_or(t.clone(), |(a, _)| a.to_string()))
        })
        .unwrap_or_default();
    let (mut page, total_pages) = pagination(root);
    if page == 1 {
        if let VanillaLink::Discussion { page: p, .. } = link {
            page = p;
        }
    }
    let mut forums = breadcrumbs(root);
    if forums.is_empty() {
        // Older themes: only the "in <Category>" line of the opening post.
        if let Some(a) = first(root, ".DiscussionMeta .Category a, .MItem.Category a") {
            if let Some(f) = forum_from_link(a, None) {
                forums.push(f);
            }
        }
    }
    Some(ThreadPage { thread_id, title, path, forums, page: page.max(1), total_pages: total_pages.max(page), posts })
}

fn parse_posts(root: ElementRef, thread_id: i64) -> Vec<Post> {
    let mut posts = Vec::new();
    // Opening post (only on page 1) and replies, in page order.
    for item in root.select(&sel("div[id^=Discussion_].ItemDiscussion, li[id^=Comment_]")) {
        let id = if let Some(c) = id_attr(item, "Comment_") {
            c
        } else if id_attr(item, "Discussion_") == Some(thread_id) {
            VANILLA_FIRST_POST + thread_id
        } else {
            continue;
        };
        let Some(body) = first(item, "div.Item-Body div.Message, div.Message.userContent, div.Message") else { continue };
        // The name link; some themes put a picture-only profile link (with data-userid)
        // before it, so links without text don't count.
        let name = item
            .select(&sel(".Author a.Username, a.Username, .Author a[data-userid]"))
            .map(visible_text)
            .find(|n| !n.is_empty())
            .or_else(|| first(item, ".Author, .Username").map(visible_text).filter(|n| !n.is_empty()))
            .unwrap_or_else(|| "Guest".to_string());
        let user_id = item
            .select(&sel(".Author a[data-userid], a.Username[data-userid], a[data-userid]"))
            .find_map(|a| a.value().attr("data-userid").and_then(|v| v.parse::<i64>().ok()).filter(|&n| n > 0));
        let posted_at = first(item, ".DateCreated time[datetime], time[datetime]")
            .and_then(|t| t.value().attr("datetime"))
            .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
            .map(|d| d.with_timezone(&chrono::Utc).to_rfc3339());
        posts.push(Post {
            id,
            author: User { id: user_id, name },
            posted_at,
            body_html: body.inner_html().trim().to_string(),
            body_text: visible_text(body),
            attachments: Vec::new(),
        });
    }
    posts
}

/// `(current page, last page)` from the numbered pager.
fn pagination(root: ElementRef) -> (u32, u32) {
    let mut current = 1;
    let mut last = 1;
    for a in root.select(&sel(".Pager .Pager-p, .Pager a, .Pager span")) {
        let n: Option<u32> = visible_text(a).trim().parse().ok();
        let Some(n) = n else { continue };
        last = last.max(n);
        let class = a.value().attr("class").unwrap_or("");
        if class.split_whitespace().any(|c| c == "Highlight") || a.value().attr("aria-current") == Some("page") {
            current = n;
        }
    }
    (current, last)
}

fn forum_from_link(a: ElementRef, parent_id: Option<i64>) -> Option<Forum> {
    let href = a.value().attr("href")?;
    let VanillaLink::Category { id, .. } = vanilla_link(href)? else { return None };
    let title = visible_text(a);
    Some(Forum { id, title, path: vanilla_base_path(href)?, parent_id })
}

/// Breadcrumb trail (outermost first), categories only.
fn breadcrumbs(root: ElementRef) -> Vec<Forum> {
    let mut out: Vec<Forum> = Vec::new();
    for a in root.select(&sel(".Breadcrumbs .CrumbLabel a")) {
        let parent = out.last().map(|f| f.id);
        if let Some(f) = forum_from_link(a, parent) {
            if !out.iter().any(|g| g.id == f.id) {
                out.push(f);
            }
        }
    }
    out
}

/// The page's heading. Tried in order, because some themes (Elder Scrolls Online) put the
/// site logo in an earlier <h1 class="Logo">.
fn page_title(root: ElementRef) -> Option<String> {
    ["div.PageTitle h1", "h1.PageTitle", "h1.H", "h1:not(.Logo)"]
        .iter()
        .flat_map(|s| root.select(&sel(s)).map(visible_text).collect::<Vec<_>>())
        .find(|t| !t.is_empty())
        .map(|t| undo_double_escape(&t))
}

/// Some Vanilla sites escape titles twice, so after parsing they still read "Q&amp;As".
/// Undo one level for the common entities only (a real "&amp;" in a title is very rare).
pub(crate) fn undo_double_escape(t: &str) -> String {
    if !t.contains('&') {
        return t.to_string();
    }
    t.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&#039;", "'").replace("&amp;", "&")
}

// ---------------------------------------------------------------- categories

fn parse_category(root: ElementRef, url: &str, id: i64) -> Option<ForumPage> {
    let path = vanilla_base_path(url)?;
    let mut parents = breadcrumbs(root);
    // The last crumb is the category itself.
    let title = match parents.last() {
        Some(f) if f.id == id => parents.pop().map(|f| f.title).unwrap_or_default(),
        _ => page_title(root).unwrap_or_default(),
    };
    let parent_id = parents.last().map(|f| f.id);
    let mut threads = Vec::new();
    for row in root.select(&sel("li.ItemDiscussion, tr.ItemDiscussion")) {
        let Some(a) = first(row, ".Title a, a.Title") else { continue };
        let Some(href) = a.value().attr("href") else { continue };
        let Some(VanillaLink::Discussion { id: tid, .. }) = vanilla_link(href) else { continue };
        let Some(tpath) = vanilla_base_path(href) else { continue };
        let author = first(row, ".DiscussionAuthor a, .FirstUser a.UserLink, .MItem.DiscussionAuthor").map(visible_text).filter(|n| !n.is_empty());
        threads.push(ThreadSummary { id: tid, title: undo_double_escape(&visible_text(a)), path: tpath, author });
    }
    if threads.is_empty() {
        threads = react_discussions(root);
    }
    let (page, total_pages) = pagination(root);
    let page = match vanilla_link(url) {
        Some(VanillaLink::Category { page: p, .. }) if page == 1 => p,
        _ => page,
    };
    Some(ForumPage { forum: Forum { id, title, path, parent_id }, parents, page, total_pages: total_pages.max(page), threads })
}

/// Newer hosted themes ("dataDriven") build the discussion list in the browser from
/// JSON in `data-props` of a `DiscussionListModule`; the HTML has no rows.
fn react_discussions(root: ElementRef) -> Vec<ThreadSummary> {
    let mut out = Vec::new();
    for el in root.select(&sel("[data-react=DiscussionListModule]")) {
        let Some(props) = el.value().attr("data-props") else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(props) else { continue };
        for d in v["discussions"].as_array().into_iter().flatten() {
            let Some(url) = d["canonicalUrl"].as_str().or_else(|| d["url"].as_str()) else { continue };
            let Some(VanillaLink::Discussion { id, .. }) = vanilla_link(url) else { continue };
            let Some(path) = vanilla_base_path(url) else { continue };
            let title = d["name"].as_str().unwrap_or_default().trim().to_string();
            let author = d["insertUser"]["name"].as_str().map(str::to_string);
            out.push(ThreadSummary { id, title, path, author });
        }
    }
    out
}
