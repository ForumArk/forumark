//! Parser for Discourse forums, from the plain "crawler" pages Discourse serves to search
//! engines and the Wayback Machine (the JavaScript app is not needed).
//!
//! Topic pages: `#topic-title h1 a`, category trail in `.topic-category [itemprop=itemListElement]`,
//! posts in `.crawler-post` (author `.creator [itemprop=name]`, `time[datetime]`, body `.post`).
//! Posts carry only their position in the topic, so post ids are `topic × 100 000 + position`
//! (`urls::discourse_post_id`). Pages hold 20 posts; there is no total, only a "next" link, so
//! total = this page + 1 when there is one (the store keeps the highest number seen).
//! Category pages: `table.topic-list a.raw-topic-link`; their `?page=` counts from 0.
//!
//! Stored paths: `/t/slug/123`, `/c/parent/child/10`.

use anyhow::Result;
use chrono::{DateTime, Utc};
use scraper::{ElementRef, Html, Selector};

use crate::model::{Forum, ForumPage, Page, Post, ThreadPage, ThreadSummary, User};
use crate::parse::xenforo::visible_text;
use crate::urls::{DiscourseLink, discourse_link, discourse_post_id, strip_wayback};

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

fn first<'a>(root: ElementRef<'a>, s: &str) -> Option<ElementRef<'a>> {
    root.select(&sel(s)).next()
}

/// Does this document look like a Discourse page?
pub fn detect(doc: &Html) -> bool {
    let html = doc.html();
    html.contains("content=\"Discourse") || html.contains("crawler-post") || html.contains("data-discourse-setup")
}

/// Site-relative path of a link, without query and fragment.
fn rel_path(href: &str) -> String {
    let href = strip_wayback(href.trim());
    let rel = match href.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => href,
    };
    rel.split(['?', '#']).next().unwrap_or("/").to_string()
}

/// Parse one Discourse page. Returns `Ok(None)` for pages we don't archive.
pub fn parse(html: &str, url: &str) -> Result<Option<Page>> {
    // Older Discourse (2.x) puts the crawler content inside <noscript>, which an HTML parser
    // reads as plain text: unwrap it first.
    let unwrapped;
    let html = if html.contains("<noscript") {
        unwrapped = html.replace("<noscript", "<div data-noscript=\"1\"").replace("</noscript>", "</div>");
        unwrapped.as_str()
    } else {
        html
    };
    let doc = Html::parse_document(html);
    let root = doc.root_element();
    let url = strip_wayback(url);
    let link = discourse_link(url);
    if first(root, ".crawler-post").is_some() {
        return Ok(parse_topic(root, url, link).map(Page::Thread));
    }
    if let Some(DiscourseLink::Category { id, page }) = link {
        return Ok(parse_category(root, url, id, page).map(Page::Forum));
    }
    Ok(None)
}

fn has_next(root: ElementRef) -> bool {
    root.select(&sel("a[rel='next'], link[rel='next']")).next().is_some()
}

// ---------------------------------------------------------------- topics

fn parse_topic(root: ElementRef, url: &str, link: Option<DiscourseLink>) -> Option<ThreadPage> {
    let title_link = first(root, "#topic-title h1 a, h1.crawler-topic-title a");
    let from_title = title_link.and_then(|a| a.value().attr("href")).and_then(discourse_link);
    let canonical = first(root, "link[rel='canonical']").and_then(|l| l.value().attr("href"));
    let topic_of = |l: Option<DiscourseLink>| match l {
        Some(DiscourseLink::Topic { id, .. }) => Some(id),
        Some(DiscourseLink::Post { topic, .. }) => Some(topic),
        _ => None,
    };
    let thread_id = topic_of(link).or_else(|| topic_of(from_title)).or_else(|| topic_of(canonical.and_then(discourse_link)))?;

    // Page: the address says (?page=2); a post link (/t/x/12/45) opens the page holding that
    // post, which the canonical link names.
    let page = match link {
        Some(DiscourseLink::Topic { page, .. }) => page,
        _ => match canonical.and_then(discourse_link) {
            Some(DiscourseLink::Topic { page, .. }) => page,
            _ => 1,
        },
    };
    let total_pages = if has_next(root) { page + 1 } else { page };

    let title = title_link
        .map(visible_text)
        .or_else(|| first(root, "h1").map(visible_text))
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    let path = title_link
        .and_then(|a| a.value().attr("href"))
        .or(canonical)
        .map(rel_path)
        .filter(|p| p.contains("/t/"))
        .unwrap_or_else(|| rel_path(url));
    // Drop a trailing post number (/t/slug/12/45 → /t/slug/12).
    let path = match path.rsplit_once('/') {
        Some((head, last)) if last.chars().all(|c| c.is_ascii_digit()) && head.rsplit('/').next().is_some_and(|s| s.chars().all(|c| c.is_ascii_digit())) => {
            head.to_string()
        }
        _ => path,
    };

    // Category trail, outermost first.
    let mut forums: Vec<Forum> = Vec::new();
    for a in root.select(&sel(".topic-category [itemprop='itemListElement'] a, .topic-category a.badge-wrapper")) {
        let Some(href) = a.value().attr("href") else { continue };
        let Some(DiscourseLink::Category { id, .. }) = discourse_link(href) else { continue };
        if forums.iter().any(|f| f.id == id) {
            continue;
        }
        let name = first(a, ".category-name, [itemprop='name']").map(visible_text).unwrap_or_else(|| visible_text(a));
        let name = name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let parent_id = forums.last().map(|f| f.id);
        forums.push(Forum { id, title: name, path: rel_path(href), parent_id });
    }

    let mut posts = Vec::new();
    for (i, box_) in root.select(&sel(".crawler-post")).enumerate() {
        let number = box_
            .value()
            .attr("id")
            .and_then(|v| v.strip_prefix("post_"))
            .and_then(|n| n.parse::<i64>().ok())
            .or_else(|| {
                first(box_, "[itemprop='position']")
                    .map(visible_text)
                    .and_then(|t| t.trim().trim_start_matches('#').parse::<i64>().ok())
            })
            .unwrap_or(((page as i64 - 1) * 20) + i as i64 + 1);
        let id = discourse_post_id(thread_id, number);
        if posts.iter().any(|p: &Post| p.id == id) {
            continue;
        }
        let name = first(box_, ".creator [itemprop='name'], .creator a, [itemprop='author'] [itemprop='name']")
            .map(visible_text)
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Guest".into());
        let posted_at = first(box_, "time[datetime], [itemprop='datePublished']")
            .and_then(|t| t.value().attr("datetime").or_else(|| t.value().attr("content")))
            .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
            .map(|d| d.with_timezone(&Utc).to_rfc3339());
        let Some(body) = first(box_, ".post, [itemprop='articleBody'], [itemprop='text']") else { continue };
        posts.push(Post {
            id,
            author: User { id: None, name },
            posted_at,
            body_html: body.inner_html().trim().to_string(),
            body_text: visible_text(body),
            attachments: Vec::new(),
        });
    }
    if posts.is_empty() {
        return None;
    }
    Some(ThreadPage { thread_id, title, path, forums, page, total_pages, posts })
}

// ---------------------------------------------------------------- categories

fn parse_category(root: ElementRef, url: &str, id: i64, page: u32) -> Option<ForumPage> {
    let title = first(root, "#main-outlet h1 [itemprop='name'], #main-outlet h1")
        .map(visible_text)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())?;
    let path = rel_path(url);
    let path = path.split("/l/").next().unwrap_or(&path).to_string();
    let forum = Forum { id, title, path, parent_id: None };
    let total_pages = if has_next(root) { page + 1 } else { page };
    let mut threads = Vec::new();
    for a in root.select(&sel("a.raw-topic-link, .topic-list a.title")) {
        let Some(href) = a.value().attr("href") else { continue };
        let Some(DiscourseLink::Topic { id: tid, .. }) = discourse_link(href) else { continue };
        if threads.iter().any(|t: &ThreadSummary| t.id == tid) {
            continue;
        }
        let title = visible_text(a).trim().to_string();
        if title.is_empty() {
            continue;
        }
        // The original poster is the first avatar in the row (title "Name - Original Poster").
        let row = a.ancestors().filter_map(ElementRef::wrap).find(|e| e.value().name() == "tr");
        let author = row.and_then(|r| first(r, "td.posters a")).and_then(|p| {
            first(p, "img[title]")
                .and_then(|i| i.value().attr("title"))
                .map(|t| t.split(" - ").next().unwrap_or(t).trim().to_string())
                .or_else(|| p.value().attr("href").and_then(|h| h.rsplit('/').next()).map(str::to_string))
        });
        threads.push(ThreadSummary { id: tid, title, path: rel_path(href), author: author.filter(|n| !n.is_empty()) });
    }
    Some(ForumPage { forum, parents: Vec::new(), page, total_pages, threads })
}
