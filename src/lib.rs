//! Forum Ark: turn forum pages from any source into a permanent, searchable static site.

pub mod check;
pub mod delta;
pub mod discourse_db;
pub mod embeds;
pub mod forumscraper;
pub mod model;
pub mod pack;
pub mod parse;
mod quotes;
pub mod removals;
pub mod sanitize;
mod search_merge;
pub mod serve;
pub mod site;
pub mod store;
pub mod tidy;
pub mod urls;
pub mod vanilla_api;
pub mod wayback;

/// Where the Forum Ark project lives; linked from every built site and sent in the User-Agent.
pub const PROJECT_URL: &str = "https://github.com/ForumArk/forumark";
