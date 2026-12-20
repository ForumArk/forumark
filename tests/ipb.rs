//! Parser tests against hand-made IPB 2, 3 and 4 pages (made-up content,
//! real markup structure).

use forumark::model::Page;
use forumark::parse::{Software, parse_page};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn ipb2_topic_page() {
    let url = "http://www.old.example.net:80/index.php?showtopic=139&st=20";
    let Page::Thread(t) = parse_page(&fixture("ipb2_topic.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.path.as_str()), (139, "Lantern puzzles", "/index.php?showtopic=139"));
    assert_eq!((t.page, t.total_pages), (2, 3));
    let crumbs: Vec<_> = t.forums.iter().map(|f| (f.id, f.title.as_str(), f.path.as_str())).collect();
    assert_eq!(crumbs, vec![(11, "Creator Commons", "/index.php?showforum=11"), (24, "Fun & Games", "/index.php?showforum=24")]);
    assert_eq!(t.posts.len(), 2);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (1626, Some(94), "Wren"));
    assert_eq!(p.posted_at.as_deref(), Some("2007-12-02T21:34:00"));
    assert!(p.body_html.contains("mirror room") && !p.body_html.contains("coming soon"), "no signature");
    let g = &t.posts[1];
    assert_eq!((g.id, g.author.id, g.author.name.as_str()), (1630, None, "Visitor"));
    assert_eq!(g.posted_at.as_deref(), Some("2008-07-12T17:03:00"));
}

#[test]
fn ipb3_topic_page() {
    let url = "http://www.example.org:80/topic/14084-survival-meters/page-2";
    let Page::Thread(t) = parse_page(&fixture("ipb3_topic.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.path.as_str()), (14084, "Survival meters", "/topic/14084-survival-meters/"));
    assert_eq!((t.page, t.total_pages), (2, 7));
    let crumbs: Vec<_> = t.forums.iter().map(|f| f.id).collect();
    assert_eq!(crumbs, vec![76, 80]);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (127381, Some(33656), "tamsin"));
    assert_eq!(p.posted_at.as_deref(), Some("2013-09-15T10:13:02+00:00"));
    assert!(!p.body_html.contains("Signature"));
    assert_eq!(p.attachments.len(), 1);
    assert_eq!(p.attachments[0].filename, "meters.txt");
    assert_eq!(p.attachments[0].path, "/index.php?app=core&module=attach&section=attach&attach_id=555");
    let g = &t.posts[1];
    assert_eq!((g.id, g.author.id, g.author.name.as_str()), (127390, None, "OldGuest"));
    assert_eq!(g.posted_at.as_deref(), Some("2013-09-16T13:00:00"));
}

#[test]
fn ipb4_topic_page() {
    let url = "https://www.example.com/topic/14302-the-photo-booth/?page=7";
    let Page::Thread(t) = parse_page(&fixture("ipb4_topic.html"), url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.thread_id, t.title.as_str(), t.path.as_str()), (14302, "The Photo Booth", "/topic/14302-the-photo-booth/"));
    assert_eq!((t.page, t.total_pages), (7, 37));
    assert_eq!(t.forums.iter().map(|f| f.id).collect::<Vec<_>>(), vec![9, 10]);
    let p = &t.posts[0];
    assert_eq!((p.id, p.author.id, p.author.name.as_str()), (133001, Some(13169), "darcy"));
    assert_eq!(p.posted_at.as_deref(), Some("2013-10-24T18:52:58+00:00"));
    assert!(p.body_text.starts_with("New picture!") && !p.body_html.contains("sig"));
    assert_eq!(p.attachments[0].path, "/applications/core/interface/file/attachment.php?id=901");
    let g = &t.posts[1];
    assert_eq!((g.id, g.author.id, g.author.name.as_str()), (133050, None, "Wanderer"));
    assert_eq!(g.posted_at.as_deref(), Some("2013-10-25T11:20:00+00:00"));
}

#[test]
fn ipb4_forum_page() {
    let url = "https://www.example.com/forum/10-general-discussion/?page=2";
    let Page::Forum(f) = parse_page(&fixture("ipb4_forum.html"), url, Software::Auto).unwrap().unwrap() else { panic!("forum") };
    assert_eq!((f.forum.id, f.forum.title.as_str(), f.forum.path.as_str()), (10, "General Discussion", "/forum/10-general-discussion/"));
    assert_eq!(f.parents.iter().map(|p| p.id).collect::<Vec<_>>(), vec![9]);
    assert_eq!((f.page, f.total_pages), (2, 12));
    let rows: Vec<_> = f.threads.iter().map(|t| (t.id, t.title.as_str(), t.author.as_deref())).collect();
    assert_eq!(rows, vec![(43105, "To ascend or not", Some("vic")), (43200, "Favourite tunes", None)]);
}

#[test]
fn ipb_post_link_page_uses_canonical_topic() {
    let url = "http://www.example.org/topic/14084-survival-meters/page__pid__127381";
    let Page::Thread(t) = parse_page(&fixture("ipb3_topic.html"), url, Software::Ipb).unwrap().unwrap() else { panic!("thread") };
    assert_eq!(t.thread_id, 14084);
    assert_eq!(t.path, "/topic/14084-survival-meters/");
}

#[test]
fn ipb3_pagination_without_page_x_of_y() {
    // Some IPB 3 skins (Dream.In.Code) show no "Page X of Y"; the page jump only has a script.
    let html = fixture("ipb3_topic.html").replace(
        "<ul class='pages left'><li class='pagejump clickable pj0'>Page 2 of 7</li><li class='page active'>2</li></ul>",
        "<ul class='pagination left'><li class='pagejump clickable pj0'><script>ipb.global.registerPageJump('0', { url: \"x\", stKey: 'st', perPage: 15, totalPages: 5 } );</script></li><li><a href=\"http://www.example.org/topic/14084-survival-meters/\">1</a></li><li class='active'>2</li><li><a href=\"http://www.example.org/topic/14084-survival-meters/page__st__30\">3</a></li></ul>",
    );
    assert!(!html.contains("Page 2 of 7"));
    let url = "http://www.example.org/topic/14084-survival-meters/page__st__15";
    let Page::Thread(t) = parse_page(&html, url, Software::Auto).unwrap().unwrap() else { panic!("thread") };
    assert_eq!((t.page, t.total_pages), (2, 5));
}
