//! Small clean-ups of captured post HTML that make old posts readable again.
//!
//! * XenForo "sprite" smilies are a blank 1×1 image plus CSS the archive doesn't
//!   have, so they would show as broken images. They become emoji (or their code).
//! * phpBB and SMF smilies point into the board's own image folder; they become emoji too.
//! * RPG Maker Forums staff typed tags such as `[move]Forum[/move]` by hand. The
//!   forum showed them as raw text; here they become small labelled notes.

use std::borrow::Cow;

/// Replace sprite smilies with emoji. Smilies with a real image URL are left alone.
pub fn smilies_to_emoji(html: &str) -> Cow<'_, str> {
    if !html.contains("smilie") && !html.contains("Smilie") && !html.contains("/smiles/") && !html.contains("smiley") && !html.contains("Smileys/")
        && !html.contains("style_emoticons/") && !html.contains("bbc_emoticon") && !html.contains("html/emoticons/")
        && !html.contains("class=\"emoji\"")
    {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    while let Some(i) = html[pos..].find("<img").map(|i| pos + i) {
        let Some(end) = html[i..].find('>').map(|e| i + e + 1) else { break };
        let tag = &html[i..end];
        out.push_str(&html[pos..i]);
        let sprite = (tag.contains("class=\"smilie") && tag.contains("src=\"data:"))
            // XenForo 1 editor smilies: a blank `clear.png` relative to the forum, plus CSS.
            || (tag.contains("mceSmilie") && tag.contains("clear.png"));
        if sprite {
            let code = attr(tag, "data-shortname").or_else(|| attr(tag, "alt")).unwrap_or_default();
            let code = unescape(&code);
            match emoji_for(&code) {
                Some(e) => out.push_str(&format!(r#"<span class="smilie" title="{}">{e}</span>"#, escape(&code))),
                None => out.push_str(&format!(r#"<span class="smilie smilie-text">{}</span>"#, escape(&code))),
            }
        } else if let Some(stem) = phpbb_smilie(tag) {
            // phpBB smilies point into the board's own image folder (`images/smilies/`),
            // which the archive doesn't have.
            let code = attr(tag, "alt").map(|a| unescape(&a)).unwrap_or_default();
            let title = attr(tag, "title").map(|a| unescape(&a)).filter(|t| !t.is_empty()).unwrap_or_else(|| code.clone());
            let vanilla = if tag.contains("class=\"emoji\"") { vanilla_emoji(&stem) } else { None };
            match vanilla.or_else(|| phpbb_emoji(&stem)).or_else(|| emoji_for(&code)) {
                Some(e) => out.push_str(&format!(r#"<span class="smilie" title="{}">{e}</span>"#, escape(&title))),
                None if !code.is_empty() => out.push_str(&format!(r#"<span class="smilie smilie-text">{}</span>"#, escape(&code))),
                None => {}
            }
        } else {
            out.push_str(tag);
        }
        pos = end;
    }
    out.push_str(&html[pos..]);
    Cow::Owned(out)
}

/// Old IPB 1 quote and code blocks, still inside posts on IPB 2/3 boards that were upgraded
/// (Xbox-Scene). They are tables wrapped in marker comments, and the opening part often
/// closes the post's own `<div>` early, so the rest of the post falls outside it. Run on the
/// whole page before parsing: each block becomes a plain blockquote / pre.
pub fn ipb_legacy_markup(html: &str) -> Cow<'_, str> {
    if !html.contains("<!--QuoteBegin") && !html.contains("<!--c1-->") {
        return Cow::Borrowed(html);
    }
    let s = replace_marked(html, "<!--QuoteBegin", "<!--QuoteEBegin-->", |inner| {
        let head = inner
            .find("<b>QUOTE</b>")
            .map(|i| {
                let rest = &inner[i..];
                let cell = rest.find("</td>").map_or(rest, |j| &rest[..j]);
                strip_tags(cell).split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .unwrap_or_else(|| "QUOTE".into());
        format!("<blockquote class=\"ipsBlockquote\"><cite>{head}</cite>")
    });
    let s = replace_marked(&s, "<!--QuoteEnd-->", "<!--QuoteEEnd-->", |_| "</blockquote>".into());
    let s = replace_marked(&s, "<!--c1-->", "<!--ec1-->", |_| "<pre class=\"code\">".into());
    let s = replace_marked(&s, "<!--c2-->", "<!--ec2-->", |_| "</pre>".into());
    Cow::Owned(s)
}

/// Replace every `start … end` span (first `end` after each `start`) with `f(inner)`.
fn replace_marked(html: &str, start: &str, end: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find(start) {
        let Some(j) = rest[i + start.len()..].find(end) else { break };
        let inner = &rest[i + start.len()..i + start.len() + j];
        out.push_str(&rest[..i]);
        out.push_str(&f(inner));
        rest = &rest[i + start.len() + j + end.len()..];
    }
    out.push_str(rest);
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// File name (without extension) of a phpBB smilie image, e.g. `icon_e_wink`.
fn phpbb_smilie(tag: &str) -> Option<String> {
    let src = attr(tag, "src")?;
    // phpBB 3 marks them with class="smilies"; phpBB 2 uses `images/smiles/` next to
    // the board's scripts. (XenForo's own smilie images live elsewhere and stay.)
    // SMF uses class="smiley" and a `Smileys/<set>/` folder.
    // IPB keeps them in `style_emoticons/<set>/` (class `bbc_emoticon` in IPB 3).
    let is_smilie = tag.contains("class=\"smilies\"") || src.contains("images/smilies/") || src.contains("images/smiles/")
        || tag.contains("class=\"smiley\"") || src.contains("/Smileys/")
        || src.contains("style_emoticons/") || tag.contains("bbc_emoticon")
        // IPB 1 kept them in `html/emoticons/` (still in old posts on upgraded boards).
        || src.contains("html/emoticons/")
        // Vanilla: `/resources/emoji/smile.png` (hosted sites can use their own folder).
        || (tag.contains("class=\"emoji\"") && src.contains("/emoji/"));
    if !is_smilie {
        return None;
    }
    let file = src.split(['?', '#']).next()?.rsplit('/').next()?;
    Some(file.rsplit_once('.').map_or(file, |x| x.0).to_ascii_lowercase())
}

/// Vanilla's emoji pictures, by name.
fn vanilla_emoji(stem: &str) -> Option<&'static str> {
    Some(match stem {
        "smile" => "🙂",
        "smiley" => "😃",
        "lol" => "😄",
        "joy" => "😂",
        "sweat_smile" => "😅",
        "blush" => "😊",
        "relaxed" | "relieved" => "😌",
        "innocent" => "😇",
        "heart_eyes" => "😍",
        "kiss" | "kissing_heart" => "😘",
        "tongue" | "stuck_out_tongue" => "😛",
        "stuck_out_tongue_winking_eye" => "😜",
        "wink" => "😉",
        "sunglasses" => "😎",
        "neutral" | "neutral_face" => "😐",
        "expressionless" => "😑",
        "confused" => "😕",
        "confounded" => "😖",
        "worried" => "😟",
        "frowning" => "🙁",
        "disappointed" => "😞",
        "cry" => "😢",
        "sob" | "bawling" => "😭",
        "scream" => "😱",
        "fearful" => "😨",
        "cold_sweat" => "😰",
        "sweat" => "😓",
        "open_mouth" => "😮",
        "astonished" => "😲",
        "flushed" => "😳",
        "grimace" | "grimacing" => "😬",
        "angry" => "😠",
        "rage" => "😡",
        "triumph" => "😤",
        "naughty" | "smiling_imp" => "😈",
        "imp" => "👿",
        "tired_face" => "😫",
        "weary" => "😩",
        "sleeping" => "😴",
        "sleepy" => "😪",
        "mask" => "😷",
        "dizzy" => "😵",
        "skull" => "💀",
        "heart" => "❤️",
        "broken_heart" => "💔",
        "star" => "⭐",
        "warning" => "⚠️",
        "pensive" => "😔",
        "persevere" => "😣",
        "+1" | "thumbsup" => "👍",
        "-1" | "thumbsdown" => "👎",
        _ => return None,
    })
}

/// phpBB's and SMF's standard smilie sets, by image name.
fn phpbb_emoji(stem: &str) -> Option<&'static str> {
    let s = stem.trim_start_matches("icon_").trim_start_matches("e_");
    Some(match s {
        "biggrin" | "grin" => "😀",
        "smile" | "smile2" => "🙂",
        "wink" => "😉",
        "sad" => "🙁",
        "surprised" | "eek" | "shock" => "😮",
        "confused" => "😕",
        "cool" => "😎",
        "lol" | "laugh" => "😆",
        "mad" | "angry" => "😠",
        "razz" | "tongue" => "😛",
        "redface" | "oops" | "embarrassed" => "😳",
        "cry" => "😢",
        "evil" => "😈",
        "twisted" => "👿",
        "rolleyes" | "roll" => "🙄",
        "exclaim" => "❗",
        "question" => "❓",
        "idea" => "💡",
        "arrow" => "➡️",
        "neutral" => "😐",
        "mrgreen" => "😁",
        "geek" | "ugeek" => "🤓",
        "thumbup" | "thumbsup" => "👍",
        // SMF's default set
        "smiley" => "🙂",
        "cheesy" => "😃",
        "shocked" => "😮",
        "huh" => "🤨",
        "embarassed" => "😳",
        "lipsrsealed" => "🤐",
        "undecided" => "😕",
        "kiss" => "😘",
        "angel" => "😇",
        "police" => "👮",
        "azn" => "😊",
        "afro" => "😎",
        "thumbdown" | "thumbsdown" => "👎",
        // IPB's default set
        "happy" => "😊",
        "ohmy" => "😮",
        "blink" => "😳",
        "dry" => "😒",
        "mellow" => "😐",
        "wacko" => "😵",
        "wub" => "😍",
        "ph34r" => "🥷",
        "unsure" => "😕",
        "sleep" => "😴",
        "closedeyes" => "😌",
        "excl" => "❗",
        "glare" => "😠",
        "sneaky" => "😏",
        "blush" => "😊",
        "beerchug" => "🍻",
        _ => return None,
    })
}

fn attr(tag: &str, name: &str) -> Option<String> {
    // Raw forum HTML uses either quote style (IPB: `src='...'`).
    for q in ['"', '\''] {
        let key = format!("{name}={q}");
        // A whole attribute name: `src=` but not `data-src=`.
        let found = tag.match_indices(&key).find(|(i, _)| tag[..*i].ends_with(|c: char| c.is_whitespace()));
        if let Some((i, _)) = found {
            let i = i + key.len();
            let end = tag[i..].find(q)?;
            return Some(tag[i..i + end].to_string());
        }
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#039;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The RPG Maker Forums' smilies, matched to the closest emoji.
fn emoji_for(code: &str) -> Option<&'static str> {
    let c = code.trim();
    Some(match c {
        ":)" | ":smile:" | ":LZSsmile:" | ":rhappy:" => "🙂",
        ":D" | ":biggrin:" | ":LZScheeze:" => "😀",
        ":p" | ":P" | ":stickytongue:" | ":LZStongue:" => "😛",
        ";)" | ":wink:" | ":LZSwink:" | ":rwink:" | ":kaowink:" => "😉",
        ":(" | ":frown:" | ":kaosad:" | ":LZSsad:" => "🙁",
        ":o" | ":O" | ":eek:" | ":kaoshock:" => "😮",
        "B)" | ":cool:" | ":kaocool:" => "😎",
        "o_O" | "O_o" | "o.O" => "😳",
        ";_;" | ":kaocry:" | ":LZScry:" | ":cry:" => "😢",
        ":kaojoy:" | ":LZSjoy:" => "😂",
        ":guffaw:" | ":LZSlol:" | ":kaolol:" => "🤣",
        ":kaohi:" | ":LZShi:" => "👋",
        ":kaoluv:" | ":wub" | ":wub:" | ":LZSluv:" => "😍",
        ":kaoswt:" | ":kaoswt2:" | ":rswt" | ":rswt:" | ":aswt:" | ":yswt:" | ":LZSswt:" => "😅",
        ":kaopride:" => "😤",
        ":kaothx:" => "🙏",
        ":kaoslp:" => "😴",
        ":kaophew:" => "😮‍💨",
        ":kaoblush:" | ":LZSblush:" => "😊",
        ":kaosigh:" => "😔",
        ":kaodes:" => "😩",
        ":kaoeh:" => "😐",
        ":kaoback:" => "👋",
        ":kaoangry:" | ":LZSangry:" | ":mad:" => "😠",
        ":kaoyay:" | ":LZSexcite:" => "🤩",
        ":cutesmile:" => "☺️",
        ":thumbsup-right:" | ":thumbsup-left:" | ":thumbsup:" => "👍",
        ":rock-right:" | ":rock-left:" => "🤘",
        ":unsure:" | ":kaohmm:" => "🤔",
        ":rolleyes:" => "🙄",
        ":confused:" => "😕",
        _ => return None,
    })
}

/// Staff tags and how they are labelled.
const STAFF_TAGS: [(&str, &str); 5] = [
    ("move", "Moved to:"),
    ("closed", "Thread closed"),
    ("mod", "Moderator note:"),
    ("necro", "Necro-post notice:"),
    ("dpost", "Double-post notice:"),
];

/// Literal `[IMG]url[/IMG]` left in a post (the forum didn't turn it into a picture, often
/// because the poster mistyped something) becomes a real image; the link rewriter then
/// points it at the Wayback copy like every other image.
pub fn bbcode_images(html: &str) -> Cow<'_, str> {
    let lower = html.to_ascii_lowercase();
    if !lower.contains("[img]") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    while let Some(i) = lower[pos..].find("[img]").map(|i| pos + i) {
        let start = i + 5;
        let Some(end) = lower[start..].find("[/img]").map(|e| start + e) else { break };
        let url = html[start..end].trim();
        let ok = (url.starts_with("http://") || url.starts_with("https://"))
            && !url.contains(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '[' | ']'));
        out.push_str(&html[pos..i]);
        if ok {
            out.push_str(&format!(r#"<img src="{url}" alt="Image">"#));
        } else {
            out.push_str(&html[i..end + 6]);
        }
        pos = end + 6;
    }
    out.push_str(&html[pos..]);
    Cow::Owned(out)
}

/// phpBB code boxes have a "Select all" link that needs the forum's own script.
pub fn drop_select_all(html: &str) -> Cow<'_, str> {
    if !html.contains("selectCode(") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("<a ") {
        let link = &rest[i..];
        let (Some(open), Some(close)) = (link.find('>'), link.find("</a>")) else { break };
        out.push_str(&rest[..i]);
        if !(link[..open].contains("selectCode(") && open < close) {
            out.push_str(&link[..close + 4]);
        }
        rest = &link[close + 4..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// IP.Board 2 draws quotes and code as two boxes under each other (`quotetop` + `quotemain`,
/// `codetop` + `codemain`), styled by CSS the archive doesn't have. They become a normal
/// quote and code box, like those of every other forum.
pub fn ipb2_boxes(html: &str) -> Cow<'_, str> {
    if !html.contains("class=\"quotetop\"") && !html.contains("class=\"codetop\"") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let quote = rest.find("<div class=\"quotetop\"");
        let code = rest.find("<div class=\"codetop\"");
        let (i, is_quote) = match (quote, code) {
            (Some(q), Some(c)) if c < q => (c, false),
            (Some(q), _) => (q, true),
            (None, Some(c)) => (c, false),
            (None, None) => break,
        };
        let main = if is_quote { "<div class=\"quotemain\"" } else { "<div class=\"codemain\"" };
        let block = &rest[i..];
        let parts = div_block(block).and_then(|(head, after)| {
            let gap = block[after..].len() - block[after..].trim_start().len();
            let body = &block[after + gap..];
            let (text, end) = body.starts_with(main).then(|| div_block(body))??;
            Some((head, text, after + gap + end))
        });
        out.push_str(&rest[..i]);
        match parts {
            Some((head, text, end)) => {
                if is_quote {
                    out.push_str(&format!("<blockquote><cite>{}</cite>{}</blockquote>", snapback(head), ipb2_boxes(text)));
                } else {
                    out.push_str(&format!("<pre class=\"code\">{text}</pre>"));
                }
                rest = &block[end..];
            }
            None => {
                // Not the usual pair (cut-off post): leave this one as it is.
                let n = block.find('>').map_or(block.len(), |n| n + 1);
                out.push_str(&block[..n]);
                rest = &block[n..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Snitz Forums codes that a later forum showed as text (BikeRadar's posts from 2007 say
/// `<blockquote id="quote"><font …>quote:<hr …><i>Originally posted by Bob</i>`) become a
/// normal quote box. Only Snitz writes closing tags with an id, so nothing else matches.
pub fn snitz_codes(html: &str) -> Cow<'_, str> {
    if !html.contains("&lt;/font id=") && !html.contains("&lt;/blockquote id=") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("&lt;") {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find("&gt;").filter(|e| !rest[4..*e].contains(['<', '\n']) && !rest[4..*e].contains("&lt;")) else {
            out.push_str("&lt;");
            rest = &rest[4..];
            continue;
        };
        let code = rest[4..end].replace("&quot;", "\"");
        let after = &rest[end + 4..];
        let name = code.split([' ', '=']).next().unwrap_or_default();
        let known = match name {
            "blockquote" if code.contains("id=\"quote\"") => Some("<blockquote>"),
            "/blockquote" => Some("</blockquote>"),
            "hr" if code.contains("id=\"quote\"") => Some(""),
            "font" | "/font" => Some(""),
            "i" => Some("<i>"),
            "/i" => Some("</i>"),
            "b" => Some("<b>"),
            "/b" => Some("</b>"),
            _ => None,
        };
        match known {
            Some(tag) => {
                out.push_str(tag);
                rest = after;
                // "quote:" + a line + "Originally posted by Bob": the box's heading.
                if name == "font" {
                    if let Some(r) = rest.strip_prefix("quote:") {
                        rest = r;
                    }
                }
            }
            None => {
                out.push_str(&rest[..end + 4]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    let mut s = String::with_capacity(out.len());
    let mut rest = out.as_str();
    const HEAD: &str = "<blockquote><i>Originally posted by ";
    while let Some(i) = rest.find(HEAD) {
        let body = &rest[i + HEAD.len()..];
        s.push_str(&rest[..i]);
        rest = match body.find("</i>").filter(|e| !body[..*e].contains('<')) {
            Some(e) => {
                s.push_str(&format!("<blockquote><cite>Originally posted by {}</cite>", &body[..e]));
                let mut r = body[e + 4..].trim_start();
                while let Some(x) = r.strip_prefix("<br>").or_else(|| r.strip_prefix("<br />")) {
                    r = x.trim_start();
                }
                r
            }
            None => {
                s.push_str(HEAD);
                body
            }
        };
    }
    s.push_str(rest);
    Cow::Owned(s)
}

/// Vanilla spoilers (`<div class="Spoiler">`, `class="Spoiler spoiler"`) were folded shut by the
/// forum's own script; here they would show openly. They become a `<details>` to click open.
pub fn vanilla_spoilers(html: &str) -> Cow<'_, str> {
    const OPEN: [&str; 2] = [r#"<div class="Spoiler">"#, r#"<div class="Spoiler spoiler">"#];
    let next = |s: &str| OPEN.iter().filter_map(|o| s.find(o)).min();
    if next(html).is_none() {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while let Some(i) = next(rest) {
        let Some((inside, end)) = div_block(&rest[i..]) else { break };
        out.push_str(&rest[..i]);
        out.push_str("<details><summary>Spoiler</summary><div>");
        out.push_str(&vanilla_spoilers(inside));
        out.push_str("</div></details>");
        rest = &rest[i + end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The inside of the `<div …>` that `html` starts with, and where the div ends.
fn div_block(html: &str) -> Option<(&str, usize)> {
    let start = html.find('>')? + 1;
    let (mut depth, mut at) = (1, start);
    loop {
        let close = at + html[at..].find("</div")?;
        match html[at..close].find("<div") {
            Some(open) => {
                depth += 1;
                at += open + 4;
            }
            None => {
                depth -= 1;
                let end = close + html[close..].find('>')? + 1;
                if depth == 0 {
                    return Some((&html[start..close], end));
                }
                at = end;
            }
        }
    }
}

/// IP.Board's "go to the quoted post" picture becomes an arrow, as on XenForo.
pub fn snapback(html: &str) -> Cow<'_, str> {
    if !html.contains("snapback") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("<img") {
        let Some(end) = rest[i..].find('>').map(|e| i + e + 1) else { break };
        out.push_str(&rest[..i]);
        out.push_str(if rest[i..end].contains("snapback") { "↑" } else { &rest[i..end] });
        rest = &rest[end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// XenForo's "Click to expand..." quote toggle does nothing in the archive (and showed up in
/// search snippets): drop it.
pub fn drop_expand_links(html: &str) -> Cow<'_, str> {
    const OPEN: &str = "<div class=\"bbCodeBlock-expandLink";
    if !html.contains(OPEN) {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    while let Some(i) = html[pos..].find(OPEN).map(|i| pos + i) {
        out.push_str(&html[pos..i]);
        // The toggle is one div holding one link: skip to its closing </div>.
        match html[i..].find("</div>") {
            Some(e) if !html[i + OPEN.len()..i + e].contains("<div") => pos = i + e + 6,
            _ => {
                out.push_str(OPEN);
                pos = i + OPEN.len();
            }
        }
    }
    out.push_str(&html[pos..]);
    Cow::Owned(out)
}

/// Turn `[move]X[/move]`-style staff tags into labelled notes.
pub fn staff_notes(html: &str) -> Cow<'_, str> {
    if !html.contains("[/") {
        return Cow::Borrowed(html);
    }
    let mut s = html.to_string();
    for (tag, label) in STAFF_TAGS {
        let open = format!("[{tag}]");
        let close = format!("[/{tag}]");
        let mut out = String::with_capacity(s.len());
        let mut pos = 0;
        let lower = s.to_ascii_lowercase();
        while let Some(a) = lower[pos..].find(&open).map(|i| pos + i) {
            let Some(b) = lower[a..].find(&close).map(|i| a + i) else { break };
            let inner = s[a + open.len()..b].trim();
            out.push_str(&s[pos..a]);
            // "[closed].[/closed]" carries no text: just say it was closed.
            let body = if inner.is_empty() || inner == "." { String::new() } else { format!(" {inner}") };
            out.push_str(&format!(r#"<span class="staff-note">{label}{body}</span>"#));
            pos = b + close.len();
        }
        out.push_str(&s[pos..]);
        s = out;
    }
    if s == html { Cow::Borrowed(html) } else { Cow::Owned(s) }
}

/// The byte a character stands for when UTF-8 text was wrongly read as Windows-1252
/// (or Latin-1): "Ã©" are the two bytes of "é". Only non-ASCII characters count.
fn mojibake_byte(c: char) -> Option<u8> {
    let b = match c {
        '\u{80}'..='\u{FF}' => c as u32 as u8,
        '€' => 0x80, '‚' => 0x82, 'ƒ' => 0x83, '„' => 0x84, '…' => 0x85, '†' => 0x86, '‡' => 0x87,
        'ˆ' => 0x88, '‰' => 0x89, 'Š' => 0x8A, '‹' => 0x8B, 'Œ' => 0x8C, 'Ž' => 0x8E,
        '\u{2018}' => 0x91, '\u{2019}' => 0x92, '\u{201C}' => 0x93, '\u{201D}' => 0x94, '•' => 0x95,
        '–' => 0x96, '—' => 0x97, '˜' => 0x98, '™' => 0x99, 'š' => 0x9A, '›' => 0x9B, 'œ' => 0x9C,
        'ž' => 0x9E, 'Ÿ' => 0x9F,
        _ => return None,
    };
    Some(b)
}

/// Repair text that was garbled before it was archived: some forums (RPG Maker Central,
/// xkcd, HBGames) stored UTF-8 as if it were Windows-1252, so "Pokémon" shows as
/// "PokÃ©mon" and "–" as "â€“". Only character groups that turn into valid UTF-8 again
/// are changed; a lone "é" or "Ã" stays as it is.
pub fn fix_mojibake(text: &str) -> Cow<'_, str> {
    // Some text was garbled twice or three times ("fÃƒÆ’Ã‚Â¼r"): repeat while it helps.
    let mut cur: Cow<'_, str> = Cow::Borrowed(text);
    for _ in 0..3 {
        match fix_once(&cur) {
            Cow::Owned(next) => cur = Cow::Owned(next),
            Cow::Borrowed(_) => break,
        }
    }
    cur
}

fn fix_once(text: &str) -> Cow<'_, str> {
    // Fast path: every garbled sequence starts with one of these lead characters.
    if !text.chars().any(|c| ('\u{C2}'..='\u{F4}').contains(&c)) {
        return Cow::Borrowed(text);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let need = match mojibake_byte(c) {
            Some(0xC2..=0xDF) => 2,
            Some(0xE0..=0xEF) => 3,
            Some(0xF0..=0xF4) => 4,
            _ => 0,
        };
        if need > 0 && i + need <= chars.len() {
            let bytes: Option<Vec<u8>> = chars[i..i + need].iter().map(|&c| mojibake_byte(c)).collect();
            if let Some(Ok(fixed)) = bytes.as_deref().map(std::str::from_utf8) {
                out.push_str(fixed);
                changed = true;
                i += need;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    if changed { Cow::Owned(out) } else { Cow::Borrowed(text) }
}

/// [`fix_mojibake`] for an owned string (database rows).
pub fn fix_text(text: String) -> String {
    match fix_mojibake(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(fixed) => fixed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vanilla_spoilers_fold_shut() {
        assert_eq!(
            vanilla_spoilers(r#"a<div class="Spoiler spoiler">x<div>y</div><div class="Spoiler">z</div></div>b"#),
            "a<details><summary>Spoiler</summary><div>x<div>y</div><details><summary>Spoiler</summary><div>z</div></details></div></details>b"
        );
        // Never closed: left as it is, nothing lost.
        let open = r#"a<div class="Spoiler">x"#;
        assert_eq!(vanilla_spoilers(open), open);
        assert!(matches!(vanilla_spoilers("a spoiler"), Cow::Borrowed(_)));
    }

    #[test]
    fn phpbb_smilies() {
        let h = r#"hi <img src="images/smiles/icon_wink.gif" alt="Wink" border="0" /> and <img class="smilies" src="./images/smilies/icon_e_biggrin.gif" alt=":D" title="Very Happy">"#;
        let out = smilies_to_emoji(h);
        assert!(out.contains("😉") && out.contains("😀") && !out.contains("<img"), "{out}");
        let smf = r#"<img src="https://f.example/Smileys/default/cheesy.gif" alt="&nbsp;:D" title="Cheesy" class="smiley" />"#;
        assert!(smilies_to_emoji(smf).contains("😃"));
        let other = r#"<img src="https://i.imgur.com/smiles/x.png"> <img class="smilie" alt=":x:" src="/data/attachments/smilies/x.png">"#;
        assert!(smilies_to_emoji(other).contains("<img"));
    }

    #[test]
    fn vanilla_emoji_pictures() {
        let h = r#"<img class="emoji" src="https://f.example/resources/emoji/heart.png" title="&lt;3" alt="&lt;3" height="20" loading="lazy"></img> <img class="emoji" src="/resources/emoji/trollface.png" title=":trollface:" alt=":trollface:" height="20">"#;
        let out = smilies_to_emoji(h);
        assert!(out.contains(r#"<span class="smilie" title="&lt;3">❤️</span>"#), "{out}");
        assert!(out.contains(":trollface:</span>") && !out.contains("<img"), "{out}");
    }

    #[test]
    fn xenforo1_editor_smilies_and_bbcode_images() {
        let h = r#"wow <img alt=":eek:" class="mceSmilieSprite mceSmilie9" src="styles/default/xenforo/clear.png" title="Eek!    :eek:"> ok"#;
        let out = smilies_to_emoji(h);
        assert!(!out.contains("clear.png"), "{out}");
        let b = bbcode_images("First: [IMG]http://i60.tinypic.com/xq0l4.png[/IMG] and [img]javascript:x[/img] [IMG]http://a b[/IMG]");
        assert!(b.contains(r#"<img src="http://i60.tinypic.com/xq0l4.png" alt="Image">"#), "{b}");
        assert!(b.contains("[img]javascript:x[/img]") && b.contains("[IMG]http://a b[/IMG]"), "{b}");
        let q = r#"<blockquote><div class="bbCodeBlock-content">x</div><div class="bbCodeBlock-expandLink js-expandLink"><a rel="nofollow">Click to expand...</a></div></blockquote>"#;
        assert_eq!(drop_expand_links(q), r#"<blockquote><div class="bbCodeBlock-content">x</div></blockquote>"#);
    }

    #[test]
    fn sprite_smilies_become_emoji() {
        let html = r#"easy <img alt=":)" class="smilie smilie--sprite" data-shortname=":)" src="data:image/gif;base64,R0l" title="Smile"> and <img class="smilie" alt=":zzz:" src="data:x"> <img class="smilie" alt=":x:" src="/data/attachments/smilies/x.png">"#;
        let out = smilies_to_emoji(html);
        assert!(out.contains(r#"<span class="smilie" title=":)">🙂</span>"#), "{out}");
        assert!(out.contains(r#"<span class="smilie smilie-text">:zzz:</span>"#), "{out}");
        assert!(out.contains(r#"src="/data/attachments/smilies/x.png""#), "real smilie images stay: {out}");
    }

    #[test]
    fn staff_tags_become_notes() {
        assert_eq!(
            staff_notes("[move]RGSS3 Script Requests[/move]<br>Hi"),
            r#"<span class="staff-note">Moved to: RGSS3 Script Requests</span><br>Hi"#
        );
        assert_eq!(staff_notes("[CLOSED].[/CLOSED]"), r#"<span class="staff-note">Thread closed</span>"#);
        assert_eq!(staff_notes("a [move] but never closed"), "a [move] but never closed");
    }

    #[test]
    fn ipb1_legacy_quotes_and_code() {
        let h = "<div class='post'><!--QuoteBegin-Gam+Apr 16 2004--></div><table><tr><td><b>QUOTE</b> (Gam @ Apr 16 2004)</td></tr><tr><td id='QUOTE'><!--QuoteEBegin--> hi <!--QuoteEnd--> </td></tr></table><div class='postcolor'> <!--QuoteEEnd--> reply <!--c1--><div class=\"codetop\">CODE</div><div class=\"codemain\"><!--ec1-->x=1<!--c2--></div><!--ec2--> end</div>";
        let out = ipb_legacy_markup(h);
        assert_eq!(
            out,
            "<div class='post'><blockquote class=\"ipsBlockquote\"><cite>QUOTE (Gam @ Apr 16 2004)</cite> hi </blockquote> reply <pre class=\"code\">x=1</pre> end</div>"
        );
        let img = "<span rel='lightbox'><img class='bbc_img' src='html/emoticons/smile.html' alt='smile.gif' /></span>";
        assert!(smilies_to_emoji(img).contains("🙂"), "{}", smilies_to_emoji(img));
    }

    #[test]
    fn ipb_emoticons() {
        let ipb3 = "<img src='http://f.example/public/style_emoticons/default/huh.png' class='bbc_emoticon' alt=':huh:' />";
        assert!(smilies_to_emoji(ipb3).contains("🤨"));
        let ipb2 = "<img src='style_emoticons/default/happy.gif' alt='' />";
        assert!(smilies_to_emoji(ipb2).contains("😊"));
    }


    #[test]
    fn repairs_garbled_utf8() {
        use super::fix_mojibake;
        assert_eq!(fix_mojibake("PokÃ©mon Master Anew!"), "Pokémon Master Anew!");
        assert_eq!(fix_mojibake("Crystal Engine â€“ PokÃ©mon"), "Crystal Engine – Pokémon");
        assert_eq!(fix_mojibake("[RÃ©solu] FÃ³mhar"), "[Résolu] Fómhar");
        assert_eq!(fix_mojibake("weâ€™re"), "we’re");
        assert_eq!(fix_mojibake("fÃƒÆ’Ã‚Â¼r"), "für"); // garbled three times
        assert_eq!(fix_mojibake("bullyÃ¢â‚¬â„¢s"), "bully’s"); // twice
        // Real accented text is left alone.
        for ok in ["café", "Ägypten für Ärzte", "São Paulo", "naïve résumé", "Ã alone", "plain"] {
            assert!(matches!(fix_mojibake(ok), std::borrow::Cow::Borrowed(_)), "{ok}");
        }
        // Mixed: correct and garbled in one string.
        assert_eq!(fix_mojibake("café vs cafÃ©"), "café vs café");
    }

    #[test]
    fn ipb2_quotes_and_code_become_normal_boxes() {
        let html = r#"a<div class="quotetop">QUOTE(Bob) <a href="x"><img alt="View Post" src="public/snapback.png"></a></div><div class="quotemain">one<div class="quotetop">QUOTE(Al)</div><div class="quotemain"><div>two</div></div></div>b<div class="codetop">CODE</div><div class="codemain" style="height:200px">x = 1<br>  y</div>c"#;
        assert_eq!(
            ipb2_boxes(html),
            r#"a<blockquote><cite>QUOTE(Bob) <a href="x">↑</a></cite>one<blockquote><cite>QUOTE(Al)</cite><div>two</div></blockquote></blockquote>b<pre class="code">x = 1<br>  y</pre>c"#
        );
        // Cut off: nothing lost.
        let cut = r#"a<div class="quotetop">QUOTE</div><div class="quotemain">never closed"#;
        assert_eq!(ipb2_boxes(cut), cut);
    }

    #[test]
    fn snitz_codes_become_a_quote_box() {
        let html = r#"&lt;blockquote id="quote"&gt;&lt;font size="1" face="Verdana, Arial" id="quote"&gt;quote:&lt;hr height="1" noshade id="quote"&gt;&lt;i&gt;Originally posted by Bob&lt;/i&gt;<br><br>
one &lt;two&gt;<br>&lt;hr height="1" noshade id="quote"&gt;&lt;/blockquote id="quote"&gt;&lt;/font id="quote"&gt;<br>yes"#;
        assert_eq!(
            snitz_codes(html),
            "<blockquote><cite>Originally posted by Bob</cite>one &lt;two&gt;<br></blockquote><br>yes"
        );
        // Someone explaining HTML on another forum: left alone.
        let talk = "use &lt;b&gt;bold&lt;/b&gt; or &lt;font size=1&gt;x&lt;/font&gt;";
        assert_eq!(snitz_codes(talk), talk);
        // Cut off or a lone "<": nothing lost.
        let odd = r#"5 &lt; 6 é &lt;/font id="size1"&gt; a &lt;"#;
        assert_eq!(snitz_codes(odd), "5 &lt; 6 é  a &lt;");
    }

    #[test]
    fn select_all_links_go() {
        let html = r##"<p>Code: <a href="#" onclick="selectCode(this); return false;">Select all</a></p><a href="y">Select all</a>"##;
        assert_eq!(drop_select_all(html), r#"<p>Code: </p><a href="y">Select all</a>"#);
    }
}
