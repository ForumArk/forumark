//! Forum-software parsers. Each turns one HTML page into the normalized model.

pub mod discourse;
pub mod ipb;
pub mod phpbb;
pub mod smf;
pub mod vanilla;
pub mod vbulletin;
pub mod xenforo;

use anyhow::Result;
use scraper::Html;

use crate::model::Page;

/// Forum software we can parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Software {
    /// Detect from the page.
    Auto,
    Xenforo,
    /// phpBB 2 and 3.
    Phpbb,
    /// SMF (Simple Machines Forum) 1.x and 2.x.
    Smf,
    /// Invision Power Board 1.x-4.x (Invision Community).
    Ipb,
    /// Vanilla Forums 2 (also the hosted Vanilla theme).
    Vanilla,
    /// vBulletin 3.x and 4.x (also vBSEO addresses).
    Vbulletin,
    /// Discourse (from its plain crawler pages).
    Discourse,
}

/// Parse a page with the given (or detected) parser.
pub fn parse_page(html: &str, url: &str, software: Software) -> Result<Option<Page>> {
    match software {
        Software::Xenforo => xenforo::parse(html, url),
        Software::Phpbb => phpbb::parse(html, url),
        Software::Smf => smf::parse(html, url),
        Software::Ipb => ipb::parse(html, url),
        Software::Vanilla => vanilla::parse(html, url),
        Software::Vbulletin => vbulletin::parse(html, url),
        Software::Discourse => discourse::parse(html, url),
        Software::Auto => {
            let doc = Html::parse_document(html);
            // Structural XenForo markers first, then phpBB, then the looser XenForo check
            // (a phpBB post that merely mentions "XenForo" must stay phpBB).
            if xenforo::detect_strong(&doc) {
                xenforo::parse(html, url)
            } else if ipb::detect(&doc) {
                ipb::parse(html, url)
            } else if vanilla::detect(&doc) {
                vanilla::parse(html, url)
            } else if discourse::detect(&doc) {
                discourse::parse(html, url)
            } else if vbulletin::detect(&doc) {
                vbulletin::parse(html, url)
            } else if phpbb::detect(&doc) {
                phpbb::parse(html, url)
            } else if smf::detect(&doc) {
                smf::parse(html, url)
            } else if xenforo::detect(&doc) {
                xenforo::parse(html, url)
            } else {
                Ok(None)
            }
        }
    }
}
