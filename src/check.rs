//! `forumark check`: look for signs that posts were lost or read wrongly, before publishing.
//!
//! None of these signs is proof: merged threads, deleted posts and odd dates exist on real
//! forums. A few are normal, so every sign has its own limit; above it, something in the
//! import is probably broken.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

const EXAMPLES: usize = 5;

pub struct Finding {
    /// What was found, for people.
    pub what: &'static str,
    pub count: u64,
    /// Out of how many.
    pub of: u64,
    /// Percentage above which this is a problem and not just a remark.
    pub limit: f64,
    /// Thread ids to look at.
    pub examples: Vec<i64>,
}

impl Finding {
    fn new(what: &'static str, limit: f64) -> Self {
        Finding { what, count: 0, of: 0, limit, examples: Vec::new() }
    }

    fn seen(&mut self, bad: bool, thread: i64) {
        self.of += 1;
        if bad {
            self.count += 1;
            if self.examples.len() < EXAMPLES && self.examples.last() != Some(&thread) {
                self.examples.push(thread);
            }
        }
    }

    pub fn percent(&self) -> f64 {
        if self.of == 0 { 0.0 } else { self.count as f64 * 100.0 / self.of as f64 }
    }

    pub fn is_problem(&self) -> bool {
        self.count > 0 && self.percent() > self.limit
    }
}

/// UTF-8 text that was decoded as Latin-1/Windows-1252 once too often, or not decoded at all.
fn garbled(text: &str) -> bool {
    text.contains('\u{FFFD}')
        || ["Ã©", "Ã¨", "Ã¼", "Ã¶", "Ã¤", "Ã±", "Ã¡", "Ã³", "â€™", "â€œ", "â€“", "â€¦"].iter().any(|m| text.contains(m))
}

pub fn check(db: &Path) -> Result<Vec<Finding>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    check_conn(&conn)
}

fn check_conn(conn: &Connection) -> Result<Vec<Finding>> {
    let mut no_posts = Finding::new("threads whose page was downloaded, but without a single post", 0.1);
    let mut no_opening = Finding::new("threads whose first page was downloaded, but starts with somebody else's post", 2.0);
    let mut garbled_titles = Finding::new("thread titles with garbled letters", 0.1);
    let mut short_page = Finding::new("longer threads whose first page has fewer posts than the others", 5.0);
    let mut no_title = Finding::new("threads without a title", 0.1);
    let mut no_board = Finding::new("threads without a board", 5.0);
    let mut empty = Finding::new("posts without any text or picture", 1.0);
    let mut garbled_posts = Finding::new("posts with garbled letters", 1.0);
    let mut no_date = Finding::new("posts without a date", 1.0);
    let mut odd_date = Finding::new("posts dated before 1990 or in the future", 0.1);
    let mut no_author = Finding::new("posts without an author name", 0.1);

    // First pages we know were read. Archives imported from elsewhere have no such list.
    let has_queue = conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'wayback_queue'", [], |r| r.get::<_, i64>(0))? > 0;
    let mut read: HashSet<i64> = HashSet::new();
    if has_queue {
        let mut st = conn.prepare("SELECT key FROM wayback_queue WHERE status = 'ok' AND key LIKE '/threads/%'")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            // "/threads/12"; later pages have another part behind the id.
            if let Ok(id) = r.get_ref(0)?.as_str()?["/threads/".len()..].parse() {
                read.insert(id);
            }
        }
    }

    // Who wrote the first post we have on page 1, per thread.
    let mut opening: HashMap<i64, String> = HashMap::new();
    let mut with_posts: HashSet<i64> = HashSet::new();
    let mut on_first: HashMap<i64, u32> = HashMap::new();
    let latest = (chrono::Utc::now() + chrono::Duration::days(2)).format("%Y-%m-%d").to_string();
    let mut st = conn.prepare("SELECT thread_id, page, author_name, posted_at, body_text, body_html FROM posts ORDER BY thread_id, page, position")?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let thread: i64 = r.get(0)?;
        let page: i64 = r.get(1)?;
        let author = r.get_ref(2)?.as_str()?;
        if page == 1 {
            *on_first.entry(thread).or_default() += 1;
        }
        if with_posts.insert(thread) && page == 1 {
            opening.insert(thread, author.to_string());
        }
        let text = r.get_ref(4)?.as_str()?;
        let html = r.get_ref(5)?.as_str()?;
        no_author.seen(author.trim().is_empty(), thread);
        empty.seen(text.trim().is_empty() && !["<img", "<iframe", "<a ", "<video", "<object", "<embed", "data-"].iter().any(|t| html.contains(t)), thread);
        garbled_posts.seen(garbled(text), thread);
        let date = r.get_ref(3)?.as_str_or_null()?.filter(|d| !d.is_empty());
        no_date.seen(date.is_none(), thread);
        if let Some(d) = date {
            odd_date.seen(d < "1990" || d > latest.as_str(), thread);
        }
    }

    let mut st = conn.prepare("SELECT id, forum_id, title, author_name, total_pages FROM threads ORDER BY id")?;
    let mut rows = st.query([])?;
    let mut longer: Vec<(i64, u32)> = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let title = r.get_ref(2)?.as_str()?;
        no_title.seen(title.trim().is_empty(), id);
        garbled_titles.seen(garbled(title), id);
        no_board.seen(r.get::<_, Option<i64>>(1)?.is_none(), id);
        if read.contains(&id) {
            no_posts.seen(!with_posts.contains(&id), id);
            if r.get::<_, i64>(4)? > 1 {
                longer.push((id, on_first.get(&id).copied().unwrap_or(0)));
            }
            let starter = r.get_ref(3)?.as_str_or_null()?.map(str::trim).filter(|a| !a.is_empty());
            if let (Some(starter), true) = (starter, with_posts.contains(&id)) {
                // No post at all on page 1 counts too.
                let same = opening.get(&id).is_some_and(|a| a.trim().to_lowercase() == starter.to_lowercase());
                no_opening.seen(!same, id);
            }
        }
    }
    // The first page of a longer thread is full: it holds what most of them hold. Forums
    // sometimes changed their page size, so any count that is common enough is fine.
    let mut sizes: HashMap<u32, usize> = HashMap::new();
    longer.retain(|l| l.1 > 0);
    for (_, n) in &longer {
        *sizes.entry(*n).or_default() += 1;
    }
    if let Some((&full, _)) = sizes.iter().max_by_key(|(n, times)| (**times, **n)) {
        for (id, n) in &longer {
            short_page.seen(*n < full && sizes[n] * 5 < longer.len(), *id);
        }
    }
    Ok(vec![no_posts, no_opening, short_page, no_title, garbled_titles, no_board, empty, garbled_posts, no_date, odd_date, no_author])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_lost_and_broken_posts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id INTEGER, forum_id INTEGER, title TEXT, author_name TEXT, total_pages INTEGER DEFAULT 1);
             CREATE TABLE posts (thread_id INTEGER, page INTEGER, position INTEGER, author_name TEXT, posted_at TEXT, body_text TEXT, body_html TEXT);
             CREATE TABLE wayback_queue (key TEXT, status TEXT);
             INSERT INTO threads (id, forum_id, title, author_name) VALUES (1, 1, 'Fine', 'Ann'), (2, 1, 'No posts', 'Ann'), (3, 1, 'Opening lost', 'Ann'),
               (4, NULL, 'PokÃ©mon', NULL), (5, 1, 'Not downloaded', 'Ann'), (6, 1, 'Only page 2 read', 'Ann');
             INSERT INTO wayback_queue VALUES ('/threads/1','ok'), ('/threads/2','ok'), ('/threads/3','ok'), ('/threads/4','ok'),
               ('/threads/5','error:404'), ('/threads/6/page-2','ok');
             INSERT INTO posts VALUES (1,1,0,'ann','2015-01-01T00:00:00','hi','hi'), (1,1,1,'Bea','2015-01-01T00:00:00','','<img src=x>'),
               (3,1,0,'Bea',NULL,'reply','reply'), (4,1,0,'Bea','1970-01-01T00:00:00','',''), (6,2,0,'Bea','2015-01-01T00:00:00','donâ€™t','x');",
        )
        .unwrap();
        let found: Vec<(u64, u64, Vec<i64>)> = check_conn(&conn).unwrap().into_iter().map(|f| (f.count, f.of, f.examples)).collect();
        assert_eq!(found[0], (1, 4, vec![2])); // no posts
        assert_eq!(found[1], (1, 2, vec![3])); // opening post lost
        assert_eq!(found[3].0, 0); // title missing
        assert_eq!(found[4], (1, 6, vec![4])); // garbled title
        assert_eq!(found[5], (1, 6, vec![4])); // no board
        assert_eq!(found[6], (1, 5, vec![4])); // empty post
        assert_eq!(found[7], (1, 5, vec![6])); // garbled post
        assert_eq!(found[8], (1, 5, vec![3])); // no date
        assert_eq!(found[9], (1, 4, vec![4])); // odd date
        assert_eq!(found[10].0, 0); // author missing
    }

    #[test]
    fn finds_first_pages_that_miss_a_post() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id INTEGER, forum_id INTEGER, title TEXT, author_name TEXT, total_pages INTEGER);
             CREATE TABLE posts (thread_id INTEGER, page INTEGER, position INTEGER, author_name TEXT, posted_at TEXT, body_text TEXT, body_html TEXT);
             CREATE TABLE wayback_queue (key TEXT, status TEXT);",
        )
        .unwrap();
        // 4 misses a post, 5 has a single page, the rest are full (2 posts).
        for (id, pages, posts) in [(1, 2, 2), (2, 2, 2), (3, 3, 2), (4, 2, 1), (5, 1, 1), (6, 2, 2), (7, 2, 2)] {
            conn.execute("INSERT INTO threads VALUES (?1, 1, 't', NULL, ?2)", [id, pages]).unwrap();
            conn.execute("INSERT INTO wayback_queue VALUES ('/threads/' || ?1, 'ok')", [id]).unwrap();
            for n in 0..posts {
                conn.execute("INSERT INTO posts VALUES (?1, 1, ?2, 'Ann', '2015-01-01', 'x', 'x')", [id, n]).unwrap();
            }
        }
        let f = check_conn(&conn).unwrap().swap_remove(2);
        assert_eq!((f.count, f.of, f.examples), (1, 6, vec![4]));
    }

    #[test]
    fn a_few_oddities_are_no_problem() {
        let mut f = Finding::new("x", 1.0);
        for i in 0..200 {
            f.seen(i < 2, i);
        }
        assert!(!f.is_problem());
        f.seen(true, 201);
        assert!(f.is_problem());
    }
}
