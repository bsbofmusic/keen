//! Core data types shared by every module. No I/O, no SQLite.

use serde::{Deserialize, Serialize};

/// A parsed markdown document (frontmatter + body + title).
#[derive(Debug, Clone)]
pub struct Doc {
    pub path: String,
    pub title: Option<String>,
    pub body: String,
    /// 1-based line in the original file where `body` starts.
    ///
    /// Chunk line numbers are relative to `body`; this is the offset that turns
    /// them into file lines a human (or `keen get --from-line`) can use.
    pub body_first_line: usize,
    pub frontmatter: Frontmatter,
    /// Why the frontmatter was dropped (invalid YAML, or not a mapping). The
    /// document is still indexed, with empty frontmatter and an unchanged body.
    pub frontmatter_warning: Option<String>,
    pub mtime: i64,
    pub size: i64,
    pub doc_hash: String,
}

/// The subset of YAML frontmatter keen cares about.
///
/// Deliberately flat and forgiving: the vault contains hand-written as well as
/// generated notes, and a strict YAML parser would silently drop whole
/// documents on a single malformed line. Every field is optional.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Frontmatter {
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub confidence: Option<String>,
    pub source_type: Option<String>,
    pub date: Option<String>,
    pub updated: Option<String>,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    /// Everything else, kept verbatim for filtering by arbitrary key.
    pub extra: Vec<(String, String)>,
}

impl Frontmatter {
    pub fn get(&self, key: &str) -> Option<&str> {
        match key {
            "status" => self.status.as_deref(),
            "confidence" => self.confidence.as_deref(),
            "source_type" => self.source_type.as_deref(),
            "date" => self.date.as_deref(),
            "updated" => self.updated.as_deref(),
            "valid_from" => self.valid_from.as_deref(),
            "valid_until" => self.valid_until.as_deref(),
            other => self
                .extra
                .iter()
                .find(|(k, _)| k == other)
                .map(|(_, v)| v.as_str()),
        }
    }
}

/// A chunk ready for indexing.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub chunk_id: String,
    pub seq: usize,
    pub line_start: usize,
    pub line_end: usize,
    pub heading: Option<String>,
    pub text: String,
    pub text_hash: String,
}

/// One search hit.
#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub chunk_id: String,
    /// The collection this hit was read from. A path is only unique inside one
    /// collection (`index.md` exists in many), so anything that groups hits by
    /// file, or fetches one back with `keen_get`, needs both.
    pub collection: String,
    pub path: String,
    pub title: Option<String>,
    pub heading: Option<String>,
    pub line_start: usize,
    pub line_end: usize,
    pub score: f32,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_breakdown: Option<ScoreBreakdown>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub neighbors: Vec<Neighbor>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Neighbor {
    pub seq: usize,
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
}

/// Per-stage score contributions. Never hidden: every point added to `score`
/// must be attributable to a field here.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ScoreBreakdown {
    pub bm25_raw: f32,
    pub bm25_norm: f32,
    pub vec_sim: f32,
    pub rrf: f32,
    pub alpha: f32,
    /// Bounded graph bonus: how many other notes link here, log-damped to
    /// [`crate::backlink::MAX_BOOST`]. Zero when the mechanism is off.
    ///
    /// (`path_boost`, `title_boost`, `tag_boost` and `metadata_boost` used to sit
    /// here. They were never written by any code path, so every `--explain` output
    /// printed four zeros — a breakdown that advertises a signal it does not
    /// compute is worse than one that omits it.)
    pub backlink_boost: f32,
    pub recency_boost: f32,
    /// Where `recency_boost` got its date: `frontmatter.date`, `path`,
    /// `frontmatter.updated` or `mtime`. `None` when decay is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recency_date_source: Option<String>,
    /// The literal date text that was resolved (`2022-12`, `2026-11-02`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recency_date: Option<String>,
    pub proximity_boost: f32,
    pub rerank: f32,
    pub rerank_applied: bool,
    pub fused: f32,
    pub final_score: f32,
    /// Rank in the BM25F candidate list of this chunk's collection, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword_rank: Option<usize>,
    /// Rank in the vector candidate list of this chunk's collection, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_rank: Option<usize>,
}

/// One row of the mechanisms report: which switch is on, and at what value.
#[derive(Debug, Clone, Serialize)]
pub struct Mechanism {
    pub name: String,
    /// `"default-on"` (pure mechanics) or `"configured"` (model/corpus dependent).
    pub layer: String,
    pub enabled: bool,
    /// The effective value, human readable. Empty when disabled.
    pub value: String,
    pub note: String,
}

/// Per-collection index statistics.
#[derive(Debug, Clone, Serialize)]
pub struct CollectionStats {
    pub name: String,
    pub docs: i64,
    pub chunks: i64,
    pub vectors: i64,
    pub profile_hash: String,
    pub built_at: String,
    pub stale: bool,
    /// Why the collection could not be read, when it exists but is unusable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result envelope returned by the library and serialized by the CLI.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub ok: bool,
    pub query: String,
    pub collections: Vec<String>,
    pub hits: Vec<Hit>,
    pub notes: Vec<String>,
    pub took_ms: u128,
    /// Absolute confidence band for the whole result set.
    ///
    /// Reported even when `routing` is absent: a caller who asked for no
    /// diagnostics still has to know whether the vault answered the question or
    /// merely returned its nearest neighbours. `low` on an empty `hits` array is
    /// an answer — "the corpus does not cover this" — not a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing: Option<Routing>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Routing {
    pub bm25_ms: u128,
    pub embed_ms: u128,
    pub vector_ms: u128,
    pub rerank_ms: u128,
    pub hydrate_ms: u128,
    pub total_ms: u128,
    pub alpha: f32,
    pub rerank_skipped: bool,
    pub rerank_skip_reason: Option<String>,
    pub candidates: usize,
    /// Whether the query embedding came from the persistent LRU cache.
    pub cache_hit: bool,
    /// Absolute vector-confidence band: `high` / `medium` / `low`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_topic: Option<String>,
    /// `hybrid` or `lexical`: what this run was asked to do.
    pub mode: String,
    /// Whether the master switch was on for this run.
    pub full_blood: bool,
    /// Every switch with its configured value, its effective value and whether
    /// the master switch changed it. Present only with `--explain`, because it
    /// is a page of JSON and a caller who did not ask why does not need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switches: Option<Vec<crate::switches::SwitchState>>,
}

/// Query intent drives the convex-combination weight `alpha`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Exact identifiers, quoted phrases, paths, all-caps codes.
    Exact,
    /// Very short queries where semantics are weak.
    Short,
    /// Default natural language.
    General,
    /// Long descriptive questions.
    Descriptive,
}

impl Intent {
    /// The single definition of the intent's vector weight, in `[0, 1]`.
    ///
    /// `0.0` (exact lookups) means pure BM25. Callers apply it only when the
    /// vector arm actually contributed; whether vectors *exist* is a property of
    /// the request, not of the intent, so this never reports availability.
    pub fn weight(self) -> f32 {
        match self {
            Intent::Exact => 0.0,
            Intent::Short => 0.35,
            Intent::General => 0.55,
            Intent::Descriptive => 0.70,
        }
    }

    /// [`Intent::weight`] in the historical `Option` shape.
    ///
    /// Kept so the public API does not change; the `None` arm is unreachable —
    /// the weight is a constant of the intent — and callers that translate it to
    /// `alpha = 0.0` are doing twice the work.
    pub fn alpha(self) -> Option<f32> {
        Some(self.weight())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Intent::Exact => "exact",
            Intent::Short => "short",
            Intent::General => "general",
            Intent::Descriptive => "descriptive",
        }
    }
}

#[cfg(test)]
mod intent_tests {
    use super::*;

    #[test]
    fn weights_are_the_documented_curve() {
        assert_eq!(Intent::Exact.weight(), 0.0);
        assert_eq!(Intent::Short.weight(), 0.35);
        assert_eq!(Intent::General.weight(), 0.55);
        assert_eq!(Intent::Descriptive.weight(), 0.70);
    }

    #[test]
    fn alpha_stays_compatible_with_weight() {
        for i in [Intent::Exact, Intent::Short, Intent::General, Intent::Descriptive] {
            assert_eq!(i.alpha(), Some(i.weight()), "{i:?}");
        }
    }
}
