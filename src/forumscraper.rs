//! Import threads saved by [forumscraper](https://github.com/TUVIMEN/forumscraper): one JSON
//! file per thread with every post (`format_version` like `vbulletin-3+-thread`,
//! `xenforo-2+-thread`, ...). Fans use it to back up forums before they close, so a backup
//! like that can be imported in minutes instead of fetching every page from the Wayback Machine.
//!
//! Each thread becomes thread pages of `per_page` posts, numbered like the original forum's
//! pages. Boards come from the thread's address (`/forum/general/off-topic/123-title` →
//! `/forum/general/off-topic`) with names from the file's breadcrumb trail.

use anyhow::{Context, Result};
use scraper::Html;
use serde::Deserialize;

use crate::model::{Forum, Post, ThreadPage, User};
use crate::parse::xenforo::visible_text;
use crate::urls::vanilla_category_id;

#[derive(Deserialize)]
struct Thread {
    #[serde(default)]
    format_version: String,
    url: String,
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    path: Vec<String>,
    #[serde(default)]
    posts: Vec<RawPost>,
}

#[derive(Deserialize)]
struct RawPost {
    id: i64,
    #[serde(default)]
    date: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    user: RawUser,
}

#[derive(Deserialize, Default)]
struct RawUser {
    #[serde(default)]
    link: String,
    #[serde(default)]
    name: String,
}

/// The thread's original URL (without page number), its thread pages, and the `per_page`
/// used. `None` when the JSON is not a forumscraper thread.
pub fn thread_pages(json: &str, per_page: usize, skip_crumbs: usize) -> Result<Option<(String, Vec<ThreadPage>)>> {
    let v: serde_json::Value = serde_json::from_str(json).context("not JSON")?;
    if !v.get("format_version").and_then(|f| f.as_str()).is_some_and(|f| f.ends_with("-thread")) {
        return Ok(None);
    }
    let t: Thread = serde_json::from_value(v).context("unexpected forumscraper thread layout")?;
    let _ = &t.format_version;
    let Some(path) = url_path(&t.url) else { return Ok(None) };
    let forums = boards(&path, &t.path, skip_crumbs);
    let mut posts: Vec<Post> = t.posts.iter().map(post).collect();
    // Same post twice (a scraper retry) would break the page numbering.
    let mut seen = std::collections::HashSet::new();
    posts.retain(|p| seen.insert(p.id));
    if posts.is_empty() {
        return Ok(None);
    }
    let per_page = per_page.max(1);
    let total = posts.len().div_ceil(per_page) as u32;
    let title = if t.title.trim().is_empty() { format!("Thread {}", t.id) } else { t.title.trim().to_string() };
    let pages = posts
        .chunks(per_page)
        .enumerate()
        .map(|(i, chunk)| ThreadPage {
            thread_id: t.id,
            title: title.clone(),
            path: path.clone(),
            forums: forums.clone(),
            page: i as u32 + 1,
            total_pages: total,
            posts: chunk.to_vec(),
        })
        .collect();
    Ok(Some((t.url, pages)))
}

fn url_path(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let p = u.path().trim_end_matches('/');
    (!p.is_empty()).then(|| p.to_string())
}

/// Boards from the breadcrumb trail (after the first `skip_crumbs` entries, e.g. "Home" and the
/// site's name). Ids come from the chain of names, because some forums (vBulletin 5/6) use the
/// same folder name for different sections. Addresses come from the thread's folders, matched
/// from the end; boards without a folder of their own get their parent's address.
fn boards(thread_path: &str, crumbs: &[String], skip_crumbs: usize) -> Vec<Forum> {
    let segs: Vec<&str> = thread_path.trim_matches('/').split('/').collect();
    let names: Vec<&str> = crumbs.iter().skip(skip_crumbs).map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    // Folders between the site's root folder (`/forum/`) and the thread itself.
    let folders: Vec<&str> = if segs.len() >= 3 { segs[1..segs.len() - 1].to_vec() } else { Vec::new() };
    let root = segs.first().copied().unwrap_or("");
    let mut out: Vec<Forum> = Vec::new();
    let mut chain = String::new();
    let offset = folders.len() as isize - names.len() as isize;
    for (i, name) in names.iter().enumerate() {
        chain.push('/');
        chain.push_str(name);
        let fi = i as isize + offset;
        let path = if fi >= 0 {
            format!("/{root}/{}", folders[..=fi as usize].join("/"))
        } else {
            out.last().map(|f: &Forum| f.path.clone()).unwrap_or_else(|| format!("/{root}"))
        };
        let parent_id = out.last().map(|f| f.id);
        out.push(Forum { id: vanilla_category_id(&chain), title: name.to_string(), path, parent_id });
    }
    out
}

fn post(p: &RawPost) -> Post {
    let body = Html::parse_fragment(&p.content);
    let posted_at = chrono::DateTime::parse_from_rfc3339(p.date.trim())
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc).to_rfc3339());
    let name = if p.user.name.trim().is_empty() { "Guest".to_string() } else { p.user.name.trim().to_string() };
    Post {
        id: p.id,
        author: User { id: member_id(&p.user.link), name },
        posted_at,
        body_html: p.content.trim().to_string(),
        body_text: visible_text(body.root_element()),
        attachments: Vec::new(),
    }
}

/// `https://forum.example.com/member/6783-name` → 6783 (also `/members/name.6783/`).
fn member_id(link: &str) -> Option<i64> {
    let last = link.trim_end_matches('/').rsplit('/').next()?;
    let digits: String = last
        .split(['-', '.'])
        .find(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))?
        .to_string();
    digits.parse().ok().filter(|&n: &i64| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"format_version":"vbulletin-3+-thread","url":"https://forum.example.com/forum/general/off-topic/1001-lantern-night","id":1001,"title":"Lantern night","path":["Home","Example","General","Off-Topic"],
      "posts":[
        {"date":"2016-11-09T17:18:00-08:00","id":1001,"content":"First <b>post</b>","user":{"link":"https://forum.example.com/member/6783-wren","name":"wren"}},
        {"date":"2016-11-10T01:00:00-08:00","id":1002,"content":"Reply one","user":{"link":"","name":""}},
        {"date":"2016-11-11T01:00:00-08:00","id":1003,"content":"Reply two","user":{"link":"https://forum.example.com/member/12-tamsin","name":"tamsin"}},
        {"date":"2016-11-11T01:00:00-08:00","id":1003,"content":"Reply two","user":{"link":"https://forum.example.com/member/12-tamsin","name":"tamsin"}}
      ]}"#;

    #[test]
    fn forumscraper_thread_becomes_pages() {
        let (url, pages) = thread_pages(SAMPLE, 2, 2).unwrap().unwrap();
        assert_eq!(url, "https://forum.example.com/forum/general/off-topic/1001-lantern-night");
        assert_eq!(pages.len(), 2, "3 distinct posts, 2 per page");
        let p1 = &pages[0];
        assert_eq!((p1.thread_id, p1.title.as_str(), p1.path.as_str()), (1001, "Lantern night", "/forum/general/off-topic/1001-lantern-night"));
        assert_eq!((p1.page, p1.total_pages, pages[1].page), (1, 2, 2));
        let trail: Vec<_> = p1.forums.iter().map(|f| (f.title.as_str(), f.path.as_str())).collect();
        assert_eq!(trail, vec![("General", "/forum/general"), ("Off-Topic", "/forum/general/off-topic")]);
        assert_eq!(p1.forums[1].parent_id, Some(p1.forums[0].id));
        // vBulletin 5: generic folders shared by sections with different names.
        let a = boards("/forum/main-category/main-forum/wod/vtm/12-x", &["Home".into(), "OP".into(), "White Wolf Worlds".into(), "WoD".into(), "VtM".into()], 2);
        let b = boards("/forum/main-category/main-forum/scion/13-y", &["Home".into(), "OP".into(), "Onyx Path Worlds".into(), "Scion".into()], 2);
        assert_eq!((a[0].title.as_str(), a[0].path.as_str()), ("White Wolf Worlds", "/forum/main-category/main-forum"));
        assert_ne!(a[0].id, b[0].id, "same folder, different section");
        assert_eq!(a[2].path, "/forum/main-category/main-forum/wod/vtm");
        let op = &p1.posts[0];
        assert_eq!((op.id, op.author.id, op.author.name.as_str()), (1001, Some(6783), "wren"));
        assert_eq!(op.posted_at.as_deref(), Some("2016-11-10T01:18:00+00:00"));
        assert_eq!(op.body_text, "First post");
        assert_eq!((p1.posts[1].author.id, p1.posts[1].author.name.as_str()), (None, "Guest"));
        assert_eq!(pages[1].posts.len(), 1);
    }

    #[test]
    fn other_json_is_ignored() {
        assert!(thread_pages(r#"{"format_version":"vbulletin-3+-forum","url":"x","id":1}"#, 15, 1).unwrap().is_none());
        assert!(thread_pages(r#"{"a":1}"#, 15, 1).unwrap().is_none());
        assert_eq!(member_id("https://x/members/sam.42/"), Some(42));
    }
}
