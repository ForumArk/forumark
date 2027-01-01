//! End-to-end: sample pages → database → static site.

use forumark::model::Capture;
use forumark::removals::Removals;
use forumark::parse::{Software, parse_page};
use forumark::site::{BuildOptions, Collection, build};
use forumark::store::Store;

fn sample_store() -> Store {
    let mut store = Store::open_in_memory().unwrap();
    for name in ["xf2_thread.html", "xf1_thread_wayback.html", "xf2_forum.html"] {
        let html = std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let page = parse_page(&html, name, Software::Auto).unwrap().unwrap();
        let cap = Capture { url: name.into(), captured_at: "20210101000000".into(), source: "test".into() };
        store.save(&page, &cap).unwrap();
    }
    store
}

fn options(out: &std::path::Path) -> BuildOptions {
    BuildOptions {
        out_dir: out.to_path_buf(),
        base: "/rm/".into(),
        title: "Test Archive".into(),
        origin: "https://forums.example.com".into(),
        contact: "contact@example.org".into(),
        removal_url: Some("/legal/removal/".into()),
        privacy_url: None,
        about_url: None,
        home_url: None,
        about_page: None,
        notice: "notice".into(),
        threads_per_page: 50,
        skip_search: true,
        search_chunk: 12000,
        public_url: Some("https://archive.example.org".into()),
        collections: vec![Collection::parse("plugins|Plugins & Scripts|12=MZ plugins,999").unwrap()],
        see_also: Some(("Other Archive".into(), "https://other.example/".into())),
        also_hosts: vec![],
        removals: Removals::default(),
        site_name: Some("Forum Ark".into()),
        og_image: Some("https://archive.example.org/assets/og.png".into()),
    }
}

#[test]
fn builds_site_with_local_links_and_missing_pages() {
    let store = sample_store();
    let out = tempfile::tempdir().unwrap();
    let opts = options(out.path());
    let r = build(&store, &opts).unwrap();
    assert_eq!(r.thread_pages, 7); // 3 pages + 4 pages
    assert_eq!(r.missing_thread_pages, 5);

    let page2 = std::fs::read_to_string(out.path().join("threads/4242/page-2/index.html")).unwrap();
    assert!(page2.contains("Version 1.2 is out!"));
    assert!(page2.contains(r#"href="/rm/members/777/""#));
    assert!(page2.contains(r#"href="/rm/threads/4242/page-3/""#));
    assert!(!page2.contains("My signature"));
    // Thread titles end with the archive name only (search results show the site name on
    // their own); og:title is the same.
    let title = page2.split_once("<title>").unwrap().1.split_once("</title>").unwrap().0;
    assert_eq!(title, "MZ Simple Lighting Plugin (page 2) · Test Archive");
    let og = format!(r#"<meta property="og:title" content="{title}">"#);
    assert!(page2.contains(&og), "missing {og}");
    assert!(page2.contains(r#"<meta property="og:site_name" content="Forum Ark">"#));
    assert!(page2.contains(r#"<meta property="og:image" content="https://archive.example.org/assets/og.png">"#));
    assert!(page2.contains(r#"<meta property="og:url" content="https://archive.example.org/rm/threads/4242/page-2/">"#));
    assert!(!page2.contains("__OG_TITLE__"));

    let missing = std::fs::read_to_string(out.path().join("threads/4242/index.html")).unwrap();
    assert!(missing.contains("was not preserved"));
    assert!(missing.contains("https://web.archive.org/web/2/https://forums.example.com/threads/mz-simple-lighting-plugin.4242/"));
    assert!(!missing.contains("data-pagefind-body"));
    assert!(missing.contains(r#"<a href="https://other.example/" rel="noopener">Other Archive</a>'s more complete archive"#));
    let home = std::fs::read_to_string(out.path().join("index.html")).unwrap();
    assert!(home.contains("has a more complete archive of this forum"));

    let forum = std::fs::read_to_string(out.path().join("forums/12/index.html")).unwrap();
    assert!(forum.contains(r#"href="/rm/threads/4242/""#));
    // Thread 4300 has no archived posts: it links to the Wayback Machine instead.
    assert!(forum.contains("https://web.archive.org/web/2/https://forums.example.com/threads/another-plugin.4300/"));
    // ... and the list says so, only there.
    assert_eq!(forum.matches(r#"class="not-saved""#).count(), forum.matches("<td>–</td>").count());
    let row = |id: &str| forum.split("<tr>").find(|r| r.contains(id)).unwrap().to_string();
    assert!(row("another-plugin.4300").contains("not saved") && !row("/threads/4242/").contains("not saved"));

    // From a missing page there is a button to the next page that was saved, or the last one.
    assert!(missing.contains(r#"<a href="/rm/threads/4242/page-2/">Next saved page: 2 ›</a>"#));
    let after = std::fs::read_to_string(out.path().join("threads/4242/page-3/index.html")).unwrap();
    assert!(after.contains(r#"<a href="/rm/threads/4242/page-2/">‹ Last saved page: 2</a>"#));
    assert!(!page2.contains("saved page:"));

    let index = std::fs::read_to_string(out.path().join("index.html")).unwrap();
    assert!(index.contains("RPG Maker MZ") && index.contains(r#"href="/rm/forums/12/""#));
    // Stylesheet and script are shared files with their content hash in the link, the same one
    // the pack uses as ETag; only the theme script (before first paint) is repeated per page.
    let pack = out.path().with_extension("pack");
    forumark::pack::pack_dir(out.path(), &pack).unwrap();
    let conn = rusqlite::Connection::open(&pack).unwrap();
    for (file, link) in [("assets/style.css", "href"), ("assets/page.js", "src")] {
        let etag: String = conn.query_row("SELECT etag FROM files WHERE path = ?1", [file], |r| r.get(0)).unwrap();
        let want = format!(r#"{link}="/rm/{file}?v={}""#, &etag[1..11]);
        assert!(index.contains(&want) && forum.contains(&want), "{want}");
    }
    drop(conn);
    std::fs::remove_file(&pack).unwrap();
    assert!(!index.contains("pager-jump').forEach") && !index.contains("img-js"));

    // Collections: an overview, and one A–Z page per board (board 999 doesn't exist: skipped).
    assert!(index.contains(r#"href="/rm/plugins/""#) && index.contains("Plugins &amp; Scripts"));
    let overview = std::fs::read_to_string(out.path().join("plugins/index.html")).unwrap();
    assert!(overview.contains(r#"href="/rm/plugins/12/""#) && overview.contains("MZ plugins"));
    let az = std::fs::read_to_string(out.path().join("plugins/12/index.html")).unwrap();
    let (a, b) = (az.find("Another Plugin").unwrap(), az.find("Simple Lighting Plugin").unwrap());
    assert!(a < b, "A–Z order");

    // Search engines: canonical link, description, structured data, sitemap; no member pages.
    let page2 = std::fs::read_to_string(out.path().join("threads/4242/page-2/index.html")).unwrap();
    assert!(page2.contains(r#"<link rel="canonical" href="https://archive.example.org/rm/threads/4242/page-2/">"#));
    assert!(page2.contains(r#"<meta name="description" content=""#));
    // The description leads with the thread's size and years; with pages missing it gives
    // the page count rather than an undercounted number of replies.
    assert!(page2.contains(r#"<meta name="description" content="3 pages, 2021 · Version 1.2 is out!"#));
    // Structured data: a url for every author (member page) and comment, no guessed timezones.
    let first = std::fs::read_to_string(out.path().join("threads/31337/index.html")).unwrap();
    let ld = first.split_once("application/ld+json\">").unwrap().1.split_once("</script>").unwrap().0;
    assert!(ld.contains(r#""url":"https://archive.example.org/rm/members/88/""#));
    assert!(ld.contains(r#""url":"https://archive.example.org/rm/threads/31337/#post-500101""#));
    assert!(ld.contains(r#""datePublished":"2015-01-01T00:00:00+00:00""#) && ld.contains(r#""datePublished":"2015-01-02""#));
    let desc = first.split_once(r#"name="description" content=""#).unwrap().1.split_once('"').unwrap().0;
    assert_eq!(desc, "4 pages, 2015 · Old Battle System Help: archived thread from the Test Archive.");
    assert!(missing.contains(r#"<meta name="robots" content="noindex">"#));
    let member = std::fs::read_to_string(out.path().join("members/777/index.html")).unwrap();
    assert!(member.contains("noindex"));
    let sitemap = std::fs::read_to_string(out.path().join("sitemap.xml")).unwrap();
    assert!(sitemap.contains("https://archive.example.org/rm/sitemap-1.xml"));
    let urls = std::fs::read_to_string(out.path().join("sitemap-1.xml")).unwrap();
    assert!(urls.contains("<loc>https://archive.example.org/rm/threads/4242/page-2/</loc>"));
    assert!(!urls.contains("/members/") && !urls.contains("threads/4242/</loc>"));
}

#[test]
fn collection_specs() {
    let c = Collection::parse("tutorials|Tutorials|182=MZ, 130 ,22").unwrap();
    assert_eq!(c.slug, "tutorials");
    assert_eq!(c.groups, vec![(182, Some("MZ".into())), (130, None), (22, None)]);
    assert!(Collection::parse("threads|X|1").is_err());
    assert!(Collection::parse("Bad Name|X|1").is_err());
    assert!(Collection::parse("ok|X|abc").is_err());
}

#[test]
fn removal_requests_are_applied() {
    let store = sample_store();
    let out = tempfile::tempdir().unwrap();
    let mut opts = options(out.path());
    opts.removals = Removals::parse(
        "thread 31337            # whole thread\n\
         anonymize 777           # LightSmith keeps posts, loses name\n\
         https://archive.example.org/rm/threads/4242/page-2/#post-900002\n",
    )
    .unwrap();
    let r = build(&store, &opts).unwrap();
    assert_eq!(r.thread_pages, 3, "thread 31337 is gone, 4242 (3 pages) stays");

    assert!(!out.path().join("threads/31337").exists());
    let page2 = std::fs::read_to_string(out.path().join("threads/4242/page-2/index.html")).unwrap();
    assert!(page2.contains("Version 1.2 is out!"), "anonymized posts stay");
    assert!(page2.contains("Former member"));
    assert!(!page2.contains("LightSmith"));
    assert!(!page2.contains("/rm/members/777/"));
    assert!(!out.path().join("members/777").exists());
    assert!(page2.contains("lighting-demo.png"), "attachments of anonymized posts stay");
    assert!(!page2.contains("Thanks, works great!"));
    assert!(page2.contains("This post was removed on request."));

    let forum = std::fs::read_to_string(out.path().join("forums/12/index.html")).unwrap();
    assert!(!forum.contains("LightSmith") && forum.contains("Former member"));
    let urls = std::fs::read_to_string(out.path().join("sitemap-1.xml")).unwrap();
    assert!(!urls.contains("31337"));
    // The member who only posted in the removed thread has nothing listed.
    let member = std::fs::read_to_string(out.path().join("members/88/index.html")).unwrap();
    assert!(!member.contains("Old Battle System Help"));
    // The database itself is untouched, and the views are gone after the build.
    let n: i64 = store.conn().query_row("SELECT COUNT(*) FROM posts", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 4);
}

#[test]
fn home_page_lists_popular_threads() {
    let store = Store::open_in_memory().unwrap();
    let c = store.conn();
    c.execute_batch(
        "INSERT INTO forums VALUES (1, 'Plugins', '/forums/plugins.1/', NULL, 'x');
         INSERT INTO forums VALUES (2, 'Forum Games', '/forums/games.2/', NULL, 'x');
         INSERT INTO forums VALUES (3, 'Help', '/forums/help.3/', NULL, 'x');",
    )
    .unwrap();
    // (thread, board, total pages, archived posts, every page archived)
    let threads = [(10, 1, 3, 60, true), (11, 1, 5, 40, false), (12, 1, 4, 30, true), (20, 2, 900, 500, false), (30, 3, 2, 25, true), (40, 3, 1, 5, true), (50, 3, 50, 80, false)];
    for (id, forum, pages, posts, all_pages) in threads {
        c.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, 'a', ?5, 'x')",
            rusqlite::params![id, forum, if id == 50 { "The last post wins! Thread 50".into() } else { format!("Thread {id}") }, format!("/threads/t.{id}/"), pages],
        )
        .unwrap();
        for i in 0..posts {
            let page = if all_pages { 1 + i * pages / posts } else { 1 };
            c.execute(
                "INSERT INTO posts VALUES (?1, ?2, ?3, ?4, NULL, 'a', '2015-01-01T00:00:00', '<p>hi</p>', 'hi', 'x', 'u')",
                rusqlite::params![id * 1000 + i, id, page, i],
            )
            .unwrap();
        }
    }
    let out = tempfile::tempdir().unwrap();
    build(&store, &options(out.path())).unwrap();
    let home = std::fs::read_to_string(out.path().join("index.html")).unwrap();
    let list = home.split_once("Popular threads").unwrap().1.split_once("</ol>").unwrap().0;
    let order: Vec<&str> = list.match_indices("Thread ").map(|(i, _)| &list[i..i + 9]).collect();
    // Longest first, at most two per board (10 is dropped), forum games left out (20),
    // threads under 10 posts left out (40), forum games in other boards too (50).
    assert_eq!(order, ["Thread 11", "Thread 12", "Thread 30"]);
    assert!(list.contains("5 pages · Plugins")); // pages missing: show the length in pages
    assert!(list.contains("29 replies · Plugins"));
    assert!(list.contains(r#"href="/rm/threads/30/""#));
}

#[test]
fn about_page_shows_text_and_numbers() {
    let store = sample_store();
    let out = tempfile::tempdir().unwrap();
    let mut opts = options(out.path());
    opts.about_page = Some(
        "<h2>History</h2><p>Opened in 2006. <a href=\"https://example.org/news\">News</a></p><script>alert(1)</script><p onclick=\"x()\">Closed.</p>".into(),
    );
    build(&store, &opts).unwrap();
    let about = std::fs::read_to_string(out.path().join("about/index.html")).unwrap();
    assert!(about.contains("<h2>History</h2>"));
    assert!(about.contains(r#"href="https://example.org/news""#));
    assert!(!about.contains("alert(1)"));
    assert!(!about.contains("onclick"));
    assert!(about.contains("In this archive"));
    let home = std::fs::read_to_string(out.path().join("index.html")).unwrap();
    assert!(home.contains(r#"href="/rm/about/""#));
    let sitemap = std::fs::read_to_string(out.path().join("sitemap.xml")).unwrap_or_default()
        + &std::fs::read_dir(out.path()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("sitemap-")).map(|e| std::fs::read_to_string(e.path()).unwrap()).collect::<String>();
    assert!(sitemap.contains("/rm/about/"));

    // Without the option there is no page and no link.
    let out2 = tempfile::tempdir().unwrap();
    build(&store, &options(out2.path())).unwrap();
    assert!(!out2.path().join("about").exists());
    assert!(!std::fs::read_to_string(out2.path().join("index.html")).unwrap().contains("/rm/about/"));
}

/// Page 5 was read long ago; since then the forum put more posts on a page and a newer copy
/// moved its posts forward. Page 4 was never read.
#[test]
fn a_last_page_that_no_longer_exists_is_not_called_missing() {
    let store = sample_store();
    let pages = |n: i64| store.conn().execute("UPDATE threads SET total_pages = ?1 WHERE id = 4242", [n]).unwrap();
    let missing = || {
        let out = tempfile::tempdir().unwrap();
        build(&store, &options(out.path())).unwrap().missing_thread_pages
    };
    let before = missing();
    let n: i64 = store.conn().query_row("SELECT total_pages FROM threads WHERE id = 4242", [], |r| r.get(0)).unwrap();
    pages(n + 2);
    assert_eq!(missing(), before + 2);
    store.conn().execute_batch("CREATE TABLE IF NOT EXISTS wayback_queue (key TEXT PRIMARY KEY, url TEXT, timestamp TEXT, status TEXT)").unwrap();
    store.conn().execute("INSERT INTO wayback_queue VALUES (?1, '', '', 'ok')", [format!("/threads/4242/page-{}", n + 2)]).unwrap();
    assert_eq!(missing(), before + 1);
}

#[test]
fn empty_boards_are_hidden_but_keep_their_page() {
    let store = Store::open_in_memory().unwrap();
    let c = store.conn();
    c.execute_batch(
        "INSERT INTO forums VALUES (1, 'V - Skyrim / Skyrim Special Edition', '/forum/1-skyrim/', NULL, 'x');
         INSERT INTO forums VALUES (2, 'Skyrim Hardware', '/forum/2-hw/', 1, 'x');
         INSERT INTO forums VALUES (3, 'PC', '/forum/3-pc/', 2, 'x');
         INSERT INTO forums VALUES (4, 'Brink', '/forum/4-brink/', NULL, 'x');
         INSERT INTO forums VALUES (5, 'Brink Hardware', '/forum/5-hw/', 4, 'x');
         INSERT INTO forums VALUES (6, 'PC', '/forum/6-pc/', 5, 'x');
         INSERT INTO forums VALUES (7, 'Dawnguard', '/forum/7-dawnguard/', 1, 'x');
         INSERT INTO forums VALUES (8, 'QuakeCon', '/forum/8-quakecon/', NULL, 'x');
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1234)
           INSERT INTO threads SELECT i, 3, 'Crash ' || i, '/topic/' || i || '-t/', 'a', 1, 'x' FROM n;
         INSERT INTO threads VALUES (2000, 6, 'Brink crash', '/topic/2000-t/', 'a', 1, 'x');
         INSERT INTO threads VALUES (2002, 4, 'Brink itself', '/topic/2002-t/', 'a', 1, 'x');
         INSERT INTO threads VALUES (2001, 5, 'Brink talk', '/topic/2001-t/', 'a', 1, 'x');
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1500)
           INSERT INTO posts SELECT i, 1, 1, i, NULL, 'a', '2015-01-01T00:00:00', '<p>hi</p>', 'hi', 'x', 'u' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20)
           INSERT INTO posts SELECT 3000 + i, 2000, 1, i, NULL, 'a', '2015-01-01T00:00:00', '<p>hi</p>', 'hi', 'x', 'u' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 15)
           INSERT INTO posts SELECT 4000 + i, 2001, 1, i, NULL, 'a', '2015-01-01T00:00:00', '<p>hi</p>', 'hi', 'x', 'u' FROM n;",
    )
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let mut opts = options(out.path());
    opts.home_url = Some("/".into());
    build(&store, &opts).unwrap();
    let read = |p: &str| std::fs::read_to_string(out.path().join(p).join("index.html")).unwrap();

    let home = read("");
    assert!(home.contains("1,234 threads</span>"));
    assert!(home.contains("1,499 replies · Skyrim › PC"));
    assert!(home.contains("19 replies · Brink › PC"));
    assert!(home.contains("14 replies · Brink Hardware<"));
    assert!(!home.contains("QuakeCon") && !home.contains("Dawnguard") && !home.contains(">0 threads</span></li>"));
    // A heading is a link when that board has threads of its own.
    assert!(home.contains(r#"<h2><a href="/rm/forums/4/">Brink</a></h2>"#));
    assert!(home.contains("<h2>V - Skyrim / Skyrim Special Edition</h2>"));
    // The archive's own link comes first: page.js reads the base address from it.
    let (own, main_site) = (home.find(r#"class="site-name" href="/rm/""#).unwrap(), home.find("phone-home").unwrap());
    assert!(own < main_site);
    assert!(!read("threads/1").contains("phone-home"));

    // Links to an empty board still work, and its page says why there is nothing.
    let empty = read("forums/8");
    assert!(empty.contains("No threads from this board were saved."));
    assert!(empty.contains("https://web.archive.org/web/2/https://forums.example.com/forum/8-quakecon/"));
    assert!(empty.contains(r#"content="noindex""#) && !empty.contains("<table"));
    let parent = read("forums/1");
    assert!(parent.contains("Skyrim Hardware") && !parent.contains("Dawnguard"));
    assert!(!parent.contains("<table") && !parent.contains("were saved"));
    assert!(read("forums/3").contains("<td>1,500</td>"));
}
