//! Parser for Invision Power Board (IPB / Invision Community) pages:
//!
//! * IPB 1.x/2.x: table layout, posts in `div.postcolor`, query URLs (`?showtopic=12&st=20`)
//! * IPB 3.x: `div.post_block#post_id_N`, friendly URLs (`/topic/12-title/page-2`)
//! * IPB 4.x (Invision Community): `article#elComment_N`, `/topic/12-title/?page=2`
//!
//! Stored paths keep the forum's own address style: `/topic/12-title/` or
//! `/index.php?showtopic=12` (see [`ipb_base_path`]).

use anyhow::Result;
use chrono::{DateTime, Utc};
use scraper::{ElementRef, Html, Selector};

use crate::model::{Attachment, Forum, ForumPage, Page, Post, ThreadPage, ThreadSummary, User};
use crate::parse::phpbb::parse_date;
use crate::parse::xenforo::visible_text;
use crate::urls::{IpbLink, ipb_base_path, ipb_link, normalize_path, strip_wayback};

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

fn text_of(el: ElementRef) -> String {
    visible_text(el)
}

fn first<'a>(root: ElementRef<'a>, s: &str) -> Option<ElementRef<'a>> {
    root.select(&sel(s)).next()
}

fn link_of(el: ElementRef) -> Option<IpbLink> {
    el.value().attr("href").and_then(ipb_link)
}

fn has_class(el: ElementRef, class: &str) -> bool {
    el.value().attr("class").is_some_and(|c| c.split_whitespace().any(|c| c == class))
}

/// Does this document look like an IPB page? Markup and script markers only, so a
/// post on another forum that merely mentions "IP.Board" doesn't count.
pub fn detect(doc: &Html) -> bool {
    let html = doc.html();
    html.contains("ipb.vars[")
        || html.contains("ipb_var_base_url")
        || html.contains("ipsSettings")
        || html.contains("id='elComment_")
        || html.contains("id=\"elComment_")
        || (html.contains("post_block") && html.contains("post_id_"))
        || (html.contains("class=\"postcolor\"") && html.contains("showuser="))
        || html.contains("Powered by Invision Power Board")
}

/// Parse one IPB page. Returns `Ok(None)` for pages we don't archive.
pub fn parse(html: &str, url: &str) -> Result<Option<Page>> {
    let url = strip_wayback(url);
    let Some(link) = ipb_link(url) else { return Ok(None) };
    let html = crate::tidy::ipb_legacy_markup(html);
    let doc = Html::parse_document(&html);
    let root = doc.root_element();
    Ok(match link {
        IpbLink::Topic { .. } | IpbLink::Post { .. } => parse_topic(root, url, link).map(Page::Thread),
        IpbLink::Forum { id, .. } => parse_forum(root, url, id).map(Page::Forum),
        IpbLink::Member { .. } => None,
    })
}

// ---------------------------------------------------------------- topics

fn parse_topic(root: ElementRef, url: &str, link: IpbLink) -> Option<ThreadPage> {
    // The topic: from the address, else from the canonical link (post links open some topic page).
    let canonical = first(root, "link[rel=canonical]").and_then(|l| l.value().attr("href")).map(str::to_string);
    let from_url = match link {
        IpbLink::Topic { id, .. } => Some((id, ipb_base_path(url))),
        _ => None,
    };
    let (thread_id, path) = from_url.or_else(|| {
        let c = canonical.as_deref()?;
        match ipb_link(c)? {
            IpbLink::Topic { id, .. } => Some((id, ipb_base_path(c))),
            _ => None,
        }
    })?;
    let path = path?;

    let posts = parse_posts(root);
    if posts.is_empty() {
        return None;
    }
    let title = topic_title(root);
    let (page, total_pages) = pagination(root);
    let forums = breadcrumbs(root);
    Some(ThreadPage { thread_id, title, path, forums, page, total_pages, posts })
}

fn topic_title(root: ElementRef) -> String {
    let h1 = first(root, "h1.ipsType_pageTitle, h1.ipsType_pagetitle")
        .map(text_of)
        .or_else(|| first(root, "div.maintitle b, div.maintitle strong").map(text_of))
        .filter(|t| !t.is_empty());
    h1.unwrap_or_else(|| {
        // "<title>Topic - Page 2 - Board - Site</title>"
        first(root, "title").map(text_of).unwrap_or_default().split(" - ").next().unwrap_or("").trim().to_string()
    })
}

/// Post bodies on a topic page, newest IPB first.
fn bodies(root: ElementRef) -> Vec<(ElementRef, ElementRef, i64)> {
    let mut out = Vec::new();
    // IPB 4: <article id="elComment_N"> … <div data-role="commentContent">
    for art in root.select(&sel("article[id^='elComment_']")) {
        let Some(id) = art.value().attr("id").and_then(|v| v.strip_prefix("elComment_")).and_then(|n| n.parse().ok()) else {
            continue;
        };
        if let Some(body) = first(art, "[data-role='commentContent']") {
            out.push((art, body, id));
        }
    }
    if !out.is_empty() {
        return out;
    }
    // IPB 3: <div class="post_block" id="post_id_N"> … <div class="post entry-content">
    for block in root.select(&sel("div[id^='post_id_']")) {
        let Some(id) = block.value().attr("id").and_then(|v| v.strip_prefix("post_id_")).and_then(|n| n.parse().ok()) else {
            continue;
        };
        if let Some(body) = first(block, "div.entry-content, [itemprop='commentText'], div.post") {
            out.push((block, body, id));
        }
    }
    if !out.is_empty() {
        return out;
    }
    // IPB 1/2: <div class="postcolor" id="post-N">; the post box is the table around it.
    let bodies: Vec<ElementRef> = root.select(&sel("div.postcolor")).collect();
    let body_ids: Vec<_> = bodies.iter().map(|b| b.id()).collect();
    for body in &bodies {
        let mut container = *body;
        for anc in body.ancestors().filter_map(ElementRef::wrap) {
            if anc.value().name() == "body" || anc.descendants().filter(|n| body_ids.contains(&n.id())).count() > 1 {
                break;
            }
            container = anc;
        }
        let id = body
            .value()
            .attr("id")
            .and_then(|v| v.strip_prefix("post-"))
            .and_then(|n| n.parse().ok())
            .or_else(|| {
                container.select(&sel("a[name^='entry']")).find_map(|a| a.value().attr("name")?.strip_prefix("entry")?.parse().ok())
            })
            .or_else(|| {
                container.select(&sel("a[href]")).find_map(|a| match link_of(a) {
                    Some(IpbLink::Post { id }) => Some(id),
                    _ => None,
                })
            });
        if let Some(id) = id {
            out.push((container, *body, id));
        }
    }
    out
}

fn parse_posts(root: ElementRef) -> Vec<Post> {
    let mut posts: Vec<Post> = Vec::new();
    let mut now: Option<Option<String>> = None; // the forum's clock, looked up when needed
    for (container, body, id) in bodies(root) {
        if posts.iter().any(|p| p.id == id) {
            continue;
        }
        let in_body = |e: &ElementRef| e.ancestors().any(|a| a.id() == body.id());

        // IPB 4 keeps the author and time in a JSON attribute too.
        let quote: Option<serde_json::Value> = first(container, "[data-quotedata]")
            .and_then(|e| e.value().attr("data-quotedata"))
            .and_then(|q| serde_json::from_str(q).ok());

        let author = container
            .select(&sel("a[href]"))
            .filter(|a| !in_body(a))
            .find_map(|a| match link_of(a) {
                Some(IpbLink::Member { id }) => {
                    let name = text_of(a);
                    (!name.is_empty()).then_some(User { id: Some(id), name })
                }
                _ => None,
            })
            .or_else(|| {
                let name = quote.as_ref()?.get("username")?.as_str()?.trim().to_string();
                let uid = quote.as_ref()?.get("userid").and_then(|v| v.as_i64()).filter(|&u| u > 0);
                (!name.is_empty()).then_some(User { id: uid, name })
            })
            .or_else(|| {
                // Guests: name without a profile link.
                first(container, ".cAuthorPane_author, span.author, .normalname, span.unreg, [itemprop='creator'] [itemprop='name']")
                    .map(text_of)
                    .filter(|n| !n.is_empty())
                    .map(|name| User { id: None, name })
            })
            .unwrap_or_else(|| User { id: None, name: "Guest".into() });

        let iso = |s: &str| DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc).to_rfc3339());
        let posted_at = container
            .select(&sel("time[datetime]"))
            .filter(|t| !in_body(t))
            .find_map(|t| iso(t.value().attr("datetime")?))
            .or_else(|| {
                container.select(&sel("abbr.published[title], [itemprop='commentTime'][title]")).filter(|t| !in_body(t)).find_map(|t| iso(t.value().attr("title")?))
            })
            .or_else(|| {
                let ts = quote.as_ref()?.get("timestamp")?.as_i64()?;
                DateTime::<Utc>::from_timestamp(ts, 0).map(|d| d.to_rfc3339())
            })
            .or_else(|| {
                container
                    .select(&sel(".posted_info, .postdetails, .post_date, .postdate"))
                    .filter(|e| !in_body(e))
                    .find_map(|e| {
                        let t = text_of(e);
                        date_from(&t).or_else(|| relative_date(&t, now.get_or_insert_with(|| forum_clock(root)).as_deref()?))
                    })
            });

        posts.push(Post {
            id,
            author,
            posted_at,
            body_html: restore_guest_images(body.inner_html().trim()),
            body_text: strip_img_markers(&text_of(body)),
            attachments: attachments(container),
        });
    }
    posts
}

/// IPB 1/2 could hide images from guests, which the Wayback Machine was: each image
/// became `(IMG:<a href='URL' target='_blank'>URL</a>)`. Turn those back into images.
fn restore_guest_images(html: &str) -> String {
    if !html.contains("(IMG:") {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("(IMG:") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 5..];
        // (IMG:<a href='URL' ...>URL</a>)
        let parsed = after.strip_prefix("<a ").and_then(|a| {
            let end = a.find("</a>)")?;
            let tag_end = a.find('>')?;
            let tag = &a[..tag_end];
            let q = tag.find("href=")? + 5;
            let quote = tag[q..].chars().next()?;
            let src = &tag[q + 1..];
            let src = &src[..src.find(quote)?];
            Some((src.to_string(), end + "</a>)".len() + 3))
        });
        match parsed {
            Some((src, used)) => {
                out.push_str(&format!("<img src=\"{}\" alt=\"\" />", src.replace('"', "&quot;")));
                rest = &after[used..];
            }
            None => {
                out.push_str("(IMG:");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Drop `(IMG:url)` markers from plain text.
fn strip_img_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("(IMG:") {
        out.push_str(&rest[..i]);
        match rest[i..].find(')') {
            Some(end) => rest = &rest[i + end + 1..],
            None => {
                rest = &rest[i..];
                break;
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "Posted 15 September 2013 - 04:13 AM", "Dec 2 2007, 09:34 PM" → the date.
fn date_from(t: &str) -> Option<String> {
    let t = t.trim();
    let t = t.strip_prefix("Posted").unwrap_or(t).trim();
    let t = t.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
    if t.starts_with("Today") || t.starts_with("Yesterday") {
        return None; // see relative_date
    }
    // Ordinals: "12th July 2008 - 05:03 PM".
    let words: Vec<String> = t
        .split_whitespace()
        .map(|w| {
            let digits: String = w.chars().take_while(|c| c.is_ascii_digit()).collect();
            let rest = &w[digits.len()..];
            if !digits.is_empty() && matches!(rest, "st" | "nd" | "rd" | "th") { digits } else { w.to_string() }
        })
        .filter(|w| w != "-")
        .collect();
    let t = words.join(" ");
    parse_date(&t).or_else(|| parse_date(&t.replace(", ", " ")))
}

/// The forum's own clock at the bottom of IPB 1/2 pages: "Time is now: 17th June 2010 - 04:51 AM".
fn forum_clock(root: ElementRef) -> Option<String> {
    let mut texts = root.text().skip_while(|t| !t.contains("Time is now")).take(3).collect::<String>();
    let at = texts.rfind("Time is now")?;
    texts.drain(..at + "Time is now".len());
    date_from(texts.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ").as_str())
}

/// "Yesterday, 12:56 AM" on a page whose clock says `now`.
fn relative_date(t: &str, now: &str) -> Option<String> {
    let at = t.find("Yesterday").or_else(|| t.find("Today"))?;
    let (days, time) = match t[at..].strip_prefix("Yesterday") {
        Some(rest) => (1, rest),
        None => (0, &t[at + "Today".len()..]),
    };
    let day = chrono::NaiveDate::parse_from_str(now.get(..10)?, "%Y-%m-%d").ok()? - chrono::Duration::days(days);
    date_from(&format!("{}, {}", day.format("%b %-d %Y"), time.trim_start_matches([',', ' ', '-'])))
}

fn attachments(container: ElementRef) -> Vec<Attachment> {
    let mut out: Vec<Attachment> = Vec::new();
    for a in container.select(&sel("a[href*='attach_id='], a[href*='attachment.php?id='], a[href*='act=Attach']")) {
        let Some(href) = a.value().attr("href") else { continue };
        let href = strip_wayback(href).replace("&amp;", "&");
        let query = href.split_once('?').map_or("", |x| x.1);
        let id = query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            matches!(k, "attach_id" | "id").then(|| v.parse::<i64>().ok()).flatten()
        });
        let Some(id) = id else { continue };
        if out.iter().any(|x| x.id == Some(id)) {
            continue;
        }
        let name = text_of(a);
        let filename = if name.is_empty() { format!("attachment-{id}") } else { name };
        // Site-relative path with its query (the query is what names the file).
        let rel = match href.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/".to_string(), |i| rest[i..].to_string()),
            None => {
                let p = normalize_path(&href);
                format!("{p}?{query}")
            }
        };
        out.push(Attachment { id: Some(id), filename, path: rel });
    }
    out
}

// ---------------------------------------------------------------- shared bits

fn breadcrumbs(root: ElementRef) -> Vec<Forum> {
    let mut out: Vec<Forum> = Vec::new();
    for c in [
        "[data-role='breadcrumbList'] a",
        "nav.ipsBreadcrumb a",
        "#breadcrumb a",
        "ol.breadcrumb a",
        "ul.breadcrumb a",
        "#navstrip a",
        "div.navstrip a",
    ] {
        for a in root.select(&sel(c)) {
            let Some(IpbLink::Forum { id, .. }) = link_of(a) else { continue };
            let title = text_of(a);
            if title.is_empty() || out.iter().any(|f| f.id == id) {
                continue;
            }
            let Some(path) = a.value().attr("href").and_then(ipb_base_path) else { continue };
            out.push(Forum { id, title, path, parent_id: None });
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

/// (current page, total pages).
fn pagination(root: ElementRef) -> (u32, u32) {
    // IPB 4: <ul class="ipsPagination" data-pages="37"> … <li class="ipsPagination_active">
    if let Some(ul) = first(root, "ul.ipsPagination[data-pages]") {
        let total = ul.value().attr("data-pages").and_then(|n| n.parse::<u32>().ok()).unwrap_or(1);
        let page = first(ul, "li.ipsPagination_active a, li.ipsPagination_active")
            .and_then(|a| a.value().attr("data-page").map(str::to_string).or_else(|| Some(text_of(a))))
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or(1);
        return (page, total.max(page));
    }
    // IPB 3: "Page 5 of 5" in the page jump; current page in li.active.
    for el in root.select(&sel(".pagination, li.pagejump, .topic_controls")) {
        let t = text_of(el);
        if let Some(i) = t.find("Page ") {
            let nums: Vec<u32> = t[i + 5..].split_whitespace().take(3).filter_map(|w| w.parse().ok()).collect();
            if let [page, total] = nums[..] {
                return (page, total.max(page));
            }
        }
    }
    // IPB 3 skins without "Page X of Y" (Dream.In.Code): <li class='active'>2</li> in
    // ul.pagination, total from the page jump script (`totalPages: 7`) or the page links.
    for ul in root.select(&sel("ul.pagination")) {
        let Some(cur) = ul.select(&sel("li.active")).find_map(|li| text_of(li).trim().parse::<u32>().ok()) else {
            continue;
        };
        let mut total = cur;
        for a in ul.select(&sel("li a")) {
            if let Ok(n) = text_of(a).trim().parse::<u32>() {
                total = total.max(n);
            }
        }
        let html = ul.html();
        if let Some(i) = html.find("totalPages:") {
            let digits: String = html[i + 11..].trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u32>() {
                total = total.max(n);
            }
        }
        return (cur, total);
    }
    // IPB 1/2: <span class="pagecurrent">3</span>, "37 Pages" in the page jump.
    if let Some(cur) = first(root, "span.pagecurrent").and_then(|e| text_of(e).parse::<u32>().ok()) {
        let mut total = cur;
        for el in root.select(&sel("span.pagelink, span.pagelinklast, span.pagecurrent, a[title]")) {
            let t = text_of(el);
            if let Some(n) = t.strip_suffix(" Pages").or_else(|| t.strip_suffix("Pages")).and_then(|n| n.trim().parse::<u32>().ok()) {
                total = total.max(n);
            } else if has_class(el, "pagelink") || has_class(el, "pagecurrent") {
                if let Ok(n) = t.parse::<u32>() {
                    total = total.max(n);
                }
            }
        }
        return (cur, total);
    }
    (1, 1)
}

// ---------------------------------------------------------------- forum listings

fn parse_forum(root: ElementRef, url: &str, id: i64) -> Option<ForumPage> {
    let path = ipb_base_path(url)?;
    let mut parents = breadcrumbs(root);
    let title = parents
        .iter()
        .find(|f| f.id == id)
        .map(|f| f.title.clone())
        .or_else(|| first(root, "h1.ipsType_pageTitle, h1.ipsType_pagetitle").map(text_of))
        .or_else(|| first(root, "div.maintitle").map(text_of))
        .filter(|t| !t.is_empty())?;
    parents.retain(|f| f.id != id);
    // A board page always shows a topic list or sub-boards; error and login pages don't.
    let forum = Forum { id, title, path, parent_id: None };
    let (page, total_pages) = pagination(root);

    let mut threads: Vec<ThreadSummary> = Vec::new();
    for a in root.select(&sel("a.topic_title, a[id^='tid-link-'], .ipsDataItem_title a, h4 a")) {
        let Some(IpbLink::Topic { id: tid, page: 1, start: 0 }) = link_of(a) else { continue };
        if threads.iter().any(|t| t.id == tid) {
            continue;
        }
        let title = text_of(a);
        if title.is_empty() || title.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(tpath) = a.value().attr("href").and_then(ipb_base_path) else { continue };
        let row = a
            .ancestors()
            .filter_map(ElementRef::wrap)
            .find(|e| e.value().name() == "tr" || has_class(*e, "ipsDataItem"));
        let author = row.and_then(|r| {
            let mut after = false;
            for e in r.descendants().filter_map(ElementRef::wrap) {
                if e.id() == a.id() {
                    after = true;
                    continue;
                }
                if after && e.value().name() == "a" {
                    if let Some(IpbLink::Member { .. }) = link_of(e) {
                        let name = text_of(e);
                        if !name.is_empty() {
                            return Some(name);
                        }
                    }
                }
            }
            None
        });
        threads.push(ThreadSummary { id: tid, title, path: tpath, author });
    }
    if threads.is_empty() && first(root, "[data-forumid], table.ipb_table, .cForumRow, td.row1, .ipsDataItem").is_none() {
        return None;
    }
    Some(ForumPage { forum, parents, page, total_pages, threads })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_images() {
        let h = "Demo is out (IMG:<a href='style_emoticons/default/happy.gif' target='_blank'>style_emoticons/default/happy.gif</a>) yay";
        assert_eq!(restore_guest_images(h), "Demo is out <img src=\"style_emoticons/default/happy.gif\" alt=\"\" /> yay");
        assert_eq!(strip_img_markers("Shots (IMG:http://x/a.jpg)  (IMG:http://x/b.jpg) end"), "Shots end");
        assert_eq!(restore_guest_images("(IMG: broken"), "(IMG: broken");
    }

    #[test]
    fn dates() {
        assert_eq!(date_from("Dec 2 2007, 09:34 PM").as_deref(), Some("2007-12-02T21:34:00"));
        assert_eq!(date_from("Posted 15 September 2013 - 04:13 AM").as_deref(), Some("2013-09-15T04:13:00"));
        assert_eq!(date_from("12th July 2008 - 05:03 PM").as_deref(), Some("2008-07-12T17:03:00"));
        assert_eq!(date_from("Today, 05:03 PM"), None);
        let now = "2010-03-01T04:51:00";
        assert_eq!(relative_date("Yesterday, 12:56 AM", now).as_deref(), Some("2010-02-28T00:56:00"));
        assert_eq!(relative_date("Posted Today, 04:03 AM", now).as_deref(), Some("2010-03-01T04:03:00"));
        assert_eq!(relative_date("some time ago", now), None);
        for clock in ["Time is now: 17th June 2010 - 04:51 AM", "<b>Time is now:</b> 17th June 2010 - 04:51 AM"] {
            let doc = Html::parse_document(&format!("<p>x</p><table><tr><td>{clock}</td></tr></table><p>IP.Board</p>"));
            assert_eq!(forum_clock(doc.root_element()).as_deref(), Some("2010-06-17T04:51:00"), "{clock}");
        }
    }
}
