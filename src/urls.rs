//! URL helpers: undo Wayback Machine rewriting and pull XenForo content IDs out of paths.

/// Strip a Wayback Machine prefix such as
/// `https://web.archive.org/web/20200101000000im_/https://forum.example/x`
/// (or the relative `/web/2020.../https://...`) and return the original URL.
pub fn strip_wayback(url: &str) -> &str {
    let rest = if let Some(i) = url.find("/web/") {
        &url[i + 5..]
    } else {
        return url;
    };
    // Timestamp is digits, optionally followed by a modifier like `id_`, `im_`, `js_`.
    let ts_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if ts_end < 4 {
        return url;
    }
    let mut after = &rest[ts_end..];
    if let Some(slash) = after.find('/') {
        if after[..slash].chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
            after = &after[slash + 1..];
            return after;
        }
    }
    url
}

/// Reduce a URL to a site-relative path in modern XenForo form.
///
/// * removes Wayback prefixes, scheme and host
/// * converts XenForo 1 style `index.php?threads/x.1/` to `/threads/x.1/`
/// * drops query strings and fragments
pub fn normalize_path(url: &str) -> String {
    let url = strip_wayback(url.trim());
    let mut s = url;
    if let Some(i) = s.find("://") {
        s = &s[i + 3..];
        s = match s.find('/') {
            Some(j) => &s[j..],
            None => "/",
        };
    }
    let owned;
    if let Some(i) = s.find("index.php?") {
        owned = format!("/{}", &s[i + "index.php?".len()..]);
        s = &owned;
        let s = s.split(['#']).next().unwrap_or("");
        // XenForo 1 puts extra params after `&`.
        let s = s.split('&').next().unwrap_or("");
        return ensure_leading_slash(s);
    }
    let s = s.split(['?', '#']).next().unwrap_or("");
    ensure_leading_slash(s)
}

fn ensure_leading_slash(s: &str) -> String {
    if s.starts_with('/') { s.to_string() } else { format!("/{s}") }
}

/// Extract the numeric ID that XenForo appends to a route segment.
///
/// `id_after("/threads/my-title.1234/page-2", "threads")` → `Some(1234)`;
/// also handles ID-only segments like `/threads/1234/`.
pub fn id_after(path: &str, route: &str) -> Option<i64> {
    let needle = format!("{route}/");
    let start = path.find(&needle)? + needle.len();
    let seg = path[start..].split('/').next()?;
    let num = match seg.rfind('.') {
        Some(dot) => &seg[dot + 1..],
        None => seg,
    };
    num.parse().ok()
}

/// Page number from a `page-N` path segment (1 when absent).
pub fn page_number(path: &str) -> u32 {
    path.split('/')
        .find_map(|seg| seg.strip_prefix("page-").and_then(|n| n.parse().ok()))
        .unwrap_or(1)
}

/// The canonical path of a thread or forum, without any `page-N` / `post-N` suffix.
pub fn base_path(path: &str, route: &str) -> Option<String> {
    let needle = format!("/{route}/");
    let start = path.find(&needle)?;
    let rest = &path[start + needle.len()..];
    let seg = rest.split('/').next()?;
    Some(format!("/{route}/{seg}/"))
}

/// Decode a downloaded or saved page. Old forums often aren't UTF-8 (phpBB 2 boards
/// were usually ISO-8859-1 / Windows-1252), so use the declared charset: the HTTP
/// header if given, else the page's `<meta charset>`, else Windows-1252.
pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    fn label_after(s: &str) -> Option<&str> {
        let i = s.to_ascii_lowercase().find("charset=")?;
        let rest = s[i + 8..].trim_start_matches(['"', '\'', ' ']);
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':' || c == '.')).unwrap_or(rest.len());
        Some(&rest[..end]).filter(|l| !l.is_empty())
    }
    // Valid UTF-8 is taken as UTF-8 even when the page claims otherwise: legacy text
    // with accents is practically never valid UTF-8, and pages Forum Ark saved itself
    // (`--raw-dir`) are stored as UTF-8 but keep their original `<meta charset>`.
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let label = content_type.and_then(label_after).map(str::to_string).or_else(|| label_after(&head).map(str::to_string));
    if let Some(enc) = label.and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes())) {
        return enc.decode(bytes).0.into_owned();
    }
    encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()
}

/// A link to a phpBB page (phpBB 2 and 3 use the same script names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhpbbLink {
    /// `viewtopic.php?t=ID[&start=N]`
    Topic { id: i64, start: u32 },
    /// `viewtopic.php?p=ID` (opens the page holding that post)
    Post { id: i64 },
    /// `viewforum.php?f=ID[&start=N]`
    Forum { id: i64, start: u32 },
    /// `memberlist.php?mode=viewprofile&u=ID` (3.x) or `profile.php?mode=viewprofile&u=ID` (2.x)
    Member { id: i64 },
}

/// Query parameters of a URL, with `&amp;` decoded. Later keys win.
pub fn query_params(url: &str) -> Vec<(String, String)> {
    let Some((_, q)) = url.split_once('?') else { return Vec::new() };
    let q = q.split('#').next().unwrap_or("").replace("&amp;", "&");
    q.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.to_string()),
            None => (kv.to_ascii_lowercase(), String::new()),
        })
        .collect()
}

fn param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn num<T: std::str::FromStr>(params: &[(String, String)], key: &str) -> Option<T> {
    param(params, key).and_then(|v| v.parse().ok())
}

/// The script file name of a (Wayback-stripped) URL, e.g. `viewtopic.php`.
fn script_name(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit('/').next().unwrap_or("")
}

/// Recognise a phpBB topic, post, forum or member link.
pub fn phpbb_link(url: &str) -> Option<PhpbbLink> {
    let url = strip_wayback(url.trim());
    let script = script_name(url).to_ascii_lowercase();
    let params = query_params(url);
    match script.as_str() {
        "viewtopic.php" => {
            if let Some(id) = num(&params, "t") {
                Some(PhpbbLink::Topic { id, start: num(&params, "start").unwrap_or(0) })
            } else {
                num(&params, "p").map(|id| PhpbbLink::Post { id })
            }
        }
        "viewforum.php" => num(&params, "f").map(|id| PhpbbLink::Forum { id, start: num(&params, "start").unwrap_or(0) }),
        "memberlist.php" | "profile.php" => {
            if param(&params, "mode") == Some("viewprofile") {
                num(&params, "u").map(|id| PhpbbLink::Member { id })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Folder of a forum script, relative to the site root: `/phpBB2/viewtopic.php?t=1` → `/phpBB2/`.
pub fn script_dir(url: &str) -> String {
    let path = normalize_path(url);
    match path.rfind('/') {
        Some(i) => path[..=i].to_string(),
        None => "/".to_string(),
    }
}

/// A link to an SMF (Simple Machines Forum) page. SMF puts everything behind
/// `index.php`, either as a query (`index.php?topic=12.30`, parameters joined by
/// `;`) or as a "queryless" path (`index.php/topic,12.30.html`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmfLink {
    /// `topic=ID.START`
    Topic { id: i64, start: u32 },
    /// `topic=ID.msgPOST` or `msg=POST`
    Post { id: i64 },
    /// `board=ID.START`
    Board { id: i64, start: u32 },
    /// `action=profile;u=ID`
    Member { id: i64 },
}

/// SMF's key/value pairs from either URL style, lower-cased keys, in order.
/// Returns `None` if the URL isn't an SMF `index.php` address.
pub fn smf_params(url: &str) -> Option<Vec<(String, String)>> {
    let url = strip_wayback(url.trim()).replace("&amp;", "&");
    let url = url.split('#').next().unwrap_or("");
    let i = url.find("index.php")?;
    let rest = &url[i + "index.php".len()..];
    let mut out = Vec::new();
    let mut add = |kv: &str, sep: char| {
        if kv.is_empty() {
            return;
        }
        match kv.split_once(sep) {
            Some((k, v)) => out.push((k.to_ascii_lowercase(), v.to_string())),
            None => out.push((kv.to_ascii_lowercase(), String::new())),
        }
    };
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    // Queryless: /topic,12.30.html or /topic,12.0/prev_next,next.html
    for seg in path.split('/') {
        let seg = seg.strip_suffix(".html").unwrap_or(seg);
        add(seg, ',');
    }
    for kv in query.split([';', '&']) {
        add(kv, '=');
    }
    Some(out)
}

/// Recognise an SMF topic, post, board or member link.
pub fn smf_link(url: &str) -> Option<SmfLink> {
    let params = smf_params(url)?;
    let get = |k: &str| params.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
    if let Some(v) = get("topic") {
        let (id, rest) = v.split_once('.').unwrap_or((v, "0"));
        let id: i64 = id.parse().ok()?;
        if let Some(m) = rest.strip_prefix("msg") {
            return m.parse().ok().map(|id| SmfLink::Post { id });
        }
        return rest.parse().ok().map(|start| SmfLink::Topic { id, start });
    }
    if let Some(m) = get("msg") {
        if get("action").is_none() {
            return m.parse().ok().map(|id| SmfLink::Post { id });
        }
    }
    if let Some(v) = get("board") {
        if get("action").is_none() {
            let (id, rest) = v.split_once('.').unwrap_or((v, "0"));
            return Some(SmfLink::Board { id: id.parse().ok()?, start: rest.parse().unwrap_or(0) });
        }
    }
    if get("action") == Some("profile") && get("sa").is_none() {
        return get("u").and_then(|u| u.parse().ok()).map(|id| SmfLink::Member { id });
    }
    None
}

/// A link to an Invision Power Board (IPB) page. IPB 3 and 4 use "friendly" paths
/// (`/topic/12-title/page-2`, `/forum/3-board/`, `/user/7-name/`, `/profile/7-name/`),
/// also behind `index.php?/topic/...` when URL rewriting was off; IPB 1 and 2 use
/// queries (`index.php?showtopic=12&st=20`, `?showforum=3`, `?showuser=7`, `act=ST&t=12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpbLink {
    /// A topic page: `page` (1-based page number) or `start` (post offset, IPB 2 and early 3).
    Topic { id: i64, page: u32, start: u32 },
    /// A link that opens the page holding one post.
    Post { id: i64 },
    Forum { id: i64, page: u32, start: u32 },
    Member { id: i64 },
}

/// Parts of an IPB address: the friendly path (if any), and the query parameters.
pub struct IpbParts {
    /// Path segments after the host (friendly form), e.g. `["topic", "12-title", "page-2"]`.
    pub segments: Vec<String>,
    /// Lower-cased query keys with their values, `&amp;` decoded.
    pub params: Vec<(String, String)>,
    /// Folder of the script / friendly root, e.g. `/` or `/forums/`.
    pub dir: String,
    /// `index.php?/` prefix when URL rewriting was off (`/forums/index.php?`), else empty.
    pub script_prefix: String,
    /// Friendly route index in `segments`, if any.
    route_at: Option<usize>,
}

const IPB_ROUTES: [&str; 4] = ["topic", "forum", "user", "profile"];

fn leading_id(seg: &str) -> Option<i64> {
    let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = &seg[digits.len()..];
    if digits.is_empty() || !(rest.is_empty() || rest.starts_with('-')) {
        return None;
    }
    digits.parse().ok()
}

/// Split an IPB address. `None` for empty input.
pub fn ipb_parts(url: &str) -> Option<IpbParts> {
    let url = strip_wayback(url.trim()).replace("&amp;", "&");
    let url = url.split('#').next().unwrap_or("");
    // Site-relative path + query.
    let rel = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => url,
    };
    let (path, query) = rel.split_once('?').unwrap_or((rel, ""));
    let mut script_prefix = String::new();
    let (friendly, query) = if let Some(q) = query.strip_prefix('/') {
        // index.php?/topic/12-x/&page=2 (IPB 4) or index.php?/topic/12-x/page__st__20 (IPB 3)
        script_prefix = format!("{path}?");
        let (f, rest) = q.split_once('&').unwrap_or((q, ""));
        (format!("/{f}"), rest.to_string())
    } else {
        (path.to_string(), query.to_string())
    };
    let segments: Vec<String> = friendly.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let route_at = segments
        .iter()
        .enumerate()
        .position(|(i, s)| IPB_ROUTES.contains(&s.as_str()) && segments.get(i + 1).is_some_and(|n| leading_id(n).is_some()));
    let params = query
        .split(['&', ';'])
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.to_string()),
            None => (kv.to_ascii_lowercase(), String::new()),
        })
        .collect();
    let dir = if !script_prefix.is_empty() {
        match path.rfind('/') {
            Some(i) => path[..=i].to_string(),
            None => "/".into(),
        }
    } else if let Some(i) = route_at {
        let d: Vec<&str> = segments[..i].iter().map(String::as_str).collect();
        if d.is_empty() { "/".into() } else { format!("/{}/", d.join("/")) }
    } else {
        match path.rfind('/') {
            Some(i) => path[..=i].to_string(),
            None => "/".into(),
        }
    };
    let dir = if dir.starts_with('/') { dir } else { format!("/{dir}") };
    Some(IpbParts { segments, params, dir, script_prefix, route_at })
}

impl IpbParts {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.params.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn num<T: std::str::FromStr>(&self, key: &str) -> Option<T> {
        self.get(key).and_then(|v| v.parse().ok())
    }
    /// `(route, id, segments after the id)` of a friendly address.
    pub fn route(&self) -> Option<(&str, i64, &[String])> {
        let i = self.route_at?;
        Some((self.segments[i].as_str(), leading_id(&self.segments[i + 1])?, &self.segments[i + 2..]))
    }
}

/// Recognise an IPB topic, post, forum or member link.
pub fn ipb_link(url: &str) -> Option<IpbLink> {
    let parts = ipb_parts(url)?;
    let p = &parts;
    if let Some((route, id, rest)) = p.route() {
        let mut page = p.num::<u32>("page").unwrap_or(1).max(1);
        let mut start = p.num::<u32>("st").unwrap_or(0);
        let mut post: Option<i64> = None;
        let mut i = 0;
        while i < rest.len() {
            let seg = rest[i].as_str();
            if seg == "page" {
                page = rest.get(i + 1)?.parse().ok()?;
                i += 2;
                continue;
            }
            if let Some(n) = seg.strip_prefix("page-") {
                page = n.parse().ok()?;
            } else if let Some(kv) = seg.strip_prefix("page__") {
                // page__st__20, page__pid__123, page__view__findpost__p__123
                let kv: Vec<&str> = kv.split("__").collect();
                for pair in kv.chunks(2) {
                    match pair {
                        ["st", v] => start = v.parse().ok()?,
                        ["pid", v] | ["p", v] => post = v.parse().ok(),
                        ["view", _] | ["hl", _] | ["gopid", _] | ["fromsearch", _] | ["s", _] => {}
                        _ => {}
                    }
                }
            } else {
                return None; // /topic/12-x/unread/, /profile/7-x/content/ ...
            }
            i += 1;
        }
        let comment = (p.get("do").is_some_and(|d| d.eq_ignore_ascii_case("findComment")))
            .then(|| p.num::<i64>("comment"))
            .flatten();
        post = post.or(comment).or_else(|| p.num("pid")).or_else(|| p.num("p"));
        return match route {
            "topic" => Some(match post {
                Some(id) => IpbLink::Post { id },
                None => IpbLink::Topic { id, page: page.max(1), start },
            }),
            "forum" => Some(IpbLink::Forum { id, page: page.max(1), start }),
            _ if rest.is_empty() && p.get("do").is_none() && p.get("tab").is_none() => Some(IpbLink::Member { id }),
            _ => None,
        };
    }
    // IPB 2 "FURL" search-engine addresses: `Title-t681.html`, `Title-t681-s20.html`,
    // `Board-f12.html`, `Name-m10.html`.
    if p.params.is_empty() {
        if let Some(link) = p.segments.last().and_then(|s| ipb_furl(s)) {
            return Some(link);
        }
    }
    // Query style (IPB 1, 2, and 3 without friendly URLs).
    let st = p.num::<u32>("st").unwrap_or(0);
    let act = p.get("act").map(str::to_ascii_lowercase);
    let view = p.get("view").map(str::to_ascii_lowercase);
    if let Some(id) = p.num::<i64>("showtopic").or_else(|| (act.as_deref() == Some("st")).then(|| p.num("t")).flatten()) {
        if view.as_deref() == Some("findpost") {
            if let Some(pid) = p.num::<i64>("p").or_else(|| p.num("pid")) {
                return Some(IpbLink::Post { id: pid });
            }
        }
        return Some(IpbLink::Topic { id, page: 1, start: st });
    }
    if let Some(id) = p.num::<i64>("showforum").or_else(|| (act.as_deref() == Some("sf")).then(|| p.num("f")).flatten()) {
        return Some(IpbLink::Forum { id, page: 1, start: st });
    }
    if let Some(id) = p.num::<i64>("showuser").or_else(|| (act.as_deref() == Some("profile")).then(|| p.num("mid")).flatten()) {
        return Some(IpbLink::Member { id });
    }
    let findpost = act.as_deref() == Some("findpost") || p.get("section").is_some_and(|s| s.eq_ignore_ascii_case("findpost"));
    if findpost {
        return p.num::<i64>("pid").or_else(|| p.num("p")).map(|id| IpbLink::Post { id });
    }
    None
}

fn ipb_furl(seg: &str) -> Option<IpbLink> {
    let stem = seg.strip_suffix(".html")?;
    // Read `-<letter><digits>` groups from the end: `-t681-s20`, `-f12`, `-m10`.
    let mut groups: Vec<(char, u64)> = Vec::new();
    let mut rest = stem;
    loop {
        let i = rest.rfind('-')?;
        let g = &rest[i + 1..];
        let mut chars = g.chars();
        let kind = chars.next()?;
        let num: String = chars.collect();
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) || !matches!(kind, 't' | 's' | 'f' | 'm') {
            break;
        }
        groups.push((kind, num.parse().ok()?));
        rest = &rest[..i];
        if kind != 's' {
            break;
        }
    }
    let start = groups.iter().find(|g| g.0 == 's').map_or(0, |g| g.1 as u32);
    let (kind, id) = *groups.iter().find(|g| g.0 != 's')?;
    let id = id as i64;
    Some(match kind {
        't' => IpbLink::Topic { id, page: 1, start },
        'f' => IpbLink::Forum { id, page: 1, start },
        _ => IpbLink::Member { id },
    })
}

/// Post id from an IPB `#entry123` (IPB 2/3) or `#comment-123` (IPB 4) fragment.
pub fn ipb_entry(url: &str) -> Option<i64> {
    let frag = url.split_once('#')?.1;
    frag.strip_prefix("entry").or_else(|| frag.strip_prefix("comment-")).and_then(|n| n.parse().ok())
}

/// Canonical site-relative address of an IPB topic, forum or member page (page 1),
/// keeping the address style the forum used: `/topic/12-title/` or
/// `/index.php?showtopic=12`.
pub fn ipb_base_path(url: &str) -> Option<String> {
    let p = ipb_parts(url)?;
    if let Some(i) = p.route_at {
        let route = &p.segments[i];
        let slug = &p.segments[i + 1];
        if p.script_prefix.is_empty() {
            return Some(format!("{}{route}/{slug}/", p.dir));
        }
        return Some(format!("{}/{route}/{slug}/", p.script_prefix));
    }
    let script = {
        let u = strip_wayback(url.trim());
        let rel = match u.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
            None => u,
        };
        let path = rel.split(['?', '#']).next().unwrap_or("");
        path.rsplit('/').next().unwrap_or("").to_string()
    };
    let (key, id) = match ipb_link(url)? {
        IpbLink::Topic { id, .. } => ("showtopic", id),
        IpbLink::Forum { id, .. } => ("showforum", id),
        IpbLink::Member { id } => ("showuser", id),
        IpbLink::Post { .. } => return None,
    };
    Some(format!("{}{script}?{key}={id}", p.dir))
}

// ---------------------------------------------------------------- Vanilla Forums

/// A link on a Vanilla Forums site. Vanilla boards ("categories") have names, not
/// numbers, in their addresses, so they get a stable number from the name
/// ([`vanilla_category_id`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VanillaLink {
    /// `/discussion/12/title[/p3]`
    Discussion { id: i64, page: u32 },
    /// `/discussion/comment/99#Comment_99`: opens the page holding one reply.
    Comment { id: i64 },
    /// `/categories/name[/p2]`
    Category { id: i64, page: u32 },
}

/// The opening post of a Vanilla discussion has the discussion's number, and replies
/// are numbered separately, so opening posts are stored as this plus the discussion id.
pub const VANILLA_FIRST_POST: i64 = 1_000_000_000_000;

/// Vanilla wraps outside links in a warning page: `/home/leaving?target=<encoded URL>`.
/// Returns the real destination.
pub fn vanilla_leaving_target(url: &str) -> Option<String> {
    let (path, query) = url.split_once('?')?;
    if !path.ends_with("/home/leaving") {
        return None;
    }
    let raw = query.split('&').find_map(|p| p.strip_prefix("target="))?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    let target = String::from_utf8(out).ok()?;
    (target.starts_with("http://") || target.starts_with("https://")).then_some(target)
}

/// Stable number for a Vanilla category name (FNV-1a, kept within 53 bits for JavaScript).
pub fn vanilla_category_id(slug: &str) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in slug.trim_matches('/').to_ascii_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    ((h & ((1u64 << 53) - 1)) as i64).max(1)
}

fn vanilla_segments(url: &str) -> Vec<String> {
    let u = strip_wayback(url.trim());
    let rel = match u.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |i| &rest[i..]),
        None => u,
    };
    let path = rel.split(['?', '#']).next().unwrap_or("");
    path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

fn vanilla_page(seg: &str) -> Option<u32> {
    let n = seg.strip_prefix('p')?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// Recognise a Vanilla discussion, reply or category address.
pub fn vanilla_link(url: &str) -> Option<VanillaLink> {
    let seg = vanilla_segments(url);
    let num = |s: &str| -> Option<i64> { s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse().ok()).flatten() };
    let i = seg.iter().position(|s| s == "discussion" || s == "categories")?;
    let rest = &seg[i + 1..];
    if seg[i] == "discussion" {
        if rest.first().map(String::as_str) == Some("comment") {
            return (rest.len() == 2).then(|| num(&rest[1])).flatten().map(|id| VanillaLink::Comment { id });
        }
        let id = num(rest.first()?)?;
        let page = match &rest[1..] {
            [] => 1,
            [one] => vanilla_page(one).unwrap_or(1),
            [_, last] => vanilla_page(last)?,
            _ => return None,
        };
        return Some(VanillaLink::Discussion { id, page: page.max(1) });
    }
    let slug = rest.first()?;
    // XenForo also has `/categories/name.12/`: a dot before a trailing number is never Vanilla.
    if slug.rsplit_once('.').is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let page = match &rest[1..] {
        [] => 1,
        [last] => vanilla_page(last)?,
        _ => return None,
    };
    Some(VanillaLink::Category { id: vanilla_category_id(slug), page: page.max(1) })
}

/// Page-1 address of a Vanilla discussion or category, keeping the community folder:
/// `/dead-by-daylight/discussion/470001/remove-luck-offerings`.
pub fn vanilla_base_path(url: &str) -> Option<String> {
    let seg = vanilla_segments(url);
    let i = seg.iter().position(|s| s == "discussion" || s == "categories")?;
    let mut keep: Vec<&str> = seg[..i + 1].iter().map(String::as_str).collect();
    let rest = &seg[i + 1..];
    match vanilla_link(url)? {
        VanillaLink::Discussion { .. } => {
            keep.push(&rest[0]);
            if let Some(slug) = rest.get(1).filter(|s| vanilla_page(s).is_none()) {
                keep.push(slug);
            }
        }
        VanillaLink::Category { .. } => keep.push(&rest[0]),
        VanillaLink::Comment { .. } => return None,
    }
    Some(format!("/{}", keep.join("/")))
}

/// A link to a vBulletin 3/4 page. vBulletin has many address styles:
/// `showthread.php?t=12&page=2` (vB 3), `showthread.php?12-title/page2` and
/// `showthread.php/12-title/page2` (vB 4 "basic"/"advanced" friendly URLs),
/// `/threads/12-title/page2` (vB 4 "advanced" rewrite), and the vBSEO add-on's
/// `/10-board/12-title-2.html` or `/10/board/12/title/page-2/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VbLink {
    Thread { id: i64, page: u32 },
    Post { id: i64 },
    Forum { id: i64, page: u32 },
    Member { id: i64 },
}

/// `12-some-title` or `12` → 12 (vBulletin's "ID-slug" segments).
fn vb_id_slug(seg: &str) -> Option<i64> {
    let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = &seg[digits.len()..];
    if digits.is_empty() || !(rest.is_empty() || rest.starts_with('-')) {
        return None;
    }
    // XenForo writes `slug.123`: a dot followed by digits means it isn't vBulletin.
    if seg.rsplit_once('.').is_some_and(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    digits.parse().ok()
}

/// `page2` / `page-2` → 2.
fn vb_page_seg(seg: &str) -> Option<u32> {
    let n = seg.strip_prefix("page")?;
    let n = n.strip_prefix('-').unwrap_or(n);
    n.parse().ok().filter(|&n| n >= 1)
}

/// Recognise a vBulletin thread, post, forum or member link.
pub fn vb_link(url: &str) -> Option<VbLink> {
    let url = strip_wayback(url.trim()).replace("&amp;", "&");
    let url = url.split('#').next().unwrap_or("");
    let rel = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => url,
    };
    let (path, query) = rel.split_once('?').unwrap_or((rel, ""));
    let params: Vec<(String, String)> = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.to_string()),
            None => (kv.to_string(), String::new()),
        })
        .collect();
    let get = |k: &str| params.iter().find(|(key, _)| key == k).and_then(|(_, v)| v.parse::<i64>().ok());
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // Script addresses: .../showthread.php?..., .../showthread.php/12-title/page2
    if let Some(si) = segs.iter().position(|s| s.ends_with(".php")) {
        let script = segs[si].to_ascii_lowercase();
        let after: Vec<&str> = segs[si + 1..].to_vec();
        // vB 4 "basic": the first query item is `12-title[/page2]` without `=`.
        let (friendly_id, friendly_page) = {
            let first = params.first().filter(|(_, v)| v.is_empty()).map(|(k, _)| k.as_str());
            let parts: Vec<&str> = match first {
                Some(f) => f.split('/').collect(),
                None => after.clone(),
            };
            let id = parts.first().and_then(|s| vb_id_slug(s));
            let page = parts.get(1).and_then(|s| vb_page_seg(s));
            (id, page)
        };
        let page = get("page").or_else(|| get("pagenumber")).map(|p| p.max(1) as u32).or(friendly_page).unwrap_or(1);
        return match script.as_str() {
            "showthread.php" => {
                if params.iter().any(|(k, _)| k == "goto" || k == "mode") {
                    return None;
                }
                if let Some(p) = get("p").or_else(|| get("postid")) {
                    return Some(VbLink::Post { id: p });
                }
                get("t").or_else(|| get("threadid")).or(friendly_id).map(|id| VbLink::Thread { id, page })
            }
            "showpost.php" => get("p").or_else(|| get("postid")).map(|id| VbLink::Post { id }),
            "forumdisplay.php" => get("f").or_else(|| get("forumid")).or(friendly_id).map(|id| VbLink::Forum { id, page }),
            "member.php" => get("u").or_else(|| get("userid")).or(friendly_id).map(|id| VbLink::Member { id }),
            _ => None,
        };
    }
    if !query.is_empty() && !params.iter().all(|(k, _)| k.starts_with("utm_") || k == "s") {
        return None;
    }
    // vB 4 advanced rewrite: /threads/12-title[/page2], /forums/3-name[/page2], /members/7-name
    if let Some(ri) = segs.iter().position(|s| matches!(*s, "threads" | "forums" | "members")) {
        if let Some(id) = segs.get(ri + 1).and_then(|s| vb_id_slug(s)) {
            let rest = &segs[ri + 2..];
            let page = match rest {
                [] => 1,
                [p] => vb_page_seg(p)?,
                _ => return None,
            };
            return Some(match segs[ri] {
                "threads" => VbLink::Thread { id, page },
                "forums" => VbLink::Forum { id, page },
                _ => VbLink::Member { id },
            });
        }
        return None;
    }
    // vBSEO, style 1: /10-board/12-title[-2].html, posts /10-board/12-title-post345.html,
    // board pages /10-board/ and /10-board/index2.html
    if let [board, rest @ ..] = segs.as_slice() {
        if vb_id_slug(board).is_some() && board.contains('-') {
            let board_id = vb_id_slug(board)?;
            return match rest {
                [] => Some(VbLink::Forum { id: board_id, page: 1 }),
                [file] if file.starts_with("index") && file.ends_with(".html") => {
                    let n = &file[5..file.len() - 5];
                    Some(VbLink::Forum { id: board_id, page: if n.is_empty() { 1 } else { n.parse().ok()? } })
                }
                [file] if file.ends_with(".html") => {
                    let stem = &file[..file.len() - 5];
                    let id = vb_id_slug(stem)?;
                    if let Some((_, p)) = stem.rsplit_once("-post") {
                        if let Ok(pid) = p.parse::<i64>() {
                            return Some(VbLink::Post { id: pid });
                        }
                    }
                    // A trailing "-N" is the page number (titles ending in a number then
                    // read as a page; the parser takes the real page from the page itself).
                    let page = stem
                        .rsplit_once('-')
                        .and_then(|(head, n)| (head.contains('-') || head.chars().all(|c| c.is_ascii_digit())).then_some(n))
                        .filter(|_| stem.matches('-').count() >= 2)
                        .and_then(|n| n.parse::<u32>().ok())
                        .filter(|&n| n >= 2 && n < 10_000)
                        .unwrap_or(1);
                    Some(VbLink::Thread { id, page })
                }
                _ => None,
            };
        }
    }
    // vBSEO, style 3: /board-slug/12-title[-2].html (the board has no number in the address)
    if let [board, file] = segs.as_slice() {
        if file.ends_with(".html") && vb_id_slug(board).is_none() && !board.contains('.') {
            let stem = &file[..file.len() - 5];
            if let Some(id) = vb_id_slug(stem).filter(|_| stem.contains('-')) {
                if let Some((_, p)) = stem.rsplit_once("-post") {
                    if let Ok(pid) = p.parse::<i64>() {
                        return Some(VbLink::Post { id: pid });
                    }
                }
                let page = stem
                    .rsplit_once('-')
                    .filter(|_| stem.matches('-').count() >= 2)
                    .and_then(|(_, n)| n.parse::<u32>().ok())
                    .filter(|&n| (2..10_000).contains(&n))
                    .unwrap_or(1);
                return Some(VbLink::Thread { id, page });
            }
        }
    }
    // vBSEO, style 2: /10/board/12/title/[page-2/], board /10/board/[page-2/]
    let num = |s: &str| s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty();
    match segs.as_slice() {
        [f, b, t, _title] if num(f) && !num(b) && num(t) => Some(VbLink::Thread { id: t.parse().ok()?, page: 1 }),
        [f, b, t, _title, p] if num(f) && !num(b) && num(t) => {
            Some(VbLink::Thread { id: t.parse().ok()?, page: vb_page_seg(p)? })
        }
        [f, b] if num(f) && !num(b) && path.ends_with('/') => Some(VbLink::Forum { id: f.parse().ok()?, page: 1 }),
        [f, b, p] if num(f) && !num(b) => Some(VbLink::Forum { id: f.parse().ok()?, page: vb_page_seg(p)? }),
        _ => None,
    }
}

/// The address of a vBulletin thread or board in the forum's own style, without the page part
/// (`/forum/showthread.php?t=12`, `/showthread.php/12-title`, `/10-board/12-title.html`).
pub fn vb_page1_path(url: &str) -> String {
    let url = strip_wayback(url.trim()).replace("&amp;", "&");
    let url = url.split('#').next().unwrap_or("");
    let rel = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]).to_string(),
        None => url.to_string(),
    };
    let (path, query) = rel.split_once('?').map_or((rel.as_str(), ""), |(p, q)| (p, q));
    if path.ends_with("showthread.php") || path.ends_with("forumdisplay.php") {
        let key = if path.ends_with("showthread.php") { ["t", "threadid"] } else { ["f", "forumid"] };
        for kv in query.split('&') {
            if let Some((k, v)) = kv.split_once('=') {
                if key.contains(&k.to_ascii_lowercase().as_str()) {
                    // Keep the forum's own parameter name (vB 2 era forums only knew `threadid`).
                    return format!("{path}?{}={v}", k.to_ascii_lowercase());
                }
            }
        }
        // vB 4 basic: ?12-title/page2
        let first = query.split('&').next().unwrap_or("");
        let first = first.split('/').next().unwrap_or("");
        return if first.is_empty() { path.to_string() } else { format!("{path}?{first}") };
    }
    let mut segs: Vec<&str> = path.split('/').collect();
    if segs.last().is_some_and(|s| s.is_empty()) {
        segs.pop();
    }
    if segs.last().is_some_and(|s| vb_page_seg(s).is_some()) {
        segs.pop();
        return format!("{}/", segs.join("/")).replace("//", "/");
    }
    let joined = segs.join("/");
    // vBSEO -2.html → .html
    if let Some(stem) = joined.strip_suffix(".html") {
        if let Some((head, n)) = stem.rsplit_once('-') {
            if n.parse::<u32>().is_ok_and(|n| n >= 2) && head.rsplit('/').next().is_some_and(|f| f.contains('-')) {
                if let Some(VbLink::Thread { page, .. }) = vb_link(&joined) {
                    if page > 1 {
                        return format!("{head}.html");
                    }
                }
            }
        }
    }
    if path.ends_with('/') { format!("{joined}/") } else { joined }
}

/// A link to a Discourse page: topics `/t/slug/123[/45][?page=2]` (45 = post number in the
/// topic), categories `/c/parent/child/10[?page=1]` (category pages count from 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscourseLink {
    Topic { id: i64, page: u32 },
    Post { topic: i64, number: i64 },
    Category { id: i64, page: u32 },
}

/// Discourse posts have no global number in the pages the Wayback Machine keeps, only their
/// position in the topic, so a post's id is `topic × 100 000 + position`.
pub const DISCOURSE_POST_BASE: i64 = 100_000;

pub fn discourse_post_id(topic: i64, number: i64) -> i64 {
    topic * DISCOURSE_POST_BASE + number
}

/// Recognise a Discourse topic, post or category link.
pub fn discourse_link(url: &str) -> Option<DiscourseLink> {
    let url = strip_wayback(url.trim()).replace("&amp;", "&");
    let url = url.split('#').next().unwrap_or("");
    let rel = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => url,
    };
    let (path, query) = rel.split_once('?').unwrap_or((rel, ""));
    let page_param = query.split('&').find_map(|kv| kv.strip_prefix("page=")).and_then(|v| v.parse::<u32>().ok());
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let num = |s: &str| !s.is_empty() && s.len() < 12 && s.chars().all(|c| c.is_ascii_digit());
    if segs.last().is_some_and(|s| s.ends_with(".json") || s.ends_with(".rss") || s.ends_with(".md")) || segs.contains(&"print") {
        return None;
    }
    if let Some(i) = segs.iter().position(|s| *s == "t") {
        let rest = &segs[i + 1..];
        let (id, post) = match rest {
            [id] if num(id) => (id, None),
            [slug, id] if num(id) && !num(slug) => (id, None),
            [id, n] if num(id) && num(n) => (id, Some(n)),
            [_slug, id, n] if num(id) && num(n) => (id, Some(n)),
            _ => return None,
        };
        let id: i64 = id.parse().ok()?;
        if let Some(n) = post.and_then(|n| n.parse::<i64>().ok()).filter(|&n| n > 1) {
            return Some(DiscourseLink::Post { topic: id, number: n });
        }
        return Some(DiscourseLink::Topic { id, page: page_param.unwrap_or(1).max(1) });
    }
    if let Some(i) = segs.iter().position(|s| *s == "c") {
        // /c/slug/7, /c/parent/child/10, /c/slug/7/l/latest, /c/7
        let id = segs[i + 1..].iter().take_while(|s| **s != "l" && **s != "none").filter(|s| num(s)).last()?;
        let after_l = segs[i + 1..].iter().position(|s| *s == "l");
        if let Some(l) = after_l {
            if !matches!(segs.get(i + 2 + l), Some(&"latest") | None) {
                return None; // top, new, unread, ... views of the same topics
            }
        }
        return Some(DiscourseLink::Category { id: id.parse().ok()?, page: page_param.map_or(1, |p| p + 1) });
    }
    None
}

/// A page saved by HTTrack: its original address (from the `<!-- Mirrored from host/path by
/// HTTrack ... , Sat, 19 Dec 2020 22:24:10 GMT -->` note), the save time as `YYYYMMDDhhmmss`,
/// and the HTML with HTTrack's local file names turned back into script addresses
/// (`showthread0d84-2.html?threadid=5` → `showthread.php?threadid=5`), so links resolve
/// like on the live forum. `None` for pages without the note.
/// A page saved under its own address as folders (`…/http:/host/path?query`, as wget -x
/// and HTTrack's "new/" trees do): rebuild the address. The `#fragment` is dropped.
pub fn url_from_saved_path(path: &str) -> Option<String> {
    for scheme in ["http", "https"] {
        let marker = format!("/{scheme}:/");
        if let Some(i) = path.find(&marker).or_else(|| path.starts_with(&marker[1..]).then_some(0).map(|_| usize::MAX)) {
            let rest = if i == usize::MAX { &path[marker.len() - 1..] } else { &path[i + marker.len()..] };
            let rest = rest.split('#').next().unwrap_or(rest);
            if rest.is_empty() || !rest.contains('.') {
                return None;
            }
            return Some(format!("{scheme}://{rest}"));
        }
    }
    None
}

pub fn undo_httrack(html: &str) -> Option<(String, String, Option<String>)> {
    let i = html.find("Mirrored from ")?;
    let rest = &html[i + 14..];
    let end = rest.find(" by HTTrack")?;
    if end > 2000 {
        return None;
    }
    let addr = rest[..end].trim().replace("&amp;", "&");
    let url = if addr.contains("://") { addr } else { format!("http://{addr}") };
    let captured = rest[end..].split("-->").next().and_then(|note| {
        let date = note.rsplit_once(", ").map(|(_, d)| d.trim())?;
        chrono::NaiveDateTime::parse_from_str(date.trim_end_matches(" GMT").trim(), "%a %d %b %Y %H:%M:%S")
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(date.trim_end_matches(" GMT").trim(), "%d %b %Y %H:%M:%S"))
            .ok()
            .map(|d| d.format("%Y%m%d%H%M%S").to_string())
    });
    Some((httrack_names_to_scripts(html), url, captured))
}

/// `showthread0d84.html?` / `forumdisplay2a01-3.html?` → `showthread.php?` (HTTrack names a
/// saved query page after its script plus a 4-digit hex hash and an optional `-N`).
fn httrack_names_to_scripts(html: &str) -> String {
    const SCRIPTS: [&str; 10] = [
        "showthread", "forumdisplay", "showpost", "printthread", "member", "viewtopic", "viewforum", "index", "topic", "forum",
    ];
    let b = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        let boundary = i == 0 || matches!(b[i - 1], b'"' | b'\'' | b'/' | b'=' | b' ');
        if boundary {
            if let Some(name) = SCRIPTS.iter().find(|n| html[i..].starts_with(**n)) {
                let mut j = i + name.len();
                let hex = j + 4 <= b.len() && b[j..j + 4].iter().all(|c| c.is_ascii_hexdigit());
                if hex {
                    j += 4;
                    if j < b.len() && b[j] == b'-' {
                        let k = j + 1;
                        let mut m = k;
                        while m < b.len() && b[m].is_ascii_digit() {
                            m += 1;
                        }
                        if m > k {
                            j = m;
                        }
                    }
                    if html[j..].starts_with(".html?") {
                        out.push_str(&html[last..i]);
                        out.push_str(name);
                        out.push_str(".php?");
                        i = j + 6;
                        last = i;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out.push_str(&html[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayback_prefixes() {
        assert_eq!(
            strip_wayback("https://web.archive.org/web/20190101120000/https://f.example/threads/a.1/"),
            "https://f.example/threads/a.1/"
        );
        assert_eq!(
            strip_wayback("/web/20190101120000im_/https://f.example/a.png"),
            "https://f.example/a.png"
        );
        assert_eq!(strip_wayback("https://f.example/threads/a.1/"), "https://f.example/threads/a.1/");
    }

    #[test]
    fn normalize() {
        assert_eq!(
            normalize_path("https://web.archive.org/web/2019/https://f.example/threads/a.1/page-2?x=1#post-5"),
            "/threads/a.1/page-2"
        );
        assert_eq!(normalize_path("http://f.example/index.php?threads/a.1/&page=2"), "/threads/a.1/");
        assert_eq!(normalize_path("/members/bob.7/"), "/members/bob.7/");
    }

    #[test]
    fn ids_and_pages() {
        assert_eq!(id_after("/threads/my-title.1234/page-2", "threads"), Some(1234));
        assert_eq!(id_after("/threads/1234/", "threads"), Some(1234));
        assert_eq!(id_after("/forums/a.b.c.99/", "forums"), Some(99));
        assert_eq!(id_after("/forums/", "forums"), None);
        assert_eq!(page_number("/threads/a.1/page-7"), 7);
        assert_eq!(page_number("/threads/a.1/"), 1);
        assert_eq!(base_path("/threads/a.1/page-7", "threads").as_deref(), Some("/threads/a.1/"));
    }

    #[test]
    fn vanilla_links() {
        use VanillaLink::*;
        let d = "https://forums.bhvr.com/dead-by-daylight/discussion/470001/remove-luck-offerings";
        assert_eq!(vanilla_link(d), Some(Discussion { id: 470001, page: 1 }));
        assert_eq!(vanilla_link(&format!("{d}/p3")), Some(Discussion { id: 470001, page: 3 }));
        assert_eq!(vanilla_link("https://forum.bikeradar.com/discussion/12422249/"), Some(Discussion { id: 12422249, page: 1 }));
        assert_eq!(vanilla_link("https://forum.bikeradar.com/discussion/12422249/p2"), Some(Discussion { id: 12422249, page: 2 }));
        assert_eq!(vanilla_link("/dead-by-daylight/discussion/comment/4099619/#Comment_4099619"), Some(Comment { id: 4099619 }));
        assert_eq!(vanilla_link("https://f.example/discussion/embed/12"), None);
        assert_eq!(vanilla_link("https://f.example/discussion/12/a/b/c"), None);
        let c = vanilla_category_id("suggestions");
        assert_eq!(vanilla_link("https://forums.bhvr.com/dead-by-daylight/categories/suggestions"), Some(Category { id: c, page: 1 }));
        assert_eq!(vanilla_link("https://forums.bhvr.com/dead-by-daylight/categories/suggestions/p4"), Some(Category { id: c, page: 4 }));
        assert_eq!(vanilla_link("https://forums.bhvr.com/dead-by-daylight/categories"), None);
        assert_eq!(vanilla_link("https://f.example/profile/bob"), None);
        assert_eq!(vanilla_link("https://forums.rpgmakerweb.com/index.php?categories/plugins.5/"), None);
        assert_eq!(vanilla_link("https://f.example/categories/game-dev.5/"), None);
        assert_eq!(vanilla_category_id("Suggestions"), c);
        assert_eq!(
            vanilla_leaving_target("https://forums.bhvr.com/dead-by-daylight/home/leaving?allowTrusted=1&target=https%3A%2F%2Fus.v-cdn.net%2F6030815%2Fuploads%2Fimage.png").as_deref(),
            Some("https://us.v-cdn.net/6030815/uploads/image.png")
        );
        assert_eq!(vanilla_leaving_target("https://f.example/home/leaving?target=javascript%3Aalert(1)"), None);
        assert_eq!(vanilla_leaving_target("https://f.example/discussion/1?target=x"), None);
        assert!(c > 0 && c < (1 << 53));
        assert_eq!(vanilla_base_path(&format!("{d}/p3")).as_deref(), Some("/dead-by-daylight/discussion/470001/remove-luck-offerings"));
        assert_eq!(vanilla_base_path("https://forum.bikeradar.com/discussion/12422249/p2").as_deref(), Some("/discussion/12422249"));
        assert_eq!(vanilla_base_path("https://f.example/x/categories/news/p2").as_deref(), Some("/x/categories/news"));
    }

    #[test]
    fn smf_links() {
        use SmfLink::*;
        assert_eq!(smf_link("https://f.example/index.php?topic=4.25"), Some(Topic { id: 4, start: 25 }));
        assert_eq!(smf_link("http://f.example:80/index.php/topic,20005.0.html"), Some(Topic { id: 20005, start: 0 }));
        assert_eq!(smf_link("http://f.example/index.php/topic,20005.msg252118.html#msg252118"), Some(Post { id: 252118 }));
        assert_eq!(smf_link("https://f.example/index.php?topic=4.msg561960#msg561960"), Some(Post { id: 561960 }));
        assert_eq!(smf_link("https://f.example/index.php?msg=561971"), Some(Post { id: 561971 }));
        assert_eq!(smf_link("https://f.example/forum/index.php?board=13.0"), Some(Board { id: 13, start: 0 }));
        assert_eq!(smf_link("http://f.example/index.php/board,108.40.html"), Some(Board { id: 108, start: 40 }));
        assert_eq!(smf_link("https://f.example/index.php?action=profile;u=5903"), Some(Member { id: 5903 }));
        assert_eq!(smf_link("https://f.example/index.php?action=profile;u=5;sa=showPosts"), None);
        assert_eq!(smf_link("https://f.example/index.php?topic=4.new#new"), None);
        assert_eq!(smf_link("https://f.example/index.php#c2"), None);
        assert_eq!(smf_link("https://f.example/index.php?threads/a.1/"), None);
    }

    #[test]
    fn decoding() {
        let latin = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-1\"><p>caf\xe9</p>";
        assert!(decode_html(latin, None).contains("café"));
        assert!(decode_html(b"<p>caf\xe9</p>", None).contains("café"));
        assert!(decode_html("<p>café</p>".as_bytes(), Some("text/html; charset=UTF-8")).contains("café"));
    }

    #[test]
    fn phpbb_links() {
        use PhpbbLink::*;
        assert_eq!(phpbb_link("./viewtopic.php?f=1&amp;t=427852&amp;start=135"), Some(Topic { id: 427852, start: 135 }));
        assert_eq!(phpbb_link("https://web.archive.org/web/2005/http://f.example:80/phpBB/viewtopic.php?t=9"), Some(Topic { id: 9, start: 0 }));
        assert_eq!(phpbb_link("viewtopic.php?p=1101513#1101513"), Some(Post { id: 1101513 }));
        assert_eq!(phpbb_link("/forum/viewforum.php?f=12&start=50"), Some(Forum { id: 12, start: 50 }));
        assert_eq!(phpbb_link("./memberlist.php?mode=viewprofile&amp;u=38086&amp;sid=ab"), Some(Member { id: 38086 }));
        assert_eq!(phpbb_link("profile.php?mode=viewprofile&u=7"), Some(Member { id: 7 }));
        assert_eq!(phpbb_link("memberlist.php?mode=email&u=7"), None);
        assert_eq!(phpbb_link("/threads/a.1/"), None);
        assert_eq!(script_dir("http://f.example:80/phpBB/viewtopic.php?t=9"), "/phpBB/");
        assert_eq!(script_dir("https://f.example/viewtopic.php?t=9"), "/");
    }

    #[test]
    fn ipb_links() {
        use IpbLink::*;
        assert_eq!(ipb_link("http://www.f.example:80/topic/2200-greetings-and-all/"), Some(Topic { id: 2200, page: 1, start: 0 }));
        assert_eq!(ipb_link("http://f.example/topic/21276-forum-rpg/page-5"), Some(Topic { id: 21276, page: 5, start: 0 }));
        assert_eq!(ipb_link("https://f.example/topic/14302-photo-booth/?page=7"), Some(Topic { id: 14302, page: 7, start: 0 }));
        assert_eq!(ipb_link("https://f.example/topic/14302-photo-booth/page/3/"), Some(Topic { id: 14302, page: 3, start: 0 }));
        assert_eq!(ipb_link("http://f.example/topic/123-x/page__st__40"), Some(Topic { id: 123, page: 1, start: 40 }));
        assert_eq!(ipb_link("http://f.example/topic/123-x/page__pid__999#entry999"), Some(Post { id: 999 }));
        assert_eq!(ipb_link("https://f.example/topic/123-x/?do=findComment&amp;comment=79000"), Some(Post { id: 79000 }));
        assert_eq!(ipb_link("http://f.example/topic/123-x/?p=55"), Some(Post { id: 55 }));
        assert_eq!(ipb_link("http://f.example/topic/123-x/unread/"), None);
        assert_eq!(ipb_link("http://f.example/forum/10-general/page-12"), Some(Forum { id: 10, page: 12, start: 0 }));
        assert_eq!(ipb_link("https://f.example/forum/10-general/?page=0"), Some(Forum { id: 10, page: 1, start: 0 }));
        assert_eq!(ipb_link("http://f.example/user/7123-reat/"), Some(Member { id: 7123 }));
        assert_eq!(ipb_link("https://f.example/profile/18865-king/"), Some(Member { id: 18865 }));
        assert_eq!(ipb_link("https://f.example/profile/18865-king/reputation/"), None);
        assert_eq!(ipb_link("https://f.example/profile/18865-king/?do=hovercard"), None);
        assert_eq!(ipb_link("http://f.example/index.php?/topic/12-x/&page=2"), Some(Topic { id: 12, page: 2, start: 0 }));
        assert_eq!(ipb_link("http://f.example:80/?showtopic=139&st=40"), Some(Topic { id: 139, page: 1, start: 40 }));
        assert_eq!(ipb_link("http://f.example/index.php?showtopic=139&view=findpost&p=1626"), Some(Post { id: 1626 }));
        assert_eq!(ipb_link("http://f.example/index.php?showforum=24"), Some(Forum { id: 24, page: 1, start: 0 }));
        assert_eq!(ipb_link("http://f.example/index.php?showuser=94"), Some(Member { id: 94 }));
        assert_eq!(ipb_link("http://f.example/index.php?act=ST&f=2&t=77&st=15"), Some(Topic { id: 77, page: 1, start: 15 }));
        assert_eq!(ipb_link("http://f.example/index.php?act=Profile&MID=5"), Some(Member { id: 5 }));
        assert_eq!(ipb_link("https://f.example/forum/threads/a.1/"), None);
        assert_eq!(ipb_link("https://f.example/viewtopic.php?t=1"), None);
        assert_eq!(ipb_entry("http://f.example/topic/1-x/#entry23298"), Some(23298));
        assert_eq!(ipb_link("http://www.f.example/PINEDAVX-m10.html"), Some(Member { id: 10 }));
        assert_eq!(ipb_link("http://www.f.example/Charsets-that-I-edited-VX-t681.html"), Some(Topic { id: 681, page: 1, start: 0 }));
        assert_eq!(ipb_link("http://www.f.example/Charsets-t681-s20.html"), Some(Topic { id: 681, page: 1, start: 20 }));
        assert_eq!(ipb_link("http://www.f.example/Resource-Show-Case-f12.html"), Some(Forum { id: 12, page: 1, start: 0 }));
        assert_eq!(ipb_link("http://www.f.example/my-t-shirt.html"), None);
        assert_eq!(ipb_link("http://www.f.example/page-2.html"), None);
        assert_eq!(ipb_base_path("http://www.f.example:80/topic/2200-greetings/page-3").as_deref(), Some("/topic/2200-greetings/"));
        assert_eq!(ipb_base_path("http://f.example/forums/topic/5-x/?page=2").as_deref(), Some("/forums/topic/5-x/"));
        assert_eq!(ipb_base_path("http://f.example/index.php?/topic/12-x/&page=2").as_deref(), Some("/index.php?/topic/12-x/"));
        assert_eq!(ipb_base_path("http://f.example:80/?showtopic=139&st=40").as_deref(), Some("/?showtopic=139"));
        assert_eq!(ipb_base_path("http://f.example/board/index.php?showforum=3").as_deref(), Some("/board/index.php?showforum=3"));
    }


    #[test]
    fn vb_links() {
        use VbLink::*;
        assert_eq!(vb_link("http://www.m3forum.net:80/m3forum/showthread.php?t=11247"), Some(Thread { id: 11247, page: 1 }));
        assert_eq!(vb_link("showthread.php?t=11247&amp;page=3"), Some(Thread { id: 11247, page: 3 }));
        assert_eq!(vb_link("http://f.example/showthread.php?s=abc&threadid=5"), Some(Thread { id: 5, page: 1 }));
        assert_eq!(vb_link("showthread.php?p=91223#post91223"), Some(Post { id: 91223 }));
        assert_eq!(vb_link("showthread.php?goto=newpost&t=973100"), None);
        assert_eq!(vb_link("https://forums.ubisoft.com/showthread.php/1-Prop-sims-vs-Jet-sims/page2"), Some(Thread { id: 1, page: 2 }));
        assert_eq!(vb_link("showthread.php/1-Prop-sims-vs-Jet-sims?p=5291773&viewfull=1#post5291773"), Some(Post { id: 5291773 }));
        assert_eq!(vb_link("http://f.example/showthread.php?12-A-title/page4"), Some(Thread { id: 12, page: 4 }));
        assert_eq!(vb_link("forumdisplay.php/24-1C-Maddox-Games"), Some(Forum { id: 24, page: 1 }));
        assert_eq!(vb_link("forumdisplay.php?f=58&page=2"), Some(Forum { id: 58, page: 2 }));
        assert_eq!(vb_link("member.php/49877-WalterNowi"), Some(Member { id: 49877 }));
        assert_eq!(vb_link("member.php?u=4833"), Some(Member { id: 4833 }));
        assert_eq!(vb_link("https://f.example/threads/12-title/page3"), Some(Thread { id: 12, page: 3 }));
        assert_eq!(vb_link("https://f.example/threads/a-title.12/"), None); // XenForo
        assert_eq!(vb_link("https://forums.hexus.net/general-discussion/138834-scan2hexus-free-shipping-setup-guide.html"), Some(Thread { id: 138834, page: 1 }));
        assert_eq!(vb_link("https://forums.hexus.net/general-discussion/138834-scan2hexus-free-shipping-setup-guide-3.html"), Some(Thread { id: 138834, page: 3 }));
        // Ambiguous by design: any /folder/12-words.html reads as a thread. Only vBSEO forums are
        // listed with such prefixes, and the parser still checks the page content.
        assert_eq!(vb_link("https://f.example/blog/2010-01-news.html"), Some(Thread { id: 2010, page: 1 }));
        assert_eq!(vb_link("https://forums.hexus.net/10-patch-panels/9512-12-port-cat6-10-utp-patch-panel.html"), Some(Thread { id: 9512, page: 1 }));
        assert_eq!(vb_link("https://f.example/10-board/9512-some-title-3.html"), Some(Thread { id: 9512, page: 3 }));
        assert_eq!(vb_link("https://f.example/10-board/9512-some-title-post777.html"), Some(Post { id: 777 }));
        assert_eq!(vb_link("https://f.example/10-board/"), Some(Forum { id: 10, page: 1 }));
        assert_eq!(vb_link("https://f.example/10-board/index3.html"), Some(Forum { id: 10, page: 3 }));
        assert_eq!(vb_link("http://forums.macnn.com/65/mac-desktops/455431/how-hot-does-your-quad-core/"), Some(Thread { id: 455431, page: 1 }));
        assert_eq!(vb_link("http://forums.macnn.com/65/mac-desktops/455431/how-hot-does-your-quad-core/page-2/"), Some(Thread { id: 455431, page: 2 }));
        assert_eq!(vb_link("http://forums.macnn.com/65/mac-desktops/"), Some(Forum { id: 65, page: 1 }));
        assert_eq!(vb_page1_path("http://www.m3forum.net/m3forum/showthread.php?t=11247&page=2&s=x"), "/m3forum/showthread.php?t=11247");
        assert_eq!(vb_page1_path("https://forums.ubisoft.com/showthread.php/1-Prop-sims-vs-Jet-sims/page2"), "/showthread.php/1-Prop-sims-vs-Jet-sims/");
        assert_eq!(vb_page1_path("http://f.example/showthread.php?12-A-title/page4"), "/showthread.php?12-A-title");
        assert_eq!(vb_page1_path("https://f.example/10-board/9512-some-title-3.html"), "/10-board/9512-some-title.html");
        assert_eq!(vb_page1_path("http://forums.macnn.com/65/mac-desktops/455431/how-hot/page-2/"), "/65/mac-desktops/455431/how-hot/");
    }

    #[test]
    fn discourse_links() {
        use DiscourseLink::*;
        assert_eq!(discourse_link("https://forums.mst3k.com/t/13-new-episodes/18119"), Some(Topic { id: 18119, page: 1 }));
        assert_eq!(discourse_link("https://forum.enlisted.net/t/0-4-0-133/83892?page=2"), Some(Topic { id: 83892, page: 2 }));
        assert_eq!(discourse_link("https://forums.mst3k.com/t/1202-atlantic-rim-2013/24163/26"), Some(Post { topic: 24163, number: 26 }));
        assert_eq!(discourse_link("https://forums.mst3k.com/t/1202-atlantic-rim-2013/24163/1"), Some(Topic { id: 24163, page: 1 }));
        assert_eq!(discourse_link("https://f.example/t/24163"), Some(Topic { id: 24163, page: 1 }));
        assert_eq!(discourse_link("https://f.example/forum/t/x/5"), Some(Topic { id: 5, page: 1 }));
        assert_eq!(discourse_link("https://forums.ageofempires.com/t/x/229082/1.md"), None);
        assert_eq!(discourse_link("https://f.example/t/x/5.json"), None);
        assert_eq!(discourse_link("https://forums.mst3k.com/c/artsy-craftsy/7"), Some(Category { id: 7, page: 1 }));
        assert_eq!(discourse_link("https://forums.mst3k.com/c/artsy-craftsy/7?page=1"), Some(Category { id: 7, page: 2 }));
        assert_eq!(discourse_link("https://forum.enlisted.net/c/english-speaking-section/bug-reports/10"), Some(Category { id: 10, page: 1 }));
        assert_eq!(discourse_link("https://f.example/c/x/10/l/latest"), Some(Category { id: 10, page: 1 }));
        assert_eq!(discourse_link("https://f.example/c/x/10/l/top"), None);
        assert_eq!(discourse_link("https://f.example/u/someone"), None);
    }

    #[test]
    fn saved_path_urls() {
        assert_eq!(
            url_from_saved_path("dump/new/http:/forums.x.com/index.php?/topic/12-a/page-3").as_deref(),
            Some("http://forums.x.com/index.php?/topic/12-a/page-3")
        );
        assert_eq!(url_from_saved_path("http:/f.x.com/t/1#entry5").as_deref(), Some("http://f.x.com/t/1"));
        assert_eq!(url_from_saved_path("dump/x/index1234.html"), None);
    }

    #[test]
    fn httrack() {
        let html = "<a href=\"showthread0d84-2.html?threadid=5&amp;pagenumber=2\">x</a> <a href=\"../forumdisplay2a01.html?forumid=9\">b</a> <a href=\"myshowthread0d84.html?x\">no</a>\n<!-- Mirrored from www.f.example/forums/showthread.php?threadid=5&amp;pagenumber=2 by HTTrack Website Copier/3.x [XR&CO'2014], Sat, 19 Dec 2020 22:24:10 GMT -->";
        let (fixed, url, at) = undo_httrack(html).unwrap();
        assert_eq!(url, "http://www.f.example/forums/showthread.php?threadid=5&pagenumber=2");
        assert_eq!(at.as_deref(), Some("20201219222410"));
        assert!(fixed.contains("\"showthread.php?threadid=5&amp;pagenumber=2\""));
        assert!(fixed.contains("\"../forumdisplay.php?forumid=9\""));
        assert!(fixed.contains("myshowthread0d84.html?x"));
        assert!(undo_httrack("<p>plain</p>").is_none());
    }
}
