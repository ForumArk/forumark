//! Repeated quotes: keep them out of the search index.
//!
//! On a busy forum 15-27% of all post text is quoted from a post a little higher in the same
//! thread. Indexing it again makes the search index bigger (more to download per search) and
//! puts pages in the results that only repeat somebody else's words.
//!
//! Only quotes whose text really is in an earlier archived post of the thread are left out.
//! A pasted news article, or a quote of a post on a page that was never saved, is the only
//! copy there is and stays searchable.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Words per overlapping group. Four in a row rarely match by chance.
const GROUP: usize = 4;
/// Share of a quote's word groups that must have been seen before. Not all of them: the
/// "Name said:" line, nested quotes and small edits break some groups.
const SEEN: f64 = 0.7;

const MARK: &str = " data-pagefind-ignore";

/// The word groups of the posts read so far in one thread.
#[derive(Default)]
pub struct Seen(HashSet<u64>);

impl Seen {
    /// Remember a post's plain text.
    pub fn add(&mut self, text: &str) {
        self.0.extend(groups(text));
    }

    fn has(&self, text: &str) -> bool {
        let all = groups(text);
        let seen = all.iter().filter(|g| self.0.contains(g)).count();
        !all.is_empty() && seen as f64 >= SEEN * all.len() as f64
    }

    /// Mark the outer quotes in a cleaned post that repeat earlier posts, so the search
    /// index skips them.
    pub fn mark(&self, html: &str) -> String {
        const OPEN: &str = "<blockquote";
        const CLOSE: &str = "</blockquote>";
        if self.0.is_empty() || !html.contains(OPEN) {
            return html.to_string();
        }
        let mut out = String::with_capacity(html.len() + 64);
        let mut rest = html;
        while let Some(start) = rest.find(OPEN) {
            // Find the matching end, counting quotes inside the quote.
            let mut depth = 1;
            let mut at = start + OPEN.len();
            while depth > 0 {
                let Some(close) = rest[at..].find(CLOSE).map(|i| i + at) else { break };
                match rest[at..close].find(OPEN) {
                    Some(open) => {
                        depth += 1;
                        at += open + OPEN.len();
                    }
                    None => {
                        depth -= 1;
                        at = close + CLOSE.len();
                    }
                }
            }
            if depth > 0 {
                break; // never closed: leave the rest as it is
            }
            let tag_end = start + OPEN.len();
            out.push_str(&rest[..tag_end]);
            if self.has(&plain(&rest[start..at])) {
                out.push_str(MARK);
            }
            out.push_str(&rest[tag_end..at]);
            rest = &rest[at..];
        }
        out.push_str(rest);
        out
    }
}

/// Hashes of every run of [`GROUP`] words, ignoring case and punctuation.
fn groups(text: &str) -> Vec<u64> {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    words
        .windows(GROUP)
        .map(|w| {
            let mut h = DefaultHasher::new();
            w.hash(&mut h);
            h.finish()
        })
        .collect()
}

/// Text of a cleaned piece of HTML; only used for comparing.
fn plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(text: &str) -> Seen {
        let mut s = Seen::default();
        s.add(text);
        s
    }

    #[test]
    fn repeated_quote_is_marked() {
        let s = seen("The moon landing was one of the greatest things people ever did, don't you think?");
        let html = r#"<blockquote class="q"><div>Bob said:</div>The moon landing was one of the <b>greatest</b> things people ever did</blockquote>I agree"#;
        assert_eq!(s.mark(html), html.replace("<blockquote ", "<blockquote data-pagefind-ignore "));
    }

    #[test]
    fn only_copy_stays_searchable() {
        let s = seen("Look at this article I found this morning, quite interesting stuff");
        let html = "<blockquote>Astronomers have discovered a new comet passing close to Jupiter</blockquote>";
        assert_eq!(s.mark(html), html);
        // Too short to tell.
        assert_eq!(s.mark("<blockquote>Look at this</blockquote>"), "<blockquote>Look at this</blockquote>");
    }

    #[test]
    fn nested_and_unclosed_quotes() {
        let mut s = seen("one two three four five six seven eight");
        s.add("nine ten eleven twelve thirteen fourteen fifteen sixteen");
        let html = "a<blockquote><blockquote>one two three four five six seven eight</blockquote>nine ten eleven twelve thirteen fourteen fifteen sixteen</blockquote>b<blockquote>new words nobody has written before now</blockquote>c";
        assert_eq!(s.mark(html), html.replacen("<blockquote>", "<blockquote data-pagefind-ignore>", 1));
        let open = "x<blockquote>one two three four five six seven eight";
        assert_eq!(s.mark(open), open);
    }
}
