//! Import a Discourse forum saved as a SQLite file of topic JSON, as in the public War Thunder
//! forum backup (archive.org item `war-thunder-forum-archive-2026-12`): a table
//! `topics(id, data)` with each topic's `/t/<id>.json` answer and a table
//! `categories(id, name, slug, parent_category_id)`.
//!
//! Ids and pages match what the Discourse parser makes of the forum's crawler pages
//! (`parse::discourse`): post id = topic × 100 000 + post number, 20 posts per page counted
//! along the topic's post stream. So a Wayback import of the same forum fills in the pages a
//! backup lacks (a topic JSON only holds its first ~20 posts) and the two merge cleanly.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use scraper::Html;
use serde::Deserialize;

use crate::model::{Forum, Post, ThreadPage, User};
use crate::parse::xenforo::visible_text;
use crate::urls::discourse_post_id;

/// Posts per page on Discourse's crawler pages.
pub const PER_PAGE: usize = 20;

#[derive(Deserialize)]
struct Topic {
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    category_id: Option<i64>,
    #[serde(default)]
    archetype: String,
    #[serde(default)]
    post_stream: Stream,
}

#[derive(Deserialize, Default)]
struct Stream {
    #[serde(default)]
    posts: Vec<RawPost>,
    #[serde(default)]
    stream: Vec<i64>,
}

#[derive(Deserialize)]
struct RawPost {
    id: i64,
    post_number: i64,
    #[serde(default)]
    username: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    cooked: String,
    #[serde(default)]
    post_type: Option<i64>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    deleted_at: Option<String>,
    #[serde(default)]
    user_deleted: bool,
}

#[derive(Clone)]
struct Category {
    name: String,
    slug: String,
    parent: Option<i64>,
}

/// The backup file: categories loaded once, topics read one by one.
pub struct Backup {
    conn: Connection,
    categories: HashMap<i64, Category>,
}

impl Backup {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", path.display()))?;
        let mut categories = HashMap::new();
        {
            let mut q = conn.prepare("SELECT id, name, slug, parent_category_id FROM categories")?;
            let rows = q.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, Category { name: r.get(1)?, slug: r.get::<_, Option<String>>(2)?.unwrap_or_default(), parent: r.get(3)? }))
            })?;
            for row in rows {
                let (id, c) = row?;
                categories.insert(id, c);
            }
        }
        Ok(Self { conn, categories })
    }

    /// Calls `f` with each topic's thread pages (only pages that have posts in the backup).
    pub fn for_each_topic(&self, mut f: impl FnMut(Vec<ThreadPage>) -> Result<()>) -> Result<u64> {
        let mut q = self.conn.prepare("SELECT data FROM topics ORDER BY id")?;
        let mut rows = q.query([])?;
        let mut skipped = 0;
        while let Some(row) = rows.next()? {
            let data: String = row.get(0)?;
            match self.thread_pages(&data) {
                Ok(pages) if !pages.is_empty() => f(pages)?,
                _ => skipped += 1,
            }
        }
        Ok(skipped)
    }

    /// Category trail, outermost first, with Discourse's own addresses (`/c/parent/child/10`).
    fn trail(&self, id: Option<i64>) -> Vec<Forum> {
        let mut chain = Vec::new();
        let mut cur = id;
        while let Some(c) = cur {
            if chain.iter().any(|(i, _)| *i == c) || chain.len() > 8 {
                break;
            }
            let Some(cat) = self.categories.get(&c) else { break };
            chain.push((c, cat.clone()));
            cur = cat.parent;
        }
        chain.reverse();
        let mut out: Vec<Forum> = Vec::new();
        let mut slugs: Vec<String> = Vec::new();
        for (id, c) in chain {
            slugs.push(if c.slug.is_empty() { id.to_string() } else { c.slug.clone() });
            out.push(Forum { id, title: c.name.trim().to_string(), path: format!("/c/{}/{id}", slugs.join("/")), parent_id: out.last().map(|f| f.id) });
        }
        out
    }

    pub fn thread_pages(&self, json: &str) -> Result<Vec<ThreadPage>> {
        let t: Topic = serde_json::from_str(json).context("unexpected topic layout")?;
        if t.archetype == "private_message" {
            return Ok(Vec::new());
        }
        let forums = self.trail(t.category_id);
        Ok(pages(&t, forums))
    }
}

fn pages(t: &Topic, forums: Vec<Forum>) -> Vec<ThreadPage> {
    let index: HashMap<i64, usize> = t.post_stream.stream.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let stream_len = t.post_stream.stream.len().max(t.post_stream.posts.len());
    let total = stream_len.div_ceil(PER_PAGE).max(1) as u32;
    let title = if t.title.trim().is_empty() { format!("Topic {}", t.id) } else { t.title.trim().to_string() };
    let slug = if t.slug.is_empty() { "topic" } else { &t.slug };
    let path = format!("/t/{slug}/{}", t.id);
    let mut by_page: std::collections::BTreeMap<u32, Vec<Post>> = Default::default();
    for (i, p) in t.post_stream.posts.iter().enumerate() {
        // Regular and moderator posts (types 1 and 2, e.g. official news); no "closed the
        // topic" notes (3), whispers (4) or deleted posts.
        if !matches!(p.post_type.unwrap_or(1), 1 | 2) || p.hidden || p.deleted_at.is_some() || p.user_deleted {
            continue;
        }
        let pos = index.get(&p.id).copied().unwrap_or(i);
        let page = (pos / PER_PAGE) as u32 + 1;
        let frag = Html::parse_fragment(&p.cooked);
        let posted_at = DateTime::parse_from_rfc3339(&p.created_at).ok().map(|d| d.with_timezone(&Utc).to_rfc3339());
        let name = p.username.trim();
        by_page.entry(page).or_default().push(Post {
            id: discourse_post_id(t.id, p.post_number),
            author: User { id: None, name: if name.is_empty() { "Guest".into() } else { name.to_string() } },
            posted_at,
            body_html: p.cooked.trim().to_string(),
            body_text: visible_text(frag.root_element()),
            attachments: Vec::new(),
        });
    }
    by_page
        .into_iter()
        .map(|(page, posts)| ThreadPage {
            thread_id: t.id,
            title: title.clone(),
            path: path.clone(),
            forums: forums.clone(),
            page,
            total_pages: total.max(page),
            posts,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup() -> (tempfile::TempDir, Backup) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.db");
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE categories (id INTEGER PRIMARY KEY, name TEXT, slug TEXT, parent_category_id INTEGER, topic_count INTEGER, data TEXT);
             CREATE TABLE topics (id INTEGER PRIMARY KEY, data TEXT);
             INSERT INTO categories VALUES (4, 'Vehicles', 'vehicles', NULL, 0, '{}'), (9, 'Ground', 'ground', 4, 0, '{}');",
        )
        .unwrap();
        // 25 posts in the stream; the backup only has the first page (posts 1-20, number 7
        // deleted and number 3 a small action) and nothing else.
        let posts: Vec<String> = (1..=20)
            .map(|n| {
                let extra = match n {
                    2 => r#","post_type":2"#,
                    3 => r#","post_type":3"#,
                    7 => r#","deleted_at":"2024-01-01T00:00:00Z""#,
                    _ => "",
                };
                format!(r#"{{"id":{},"post_number":{n},"username":"user{n}","created_at":"2023-07-20T00:47:17.763Z","cooked":"<p>Post <b>{n}</b></p>"{extra}}}"#, 500 + n)
            })
            .collect();
        let stream: Vec<String> = (1..=25).map(|n| (500 + n).to_string()).collect();
        let json = format!(
            r#"{{"id":8967,"title":"Leopard 2 & friends","slug":"leopard-2","category_id":9,"archetype":"regular","post_stream":{{"posts":[{}],"stream":[{}]}}}}"#,
            posts.join(","),
            stream.join(",")
        );
        c.execute("INSERT INTO topics VALUES (8967, ?1)", [json]).unwrap();
        c.execute("INSERT INTO topics VALUES (1, ?1)", [r#"{"id":1,"title":"PM","archetype":"private_message","post_stream":{"posts":[]}}"#]).unwrap();
        drop(c);
        let b = Backup::open(&path).unwrap();
        (dir, b)
    }

    #[test]
    fn topic_becomes_first_page_with_category_trail() {
        let (_d, b) = backup();
        let mut all = Vec::new();
        let skipped = b.for_each_topic(|p| Ok(all.extend(p))).unwrap();
        assert_eq!(skipped, 1, "private message left out");
        assert_eq!(all.len(), 1);
        let tp = &all[0];
        assert_eq!((tp.thread_id, tp.title.as_str(), tp.path.as_str()), (8967, "Leopard 2 & friends", "/t/leopard-2/8967"));
        assert_eq!((tp.page, tp.total_pages), (1, 2));
        let trail: Vec<_> = tp.forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str(), f.parent_id)).collect();
        assert_eq!(trail, vec![(4, "Vehicles", "/c/vehicles/4", None), (9, "Ground", "/c/vehicles/ground/9", Some(4))]);
        assert_eq!(tp.posts.len(), 18, "small action and deleted post left out");
        let p = &tp.posts[0];
        assert_eq!((p.id, p.author.name.as_str()), (8967 * 100_000 + 1, "user1"));
        assert_eq!(p.posted_at.as_deref(), Some("2023-07-20T00:47:17.763+00:00"));
        assert_eq!(p.body_text.trim(), "Post 1");
    }
}
