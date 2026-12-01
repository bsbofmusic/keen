//! Configuration: two layers of switches.
//!
//! **Model-dependent switches default OFF** (`mrl_dimensions`, `query_instruction`,
//! `quantization`, `reranker`, `recency_half_life_days`) because their correct
//! values depend on which model and which corpus you point at.
//!
//! **Zero-model mechanics default ON** (per-collection SQLite, content-addressed
//! dedup, metadata prefilter, breadcrumbs, BM25F, convex combination, MMR) because
//! they are pure engineering and always help.

use crate::chunk::Strategy;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub provider: Provider,
    #[serde(default)]
    pub reranker: Reranker,
    #[serde(default)]
    pub search: SearchDefaults,
    #[serde(default)]
    pub collections: Vec<Collection>,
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
    #[serde(default = "d_true")]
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
    #[serde(default)]
    pub enabled: bool,
    /// `{q}` is replaced with the raw query. Applied to queries only — never to
    /// documents, per the Qwen3-Embedding model card.
    #[serde(default)]
    pub template: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reranker {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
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

impl Default for Reranker {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            model: String::new(),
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
    #[serde(default)]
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
    #[serde(default = "d_limit")]
    pub limit: usize,
    #[serde(default)]
    pub min_score: f32,
    #[serde(default = "d_context")]
    pub context_chunks: usize,
    /// MMR lambda: 1.0 = pure relevance, 0.0 = pure diversity.
    #[serde(default = "d_mmr")]
    pub mmr_lambda: f32,
    /// Max surviving chunks per file. 0 disables the quota.
    #[serde(default = "d_max_per_path")]
    pub max_per_path: usize,
    /// Collapse a chunk whose line range touches an already-kept chunk from
    /// the same file.
    #[serde(default = "d_true")]
    pub dedup_adjacent: bool,
    /// Split `snake_case` / `camelCase` / `kebab-case` identifiers into parts,
    /// keeping the whole identifier too.
    #[serde(default = "d_true")]
    pub identifier_split: bool,
    /// Weight neighbouring query terms higher using FTS5 proximity.
    #[serde(default = "d_true")]
    pub proximity_boost: bool,
    /// Cut the tail off at a sharp score cliff instead of padding to `limit`.
    #[serde(default = "d_true")]
    pub autocut_enabled: bool,
    /// Relative drop that counts as a cliff (0.25 = next is 25% below this).
    #[serde(default = "d_autocut_ratio")]
    pub autocut_ratio: f32,
    /// Never autocut below this many results.
    #[serde(default = "d_autocut_min")]
    pub autocut_min_keep: usize,
    /// Persist query embeddings in a small LRU database, outside the collection
    /// indexes.
    #[serde(default = "d_true")]
    pub query_cache_enabled: bool,
    #[serde(default = "d_query_cache_entries")]
    pub query_cache_max_entries: usize,
}

fn d_autocut_ratio() -> f32 { 0.25 }
fn d_autocut_min() -> usize { 1 }
fn d_query_cache_entries() -> usize { 512 }

impl Default for SearchDefaults {
    fn default() -> Self {
        Self {
            limit: 10,
            min_score: 0.0,
            context_chunks: 1,
            mmr_lambda: d_mmr(),
            max_per_path: d_max_per_path(),
            dedup_adjacent: true,
            identifier_split: true,
            proximity_boost: true,
            autocut_enabled: true,
            autocut_ratio: d_autocut_ratio(),
            autocut_min_keep: d_autocut_min(),
            query_cache_enabled: true,
            query_cache_max_entries: d_query_cache_entries(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collection {
    pub name: String,
    /// Absolute or `~`-relative vault subpath.
    pub path: String,
    #[serde(default)]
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
    #[serde(default = "d_true")]
    pub latest_release_only: bool,
    /// Honour `.gitignore`, `.ignore` and `.keenignore` files found inside the
    /// collection root (never in a parent directory, never the global ones).
    #[serde(default = "d_true")]
    pub respect_ignore: bool,
    /// Gitignore-style globs, relative to the collection root, whose matches
    /// are never indexed. They apply even when `respect_ignore = false`.
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    #[serde(default = "d_embed_true")]
    pub embed: bool,
    /// `window` (default) or `markdown`. Chunk text is the key of every stored
    /// embedding: changing this on an indexed collection re-embeds the chunks
    /// whose text changes, which the writer's spend guard (`max_pending`)
    /// reports before it pays for them.
    #[serde(default)]
    pub chunking: Strategy,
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
        }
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
fn d_embed_true() -> bool { true }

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
        let mut seen = std::collections::HashSet::new();
        for c in &self.collections {
            if c.name.is_empty() || c.name.contains(['/', '\\']) || c.name == "all" {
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
        }
        Ok(())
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

    pub fn vectors_enabled(&self) -> bool {
        self.provider.kind != "none" && !self.provider.model.is_empty()
    }
}

pub fn expand_home(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    s.to_string()
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("KEEN_CONFIG") {
        return PathBuf::from(p);
    }
    // Never hardcode a user directory: an unset HOME falls back to a neutral
    // relative root, and KEEN_CONFIG / `--config` still win over it.
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/keen/config.toml")
}

pub fn default_index_dir() -> PathBuf {
    if let Ok(p) = std::env::var("KEEN_INDEX_DIR") {
        return PathBuf::from(p);
    }
    // Same rule as `default_config_path`: no personal path baked into the binary.
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/state/keen")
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
}
