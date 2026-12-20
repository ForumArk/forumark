//! Parser for vBulletin 3.x and 4.x pages, including the vBSEO add-on's address styles.
//!
//! Every vBulletin 3/4 theme keeps the message in `<div id="post_message_N">`, so posts are
//! found by that. Around it: the post box (`li#post_N` in vB 4, `table#postN` / `div#editN`
//! in vB 3) with the author's profile link and the date. Thread pages are told apart from
//! board listings by their content (post bodies vs. `thread_title_N` links), because vBSEO
//! addresses don't always say which is which.
//!
//! Stored paths keep the forum's own style (`/forum/showthread.php?t=12`,
//! `/showthread.php/12-title`, `/10-board/12-title.html`), see `urls::vb_page1_path`.

use anyhow::Result;
use chrono::{NaiveDate, NaiveDateTime};
use scraper::{ElementRef, Html, Selector};

use crate::model::{Attachment, Forum, ForumPage, Page, Post, ThreadPage, ThreadSummary, User};
use crate::parse::xenforo::visible_text;
use crate::urls::{VbLink, strip_wayback, vb_link, vb_page1_path};

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

fn first<'a>(root: ElementRef<'a>, s: &str) -> Option<ElementRef<'a>> {
    root.select(&sel(s)).next()
}

/// Does this document look like a vBulletin 3/4 page?
pub fn detect(doc: &Html) -> bool {
    let html = doc.html();
    html.contains("id=\"post_message_")
        || html.contains("vBulletin_init")
        || html.contains("content=\"vBulletin")
        || html.contains("clientscript/vbulletin_")
        || (html.contains("Powered by vBulletin") && html.contains("id=\"thread_title_"))
}

/// Resolve a (possibly relative) link against the page address. vBulletin links are relative
/// to the forum folder (`forumdisplay.php/5-x`), also on pages whose own address continues
/// after the script (`/showthread.php/12-title`), so resolve those against the script's folder.
fn resolve(base: &str, href: &str) -> String {
    let href = href.trim().replace("&amp;", "&");
    let first = href.split(['/', '?', '#']).next().unwrap_or("");
    let base = if !href.starts_with('/') && !href.contains("://") && first.ends_with(".php") {
        match url::Url::parse(base) {
            Ok(b) => format!("{}://{}{}", b.scheme(), b.host_str().unwrap_or(""), script_dir(base)),
            Err(_) => base.to_string(),
        }
    } else {
        base.to_string()
    };
    match url::Url::parse(&base).and_then(|b| b.join(&href)) {
        Ok(u) => u.to_string(),
        Err(_) => href,
    }
}

fn href_link(base: &str, el: ElementRef) -> Option<(VbLink, String)> {
    let href = el.value().attr("href")?;
    let abs = resolve(base, href);
    vb_link(&abs).map(|l| (l, abs))
}

/// Parse one vBulletin page. Returns `Ok(None)` for pages we don't archive (login and
/// "no permission" pages, member profiles, search results, ...).
pub fn parse(html: &str, url: &str) -> Result<Option<Page>> {
    let doc = Html::parse_document(html);
    let root = doc.root_element();
    let url = strip_wayback(url);
    let page_url = if url.contains("://") { url.to_string() } else { format!("https://forum.invalid{url}") };
    // vB 4 sets <base href="https://forum/">; relative links resolve against that.
    let base = first(root, "base[href]")
        .and_then(|b| b.value().attr("href"))
        .map(|h| resolve(&page_url, h))
        .filter(|h| h.starts_with("http"))
        .unwrap_or_else(|| page_url.clone());
    let link = vb_link(url);
    if matches!(link, Some(VbLink::Member { .. })) {
        return Ok(None);
    }
    let has_posts = first(root, "[id^='post_message_']").is_some() || first(root, "div[id='postbit'] div.message").is_some();
    if has_posts && !matches!(link, Some(VbLink::Forum { .. })) {
        return Ok(parse_thread(root, &base, &page_url, link).map(Page::Thread));
    }
    if first(root, "a[id^='thread_title_']").is_some() || matches!(link, Some(VbLink::Forum { .. })) {
        // (vB 2 era custom themes have no thread_title_ ids: their board pages are known by the address.)
        return Ok(parse_forum(root, &base, &page_url, link).map(Page::Forum));
    }
    Ok(None)
}

// ---------------------------------------------------------------- shared bits

/// Breadcrumb links: vB 4 `#breadcrumb .navbit a`, vB 3 `.navbar a`.
fn breadcrumbs(root: ElementRef, base: &str) -> Vec<Forum> {
    let mut out: Vec<Forum> = Vec::new();
    for s in ["#breadcrumb .navbit a, .breadcrumb .navbit a", "span.navbar a, td.navbar a, div.navbar a", "#crumbs li a"] {
        for a in root.select(&sel(s)) {
            let Some((VbLink::Forum { id, .. }, abs)) = href_link(base, a) else { continue };
            let title = visible_text(a);
            if title.is_empty() || out.iter().any(|f| f.id == id) {
                continue;
            }
            out.push(Forum { id, title, path: vb_page1_path(&abs), parent_id: None });
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

/// The current item's own name at the end of the breadcrumbs (thread title / board name).
fn crumb_tail(root: ElementRef) -> Option<String> {
    first(root, "#breadcrumb .lastnavbit, .breadcrumb .lastnavbit")
        .or_else(|| root.select(&sel("td.navbar strong, span.navbar strong, div.navbar strong")).last())
        // Custom theme (Tekken Zaibatsu): <div id="crumbs"><ul><li><a>…</a></li>…<li>Thread title</li>
        .or_else(|| root.select(&sel("#crumbs li")).last().filter(|li| first(*li, "a").is_none()))
        .map(visible_text)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// "Page 2 of 5" anywhere in the page navigation. (1, 1) when there is none.
fn pagination(root: ElementRef) -> (u32, u32) {
    for el in root.select(&sel(".pagenav td.vbmenu_control, .pagination a.popupctrl, .pagination span, td.vbmenu_control, .pagenav, .pagination")) {
        let t = visible_text(el);
        if let Some(p) = page_of(&t) {
            return p;
        }
    }
    // Custom themes: <span class="pagenav current">3</span> between numbered a.pagenav links.
    if let Some(cur) = first(root, "span.pagenav.current").and_then(|e| visible_text(e).trim().parse::<u32>().ok()) {
        let last = root
            .select(&sel("a.pagenav"))
            .filter_map(|a| visible_text(a).trim().parse::<u32>().ok())
            .max()
            .unwrap_or(cur)
            .max(cur);
        return (cur, last);
    }
    (1, 1)
}

fn page_of(t: &str) -> Option<(u32, u32)> {
    let i = t.find("Page ")?;
    let mut words = t[i + 5..].split_whitespace();
    let page: u32 = words.next()?.parse().ok()?;
    if words.next()? != "of" {
        return None;
    }
    let total: u32 = words.next()?.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()?;
    (page >= 1 && total >= page).then_some((page, total))
}

// ---------------------------------------------------------------- threads

fn parse_thread(root: ElementRef, base: &str, page_url: &str, link: Option<VbLink>) -> Option<ThreadPage> {
    // Thread id: hidden form field `t` (reply/pagination forms), the address, then links.
    let thread_id = root
        .select(&sel("input[name='t'], input[name='threadid']"))
        .find_map(|i| i.value().attr("value").and_then(|v| v.parse::<i64>().ok()))
        .or(match link {
            Some(VbLink::Thread { id, .. }) => Some(id),
            _ => None,
        })
        .or_else(|| {
            root.select(&sel("a[href*='printthread.php'], a[href*='showthread.php'], link[rel='canonical']")).find_map(|a| {
                match href_link(base, a) {
                    Some((VbLink::Thread { id, .. }, _)) => Some(id),
                    _ => None,
                }
            })
        })?;

    let (page, total_pages) = match (pagination(root), link) {
        ((1, 1), Some(VbLink::Thread { page, .. })) if page > 1 => (page, page),
        (p, _) => p,
    };
    let posts = parse_posts(root, base);
    if posts.is_empty() {
        return None;
    }
    let mut forums = breadcrumbs(root, base);
    forums.retain(|f| f.title != "Forums" || f.id != 0);
    let title = crumb_tail(root)
        .or_else(|| first(root, ".threadtitle").map(visible_text))
        .or_else(|| {
            first(root, "title").map(visible_text).map(|t| t.split(" - ").next().unwrap_or(&t).trim().to_string())
        })
        .map(|t| t.strip_prefix("Thread:").unwrap_or(&t).trim().to_string())
        .unwrap_or_default();

    // The thread's own address, in the forum's style, from the page address or the canonical link.
    let path = match link {
        Some(VbLink::Thread { .. }) => vb_page1_path(page_url),
        _ => first(root, "link[rel='canonical']")
            .and_then(|l| l.value().attr("href"))
            .map(|h| resolve(base, h))
            .filter(|abs| matches!(vb_link(abs), Some(VbLink::Thread { .. })))
            .map(|abs| vb_page1_path(&abs))
            .unwrap_or_else(|| {
                let dir = script_dir(page_url);
                format!("{dir}showthread.php?t={thread_id}")
            }),
    };
    Some(ThreadPage { thread_id, title, path, forums, page, total_pages, posts })
}

/// Folder of the page's script (`/forum/` for `/forum/showthread.php`), `/` otherwise.
fn script_dir(base: &str) -> String {
    let rel = base.split_once("://").map_or(base, |(_, r)| r.find('/').map_or("/", |i| &r[i..]));
    let path = rel.split(['?', '#']).next().unwrap_or("/");
    match path.find(".php") {
        Some(i) => path[..=path[..i].rfind('/').unwrap_or(0)].to_string(),
        None => "/".into(),
    }
}

fn parse_posts(root: ElementRef, base: &str) -> Vec<Post> {
    if first(root, "[id^='post_message_']").is_none() {
        return parse_postbits(root, base);
    }
    let bodies: Vec<ElementRef> = root.select(&sel("[id^='post_message_']")).collect();
    let dates_raw: Vec<String> = bodies.iter().filter_map(|b| post_box(*b).map(|c| raw_date(c, *b))).flatten().collect();
    let day_first = dates_raw.iter().any(|d| numeric_day_first(d));
    let mut posts = Vec::new();
    for body in bodies {
        let Some(id) = body.value().attr("id").and_then(|v| v.strip_prefix("post_message_")).and_then(|n| n.parse::<i64>().ok())
        else {
            continue;
        };
        if posts.iter().any(|p: &Post| p.id == id) {
            continue;
        }
        let container = post_box(body).unwrap_or(body);
        let in_body = |e: &ElementRef| e.ancestors().any(|a| a.id() == body.id());

        let author = container
            .select(&sel("a.username, a.bigusername, .username_container a[href], [id^='postmenu_'] a[href]"))
            .filter(|a| !in_body(a))
            .find_map(|a| {
                let name = visible_text(a).trim().to_string();
                if name.is_empty() {
                    return None;
                }
                match href_link(base, a) {
                    Some((VbLink::Member { id }, _)) => Some(User { id: Some(id), name }),
                    // vBSEO profile links by name (/members/someone/): the name without a number.
                    _ if a.value().attr("class").is_some_and(|c| c.contains("username")) => Some(User { id: None, name }),
                    _ => None,
                }
            })
            .or_else(|| {
                // Guests and deleted members: a name without a profile link.
                container
                    .select(&sel(".username, .username_container, [id^='postmenu_']"))
                    .filter(|e| !in_body(e))
                    .map(|e| visible_text(e).trim().to_string())
                    .find(|n| !n.is_empty())
                    .map(|name| User { id: None, name })
            })
            .unwrap_or_else(|| User { id: None, name: "Guest".into() });

        let posted_at = raw_date(container, body).and_then(|d| vb_date(&d, day_first)).or_else(|| {
            // Custom themes: the first short text in the post box that reads as a date.
            container
                .select(&sel("span, div, td, font"))
                .filter(|e| !in_body(e) && !e.ancestors().any(|a| a.value().as_element().is_some_and(|el| el.attr("id").is_some_and(|i| i.starts_with("post_message_")))))
                .map(visible_text)
                .filter(|t| t.len() <= 40 && t.chars().any(|c| c.is_ascii_digit()))
                .find_map(|t| vb_date(&t, day_first))
        });

        // vB 4 wraps the message in blockquote.postcontent; take its contents.
        let content = first(body, "blockquote.postcontent").unwrap_or(body);
        posts.push(Post {
            id,
            author,
            posted_at,
            body_html: content.inner_html().trim().to_string(),
            body_text: visible_text(content),
            attachments: attachments(container, base),
        });
    }
    posts
}

/// Custom vB 2 era theme (Tekken Zaibatsu): one `div#postbit` per post (the id repeats), with
/// `.username` (name + `<a name="postN">`), `.postdate` ("Posted: Jan 7th, 2006 19:57"),
/// `.message` and a "Profile" button linking `member.php?action=getinfo&userid=N`.
fn parse_postbits(root: ElementRef, base: &str) -> Vec<Post> {
    let mut posts = Vec::new();
    for bit in root.select(&sel("div[id='postbit']")) {
        let Some(msg) = first(bit, "div.message") else { continue };
        let id = first(bit, ".username a[name^='post']")
            .and_then(|a| a.value().attr("name")?.strip_prefix("post")?.parse::<i64>().ok())
            .or_else(|| {
                bit.select(&sel(".postdate a[href], .postdata a[href]"))
                    .find_map(|a| match href_link(base, a) {
                        Some((VbLink::Post { id }, _)) => Some(id),
                        _ => None,
                    })
            });
        let Some(id) = id else { continue };
        if posts.iter().any(|p: &Post| p.id == id) {
            continue;
        }
        let name = first(bit, ".username").map(visible_text).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let member = bit.select(&sel("a[href*='member.php']")).find_map(|a| match href_link(base, a) {
            Some((VbLink::Member { id }, _)) => Some(id),
            _ => None,
        });
        let author = match name {
            Some(name) => User { id: member, name },
            None => User { id: None, name: "Guest".into() },
        };
        let posted_at = first(bit, ".postdate").map(visible_text).and_then(|t| {
            let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
            vb_date(t.trim_start_matches("Posted:").trim(), false)
        });
        // The member buttons (Profile / Search / PM ...) sit inside .message after the text.
        let body_html = strip_postbit_buttons(&msg.inner_html());
        let body_doc = Html::parse_fragment(&body_html);
        let body_text = visible_text(body_doc.root_element());
        posts.push(Post { id, author, posted_at, body_html, body_text, attachments: attachments(bit, base) });
    }
    posts
}

/// Cut the trailing member buttons (`<div class="btnmini …">`, IP link) off a post body.
fn strip_postbit_buttons(html: &str) -> String {
    let cut = ["<div class=\"btnmini", "<div class=\"signature", "<div class=\"sig"]
        .iter()
        .filter_map(|m| html.find(m))
        .min()
        .unwrap_or(html.len());
    html[..cut].trim().to_string()
}

/// The post's box: `li#post_N` (vB 4), `table#postN` / `div#editN` (vB 3).
fn post_box(body: ElementRef) -> Option<ElementRef> {
    let id = body.value().attr("id")?.strip_prefix("post_message_")?;
    let names = [format!("post_{id}"), format!("post{id}"), format!("edit{id}")];
    body.ancestors().filter_map(ElementRef::wrap).find(|a| a.value().attr("id").is_some_and(|i| names.iter().any(|n| n == i)))
}

/// The date text of a post: vB 4 `.postdate .date`, vB 3 the first header cell.
fn raw_date(container: ElementRef, body: ElementRef) -> Option<String> {
    let in_body = |e: &ElementRef| e.ancestors().any(|a| a.id() == body.id());
    first(container, ".postdate .date, span.date, .postdate")
        .filter(|e| !in_body(e))
        .map(visible_text)
        .or_else(|| container.select(&sel("td.thead, div.thead")).filter(|e| !in_body(e)).map(visible_text).find(|t| t.chars().any(|c| c.is_ascii_digit()) && !t.trim().starts_with('#')))
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
}

/// Is this a numeric date whose first number can only be a day (`24-06-2008`, `24.06.2008`)?
fn numeric_day_first(s: &str) -> bool {
    let nums: Vec<&str> = s.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty()).collect();
    let dotted = s.contains('.') && nums.len() >= 3 && nums[2].len() == 4;
    dotted || (nums.len() >= 3 && nums[2].len() == 4 && nums[0].parse::<u32>().is_ok_and(|d| d > 12))
}

/// vBulletin dates: "03-23-2004", "02-13-2011, 10:45 PM", "Tue, Jun-24-2003, 02:49:59 AM",
/// "24th June 2008, 10:45", "June 24th, 2008, 10:45 PM", "24.06.2008, 22:45". "Today" and
/// "Yesterday" (relative to a capture date we don't know here) give `None`.
pub fn vb_date(s: &str, day_first: bool) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    if lower.contains("today") || lower.contains("yesterday") || lower.contains(" ago") {
        return None;
    }
    // Drop weekday names, ordinal suffixes, "at", commas; unify separators.
    let mut words = Vec::new();
    for w in s.replace(['\u{a0}', ','], " ").split_whitespace() {
        let wl = w.to_ascii_lowercase();
        if ["mon", "tue", "wed", "thu", "fri", "sat", "sun"].iter().any(|d| wl.starts_with(d) && wl.len() <= 9 && wl.chars().all(|c| c.is_ascii_alphabetic()))
            || wl == "at"
        {
            continue;
        }
        let w = if w.len() > 2 && w[..w.len() - 2].chars().all(|c| c.is_ascii_digit()) && ["st", "nd", "rd", "th"].contains(&&wl[wl.len() - 2..]) {
            &w[..w.len() - 2]
        } else {
            w
        };
        words.push(w.to_string());
    }
    // Extra words after the date ("… 01:26 AM by GoranAgar"): try shorter and shorter starts.
    for n in (1..=words.len()).rev() {
        if let Some(d) = vb_date_exact(&words[..n].join(" "), day_first) {
            return Some(d);
        }
    }
    None
}

fn vb_date_exact(s: &str, day_first: bool) -> Option<String> {
    let s = s.trim();
    if !s.chars().any(|c| c.is_ascii_digit()) || s.len() < 6 {
        return None;
    }
    let numeric = if day_first {
        ["%d-%m-%Y", "%d/%m/%Y", "%d.%m.%Y"]
    } else {
        ["%m-%d-%Y", "%m/%d/%Y", "%d.%m.%Y"]
    };
    let mut formats: Vec<String> = Vec::new();
    let dates: Vec<&str> = numeric.iter().copied().chain(["%Y-%m-%d", "%b-%d-%Y", "%d-%b-%Y", "%d %B %Y", "%d %b %Y", "%B %d %Y", "%b %d %Y"]).collect();
    for d in &dates {
        for t in [" %I:%M:%S %p", " %I:%M %p", " %H:%M:%S", " %H:%M", ""] {
            formats.push(format!("{d}{t}"));
        }
    }
    for f in &formats {
        if f.contains("%H") || f.contains("%I") {
            if let Ok(dt) = NaiveDateTime::parse_from_str(s, f) {
                return Some(dt.format("%Y-%m-%dT%H:%M:%S").to_string());
            }
        } else if let Ok(d) = NaiveDate::parse_from_str(s, f) {
            return Some(format!("{}T00:00:00", d.format("%Y-%m-%d")));
        }
    }
    None
}

fn attachments(container: ElementRef, base: &str) -> Vec<Attachment> {
    let mut out = Vec::new();
    for a in container.select(&sel("a[href*='attachment.php']")) {
        let Some(href) = a.value().attr("href") else { continue };
        let abs = resolve(base, href);
        let Some(id) = abs
            .split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("attachmentid=").and_then(|v| v.parse::<i64>().ok()))
        else {
            continue;
        };
        if out.iter().any(|x: &Attachment| x.id == Some(id)) {
            continue;
        }
        let name = visible_text(a).trim().to_string();
        let filename = if name.is_empty() { format!("attachment-{id}") } else { name };
        let rel = abs.split_once("://").map_or(abs.as_str(), |(_, r)| r.find('/').map_or("/", |i| &r[i..]));
        let path = rel.split('?').next().unwrap_or(rel);
        out.push(Attachment { id: Some(id), filename, path: format!("{path}?attachmentid={id}") });
    }
    out
}

// ---------------------------------------------------------------- board listings

fn parse_forum(root: ElementRef, base: &str, page_url: &str, link: Option<VbLink>) -> Option<ForumPage> {
    let mut parents = breadcrumbs(root, base);
    let id = match link {
        Some(VbLink::Forum { id, .. }) => Some(id),
        _ => None,
    }
    .or_else(|| {
        root.select(&sel("input[name='f'], input[name='forumid']")).find_map(|i| i.value().attr("value").and_then(|v| v.parse::<i64>().ok()))
    })?;
    // A real board page names itself at the end of the breadcrumbs (or is linked there);
    // login / "no permission" pages don't list threads.
    let title = parents
        .iter()
        .find(|f| f.id == id)
        .map(|f| f.title.clone())
        .or_else(|| crumb_tail(root))
        .filter(|t| !t.is_empty() && t != "vBulletin Message")?;
    let path = parents
        .iter()
        .find(|f| f.id == id)
        .map(|f| f.path.clone())
        .unwrap_or_else(|| if matches!(link, Some(VbLink::Forum { .. })) { vb_page1_path(page_url) } else { format!("{}forumdisplay.php?f={id}", script_dir(page_url)) });
    parents.retain(|f| f.id != id);
    let forum = Forum { id, title, path, parent_id: None };
    let (page, total_pages) = match (pagination(root), link) {
        ((1, 1), Some(VbLink::Forum { page, .. })) if page > 1 => (page, page),
        (p, _) => p,
    };

    let mut threads = Vec::new();
    for a in root.select(&sel("a[id^='thread_title_']")) {
        let Some(tid) = a.value().attr("id").and_then(|v| v.strip_prefix("thread_title_")).and_then(|n| n.parse::<i64>().ok()) else {
            continue;
        };
        if threads.iter().any(|t: &ThreadSummary| t.id == tid) {
            continue;
        }
        let title = visible_text(a).trim().to_string();
        if title.is_empty() {
            continue;
        }
        let path = a
            .value()
            .attr("href")
            .map(|h| resolve(base, h))
            .filter(|abs| matches!(vb_link(abs), Some(VbLink::Thread { .. })))
            .map(|abs| vb_page1_path(&abs))
            .unwrap_or_else(|| format!("{}showthread.php?t={tid}", script_dir(base)));
        // The thread starter: the first member link after the title in its row.
        let row = a.ancestors().filter_map(ElementRef::wrap).find(|e| {
            e.value().name() == "tr" || e.value().name() == "li" && e.value().attr("class").is_some_and(|c| c.contains("threadbit"))
        });
        let author = row.and_then(|r| {
            let mut after = false;
            for e in r.descendants().filter_map(ElementRef::wrap) {
                if e.id() == a.id() {
                    after = true;
                    continue;
                }
                if !after {
                    continue;
                }
                if e.value().name() == "a" {
                    if let Some((VbLink::Member { .. }, _)) = href_link(base, e) {
                        return Some(visible_text(e).trim().to_string());
                    }
                }
                // vB 3: <span style="cursor:pointer" onclick="window.open('member.php?u=5', '_self')">name</span>
                if e.value().attr("onclick").is_some_and(|o| o.contains("member.php")) {
                    return Some(visible_text(e).trim().to_string());
                }
            }
            None
        });
        threads.push(ThreadSummary { id: tid, title, path, author: author.filter(|n| !n.is_empty()) });
    }
    if threads.is_empty() {
        // Custom vB 2 era theme: <td class="firstalt"><div><a href="showthread.php?threadid=N">Title</a>
        // (page links have class "multi"); starter in the next <div class="small"><a member.php…>.
        for cell in root.select(&sel("td.firstalt, td.secondalt, td.alt1, td.alt2")) {
            let Some(a) = cell.select(&sel("div > a[href]")).find(|a| {
                a.value().attr("class").is_none_or(|c| !c.contains("multi"))
                    && matches!(href_link(base, *a), Some((VbLink::Thread { page: 1, .. }, _)))
            }) else {
                continue;
            };
            let Some((VbLink::Thread { id: tid, .. }, abs)) = href_link(base, a) else { continue };
            let title = visible_text(a).trim().to_string();
            if title.is_empty() || threads.iter().any(|t: &ThreadSummary| t.id == tid) {
                continue;
            }
            let author = cell
                .select(&sel("div.small a[href*='member.php']"))
                .next()
                .map(|e| visible_text(e).trim().to_string())
                .filter(|n| !n.is_empty());
            threads.push(ThreadSummary { id: tid, title, path: vb_page1_path(&abs), author });
        }
    }
    Some(ForumPage { forum, parents, page, total_pages, threads })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(vb_date("03-23-2004", false).as_deref(), Some("2004-03-23T00:00:00"));
        assert_eq!(vb_date("02-13-2011, 10:45 PM", false).as_deref(), Some("2011-02-13T22:45:00"));
        assert_eq!(vb_date("Tue, Jun-24-2003, 02:49:59 AM", false).as_deref(), Some("2003-06-24T02:49:59"));
        assert_eq!(vb_date("24th June 2008, 10:45", false).as_deref(), Some("2008-06-24T10:45:00"));
        assert_eq!(vb_date("June 24th, 2008, 10:45 PM", false).as_deref(), Some("2008-06-24T22:45:00"));
        assert_eq!(vb_date("05-06-2008, 22:45", true).as_deref(), Some("2008-06-05T22:45:00"));
        assert_eq!(vb_date("24.06.2008, 22:45", false).as_deref(), Some("2008-06-24T22:45:00"));
        assert_eq!(vb_date("Today, 10:45 PM", false), None);
        assert_eq!(vb_date("04-17-2003, 01:26 AM by GoranAgar", false).as_deref(), Some("2003-04-17T01:26:00"));
        assert_eq!(vb_date("Dec 27, 2011, 05:59 PM", false).as_deref(), Some("2011-12-27T17:59:00"));
        assert!(numeric_day_first("24-06-2008, 22:45"));
        assert!(!numeric_day_first("06-24-2008, 10:45 PM"));
    }

    #[test]
    fn pages() {
        assert_eq!(page_of("Page 2 of 5"), Some((2, 5)));
        assert_eq!(page_of("Results 1 to 7 of 7"), None);
        assert_eq!(script_dir("http://www.m3forum.net/m3forum/showthread.php?t=1"), "/m3forum/");
        assert_eq!(script_dir("https://f.example/10-board/12-x.html"), "/");
    }
}
