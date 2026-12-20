//! Parser tests against hand-made Vanilla Forums pages (made-up content, real markup structure).

use forumark::model::Page;
use forumark::parse::{Software, parse_page};
use forumark::urls::{VANILLA_FIRST_POST, vanilla_category_id};
use forumark::wayback::capture_key;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn vanilla_discussion_page() {
    let url = "https://forums.example.com/game/discussion/5120/lantern-room-puzzle-hints";
    let Page::Thread(t) = parse_page(&fixture("vanilla_thread.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str()), (5120, "Lantern room puzzle hints"));
    assert_eq!(t.path, "/game/discussion/5120/lantern-room-puzzle-hints");
    assert_eq!((t.page, t.total_pages), (1, 3));
    let crumbs: Vec<_> = t.forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str(), f.parent_id)).collect();
    let (help, puzzles) = (vanilla_category_id("help"), vanilla_category_id("puzzles"));
    assert_eq!(crumbs, vec![(help, "Help", "/game/categories/help", None), (puzzles, "Puzzles & Riddles", "/game/categories/puzzles", Some(help))]);
    assert_eq!(t.posts.len(), 3);
    let op = &t.posts[0];
    assert_eq!((op.id, op.author.id, op.author.name.as_str()), (VANILLA_FIRST_POST + 5120, Some(94), "Wren"));
    assert_eq!(op.posted_at.as_deref(), Some("2024-03-03T21:15:00+00:00"));
    assert!(op.body_text.contains("mirror room"));
    let r = &t.posts[1];
    assert_eq!((r.id, r.author.id, r.author.name.as_str()), (88001, Some(331), "tamsin"));
    assert!(r.body_html.contains("the guide") && !r.body_html.contains("signature"), "no signature");
    let g = &t.posts[2];
    assert_eq!((g.id, g.author.id, g.author.name.as_str()), (88002, None, "Deleted User"));
    // Page 2 of the same thread: the page number comes from the address when the pager says 1.
    let Page::Thread(t2) = parse_page(&fixture("vanilla_thread.html"), &format!("{url}/p2"), Software::Vanilla).unwrap().unwrap() else { panic!() };
    assert_eq!(t2.thread_id, 5120);
}

#[test]
fn vanilla_category_page() {
    let url = "https://forums.example.com/game/categories/puzzles/p2";
    let Page::Forum(f) = parse_page(&fixture("vanilla_category.html"), url, Software::Auto).unwrap().unwrap() else { panic!("forum") };
    assert_eq!((f.forum.id, f.forum.title.as_str(), f.forum.path.as_str()), (vanilla_category_id("puzzles"), "Puzzles & Riddles", "/game/categories/puzzles"));
    assert_eq!(f.forum.parent_id, Some(vanilla_category_id("help")));
    assert_eq!((f.page, f.total_pages), (2, 9));
    let rows: Vec<_> = f.threads.iter().map(|t| (t.id, t.title.as_str(), t.path.as_str())).collect();
    assert_eq!(rows, vec![
        (5120, "Lantern room puzzle hints", "/game/discussion/5120/lantern-room-puzzle-hints"),
        (5007, "Clock tower gears", "/game/discussion/5007/clock-tower-gears"),
    ]);
}

#[test]
fn vanilla_queue_keys() {
    let k = |u: &str| capture_key(u);
    assert_eq!(k("https://forums.example.com/game/discussion/5120/lantern"), Some("/threads/5120".into()));
    assert_eq!(k("https://forums.example.com/game/discussion/5120/lantern/p3"), Some("/threads/5120/page-3".into()));
    assert_eq!(k("https://forums.example.com/game/discussion/comment/88001"), Some("/posts/88001".into()));
    assert_eq!(k("https://forums.example.com/game/discussion/5120/lantern?sort=new"), None);
    let c = vanilla_category_id("puzzles");
    assert_eq!(k("https://forums.example.com/game/categories/puzzles/p2"), Some(format!("/forums/{c}/page-2")));
    // XenForo addresses keep their own keys.
    assert_eq!(k("https://f.example/threads/hello.12/"), Some("/threads/12".into()));
}

#[test]
fn vanilla_author_after_picture_link() {
    // Arc Games' theme: a picture-only profile link with data-userid comes before the name.
    let html = fixture("vanilla_thread.html").replace(
        r#"<span class="Author"><a href="/game/profile/tamsin" class="Username js-userCard" data-userid="331">tamsin</a></span>"#,
        r#"<span class="Author"><a title="tamsin" href="/game/profile/tamsin" class="PhotoWrap js-userCard" data-userid="331"><img src="x.jpg" alt="tamsin"></a><a href="/game/profile/tamsin" class="Username">tamsin</a></span>"#,
    );
    let url = "https://forums.example.com/game/discussion/5120/lantern-room-puzzle-hints";
    let Page::Thread(t) = parse_page(&html, url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    let r = &t.posts[1];
    assert_eq!((r.author.id, r.author.name.as_str()), (Some(331), "tamsin"));
}

#[test]
fn vanilla_logo_heading_is_not_the_title() {
    // Elder Scrolls Online's theme: the site logo is an earlier <h1 class="Logo">.
    let html = fixture("vanilla_thread.html")
        .replacen(r#"<div class="Breadcrumbs""#, r#"<h1 class="Logo"><a href="/">Elder Scrolls Online</a></h1><div class="Breadcrumbs""#, 1)
        .replace(r#"<div class="PageTitle">"#, "<div>")
        .replace("<h1>Lantern room puzzle hints", r#"<h1 class="H">Lantern room &amp;amp; puzzle hints"#);
    let url = "https://forums.example.com/game/discussion/5120/lantern-room-puzzle-hints";
    let Page::Thread(t) = parse_page(&html, url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    // ...and escapes titles twice.
    assert_eq!(t.title, "Lantern room & puzzle hints");
}
