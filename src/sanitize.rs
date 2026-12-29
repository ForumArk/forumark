//! Make captured post HTML safe to publish and keep its links working.
//!
//! * scripts, styles, event handlers and other dangerous markup are removed (ammonia)
//! * Wayback Machine prefixes are stripped from links
//! * links to threads/forums/members of the archived forum point into the archive
//! * other links to the original forum and images go through the Wayback Machine,
//!   which keeps serving them after the forum is gone

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::embeds::embeds_to_links;
use crate::tidy::{bbcode_images, drop_expand_links, drop_select_all, ipb2_boxes, snapback, smilies_to_emoji, snitz_codes, staff_notes, vanilla_spoilers};

use crate::urls::{
    IpbLink, PhpbbLink, SmfLink, VanillaLink, id_after, ipb_entry, ipb_link, normalize_path, page_number,
    phpbb_link, smf_link, strip_wayback, vanilla_leaving_target, vanilla_link, VbLink, vb_link, DiscourseLink, discourse_link, discourse_post_id,
};

/// Archive href for a route/id/page, e.g. `/rm/threads/4242/page-2/`.
pub fn local_href(base: &str, route: &str, id: i64, page: u32) -> String {
    if page > 1 { format!("{base}{route}/{id}/page-{page}/") } else { format!("{base}{route}/{id}/") }
}

#[derive(Debug, Clone)]
pub struct LinkContext {
    /// Original forum origin, e.g. `https://forums.rpgmakerweb.com` (no trailing slash).
    pub origin: String,
    /// Prefix the archive is served under, e.g. `/` or `/rpgmaker/`.
    pub base: String,
    /// Pages that exist in the built archive. When set, links to anything else
    /// (a thread the Wayback Machine never saved, a deleted member, ...) go to
    /// the Wayback Machine instead of a missing archive page.
    pub known: Option<Arc<KnownPages>>,
    /// Folder the forum software lives in (`/` or e.g. `/phpBB2/`), for relative
    /// phpBB links such as `./viewtopic.php?t=1`.
    pub board_dir: String,
    /// Other host names the same forum was served under (e.g. `echochamber.me` for the
    /// xkcd forums). Links to them are treated like links to `origin`.
    pub also_hosts: Vec<String>,
}

/// What the site builder generates pages for.
#[derive(Debug, Clone, Default)]
pub struct KnownPages {
    /// Thread id -> number of pages built.
    pub threads: HashMap<i64, u32>,
    /// Forum or category id -> its route (`forums` or `categories`).
    pub forums: HashMap<i64, &'static str>,
    pub members: HashSet<i64>,
    /// Post id -> (thread id, page), so links to a single post open the right page.
    pub posts: HashMap<i64, (i64, u32)>,
    /// Posts per thread page on the original forum (0 = unknown). phpBB links say
    /// `start=30` instead of a page number.
    pub per_page: u32,
}

impl LinkContext {
    fn host(&self) -> &str {
        self.origin.split("://").nth(1).unwrap_or(&self.origin).trim_end_matches('/')
    }

    /// Is this (Wayback-stripped) URL on the archived forum?
    fn is_forum_url(&self, url: &str) -> bool {
        let rest = url.split("://").nth(1).unwrap_or("");
        let host = rest.split('/').next().unwrap_or("");
        let host = host.rsplit_once('@').map_or(host, |(_, h)| h); // drop user:pass@
        let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase(); // drop :80
        let bare = host.strip_prefix("www.").unwrap_or(&host);
        std::iter::once(self.host())
            .chain(self.also_hosts.iter().map(String::as_str))
            .map(|h| h.split('/').next().unwrap_or(h).to_ascii_lowercase())
            .any(|h| h.strip_prefix("www.").unwrap_or(&h) == bare)
    }

    /// Archive-local href for a forum path, if the archive has a page for it.
    ///
    /// Archive pages live at ID-only paths (`threads/4242/`, `members/777/`), so
    /// links keep working even when a thread was renamed and its slug changed.
    /// Post permalinks (`/threads/x.1/post-9`) go to the thread's first page.
    pub fn local(&self, path: &str) -> Option<String> {
        let known = self.known.as_deref();
        // XenForo post links: `/posts/9/`, `/threads/x.1/post-9`, `/goto/post?id=9`.
        let post_id = id_after(path, "posts").or_else(|| {
            path.split('/').find_map(|seg| seg.strip_prefix("post-").and_then(|n| n.parse().ok()))
        });
        if let Some(pid) = post_id {
            if let Some(href) = self.post_href(pid) {
                return Some(href);
            }
        }
        if let Some(id) = id_after(path, "threads") {
            let page = page_number(path);
            if let Some(k) = known {
                match k.threads.get(&id) {
                    Some(&pages) if page <= pages => {}
                    _ => return None,
                }
            }
            return Some(local_href(&self.base, "threads", id, page));
        }
        for route in ["forums", "categories"] {
            if let Some(id) = id_after(path, route) {
                // Listing pages are numbered differently in the archive, so always open page 1.
                let route = match known {
                    Some(k) => *k.forums.get(&id)?,
                    None => route,
                };
                return Some(local_href(&self.base, route, id, 1));
            }
        }
        if let Some(id) = id_after(path, "members") {
            if known.is_some_and(|k| !k.members.contains(&id)) {
                return None;
            }
            return Some(local_href(&self.base, "members", id, 1));
        }
        None
    }

    /// phpBB posts often link relatively (`./viewtopic.php?t=1`, `viewtopic.php?p=2`).
    /// Those resolve against the board folder, which the stored path doesn't know
    /// here, but the script name is enough to recognise and map them.
    fn relative_board_link(&self, v: &str) -> Option<String> {
        let rel = v.strip_prefix("./").unwrap_or(v);
        if rel.contains("://") || rel.starts_with('#') || rel.starts_with("mailto:") {
            return None;
        }
        if phpbb_link(rel).is_none() && vb_link(rel).is_none() {
            return None;
        }
        Some(self.original(&format!("{}{rel}", self.board_dir)))
    }

    /// Any other short link (`goto/post?id=9`, `./download/file.php?id=3`). Left alone it would
    /// point at a page of the archive that doesn't exist, so it gets its full old address.
    /// `None`: not a short link, or an empty one.
    fn resolve_relative(&self, v: &str) -> Option<String> {
        if v.is_empty() || v.starts_with(['#', '/', '?']) {
            return None;
        }
        if v.split(['/', '?', '#']).next().is_some_and(|first| first.contains(':')) {
            return None; // mailto:, javascript:, ... (dropped by the sanitizer when not allowed)
        }
        let (mut rel, mut up) = (v, false);
        loop {
            if let Some(r) = rel.strip_prefix("./") {
                rel = r;
            } else if let Some(r) = rel.strip_prefix("../") {
                (rel, up) = (r, true);
            } else {
                break;
            }
        }
        // Website copies made with HTTrack write other sites as `../other-site.com/page`,
        // and people typed `www.site.com` without http://.
        let host = rel.split(['/', '?', '#']).next().unwrap_or("");
        if (up && looks_like_host(host)) || (host.starts_with("www.") && looks_like_host(host)) {
            return Some(format!("http://{}", rel.strip_suffix("/index.html").map_or(rel.to_string(), |r| format!("{r}/"))));
        }
        Some(self.original(&format!("{}{rel}", self.board_dir)))
    }

    /// Archive link to one post (its page plus `#post-N`), if the archive has it.
    fn post_href(&self, post: i64) -> Option<String> {
        let &(thread, page) = self.known.as_deref()?.posts.get(&post)?;
        Some(format!("{}#post-{post}", local_href(&self.base, "threads", thread, page)))
    }

    /// Archive-local href for a phpBB link, if the archive has that page.
    fn local_phpbb(&self, link: PhpbbLink) -> Option<String> {
        let known = self.known.as_deref();
        match link {
            PhpbbLink::Topic { id, start } => {
                let per_page = known.map_or(0, |k| k.per_page);
                let page = if start > 0 && per_page > 0 { start / per_page + 1 } else { 1 };
                if let Some(k) = known {
                    match k.threads.get(&id) {
                        Some(&pages) if page <= pages => {}
                        Some(_) => return Some(local_href(&self.base, "threads", id, 1)),
                        None => return None,
                    }
                }
                Some(local_href(&self.base, "threads", id, page))
            }
            PhpbbLink::Post { id } => self.post_href(id),
            PhpbbLink::Forum { id, .. } => {
                let route = match known {
                    Some(k) => *k.forums.get(&id)?,
                    None => "forums",
                };
                Some(local_href(&self.base, route, id, 1))
            }
            PhpbbLink::Member { id } => {
                if known.is_some_and(|k| !k.members.contains(&id)) {
                    return None;
                }
                Some(local_href(&self.base, "members", id, 1))
            }
        }
    }

    /// Archive-local href for an IPB link (`#entryN` / `#comment-N` fragments name a post).
    fn local_ipb(&self, link: IpbLink, entry: Option<i64>) -> Option<String> {
        if let Some(href) = entry.and_then(|p| self.post_href(p)) {
            return Some(href);
        }
        match link {
            IpbLink::Topic { id, page, start } => {
                if page > 1 {
                    let known = self.known.as_deref();
                    if let Some(k) = known {
                        match k.threads.get(&id) {
                            Some(&pages) if page <= pages => {}
                            Some(_) => return Some(local_href(&self.base, "threads", id, 1)),
                            None => return None,
                        }
                    }
                    return Some(local_href(&self.base, "threads", id, page));
                }
                self.local_phpbb(PhpbbLink::Topic { id, start })
            }
            IpbLink::Post { id } => self.post_href(id),
            IpbLink::Forum { id, .. } => self.local_phpbb(PhpbbLink::Forum { id, start: 0 }),
            IpbLink::Member { id } => self.local_phpbb(PhpbbLink::Member { id }),
        }
    }

    /// Archive-local href for a Vanilla link.
    fn local_vanilla(&self, link: VanillaLink) -> Option<String> {
        match link {
            VanillaLink::Discussion { id, page } => {
                if let Some(k) = self.known.as_deref() {
                    match k.threads.get(&id) {
                        Some(&pages) if page <= pages => {}
                        Some(_) => return Some(local_href(&self.base, "threads", id, 1)),
                        None => return None,
                    }
                }
                Some(local_href(&self.base, "threads", id, page))
            }
            VanillaLink::Comment { id } => self.post_href(id),
            VanillaLink::Category { id, .. } => self.local_phpbb(PhpbbLink::Forum { id, start: 0 }),
        }
    }

    /// Original-forum URL of page `page` of a thread whose page-1 URL is `thread_url`.
    pub fn original_page(&self, thread_url: &str, page: u32) -> String {
        if page <= 1 {
            return thread_url.to_string();
        }
        // SMF: index.php?topic=12.0 → index.php?topic=12.30
        if let Some(base) = thread_url.strip_suffix(".0").filter(|b| b.contains("?topic=")) {
            let per_page = self.known.as_deref().map_or(0, |k| k.per_page);
            return if per_page > 0 { format!("{base}.{}", (page - 1) * per_page) } else { thread_url.to_string() };
        }
        // IPB 1/2: ?showtopic=12 → ?showtopic=12&st=40
        if thread_url.contains("showtopic=") {
            let per_page = self.known.as_deref().map_or(0, |k| k.per_page);
            return if per_page > 0 { format!("{thread_url}&st={}", (page - 1) * per_page) } else { thread_url.to_string() };
        }
        // Vanilla: /discussion/12/title → /discussion/12/title/p2
        if thread_url.contains("/discussion/") {
            return format!("{}/p{page}", thread_url.trim_end_matches('/'));
        }
        // Discourse: /t/slug/12 → ?page=2
        if thread_url.contains("/t/") && matches!(discourse_link(thread_url), Some(DiscourseLink::Topic { .. })) {
            return format!("{thread_url}?page={page}");
        }
        // vBulletin: showthread.php?t=12 → &page=2; showthread.php/12-title or ?12-title → /page2;
        // vBSEO /10-board/12-title.html → -2.html, /65/board/12/title/ → page-2/
        if thread_url.contains("showthread.php?t=") || thread_url.contains("showthread.php?threadid=") {
            return format!("{thread_url}&page={page}");
        }
        if thread_url.contains("showthread.php") {
            return format!("{}/page{page}", thread_url.trim_end_matches('/'));
        }
        if let Some(stem) = thread_url.strip_suffix(".html").filter(|_| vb_link(thread_url).is_some()) {
            return format!("{stem}-{page}.html");
        }
        if thread_url.ends_with('/') && matches!(vb_link(thread_url), Some(VbLink::Thread { .. })) && !thread_url.contains("/threads/") {
            return format!("{thread_url}page-{page}/");
        }
        if thread_url.contains("viewtopic.php") {
            let per_page = self.known.as_deref().map_or(0, |k| k.per_page);
            return if per_page > 0 { format!("{thread_url}&start={}", (page - 1) * per_page) } else { thread_url.to_string() };
        }
        format!("{thread_url}page-{page}")
    }

    /// A Wayback Machine URL that redirects to the nearest capture of `url`.
    pub fn wayback(&self, url: &str, image: bool) -> String {
        let flag = if image { "im_" } else { "" };
        format!("https://web.archive.org/web/2{flag}/{url}")
    }

    /// Absolute original-forum URL for a forum path.
    pub fn original(&self, path: &str) -> String {
        format!("{}{}", self.origin.trim_end_matches('/'), path)
    }

    pub fn rewrite(&self, value: &str, is_image: bool) -> String {
        let unwrapped = vanilla_leaving_target(strip_wayback(value.trim()));
        let v = match &unwrapped {
            Some(target) => target.as_str(),
            None => strip_wayback(value.trim()),
        };
        let absolute = if v.starts_with("//") {
            format!("https:{v}")
        } else if v.starts_with("index.php?") && smf_link(v).is_some() {
            self.original(&format!("{}{v}", self.board_dir))
        } else if v.starts_with('/') || v.starts_with("index.php") {
            self.original(&format!("/{}", v.trim_start_matches('/')))
        } else if let Some(rel) = self.relative_board_link(v) {
            rel
        } else if let Some(full) = self.resolve_relative(v) {
            full
        } else {
            v.to_string()
        };
        // `Http://site.com` (typed on a phone)
        let absolute = match absolute.split_once("://") {
            Some((s, rest)) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => format!("{}://{rest}", s.to_ascii_lowercase()),
            _ => absolute,
        };
        if !(absolute.starts_with("http://") || absolute.starts_with("https://")) {
            return absolute; // mailto:, #anchor, relative oddities: leave alone
        }
        if self.is_forum_url(&absolute) {
            if !is_image {
                // XenForo quote links: `/goto/post?id=9` (the query is lost in normalize_path).
                if let Some(pid) = xenforo_goto_post(&absolute) {
                    if let Some(href) = self.post_href(pid) {
                        return href;
                    }
                }
                if let Some(link) = phpbb_link(&absolute) {
                    if let Some(local) = self.local_phpbb(link) {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(link) = smf_link(&absolute) {
                    // Same shapes as phpBB: topic + start offset, post, board, member.
                    let as_phpbb = match link {
                        SmfLink::Topic { id, start } => PhpbbLink::Topic { id, start },
                        SmfLink::Post { id } => PhpbbLink::Post { id },
                        SmfLink::Board { id, start } => PhpbbLink::Forum { id, start },
                        SmfLink::Member { id } => PhpbbLink::Member { id },
                    };
                    if let Some(local) = self.local_phpbb(as_phpbb) {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(link) = ipb_link(&absolute) {
                    if let Some(local) = self.local_ipb(link, ipb_entry(value)) {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(link) = vanilla_link(&absolute) {
                    if let Some(local) = self.local_vanilla(link) {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(link) = discourse_link(&absolute) {
                    let local = match link {
                        DiscourseLink::Topic { id, page } => self.local_vanilla(VanillaLink::Discussion { id, page }),
                        DiscourseLink::Post { topic, number } => self
                            .local_vanilla(VanillaLink::Comment { id: discourse_post_id(topic, number) })
                            .or_else(|| self.local_vanilla(VanillaLink::Discussion { id: topic, page: 1 })),
                        DiscourseLink::Category { id, page } => self.local_vanilla(VanillaLink::Category { id, page }),
                    };
                    if let Some(local) = local {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(link) = vb_link(&absolute) {
                    // Same shapes as Vanilla: thread + page number, post, board; members as phpBB.
                    let local = match link {
                        VbLink::Thread { id, page } => self.local_vanilla(VanillaLink::Discussion { id, page }),
                        VbLink::Post { id } => self.local_vanilla(VanillaLink::Comment { id }),
                        VbLink::Forum { id, page } => self.local_vanilla(VanillaLink::Category { id, page }),
                        VbLink::Member { id } => self.local_phpbb(PhpbbLink::Member { id }),
                    };
                    if let Some(local) = local {
                        return local;
                    }
                    return self.wayback(&absolute, false);
                }
                if let Some(local) = self.local(&normalize_path(&absolute)) {
                    return local;
                }
            }
            return self.wayback(&absolute, is_image);
        }
        if is_image {
            // Third-party images (imgur, ...) frequently vanish; the Wayback copy outlives them.
            return self.wayback(&absolute, true);
        }
        absolute
    }
}

/// `i1083.photobucket.com`, but not `showthread.php` or `picture.jpg`.
fn looks_like_host(s: &str) -> bool {
    const FILES: [&str; 14] = ["php", "html", "htm", "asp", "aspx", "cgi", "jpg", "jpeg", "png", "gif", "bmp", "css", "js", "zip"];
    let Some((name, tld)) = s.rsplit_once('.') else { return false };
    !name.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        && (2..=6).contains(&tld.len())
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && !FILES.contains(&tld.to_ascii_lowercase().as_str())
}

/// Broken markup in the original post (`href="<a href="`, `href="null"`): no link at all.
fn junk_link(v: &str) -> bool {
    let v = v.trim();
    v.contains(['<', '>']) || matches!(v, "null" | "undefined")
}

/// Post id of a XenForo `goto/post?id=N` link.
fn xenforo_goto_post(url: &str) -> Option<i64> {
    let rest = &url[url.find("/goto/post?")? + "/goto/post?".len()..];
    rest.split(['&', '#']).find_map(|kv| kv.strip_prefix("id=")?.parse().ok())
}

/// Sanitize post HTML and rewrite its links.
pub fn clean_post_html(html: &str, ctx: &LinkContext) -> String {
    let ctx = ctx.clone();
    let mut b = ammonia::Builder::default();
    b.add_tags(["details", "summary", "figure", "figcaption"])
        .add_generic_attributes(["class"])
        .add_tag_attributes("img", ["alt", "width", "height", "loading"])
        .rm_tag_attributes("img", ["srcset"])
        .link_rel(Some("nofollow noopener"))
        .url_relative(ammonia::UrlRelative::PassThrough)
        // Drop the XenForo/Wayback chrome that sometimes sits inside bodies.
        .clean_content_tags(HashSet::from(["script", "style", "noscript", "template"]))
        .attribute_filter(move |element, attribute, value| match (element, attribute) {
            // Email links are dropped (the address itself is hidden in the text).
            ("a", "href") if value.trim_start().to_ascii_lowercase().starts_with("mailto:") => None,
            ("a", "href") | ("img", "src") if junk_link(value) => None,
            ("a", "href") => Some(Cow::Owned(ctx.rewrite(value, false))),
            ("img", "src") => Some(Cow::Owned(ctx.rewrite(value, true))),
            _ => Some(Cow::Borrowed(value)),
        });
    // Lazy-load images: thread pages can carry dozens of them.
    let html = embeds_to_links(html);
    let html = smilies_to_emoji(&html);
    let html = staff_notes(&html);
    let html = bbcode_images(&html);
    let html = drop_expand_links(&html);
    let html = drop_select_all(&html);
    let html = snapback(&html);
    let html = ipb2_boxes(&html);
    let html = snitz_codes(&html);
    let html = vanilla_spoilers(&html);
    b.clean(&html).to_string().replace("<img ", "<img loading=\"lazy\" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LinkContext {
        LinkContext { origin: "https://forums.example.com".into(), base: "/rm/".into(), known: None, board_dir: "/".into(), also_hosts: vec![] }
    }

    #[test]
    fn mailto_links_are_dropped() {
        let out = clean_post_html(r#"<a href="mailto:a@b.com">write me</a>"#, &ctx());
        assert!(!out.contains("mailto"), "{out}");
        assert!(out.contains("write me"));
    }

    #[test]
    fn unknown_pages_go_to_wayback() {
        let mut k = KnownPages::default();
        k.threads.insert(5, 2);
        k.forums.insert(9, "categories");
        k.members.insert(7);
        let c = LinkContext { known: Some(Arc::new(k)), ..ctx() };
        assert_eq!(c.rewrite("/threads/a.5/page-2", false), "/rm/threads/5/page-2/");
        assert_eq!(
            c.rewrite("/threads/a.5/page-3", false),
            "https://web.archive.org/web/2/https://forums.example.com/threads/a.5/page-3"
        );
        assert_eq!(c.rewrite("/threads/b.6/", false), "https://web.archive.org/web/2/https://forums.example.com/threads/b.6/");
        assert_eq!(c.rewrite("/forums/x.9/page-4", false), "/rm/categories/9/");
        assert_eq!(c.rewrite("/members/bob.7/", false), "/rm/members/7/");
        assert_eq!(c.rewrite("/members/gone.8/", false), "https://web.archive.org/web/2/https://forums.example.com/members/gone.8/");
    }

    #[test]
    fn phpbb_links_map_into_the_archive() {
        let mut known = KnownPages { per_page: 15, ..Default::default() };
        known.threads.insert(5, 3);
        known.forums.insert(2, "forums");
        known.members.insert(7);
        known.posts.insert(99, (5, 2));
        let c = LinkContext { known: Some(Arc::new(known)), ..ctx() };
        assert_eq!(c.rewrite("./viewtopic.php?f=2&amp;t=5&amp;start=30", false), "/rm/threads/5/page-3/");
        assert_eq!(c.rewrite("https://forums.example.com/forum/viewtopic.php?t=5", false), "/rm/threads/5/");
        assert_eq!(c.rewrite("viewtopic.php?p=99#p99", false), "/rm/threads/5/page-2/#post-99");
        assert_eq!(c.rewrite("./viewforum.php?f=2", false), "/rm/forums/2/");
        assert_eq!(c.rewrite("./memberlist.php?mode=viewprofile&amp;u=7", false), "/rm/members/7/");
        assert_eq!(
            c.rewrite("./viewtopic.php?t=6", false),
            "https://web.archive.org/web/2/https://forums.example.com/viewtopic.php?t=6"
        );
        assert_eq!(c.rewrite("/threads/a.5/post-99", false), "/rm/threads/5/page-2/#post-99");
        assert_eq!(c.rewrite("https://web.archive.org/web/20160101000000/https://forums.example.com/goto/post?id=99", false), "/rm/threads/5/page-2/#post-99");
        assert_eq!(c.rewrite("/goto/post?id=98", false), "https://web.archive.org/web/2/https://forums.example.com/goto/post?id=98");
        let c2 = LinkContext { board_dir: "/forum/".into(), ..c.clone() };
        assert_eq!(
            c2.rewrite("./viewtopic.php?t=6", false),
            "https://web.archive.org/web/2/https://forums.example.com/forum/viewtopic.php?t=6"
        );
        assert_eq!(c.original_page("https://f.example/viewtopic.php?t=5", 3), "https://f.example/viewtopic.php?t=5&start=30");
        assert_eq!(c.original_page("https://f.example/threads/a.5/", 3), "https://f.example/threads/a.5/page-3");
        // SMF
        assert_eq!(c.rewrite("https://forums.example.com/index.php?topic=5.30", false), "/rm/threads/5/page-3/");
        assert_eq!(c.rewrite("https://forums.example.com/index.php/topic,5.msg99.html#msg99", false), "/rm/threads/5/page-2/#post-99");
        assert_eq!(c.rewrite("https://forums.example.com/index.php?board=2.0", false), "/rm/forums/2/");
        assert_eq!(c.rewrite("https://forums.example.com/index.php?action=profile;u=7", false), "/rm/members/7/");
        assert_eq!(c.original_page("https://f.example/index.php?topic=5.0", 3), "https://f.example/index.php?topic=5.30");
    }

    #[test]
    fn short_links_never_point_into_the_archive_by_accident() {
        let mut known = KnownPages::default();
        known.threads.insert(5, 3);
        known.posts.insert(99, (5, 2));
        let c = LinkContext { known: Some(Arc::new(known)), ..ctx() };
        assert_eq!(c.rewrite("goto/post?id=99#post-99", false), "/rm/threads/5/page-2/#post-99");
        assert_eq!(c.rewrite("goto/post?id=98", false), "https://web.archive.org/web/2/https://forums.example.com/goto/post?id=98");
        let b = LinkContext { board_dir: "/forum/".into(), ..c.clone() };
        assert_eq!(b.rewrite("./download/file.php?id=3&mode=view", false), "https://web.archive.org/web/2/https://forums.example.com/forum/download/file.php?id=3&mode=view");
        assert_eq!(b.rewrite("./download/file.php?id=3", true), "https://web.archive.org/web/2im_/https://forums.example.com/forum/download/file.php?id=3");
        // HTTrack copies, and addresses typed without http://
        assert_eq!(c.rewrite("../i1083.photobucket.com/a/IMG_1.jpg", false), "http://i1083.photobucket.com/a/IMG_1.jpg");
        assert_eq!(c.rewrite("../www.site.com/index.html", false), "http://www.site.com/");
        assert_eq!(c.rewrite("www.site.com/x", false), "http://www.site.com/x");
        assert_eq!(c.rewrite("../picture.jpg", true), "https://web.archive.org/web/2im_/https://forums.example.com/picture.jpg");
        assert_eq!(c.rewrite("Http://www.site.com/A.jpg", true), "https://web.archive.org/web/2im_/http://www.site.com/A.jpg");
        // Untouched
        for v in ["#post-1", "", "ftp://x.org/a", "tel:123"] {
            assert_eq!(c.rewrite(v, false), v);
        }
        assert_eq!(clean_post_html("<a href=\"javascript:x()\">a</a><a href=\"&lt;a href=\">b</a>", &c), "<a rel=\"nofollow noopener\">a</a><a rel=\"nofollow noopener\">b</a>");
    }

    #[test]
    fn youtube_embed_survives_cleaning() {
        let html = r#"<span data-s9e-mediaembed="youtube"><span><span data-s9e-mediaembed-iframe="[&quot;src&quot;,&quot;https:\/\/www.youtube.com\/embed\/abc&quot;]"></span></span></span>"#;
        let out = clean_post_html(html, &ctx());
        assert!(out.contains(r#"<p class="embed-link"><a href="https://www.youtube.com/watch?v=abc" rel="nofollow noopener">▶ YouTube video</a></p>"#), "{out}");
    }

    #[test]
    fn strips_dangerous_markup() {
        let out = clean_post_html(r#"<b onclick="x()">hi</b><script>alert(1)</script><style>*{}</style>"#, &ctx());
        assert_eq!(out, "<b>hi</b>");
    }

    #[test]
    fn rewrites_links() {
        let c = ctx();
        assert_eq!(
            c.rewrite("https://web.archive.org/web/2015/http://forums.example.com/index.php?threads/a.5/", false),
            "/rm/threads/5/"
        );
        assert_eq!(c.rewrite("/threads/a.5/page-3", false), "/rm/threads/5/page-3/");
        assert_eq!(c.rewrite("https://forums.example.com/members/bob.7/", false), "/rm/members/7/");
        assert_eq!(
            c.rewrite("/data/avatars/m/1/1.jpg", true),
            "https://web.archive.org/web/2im_/https://forums.example.com/data/avatars/m/1/1.jpg"
        );
        assert_eq!(c.rewrite("https://github.com/x", false), "https://github.com/x");
        assert_eq!(
            c.rewrite("https://web.archive.org/web/2015im_/http://i.imgur.com/a.png", true),
            "https://web.archive.org/web/2im_/http://i.imgur.com/a.png"
        );
        assert_eq!(c.rewrite("#post-5", false), "#post-5");
    }

    #[test]
    fn links_to_other_hosts_of_the_same_forum_stay_in_the_archive() {
        let mut known = KnownPages { per_page: 40, ..Default::default() };
        known.threads.insert(9, 2);
        let c = LinkContext {
            origin: "https://forums.xkcd.com".into(),
            also_hosts: vec!["fora.xkcd.com".into(), "echochamber.me".into()],
            known: Some(Arc::new(known)),
            ..ctx()
        };
        assert_eq!(c.rewrite("http://echochamber.me/viewtopic.php?f=7&t=9", false), "/rm/threads/9/");
        assert_eq!(c.rewrite("http://www.echochamber.me:80/viewtopic.php?t=9&start=40", false), "/rm/threads/9/page-2/");
        assert_eq!(c.rewrite("https://fora.xkcd.com/viewtopic.php?t=9", false), "/rm/threads/9/");
        assert_eq!(c.rewrite("http://forums.xkcd.com/viewtopic.php?t=9", false), "/rm/threads/9/");
        // Not saved: to the Wayback Machine, under the host the link used.
        assert_eq!(
            c.rewrite("http://echochamber.me/viewtopic.php?t=10", false),
            "https://web.archive.org/web/2/http://echochamber.me/viewtopic.php?t=10"
        );
        // Other xkcd.com pages are not the forum.
        assert_eq!(c.rewrite("https://xkcd.com/927/", false), "https://xkcd.com/927/");
    }

    #[test]
    fn images_lazy_and_nofollow() {
        let out = clean_post_html(r#"<a href="https://x.org/">x</a><img src="https://i.imgur.com/a.png">"#, &ctx());
        assert!(out.contains(r#"rel="nofollow noopener""#));
        assert!(out.contains(r#"<img loading="lazy" src="https://web.archive.org/web/2im_/https://i.imgur.com/a.png""#));
    }
}
