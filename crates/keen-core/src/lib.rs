//! `keen` — a read-only hybrid retrieval blade over Markdown.
//!
//! Layering rule: nothing in `keen-core` writes to the vault. The only writer
//! is `write.rs`, and it only ever touches the derived index database, which
//! lives outside the vault and can be deleted and rebuilt at any time.

pub mod autocut;
pub mod autosync;
pub mod backlink;
pub mod chunk;
pub mod config;
pub mod dates;
pub mod diaglog;
pub mod filter;
pub mod fuse;
pub mod lexical;
pub mod mechanisms;
pub mod writer;
pub mod miss;
pub mod model;
pub mod parse;
pub mod provider;
pub mod proximity;
pub mod prune;
pub mod qcache;
pub mod scan;
pub mod snippet;
pub mod schema;
pub mod query;
pub mod search;
pub mod switches;
pub mod tokenize;
pub mod vector;

#[cfg(test)]
pub(crate) mod testutil;
