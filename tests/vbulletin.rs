//! Parser tests against hand-made vBulletin 3 and 4 pages (made-up content, real markup structure).

use forumark::model::Page;
use forumark::parse::{Software, parse_page};
use forumark::wayback::capture_key;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn vb3_thread_page() {
    let url = "http://www.example.com/forum/showthread.php?t=4410&page=2";
    let Page::Thread(t) = parse_page(&fixture("vb3_thread.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.path.as_str()), (4410, "Brake fade on track days", "/forum/showthread.php?t=4410"));
    assert_eq!((t.page, t.total_pages), (2, 3));
    let crumbs: Vec<_> = t.forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str())).collect();
    assert_eq!(crumbs, vec![(3, "Cars", "/forum/forumdisplay.php?f=3"), (17, "Track Days", "/forum/forumdisplay.php?f=17")]);
    assert_eq!(t.posts.len(), 2);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (90001, Some(512), "pedalbox"));
    // 24-06-2008: the day comes first on this forum.
    assert_eq!(p.posted_at.as_deref(), Some("2008-06-24T22:45:00"));
    assert!(p.body_html.contains("this guide") && !p.body_html.contains("signature"));
    assert_eq!(p.attachments.len(), 1);
    assert_eq!((p.attachments[0].id, p.attachments[0].path.as_str()), (Some(777), "/forum/attachment.php?attachmentid=777"));
    let g = &t.posts[1];
    assert_eq!((g.author.id, g.author.name.as_str()), (None, "ghostdriver"));
    assert_eq!(g.posted_at.as_deref(), Some("2008-06-25T08:01:00"));
}

#[test]
fn vb4_thread_page() {
    let url = "https://forums.example.com/showthread.php/2301-Night-sky-over-the-lake";
    let Page::Thread(t) = parse_page(&fixture("vb4_thread.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str()), (2301, "Night sky over the lake"));
    assert_eq!(t.path, "/showthread.php/2301-Night-sky-over-the-lake");
    assert_eq!((t.page, t.total_pages), (1, 2));
    assert_eq!(t.forums.iter().map(|f| f.id).collect::<Vec<_>>(), vec![5, 41]);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (88001, Some(49877), "Starling"));
    assert_eq!(p.posted_at.as_deref(), Some("2012-03-23T22:45:00"));
    assert!(p.body_html.starts_with("Thirty seconds") && !p.body_html.contains("blockquote"));
    let g = &t.posts[1];
    assert_eq!((g.author.id, g.author.name.as_str(), g.posted_at.as_deref()), (None, "Visitor", None));
}

#[test]
fn vb4_forum_page() {
    let url = "https://forums.example.com/forumdisplay.php/41-Landscapes/page3";
    let Page::Forum(f) = parse_page(&fixture("vb4_forum.html"), url, Software::Vbulletin).unwrap().unwrap() else { panic!("forum") };
    assert_eq!((f.forum.id, f.forum.title.as_str(), f.forum.path.as_str()), (41, "Landscapes", "/forumdisplay.php/41-Landscapes/"));
    assert_eq!((f.page, f.total_pages), (3, 9));
    assert_eq!(f.parents.iter().map(|p| p.id).collect::<Vec<_>>(), vec![5]);
    let t: Vec<_> = f.threads.iter().map(|t| (t.id, t.title.as_str(), t.author.as_deref())).collect();
    assert_eq!(t, vec![(2301, "Night sky over the lake", Some("Starling")), (2299, "Tripods", None)]);
}

#[test]
fn vb_capture_keys() {
    let k = |u: &str| capture_key(u);
    assert_eq!(k("http://f.example/forum/showthread.php?t=4410&page=2").as_deref(), Some("/threads/4410/page-2"));
    assert_eq!(k("http://f.example/forum/showthread.php?s=abc&t=4410").as_deref(), Some("/threads/4410"));
    assert_eq!(k("http://f.example/forum/showthread.php?p=90001").as_deref(), Some("/posts/90001"));
    assert_eq!(k("http://f.example/forum/showthread.php?t=4410&mode=threaded"), None);
    assert_eq!(k("http://f.example/forum/showpost.php?p=90001&postcount=11"), None);
    assert_eq!(k("https://f.example/showthread.php/2301-Night-sky/page2").as_deref(), Some("/threads/2301/page-2"));
    assert_eq!(k("https://f.example/forumdisplay.php?f=41&order=desc&sort=lastpost"), None);
    assert_eq!(k("https://f.example/forumdisplay.php?f=41&page=3").as_deref(), Some("/forums/41/page-3"));
    assert_eq!(k("https://forums.hexus.net/general-discussion/138834-scan2hexus-guide-2.html").as_deref(), Some("/threads/138834/page-2"));
    assert_eq!(k("https://f.example/member.php?u=5"), None);
}
