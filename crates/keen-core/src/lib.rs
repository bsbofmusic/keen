//! `keen` — a read-only hybrid retrieval blade over Markdown.
//!
//! Layering rule: nothing in `keen-core` writes to the vault. User notes are
//! only ever read. What is written is entirely derived and entirely outside the
//! vault, under `index_dir`: the per-collection index databases, the query
//! embedding cache (`query_cache.db`), and the diagnostic log (`keen.log`). All
//! of it can be deleted and rebuilt from the notes at any time, which is what
//! keeps "read-only over the vault" an honest claim rather than a hope.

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
mod turso_codec;
mod turso_store;
pub mod vector;

#[cfg(test)]
pub(crate) mod testutil;
