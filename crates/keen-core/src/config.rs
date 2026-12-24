//! Configuration: two layers of switches, plus the master switch.
//!
//! **Model-dependent switches default OFF** (`mrl_dimensions`, `query_instruction`,
//! `quantization`, `reranker`, `recency_half_life_days`) because their correct
//! values depend on which model and which corpus you point at.
//!
//! **Zero-model mechanics default ON** (per-collection SQLite, content-addressed
//! dedup, metadata prefilter, breadcrumbs, BM25F, convex combination, MMR) because
//! they are pure engineering and always help.
//!
//! **`full_blood` enables available mechanisms.** Explicit opt-outs for
//! `reranker.enabled`, `query_cache_enabled`, `off_topic_lexical_grounding` and
//! `auto_sync` still apply. Missing credentials cause visible degradation (`vector_unavailable`,
//! `degraded` in `doctor`). See [`crate::switches`] for the resolution rule.
//!
//! Every switch accepts `true`/`false` and the integers `1`/`0`, and so does
//! `full_blood` — a config file written by a shell script should not need to
//! know whether a value is a boolean or a number.

use crate::chunk::Strategy;
use crate::search::{MAX_CONTEXT_CHUNKS, MAX_LIMIT};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Deserialize a `bool` that is also allowed to be `1`/`0` or `"true"`/`"false"`.
///
/// TOML has a real boolean type, but configuration here is routinely generated
/// from shell (`printf 'full_blood = %s\n' "$FLAG"`), environment templates and
/// other languages' serializers, all of which happily emit `1`. Rejecting those
/// would produce a parse error pointing at a line that looks correct.
fn bool01<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    use serde::de::Error;
    struct V;
    impl serde::de::Visitor<'_> for V {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("true/false or 1/0")
        }
        fn visit_bool<E>(self, v: bool) -> std::result::Result<bool, E> {
            Ok(v)
        }
        fn visit_i64<E: Error>(self, v: i64) -> std::result::Result<bool, E> {
            match v {
                0 => Ok(false),
                1 => Ok(true),
                other => Err(E::invalid_value(
                    serde::de::Unexpected::Signed(other),
                    &"0 or 1",
                )),
            }
        }
        fn visit_u64<E: Error>(self, v: u64) -> std::result::Result<bool, E> {
            self.visit_i64(v as i64)
        }
        fn visit_str<E: Error>(self, v: &str) -> std::result::Result<bool, E> {
            // An env-var template produces strings; accepting the obvious
            // spellings costs nothing and removes a whole class of support
            // question. Anything else is still a hard error.
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => Ok(true),
                "0" | "false" | "off" | "no" => Ok(false),
                other => Err(E::invalid_value(
                    serde::de::Unexpected::Str(other),
                    &"true/false or 1/0",
                )),
            }
        }
    }
    d.deserialize_any(V)
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub provider: Provider,
    #[serde(default, deserialize_with = "deserialize_reranker")]
    pub reranker: Reranker,
    #[serde(default)]
    pub index: IndexDefaults,
    #[serde(default)]
    pub search: SearchDefaults,
    #[serde(default)]
    pub synonyms: Synonyms,
    #[serde(default)]
    pub collections: Vec<Collection>,
}

/// Indexing defaults.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IndexDefaults {
    /// Optional spend guard: skip the embedding pass when more than this many
    /// chunks wait for a vector. `0` (default) disables the hard cap so a fresh
    /// install indexes completely out of the box; per-run `vhash` idempotency
    /// and the consecutive-failure circuit breaker still prevent runaway loops.
    #[serde(default)]
    pub embed_limit: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// `none` disables vectors entirely (pure BM25F offline mode).
    #[serde(default = "d_none")]
    pub kind: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    /// The model's native output dimension. Only used for validation.
    #[serde(default)]
    pub native_dims: usize,
    #[serde(default)]
    pub api_key_file: Option<String>,
    /// Indexing request timeout (embedding batches, retried).
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    /// Query-time embedding timeout, one attempt, capped by `timeout_secs`.
    /// A failed query embedding degrades to pure BM25F, so this budget is the
    /// worst case a caller waits for a dead endpoint.
    #[serde(default = "d_query_timeout")]
    pub query_timeout_secs: u64,
    #[serde(default)]
    pub off_topic: OffTopic,
    #[serde(default = "d_batch")]
    pub batch_size: usize,
    /// Parallel in-flight embedding requests. Indexing is dominated by network
    /// round-trip time, so a handful of concurrent batches turns a 10-minute
    /// build into a 2-minute one without touching provider rate limits
    /// (measured: 10-item batches at ~1.8 s each, serial).
    #[serde(default = "d_concurrency")]
    pub concurrency: usize,
    /// Path appended to `base_url` for embeddings. Defaults to `/embeddings`
    /// (OpenAI-compatible); some gateways use `/embed` or `/v1/embed`.
    #[serde(default = "d_embed_path")]
    pub endpoint_path: String,
    #[serde(default)]
    pub query_instruction: QueryInstruction,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            kind: "none".into(),
            base_url: String::new(),
            model: String::new(),
            native_dims: 0,
            api_key_file: None,
            timeout_secs: 30,
            query_timeout_secs: d_query_timeout(),
            off_topic: OffTopic::default(),
            batch_size: 64,
            concurrency: d_concurrency(),
            endpoint_path: d_embed_path(),
            query_instruction: QueryInstruction::default(),
        }
    }
}

/// Confidence bands for the absolute vector-distance signal.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffTopic {
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub enabled: bool,
    /// Top-1 cosine similarity at or above this is `high`.
    #[serde(default = "d_off_high")]
    pub high: f32,
    /// Below `low` the result set is probably answering a different question.
    #[serde(default = "d_off_low")]
    pub low: f32,
}

impl Default for OffTopic {
    fn default() -> Self {
        Self { enabled: true, high: d_off_high(), low: d_off_low() }
    }
}

fn d_off_high() -> f32 { 0.62 }
fn d_off_low() -> f32 { 0.35 }

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct QueryInstruction {
    #[serde(default, deserialize_with = "bool01")]
    pub enabled: bool,
    /// `{q}` is replaced with the raw query. Applied to queries only — never to
    /// documents, per the Qwen3-Embedding model card.
    #[serde(default)]
    pub template: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reranker {
    #[serde(default, deserialize_with = "bool01")]
    pub enabled: bool,
    /// Only a configured reranker with `enabled` omitted inherits `full_blood`.
    #[serde(skip)]
    pub inherit_full_blood: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    /// Top-level rerank instruction. Omission selects the default for Qwen3
    /// models only. A blank string disables the instruction for any model.
    #[serde(default)]
    pub instruct: Option<String>,
    #[serde(default)]
    pub api_key_file: Option<String>,
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "d_pool")]
    pub candidates: usize,
    /// Path appended to `base_url`. Defaults to `/rerank`, which is what
    /// SiliconFlow, Cohere and vLLM expose. Alibaba DashScope's OpenAI-compatible
    /// reranker lives at `/reranks` (plural); making this configurable keeps the
    /// client vendor-neutral instead of hard-coding either spelling.
    #[serde(default = "d_rerank_path")]
    pub endpoint_path: String,
    #[serde(default)]
    pub margin_bypass: MarginBypass,
}

// Preserve the public bool and let the usual field deserializers validate every value.
fn deserialize_reranker<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Reranker, D::Error> {
    let table = toml::Table::deserialize(d)?;
    let inherit_full_blood = !table.contains_key("enabled");
    let mut reranker: Reranker = table.try_into().map_err(serde::de::Error::custom)?;
    reranker.inherit_full_blood = inherit_full_blood;
    Ok(reranker)
}

impl Reranker {
    pub(crate) fn has_endpoint(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }
}

impl Default for Reranker {
    fn default() -> Self {
        Self {
            enabled: false,
            inherit_full_blood: false,
            base_url: String::new(),
            model: String::new(),
            instruct: None,
            api_key_file: None,
            timeout_secs: 30,
            candidates: 40,
            endpoint_path: d_rerank_path(),
            margin_bypass: MarginBypass::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarginBypass {
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub enabled: bool,
    /// Skip reranking when top1 - top2 >= margin on the normalized scale.
    #[serde(default = "d_margin")]
    pub margin: f32,
    /// ...and top1 itself is at least this good.
    #[serde(default = "d_floor")]
    pub floor: f32,
}

impl Default for MarginBypass {
    fn default() -> Self {
        Self {
            enabled: true,
            margin: 0.15,
            floor: 0.60,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchDefaults {
    /// Enable available mechanisms subject to the opt-outs in [`crate::switches`].
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub full_blood: bool,
    #[serde(default = "d_limit")]
    pub limit: usize,
    #[serde(default)]
    pub min_score: f32,
    #[serde(default = "d_context")]
    pub context_chunks: usize,
    /// MMR lambda: 1.0 = pure relevance, 0.0 = pure diversity.
    #[serde(default = "d_mmr")]
    pub mmr_lambda: f32,
    /// Re-order survivors so one file cannot monopolize the window.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub mmr: bool,
    /// Max surviving chunks per file. 0 disables the quota regardless of `quota`.
    #[serde(default = "d_max_per_path")]
    pub max_per_path: usize,
    /// Enforce `max_per_path`.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub per_document_quota: bool,
    /// Collapse a chunk whose line range touches an already-kept chunk from
    /// the same file.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub dedup_adjacent: bool,
    /// Split `snake_case` / `camelCase` / `kebab-case` identifiers into parts,
    /// keeping the whole identifier too.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub identifier_split: bool,
    /// Weight neighbouring query terms higher using FTS5 proximity.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub proximity_boost: bool,
    /// Cut the tail off at a sharp score cliff instead of padding to `limit`.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub autocut_enabled: bool,
    /// Relative drop that counts as a cliff (0.25 = next is 25% below this).
    #[serde(default = "d_autocut_ratio")]
    pub autocut_ratio: f32,
    /// Never autocut below this many results.
    #[serde(default = "d_autocut_min")]
    pub autocut_min_keep: usize,
    /// Persist query embeddings in a small LRU database, outside the collection
    /// indexes.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub query_cache_enabled: bool,
    #[serde(default = "d_query_cache_entries")]
    pub query_cache_max_entries: usize,
    /// Tier-3 character-bigram sweep for an unspaced CJK sentence whose phrase
    /// form matches nothing.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub cjk_long_query_fallback: bool,
    /// Report the absolute-similarity band of the top vector hit.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub off_topic_signal: bool,
    /// Require reranker verification when the keyword search finds no matches.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub off_topic_lexical_grounding: bool,
    /// Attach neighbouring chunks around each hit.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub neighbour_readback: bool,
    /// Weight documents that many notes link to (wikilink / `sources`).
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub backlink_boost: bool,
    /// Honour `"exact phrase"` and `-excluded` query operators.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub query_operators: bool,
    /// O(1) catch-up gate: the answer is built first, then one detached
    /// `keen index --background` child refreshes outside the search process.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub auto_sync: bool,
    /// Minimum interval in seconds between two background refreshes of the
    /// same collection (0 = every search may trigger one).
    #[serde(default = "d_auto_sync_cooldown")]
    pub auto_sync_cooldown_secs: u64,
    /// Parallelize multi-collection search and overlap query embedding with
    /// local lexical retrieval using bounded standard-library threads.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub parallel: bool,
}

fn d_autocut_ratio() -> f32 { 0.25 }
fn d_autocut_min() -> usize { 1 }
fn d_query_cache_entries() -> usize { 512 }
fn d_auto_sync_cooldown() -> u64 { 60 }

impl Default for SearchDefaults {
    fn default() -> Self {
        Self {
            full_blood: true,
            limit: 10,
            min_score: 0.0,
            context_chunks: 1,
            mmr_lambda: d_mmr(),
            mmr: true,
            max_per_path: d_max_per_path(),
            per_document_quota: true,
            dedup_adjacent: true,
            identifier_split: true,
            proximity_boost: true,
            autocut_enabled: true,
            autocut_ratio: d_autocut_ratio(),
            autocut_min_keep: d_autocut_min(),
            query_cache_enabled: true,
            query_cache_max_entries: d_query_cache_entries(),
            cjk_long_query_fallback: true,
            off_topic_signal: true,
            off_topic_lexical_grounding: true,
            neighbour_readback: true,
            backlink_boost: true,
            query_operators: true,
            auto_sync: true,
            auto_sync_cooldown_secs: d_auto_sync_cooldown(),
            parallel: true,
        }
    }
}

/// A personal thesaurus for the `lex` expansion path.
///
/// `groups = [["K8s", "Kubernetes"], ["LRU", "least recently used"]]` — matching
/// any member of a group injects the other members as lexical sub-queries. It is
/// deliberately a config file, not a built-in list: a public binary that ships
/// one person's acronyms is a binary that gets them wrong for everyone else, and
/// the groups here are the ones that actually appear in *this* corpus.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Synonyms {
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub enabled: bool,
    #[serde(default)]
    pub groups: Vec<Vec<String>>,
}

impl Default for Synonyms {
    fn default() -> Self {
        Self { enabled: true, groups: Vec::new() }
    }
}

impl Synonyms {
    /// The `lex` hints a query earns from the configured groups.
    ///
    /// A group matches on a case-insensitive substring of the query, because the
    /// corpus never repeats a term exactly (`K8s` appears as `K8s cluster`,
    /// `kubernetes` as `Kubernetes`). Hints are capped by
    /// [`crate::search::MAX_LEX_HINTS`] downstream, so a query matching many
    /// groups cannot turn into an unbounded number of BM25F passes.
    pub fn hints_for(&self, query: &str) -> Vec<String> {
        self.hints_for_with(query, true)
    }

    pub fn hints_for_with(&self, query: &str, enabled: bool) -> Vec<String> {
        if !enabled || self.groups.is_empty() {
            return Vec::new();
        }
        let q = query.to_lowercase();
        let mut out: Vec<String> = Vec::new();
        for group in &self.groups {
            let members: Vec<&str> = group.iter().map(|m| m.trim()).filter(|m| !m.is_empty()).collect();
            let hit = members.iter().any(|m| term_matches(&q, &m.to_lowercase()));
            if !hit {
                continue;
            }
            for m in members {
                if term_matches(&q, &m.to_lowercase()) {
                    // Already in the query: the query's own words are not a hint.
                    continue;
                }
                if !out.iter().any(|e| e.eq_ignore_ascii_case(m)) {
                    out.push(m.to_string());
                }
            }
        }
        out
    }
}

/// Does `needle` (already lowercased) appear in `haystack` (already lowercased)?
///
/// CJK terms match as substrings because Chinese prose has no spaces; pure-ASCII
/// terms require non-alphanumeric boundaries so a short acronym like `go` does
/// not match inside `good`.
fn term_matches(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if !needle.is_ascii() {
        return haystack.contains(needle);
    }
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        let end = pos + nlen;
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collection {
    pub name: String,
    /// Absolute or `~`-relative vault subpath.
    pub path: String,
    #[serde(default, deserialize_with = "bool01")]
    pub include_by_default: bool,
    /// `null`/absent keeps the model's native dimension.
    #[serde(default)]
    pub mrl_dimensions: Option<usize>,
    /// `int8` (default, compact) or `f32`. Validated at load time.
    #[serde(default = "d_int8")]
    pub quantization: String,
    /// `null` disables recency decay (correct for books).
    #[serde(default)]
    pub recency_half_life_days: Option<f32>,
    #[serde(default)]
    pub include_prefixes: Vec<String>,
    #[serde(default)]
    pub exclude_prefixes: Vec<String>,
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub latest_release_only: bool,
    /// Honour `.gitignore`, `.ignore` and `.keenignore` files found inside the
    /// collection root (never in a parent directory, never the global ones).
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub respect_ignore: bool,
    /// Gitignore-style globs, relative to the collection root, whose matches
    /// are never indexed. They apply even when `respect_ignore = false`.
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    /// Embed this collection's chunks. `false` keeps it lexical-only; the
    /// collection is still indexed and searchable through BM25F.
    #[serde(default = "d_true", deserialize_with = "bool01")]
    pub embed: bool,
    /// `window` (default) or `markdown`. Chunk text is the key of every stored
    /// embedding: changing this on an indexed collection re-embeds the chunks
    /// whose text changes, which the writer's spend guard (`max_pending`)
    /// reports before it pays for them.
    #[serde(default)]
    pub chunking: Strategy,
    /// Optional one-line description for this collection (display-only: never
    /// indexed into FTS or embeddings, so edits never trigger a rebuild).
    #[serde(default)]
    pub description: Option<String>,
    /// Optional one-line descriptions keyed by vault-relative directory prefix
    /// (e.g. `"policy" = "Current active decisions"`). Matched by longest
    /// path-segment boundary (`api/` never matches `api-old/`). Display-only.
    #[serde(default)]
    pub dir_descriptions: std::collections::BTreeMap<String, String>,
}

impl Default for Collection {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            include_by_default: false,
            mrl_dimensions: None,
            quantization: "int8".into(),
            recency_half_life_days: None,
            include_prefixes: Vec::new(),
            exclude_prefixes: Vec::new(),
            latest_release_only: true,
            respect_ignore: true,
            exclude_globs: Vec::new(),
            embed: true,
            chunking: Strategy::Window,
            description: None,
            dir_descriptions: std::collections::BTreeMap::new(),
        }
    }
}

impl Collection {
    /// Normalize a vault-relative directory prefix for [`Collection::dir_descriptions`].
    ///
    /// Accepts Windows separators and stray leading/trailing slashes so a
    /// hand-written config can spell `policy\` or `/policy/` and mean the same
    /// directory. Everything else is a hard error: an empty prefix, an empty
    /// segment (`a//b`), or a `.`/`..` segment would either never match or match
    /// outside the collection root, and a display description that silently
    /// applies to nothing is worse than a loud config error.
    pub(crate) fn normalize_dir_prefix(raw: &str) -> Result<String> {
        let unified = raw.replace('\\', "/");
        let trimmed = unified.trim().trim_matches('/').trim();
        if trimmed.is_empty() {
            anyhow::bail!(
                "empty directory prefix; use a vault-relative directory such as `policy`"
            );
        }
        let mut segs: Vec<&str> = Vec::new();
        for seg in trimmed.split('/') {
            let seg = seg.trim();
            if seg.is_empty() {
                anyhow::bail!("empty path segment; write `a/b`, not `a//b`");
            }
            if seg == "." || seg == ".." {
                anyhow::bail!("path segment `{seg}` is not allowed; use a plain subdirectory name");
            }
            segs.push(seg);
        }
        Ok(segs.join("/"))
    }

    /// The display-only scope note that applies to `rel_path`, if any.
    ///
    /// Returns `(prefix, description)`: `prefix` is the normalized directory
    /// that matched, or `None` when only the collection-wide description
    /// applies. Matching is on whole path segments — `api` matches `api/x.md`
    /// but never `api-old/x.md` — and the longest configured prefix wins so a
    /// file yields exactly one note instead of a stack of ancestors. A file
    /// sitting directly in a directory whose name equals the prefix
    /// (`api` next to `api/`) is not "inside" it and does not match.
    pub fn describe_path(&self, rel_path: &str) -> Option<(Option<String>, &str)> {
        #[cfg(windows)]
        let unified = rel_path.replace('\\', "/");
        #[cfg(windows)]
        let mut rel = unified.as_str();
        #[cfg(not(windows))]
        let mut rel = rel_path;
        if let Some(rest) = rel.strip_prefix("./") {
            rel = rest;
        }
        if let Some(rest) = rel.strip_prefix('/') {
            rel = rest;
        }
        let path_segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();

        let mut best: Option<(usize, String, &str)> = None;
        for (raw_prefix, raw_desc) in &self.dir_descriptions {
            let desc = raw_desc.trim();
            if desc.is_empty() {
                continue;
            }
            let Ok(norm) = Self::normalize_dir_prefix(raw_prefix) else {
                // Validation rejects these; a config loaded without it (tests,
                // a future caller) must still degrade to "no note" rather than
                // to a wrong note.
                continue;
            };
            let prefix_segs: Vec<&str> = norm.split('/').collect();
            if path_segs.len() <= prefix_segs.len() {
                continue;
            }
            if !path_segs.starts_with(&prefix_segs) {
                continue;
            }
            let longer = best.as_ref().is_none_or(|(len, _, _)| prefix_segs.len() > *len);
            if longer {
                best = Some((prefix_segs.len(), norm, desc));
            }
        }
        if let Some((_, norm, desc)) = best {
            return Some((Some(norm), desc));
        }

        self.description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| (None, d))
    }
}

/// Storage encodings the vector table supports.
pub const QUANTIZATIONS: &[&str] = &["int8", "f32"];

fn d_none() -> String { "none".into() }
fn d_timeout() -> u64 { 30 }
fn d_query_timeout() -> u64 { 10 }
fn d_batch() -> usize { 64 }
fn d_concurrency() -> usize { 4 }
fn d_embed_path() -> String { "/embeddings".into() }
fn d_pool() -> usize { 40 }
fn d_rerank_path() -> String { "/rerank".into() }
fn d_margin() -> f32 { 0.15 }
fn d_floor() -> f32 { 0.60 }
fn d_limit() -> usize { 10 }
fn d_context() -> usize { 1 }
fn d_mmr() -> f32 { 0.72 }
fn d_max_per_path() -> usize { 2 }
fn d_int8() -> String { "int8".into() }
fn d_true() -> bool { true }

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&raw).with_context(|| "parse config toml")?;
        for c in &mut cfg.collections {
            c.path = expand_home(&c.path);
        }
        cfg.validate().with_context(|| format!("invalid config {}", path.display()))?;
        Ok(cfg)
    }

    /// Reject settings that would otherwise fail later, far from their cause.
    pub fn validate(&self) -> Result<()> {
        crate::provider::validate_provider(&self.provider)?;
        self.validate_numbers()?;
        let mut seen = std::collections::HashSet::new();
        for c in &self.collections {
            if !Self::valid_collection_name(&c.name) {
                anyhow::bail!("collection name `{}` is not allowed", c.name);
            }
            if !seen.insert(c.name.as_str()) {
                anyhow::bail!("collection `{}` is defined twice", c.name);
            }
            if !QUANTIZATIONS.contains(&c.quantization.as_str()) {
                anyhow::bail!(
                    "collection `{}`: quantization must be one of {:?}, got `{}`",
                    c.name,
                    QUANTIZATIONS,
                    c.quantization
                );
            }
            crate::scan::exclude_matcher(Path::new("/"), &c.exclude_globs)
                .with_context(|| format!("collection `{}`: exclude_globs", c.name))?;
            // Display-only fields: they never enter `profile_hash` or any index
            // key, so the only thing worth refusing is a description that would
            // render as nothing, or a directory key that can never match.
            if let Some(desc) = &c.description {
                if desc.trim().is_empty() {
                    anyhow::bail!(
                        "collection `{}`: description must not be blank (omit the field instead)",
                        c.name
                    );
                }
            }
            let mut seen_dirs: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (prefix, desc) in &c.dir_descriptions {
                let norm = Collection::normalize_dir_prefix(prefix).with_context(|| {
                    format!("collection `{}`: dir_descriptions prefix `{prefix}`", c.name)
                })?;
                if !seen_dirs.insert(norm.clone()) {
                    anyhow::bail!(
                        "collection `{}`: dir_descriptions lists the directory `{norm}` more \
                         than once (keys `{prefix}` and another spelling normalize to it)",
                        c.name
                    );
                }
                if desc.trim().is_empty() {
                    anyhow::bail!(
                        "collection `{}`: dir_descriptions[`{prefix}`] must not be blank \
                         (remove the entry instead)",
                        c.name
                    );
                }
            }
        }
        Ok(())
    }

    /// Reject numbers that cannot mean what the field says they mean.
    ///
    /// `limit = 0`, a `NaN` lambda or a negative half-life do not fail at parse
    /// time — TOML parses them happily — and they do not fail where they are
    /// used either: they silently produce an empty result set, a diversity pass
    /// that compares everything with `NaN`, or a recency decay that runs
    /// backwards. Checking them here names the offending field instead.
    ///
    /// The bounds are the same ones the engine enforces per request
    /// ([`crate::search::MAX_LIMIT`], [`crate::search::MAX_CONTEXT_CHUNKS`]), so
    /// a config value can never be one the engine would refuse at query time.
    fn validate_numbers(&self) -> Result<()> {
        let s = &self.search;
        if !(1..=MAX_LIMIT).contains(&s.limit) {
            anyhow::bail!("search.limit must be between 1 and {MAX_LIMIT}, got {}", s.limit);
        }
        if s.context_chunks > MAX_CONTEXT_CHUNKS {
            anyhow::bail!(
                "search.context_chunks must be between 0 and {MAX_CONTEXT_CHUNKS}, got {}",
                s.context_chunks
            );
        }
        // Every unit-scaled score parameter shares one contract: a finite number
        // in `0.0..=1.0`. `NaN` deserves the mention: it is finite-looking in a
        // config diff and every comparison against it is `false`, which is how a
        // guard rails its way into a no-op.
        for (field, value) in [
            ("search.min_score", s.min_score),
            ("search.mmr_lambda", s.mmr_lambda),
            ("search.autocut_ratio", s.autocut_ratio),
            ("reranker.margin_bypass.margin", self.reranker.margin_bypass.margin),
            ("reranker.margin_bypass.floor", self.reranker.margin_bypass.floor),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                anyhow::bail!("{field} must be a finite value between 0.0 and 1.0, got {value}");
            }
        }
        for c in &self.collections {
            // `0.0` is legal and means "decay off", which is the documented way to
            // mix a book collection into a config that decays notes elsewhere.
            if let Some(days) = c.recency_half_life_days {
                if !days.is_finite() || days < 0.0 {
                    anyhow::bail!(
                        "collection `{}`: recency_half_life_days must be a finite value >= 0.0 \
                         (0.0 disables the decay), got {days}",
                        c.name
                    );
                }
            }
        }
        Ok(())
    }

    /// Also used to identify a detached refresh when the config cannot load.
    pub fn valid_collection_name(name: &str) -> bool {
        !name.is_empty() && name != "all" && !name.contains(['/', '\\', ','])
            && !name.chars().any(char::is_whitespace)
            && !(cfg!(windows) && name.contains(':'))
    }

    pub fn collection(&self, name: &str) -> Option<&Collection> {
        self.collections.iter().find(|c| c.name == name)
    }

    /// Collections to search when the caller does not name any.
    pub fn default_collections(&self) -> Vec<String> {
        self.collections
            .iter()
            .filter(|c| c.include_by_default)
            .map(|c| c.name.clone())
            .collect()
    }

    /// Effective embedding dimension for a collection.
    pub fn dims_for(&self, c: &Collection) -> usize {
        c.mrl_dimensions.unwrap_or(self.provider.native_dims)
    }

    /// Check only selected vector collections. A bad width elsewhere must not
    /// block lexical work or another collection's background refresh.
    pub fn validate_embedding_dims(&self, c: &Collection) -> Result<()> {
        if !c.embed || !self.vectors_enabled() {
            return Ok(());
        }
        let dims = self.dims_for(c);
        let native = self.provider.native_dims;
        if dims == 0 {
            anyhow::bail!(
                "collection `{}` resolves to 0 dimensions: set provider.native_dims or collection.mrl_dimensions",
                c.name
            );
        }
        if native > 0 && dims > native {
            anyhow::bail!(
                "collection `{}`: mrl_dimensions ({dims}) exceeds provider.native_dims ({native})",
                c.name
            );
        }
        if dims > crate::schema::MAX_STORAGE_DIMS {
            anyhow::bail!("collection `{}`: storage width {dims} exceeds sqlite-vec's limit of {}. Set a supported mrl_dimensions prefix", c.name, crate::schema::MAX_STORAGE_DIMS);
        }
        Ok(())
    }

    pub fn vectors_enabled(&self) -> bool {
        self.provider.kind != "none" && !self.provider.model.is_empty()
    }
}

pub fn expand_home(s: &str) -> String {
    #[cfg(windows)]
    if s != "~" && !s.starts_with("~/") && !s.starts_with(r"~\") {
        return s.to_string();
    }
    let home = std::env::var("HOME").ok();
    #[cfg(windows)]
    let home = home.filter(|h| !h.trim().is_empty()).or_else(|| {
        dirs::home_dir().and_then(|p| p.into_os_string().into_string().ok())
    });
    expand_home_with(s, home.as_deref())
}

fn expand_home_with(s: &str, home: Option<&str>) -> String {
    let home = home.filter(|h| !h.trim().is_empty());
    #[cfg(windows)]
    if let (Some(h), Some(rest)) = (home, s.strip_prefix(r"~\")) {
        return format!("{}\\{rest}", h.trim_end_matches(['/', '\\']));
    }
    if s == "~" {
        if let Some(h) = home {
            return h.to_string();
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Some(h) = home {
            #[cfg(windows)]
            let trimmed = h.trim_end_matches(['/', '\\']);
            #[cfg(not(windows))]
            let trimmed = h.trim_end_matches('/');
            return if trimmed.is_empty() {
                format!("/{rest}")
            } else {
                format!("{trimmed}/{rest}")
            };
        }
    }
    s.to_string()
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("KEEN_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(windows)]
    let root = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(windows))]
    let root = posix_home().join(".config");
    root.join("keen").join("config.toml")
}

pub fn default_index_dir() -> PathBuf {
    if let Ok(p) = std::env::var("KEEN_INDEX_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(windows)]
    let root = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(windows))]
    let root = posix_home().join(".local/state");
    root.join("keen")
}

#[cfg(not(windows))]
fn posix_home() -> PathBuf {
    // Blank or unset HOME keeps these defaults relative to the caller.
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config_with_defaults() {
        let toml = r#"
[provider]
kind = "openai-compatible"
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Embedding-4B"
native_dims = 1024

[[collections]]
name = "wiki"
path = "/vault/wiki"
include_by_default = true
mrl_dimensions = 512
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.vectors_enabled());
        let c = &cfg.collections[0];
        assert_eq!(cfg.dims_for(c), 512);
        assert_eq!(c.quantization, "int8");
        assert!(c.embed);
        assert!(!cfg.reranker.enabled, "reranker must default off");
        assert!(cfg.reranker.margin_bypass.enabled);
    }

    #[test]
    fn configuring_the_margin_leaves_bypass_enabled_by_default() {
        let cfg: Config = toml::from_str("[reranker.margin_bypass]\nmargin = 0.20\n").unwrap();
        assert!(cfg.reranker.margin_bypass.enabled);
        assert_eq!(cfg.reranker.margin_bypass.margin, 0.20);
        let cfg: Config = toml::from_str("[reranker.margin_bypass]\nenabled = 0\n").unwrap();
        assert!(!cfg.reranker.margin_bypass.enabled);
    }

    #[test]
    fn invalid_reranker_settings_are_not_treated_as_omitted() {
        for bad in ["enabled = 2", "enabled = 'auto'", "enable = false", "inherit_full_blood = true"] {
            assert!(toml::from_str::<Config>(&format!("[reranker]\n{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn chunking_defaults_to_window_and_is_validated() {
        let toml = |chunking: &str| {
            format!(
                "[provider]\nkind = \"none\"\n[[collections]]\nname = \"w\"\npath = \"/w\"\n{chunking}"
            )
        };
        let parse = |t: String| toml::from_str::<Config>(&t);
        assert_eq!(parse(toml("")).unwrap().collections[0].chunking, Strategy::Window);
        let c = parse(toml("chunking = \"window\"\n")).unwrap();
        assert_eq!(c.collections[0].chunking, Strategy::Window);
        let c = parse(toml("chunking = \"markdown\"\n")).unwrap();
        assert_eq!(c.collections[0].chunking, Strategy::Markdown);
        let err = parse(toml("chunking = \"sentences\"\n")).unwrap_err().to_string();
        assert!(err.contains("sentences") && err.contains("markdown"), "{err}");
        assert!(parse(toml("chunking = \"Markdown\"\n")).is_err(), "values are lower-case");
    }

    #[test]
    fn provider_none_disables_vectors() {
        let cfg: Config = toml::from_str("[provider]\nkind = \"none\"\n").unwrap();
        assert!(!cfg.vectors_enabled());
        assert_eq!(cfg.provider.kind, "none");
    }

    #[test]
    fn scan_fields_default_to_the_old_behaviour() {
        let cfg: Config = toml::from_str("[[collections]]\nname = \"a\"\npath = \"/a\"\n").unwrap();
        let c = &cfg.collections[0];
        assert!(c.respect_ignore);
        assert!(c.exclude_globs.is_empty());
        cfg.validate().unwrap();
    }

    #[test]
    fn scan_fields_are_read_from_toml() {
        let toml = "[[collections]]\nname = \"a\"\npath = \"/a\"\nrespect_ignore = false\nexclude_globs = [\"drafts/**\", \"*.tmp.md\"]\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        let c = &cfg.collections[0];
        assert!(!c.respect_ignore);
        assert_eq!(c.exclude_globs, ["drafts/**", "*.tmp.md"]);
        cfg.validate().unwrap();
    }

    #[test]
    fn an_unknown_collection_key_is_still_rejected() {
        let toml = "[[collections]]\nname = \"a\"\npath = \"/a\"\nrespect_ignores = false\n";
        assert!(toml::from_str::<Config>(toml).is_err());
    }

    #[test]
    fn a_bad_exclude_glob_fails_validation_and_names_the_collection() {
        for bad in ["[a", "", "!keep.md"] {
            let mut cfg = Config::default();
            cfg.collections.push(Collection {
                name: "wiki".into(),
                path: "/a".into(),
                exclude_globs: vec![bad.into()],
                ..Collection::default()
            });
            let err = format!("{:#}", cfg.validate().unwrap_err());
            assert!(err.contains("collection `wiki`: exclude_globs"), "{bad}: {err}");
        }
    }

    #[test]
    fn include_by_default_accepts_numeric_and_boolean_spellings() {
        let on: Config = toml::from_str("[[collections]]\nname = \"a\"\npath = \"/a\"\ninclude_by_default = 1\n").unwrap();
        assert!(on.collections[0].include_by_default);
        let off: Config = toml::from_str("[[collections]]\nname = \"a\"\npath = \"/a\"\ninclude_by_default = 0\n").unwrap();
        assert!(!off.collections[0].include_by_default);
    }

    #[test]
    fn index_embed_limit_defaults_to_zero_and_auto_sync_defaults_on() {
        let def: Config = toml::from_str("").unwrap();
        assert_eq!(def.index.embed_limit, 0, "default embed_limit must be 0 (unlimited)");
        assert!(def.search.auto_sync, "auto_sync defaults to true");
        assert_eq!(def.search.auto_sync_cooldown_secs, 60);

        let custom: Config = toml::from_str(
            "[index]\nembed_limit = 250\n[search]\nauto_sync = 0\nauto_sync_cooldown_secs = 15\n",
        )
        .unwrap();
        assert_eq!(custom.index.embed_limit, 250);
        assert!(!custom.search.auto_sync);
        assert_eq!(custom.search.auto_sync_cooldown_secs, 15);
    }

    /// An empty file is the documented "everything at its default" config, so it
    /// must pass the same validation a hand-written one does.
    #[test]
    fn an_empty_config_passes_validation_with_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        cfg.validate().unwrap();
    }

    /// `nan`/`inf` parse fine in TOML and then quietly turn a comparison into a
    /// no-op, so each one must be refused by name instead of surviving to query
    /// time.
    #[test]
    fn non_finite_numbers_are_refused_and_name_their_field() {
        for (toml, field) in [
            ("[search]\nmmr_lambda = nan\n", "search.mmr_lambda"),
            ("[search]\nmin_score = nan\n", "search.min_score"),
            ("[search]\nautocut_ratio = inf\n", "search.autocut_ratio"),
            ("[reranker.margin_bypass]\nmargin = nan\n", "reranker.margin_bypass.margin"),
            ("[reranker.margin_bypass]\nfloor = -inf\n", "reranker.margin_bypass.floor"),
            (
                "[[collections]]\nname = \"books\"\npath = \"/b\"\nrecency_half_life_days = nan\n",
                "recency_half_life_days",
            ),
        ] {
            let cfg: Config = toml::from_str(toml).unwrap();
            let err = format!("{:#}", cfg.validate().unwrap_err());
            assert!(err.contains(field), "{toml:?}: {err}");
        }
    }

    #[test]
    fn out_of_range_numbers_are_refused_and_name_their_field() {
        // The limit edges come from the engine's own constants, so this test
        // cannot disagree with the cap a query actually meets.
        let cases = [
            ("[search]\nlimit = 0\n".to_string(), "search.limit"),
            (
                format!("[search]\nlimit = {}\n", MAX_LIMIT + 1),
                "search.limit",
            ),
            (
                format!("[search]\ncontext_chunks = {}\n", MAX_CONTEXT_CHUNKS + 1),
                "search.context_chunks",
            ),
            ("[search]\nmmr_lambda = 1.5\n".to_string(), "search.mmr_lambda"),
            ("[search]\nmin_score = -0.1\n".to_string(), "search.min_score"),
            (
                "[[collections]]\nname = \"books\"\npath = \"/b\"\nrecency_half_life_days = -1.0\n"
                    .to_string(),
                "recency_half_life_days",
            ),
        ];
        for (toml, field) in cases {
            let cfg: Config = toml::from_str(&toml).unwrap();
            let err = format!("{:#}", cfg.validate().unwrap_err());
            assert!(err.contains(field), "{toml:?}: {err}");
        }
    }

    /// The inclusive edges of every range are legal values, not off-by-one bugs:
    /// `limit = 1` is a valid one-hit answer and `recency_half_life_days = 0.0`
    /// is the documented "decay off" spelling.
    #[test]
    fn the_boundary_values_pass_validation() {
        let cases = [
            "[search]\nlimit = 1\n".to_string(),
            format!("[search]\nlimit = {MAX_LIMIT}\n"),
            "[search]\ncontext_chunks = 0\n".to_string(),
            format!("[search]\ncontext_chunks = {MAX_CONTEXT_CHUNKS}\n"),
            "[search]\nmmr_lambda = 0.0\n".to_string(),
            "[search]\nmmr_lambda = 1.0\n".to_string(),
            "[search]\nmin_score = 0.0\n".to_string(),
            "[search]\nmin_score = 1.0\n".to_string(),
            "[reranker.margin_bypass]\nmargin = 0.0\nfloor = 1.0\n".to_string(),
            "[[collections]]\nname = \"notes\"\npath = \"/n\"\nrecency_half_life_days = 0.0\n"
                .to_string(),
        ];
        for toml in cases {
            let cfg: Config = toml::from_str(&toml).unwrap();
            cfg.validate().unwrap_or_else(|e| panic!("{toml:?} must pass: {e:#}"));
        }
    }

    /// The collection's own name belongs in a half-life error: with several
    /// collections configured, a bare field name cannot say which one is wrong.
    #[test]
    fn a_bad_half_life_names_the_collection() {
        let toml = "[[collections]]\nname = \"books\"\npath = \"/b\"\nrecency_half_life_days = -2.0\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains("collection `books`"), "{err}");
        assert!(err.contains("recency_half_life_days"), "{err}");
    }

    /// v0.4.0 breaking change: the pre-query `auto_sync_budget_ms` is gone, and
    /// `deny_unknown_fields` turns a stale config into a loud parse error
    /// instead of a silently ignored knob.
    #[test]
    fn the_removed_auto_sync_budget_key_is_rejected() {
        let err = toml::from_str::<Config>("[search]\nauto_sync_budget_ms = 3000\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("auto_sync_budget_ms"), "{err}");
    }

    #[test]
    fn validate_rejects_commas_and_whitespace_in_collection_names() {
        for bad in ["", "all", "a/b", "a\\b", "a,b", "my wiki", "tab\tname"] {
            let mut cfg = Config::default();
            cfg.collections.push(Collection {
                name: bad.into(),
                path: "/tmp".into(),
                ..Collection::default()
            });
            assert!(cfg.validate().is_err(), "expected `{bad}` to be rejected");
        }
    }

    /// A collection with one collection-wide description and a nested tree of
    /// directory descriptions. Defaults are visible in `Collection::default()`,
    /// so the "existing config still loads" case is covered too.
    fn described_collection() -> Collection {
        let mut c = Collection {
            name: "vault".into(),
            path: "/vault".into(),
            description: Some("Personal knowledge base".into()),
            ..Collection::default()
        };
        for (dir, desc) in [
            ("policy", "Current active decisions"),
            ("policy/2026", "This year's decision log"),
            ("api", "Endpoint notes"),
        ] {
            c.dir_descriptions.insert(dir.into(), desc.into());
        }
        c
    }

    /// `api` is a directory, not a string prefix: the sibling `api-old/` and a
    /// root file literally named `api` must not pick up its description.
    #[test]
    fn a_dir_prefix_matches_whole_segments_only() {
        let c = described_collection();
        assert_eq!(
            c.describe_path("api-old/note.md"),
            Some((None, "Personal knowledge base")),
            "`api` must not match `api-old/`"
        );
        assert_eq!(
            c.describe_path("api"),
            Some((None, "Personal knowledge base")),
            "a root file named `api` is not inside `api/`"
        );
        assert_eq!(
            c.describe_path("api/guide.md"),
            Some((Some("api".into()), "Endpoint notes"))
        );
        // The nested-directory case: a file next to the directory is outside it.
        assert_eq!(
            c.describe_path("policy"),
            Some((None, "Personal knowledge base"))
        );
    }

    /// Longest segment-boundary match wins, and it is a *single* note: the
    /// collection-level description is not stacked on top of the directory one.
    #[test]
    fn the_longest_matching_dir_prefix_wins_and_does_not_stack() {
        let c = described_collection();
        assert_eq!(
            c.describe_path("policy/2026/a.md"),
            Some((Some("policy/2026".into()), "This year's decision log"))
        );
        assert_eq!(
            c.describe_path("policy/other.md"),
            Some((Some("policy".into()), "Current active decisions"))
        );
        // Not inside any configured directory: only the collection description.
        assert_eq!(
            c.describe_path("general.md"),
            Some((None, "Personal knowledge base"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslashes_do_not_select_a_directory_description() {
        assert_eq!(
            described_collection().describe_path(r"api\note.md"),
            Some((None, "Personal knowledge base"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_match_slash_separated_descriptions() {
        assert_eq!(
            described_collection().describe_path(r"policy\2026\a.md"),
            Some((Some("policy/2026".into()), "This year's decision log"))
        );
    }

    #[test]
    fn config_separators_and_leading_slashes_are_normalized() {
        let mut trailing = Collection {
            description: None,
            ..Collection::default()
        };
        trailing.dir_descriptions.insert("policy/".into(), "decisions".into());
        assert_eq!(
            trailing.describe_path("policy/x.md"),
            Some((Some("policy".into()), "decisions"))
        );
        assert_eq!(Collection::normalize_dir_prefix(r" policy \ ").unwrap(), "policy");
        // Leading `./` and `/` on the *path* are stripped too.
        assert_eq!(
            trailing.describe_path("./policy/x.md"),
            Some((Some("policy".into()), "decisions"))
        );
        assert_eq!(
            trailing.describe_path("/policy/x.md"),
            Some((Some("policy".into()), "decisions"))
        );
    }

    #[test]
    fn a_collection_without_descriptions_returns_no_note() {
        let c = Collection::default();
        assert_eq!(c.describe_path("general.md"), None);
        assert_eq!(c.describe_path(""), None);
        // Blank descriptions behave like absent ones, including after a
        // descriptive parent dir has been rejected by `normalize_dir_prefix`.
        let mut blank = Collection {
            description: Some("   ".into()),
            ..Collection::default()
        };
        blank.dir_descriptions.insert("a//b".into(), "never matches".into());
        assert_eq!(blank.describe_path("a/b/x.md"), None);
    }

    #[test]
    fn normalize_dir_prefix_rejects_unusable_segments() {
        for bad in ["", "   ", "/", "a//b", "//", ".", "..", "a/../b", "a/./b", r"a\\b"] {
            assert!(
                Collection::normalize_dir_prefix(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
        for (raw, want) in [
            ("policy", "policy"),
            ("/policy/", "policy"),
            (r"policy\2026\", "policy/2026"),
            ("api/", "api"),
        ] {
            assert_eq!(Collection::normalize_dir_prefix(raw).unwrap(), want, "{raw}");
        }
    }

    #[test]
    fn validate_rejects_bad_descriptions_and_names_the_collection() {
        let build = |desc: Option<&str>, dirs: &[(&str, &str)]| {
            let mut c = Collection {
                name: "wiki".into(),
                path: "/a".into(),
                description: desc.map(str::to_string),
                ..Collection::default()
            };
            for (k, v) in dirs {
                c.dir_descriptions.insert((*k).into(), (*v).into());
            }
            let mut cfg = Config::default();
            cfg.collections.push(c);
            cfg
        };

        for dirs in [
            vec![("", "x")],
            vec![("/", "x")],
            vec![("a//b", "x")],
            vec![("..", "x")],
            vec![(".", "x")],
        ] {
            let err = format!("{:#}", build(None, &dirs).validate().unwrap_err());
            assert!(err.contains("collection `wiki`"), "{dirs:?}: {err}");
            assert!(err.contains("dir_descriptions"), "{dirs:?}: {err}");
        }

        let err = format!("{:#}", build(Some("  "), &[]).validate().unwrap_err());
        assert!(err.contains("collection `wiki`") && err.contains("description"), "{err}");

        let err = format!(
            "{:#}",
            build(None, &[("api", "notes"), ("api/", "notes again")])
                .validate()
                .unwrap_err()
        );
        assert!(err.contains("dir_descriptions"), "{err}");
        assert!(err.contains("api"), "{err}");

        let err = format!("{:#}", build(None, &[("policy", "   ")]).validate().unwrap_err());
        assert!(err.contains("policy") && err.contains("must not be blank"), "{err}");

        // The valid shapes, including both spellings of one directory, must pass.
        build(Some("one line"), &[("policy", "decisions"), ("api/v1", "endpoints")])
            .validate()
            .unwrap();
    }

    /// Upgrade 3 is display-only: adding, editing or removing these fields must
    /// not move anything the index is keyed on. `profile_hash` takes exactly
    /// `(provider, model, dims, quant)` — none of which a description touches —
    /// so the guard here is that the config fields feeding it are unchanged.
    #[test]
    fn descriptions_never_change_a_hash_or_index_key() {
        let toml = r#"
[provider]
kind = "openai-compatible"
base_url = "https://example.invalid/v1"
model = "Qwen/Qwen3-Embedding-4B"
native_dims = 1024

[[collections]]
name = "wiki"
path = "/vault/wiki"
quantization = "int8"
"#;
        let before: Config = toml::from_str(toml).unwrap();
        let hash_before = crate::schema::profile_hash(
            &before.provider.kind,
            &before.provider.model,
            before.dims_for(&before.collections[0]),
            &before.collections[0].quantization,
        );

        let mut after: Config = toml::from_str(toml).unwrap();
        after.collections[0].description = Some("Now with a description".into());
        after.collections[0].dir_descriptions.insert("policy".into(), "decisions".into());
        after.validate().unwrap();
        let hash_after = crate::schema::profile_hash(
            &after.provider.kind,
            &after.provider.model,
            after.dims_for(&after.collections[0]),
            &after.collections[0].quantization,
        );

        assert_eq!(hash_before, hash_after, "a description must not move the profile hash");
        let (a, b) = (&before.collections[0], &after.collections[0]);
        assert_eq!(a.name, b.name);
        assert_eq!(a.path, b.path);
        assert_eq!(a.quantization, b.quantization);
        assert_eq!(a.mrl_dimensions, b.mrl_dimensions);
        assert_eq!(a.chunking, b.chunking);
        assert_eq!(a.exclude_prefixes, b.exclude_prefixes);
        assert_eq!(a.include_prefixes, b.include_prefixes);
        // And a collection without the fields is still valid, exactly as before.
        before.validate().unwrap();
        assert_eq!(before.collections[0].description, None);
        assert!(before.collections[0].dir_descriptions.is_empty());
        let plain: Config = toml::from_str("[[collections]]\nname = \"a\"\npath = \"/a\"\n")
            .unwrap();
        assert_eq!(plain.collections[0].description, None);
        assert!(plain.collections[0].dir_descriptions.is_empty());
        plain.validate().unwrap();
    }

    #[test]
    fn expand_home_handles_bare_tilde_and_ignores_blank_home() {
        assert_eq!(expand_home_with("~", Some("/home/alice")), "/home/alice");
        assert_eq!(expand_home_with("~/notes", Some("/home/alice")), "/home/alice/notes");
        assert_eq!(expand_home_with("~/notes", Some("/home/alice/")), "/home/alice/notes");
        assert_eq!(expand_home_with("~/notes", Some("/")), "/notes");
        assert_eq!(expand_home_with("~/", Some("/home/alice")), "/home/alice/");
        // Blank or unset HOME must not corrupt `~/notes` into `/notes` or `~` into `""`.
        for blank in [None, Some(""), Some("   ")] {
            assert_eq!(expand_home_with("~", blank), "~");
            assert_eq!(expand_home_with("~/notes", blank), "~/notes");
        }
        // Non-self tilde prefixes and plain paths stay untouched.
        assert_eq!(expand_home_with("~bob/notes", Some("/home/alice")), "~bob/notes");
        assert_eq!(expand_home_with("/abs/notes", Some("/home/alice")), "/abs/notes");
        assert_eq!(expand_home_with("rel/notes", Some("")), "rel/notes");
    }

    #[cfg(windows)]
    #[test]
    fn expand_home_accepts_a_windows_separator() {
        assert_eq!(expand_home_with(r"~\notes", Some(r"C:\Users\Alice\")), r"C:\Users\Alice\notes");
        assert_eq!(expand_home_with(r"~\notes", Some(r"C:\")), r"C:\notes");
        assert_eq!(expand_home_with(r"~\notes", None), r"~\notes");
    }

    #[cfg(windows)]
    #[test]
    fn windows_defaults_use_roaming_config_and_local_index() {
        const PROBE: &str = "KEEN_TEST_WINDOWS_DEFAULTS";
        if std::env::var_os(PROBE).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config::tests::windows_defaults_use_roaming_config_and_local_index"])
                .env(PROBE, "1")
                .env("HOME", r"C:\FakeHome")
                .env("KEEN_CONFIG", " ")
                .env_remove("KEEN_INDEX_DIR")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let roaming = dirs::config_dir().unwrap();
        let local = dirs::data_local_dir().unwrap();
        assert_eq!(default_config_path(), roaming.join(r"keen\config.toml"));
        assert_eq!(default_index_dir(), local.join("keen"));
    }
}
