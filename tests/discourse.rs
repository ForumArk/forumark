//! Parser tests against hand-made Discourse crawler pages (made-up content, real markup structure).

use forumark::model::Page;
use forumark::parse::{Software, parse_page};
use forumark::urls::discourse_post_id;
use forumark::wayback::capture_key;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn discourse_topic_page() {
    let url = "https://forum.example.com/t/best-riff-of-season-3/4512?page=2";
    let Page::Thread(t) = parse_page(&fixture("discourse_topic.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.path.as_str()), (4512, "Best riff of season 3", "/t/best-riff-of-season-3/4512"));
    assert_eq!((t.page, t.total_pages), (2, 3));
    let crumbs: Vec<_> = t.forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str(), f.parent_id)).collect();
    assert_eq!(crumbs, vec![(5, "Shows", "/c/shows/5", None), (12, "Movie Talk", "/c/shows/movie-talk/12", Some(5))]);
    assert_eq!(t.posts.len(), 2);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (discourse_post_id(4512, 21), None, "gypsy"));
    assert_eq!(p.posted_at.as_deref(), Some("2023-04-19T21:06:21+00:00"));
    assert!(p.body_html.contains("list"));
}

#[test]
fn discourse_old_noscript_page() {
    let url = "https://forum.example.com/t/tank-turret-bug/1974";
    let Page::Thread(t) = parse_page(&fixture("discourse_topic_old.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.page, t.total_pages), (1974, "Tank turret bug", 1, 1));
    assert_eq!(t.posts.len(), 1);
    assert_eq!((t.posts[0].id, t.posts[0].author.name.as_str()), (discourse_post_id(1974, 1), "70242574"));
}

#[test]
fn discourse_category_page() {
    let url = "https://forum.example.com/c/shows/movie-talk/12?page=1";
    let Page::Forum(f) = parse_page(&fixture("discourse_category.html"), url, Software::Discourse).unwrap().unwrap() else { panic!("forum") };
    assert_eq!((f.forum.id, f.forum.title.as_str(), f.forum.path.as_str()), (12, "Movie Talk", "/c/shows/movie-talk/12"));
    // ?page=1 is the second page (category pages count from 0).
    assert_eq!((f.page, f.total_pages), (2, 3));
    let t: Vec<_> = f.threads.iter().map(|t| (t.id, t.title.as_str(), t.author.as_deref())).collect();
    assert_eq!(t, vec![(4512, "Best riff of season 3", Some("gypsy")), (4400, "Season 3 list", None)]);
}

#[test]
fn discourse_capture_keys() {
    let k = |u: &str| capture_key(u);
    assert_eq!(k("https://forum.example.com/t/best-riff/4512").as_deref(), Some("/threads/4512"));
    assert_eq!(k("https://forum.example.com/t/best-riff/4512?page=3").as_deref(), Some("/threads/4512/page-3"));
    assert_eq!(k("https://forum.example.com/t/best-riff/4512/22").as_deref(), Some("/posts/451200022"));
    assert_eq!(k("https://forum.example.com/t/best-riff/4512?u=someone"), None);
    assert_eq!(k("https://forum.example.com/c/shows/movie-talk/12?page=1").as_deref(), Some("/forums/12/page-2"));
    assert_eq!(k("https://forum.example.com/t/best-riff/4512/1.md"), None);
}
