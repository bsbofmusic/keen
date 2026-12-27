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
#[serde(default)]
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
    /// Internal chunk ordinal. Several windows can occupy one long source line.
    #[serde(skip)]
    pub seq: usize,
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
    /// Fraction of the score supplied by reranking, before bonuses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank_weight: Option<f32>,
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
#[derive(Debug, Clone, Default, Serialize)]
pub struct CollectionStats {
    pub name: String,
    pub docs: i64,
    pub chunks: i64,
    pub vectors: i64,
    pub vector_backend: &'static str,
    pub profile_hash: String,
    pub profile_mismatch: bool,
    pub failed_documents: usize,
    pub built_at: String,
    pub stale: bool,
    /// A read failure or invalid embedding configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result envelope returned by the library and serialized by the CLI.
///
/// Serialization is hand-written rather than derived: `view = files` answers
/// with a file list instead of chunk hits, and the derived form would emit an
/// empty `"hits": []` (or an empty `"files": []` plus a `"view"` key on the
/// default path) that every caller would have to learn to ignore. The default
/// (`Hits`) arm is byte-identical to the historical output — no `view`, no
/// `files`, no `contexts` key when there is nothing to say.
#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub ok: bool,
    pub query: String,
    pub collections: Vec<String>,
    pub hits: Vec<Hit>,
    /// `Some("files")` when the request asked for the file projection. Absent
    /// from the JSON on the default (`hits`) path.
    pub view: Option<String>,
    /// The deduplicated file entries for `view = files`.
    pub files: Option<Vec<FileHit>>,
    /// Display-only one-line scope notes for the collections/directories that
    /// actually matched.
    pub contexts: Vec<ContextNote>,
    pub notes: Vec<String>,
    pub took_ms: u128,
    /// Absolute confidence band for the whole result set.
    ///
    /// Reported even when `routing` is absent: a caller who asked for no
    /// diagnostics still has to know whether the vault answered the question or
    /// merely returned its nearest neighbours. `low` on an empty `hits` array is
    /// an answer — "the corpus does not cover this" — not a failure.
    pub off_topic: Option<String>,
    pub routing: Option<Routing>,
}

impl Serialize for SearchResponse {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let files_view = self.view.as_deref() == Some(SearchView::Files.as_str());
        let mut extra = 0;
        if !self.contexts.is_empty() {
            extra += 1;
        }
        if self.off_topic.is_some() {
            extra += 1;
        }
        if self.routing.is_some() {
            extra += 1;
        }
        // Always emitted: ok, query, collections, notes, took_ms — plus either
        // `hits` (default view) or `view` + `files` (files view).
        let base = if files_view { 7 } else { 6 };
        let len = base + extra;
        let mut st = s.serialize_struct("SearchResponse", len)?;
        st.serialize_field("ok", &self.ok)?;
        st.serialize_field("query", &self.query)?;
        st.serialize_field("collections", &self.collections)?;
        if files_view {
            st.serialize_field("view", SearchView::Files.as_str())?;
            let empty: &[FileHit] = &[];
            match &self.files {
                Some(f) => st.serialize_field("files", f)?,
                None => st.serialize_field("files", &empty)?,
            }
        } else {
            st.serialize_field("hits", &self.hits)?;
        }
        if !self.contexts.is_empty() {
            st.serialize_field("contexts", &self.contexts)?;
        }
        st.serialize_field("notes", &self.notes)?;
        st.serialize_field("took_ms", &self.took_ms)?;
        if let Some(band) = &self.off_topic {
            st.serialize_field("off_topic", band)?;
        }
        if let Some(routing) = &self.routing {
            st.serialize_field("routing", routing)?;
        }
        st.end()
    }
}

/// Result projection for a search request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchView {
    /// Default chunk hits with snippets and optional neighbour windows.
    #[default]
    Hits,
    /// Lightweight per-file listing deduplicated by `(collection, path)`,
    /// keeping the top-scoring hit's chunk id, line range, and score without
    /// snippet or neighbour hydration.
    Files,
}

impl SearchView {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hits" => Ok(SearchView::Hits),
            "files" => Ok(SearchView::Files),
            other => anyhow::bail!("unknown view `{other}`: expected `hits` or `files`"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SearchView::Hits => "hits",
            SearchView::Files => "files",
        }
    }
}

/// One deduplicated file entry returned when `view = files`.
#[derive(Debug, Clone, Serialize)]
pub struct FileHit {
    pub chunk_id: String,
    pub collection: String,
    pub path: String,
    pub line_start: usize,
    pub line_end: usize,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_breakdown: Option<ScoreBreakdown>,
}

/// Display-only one-line scope description emitted once per matched
/// collection or directory prefix in a search response.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ContextNote {
    pub collection: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    pub description: String,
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

#[cfg(test)]
mod view_tests {
    use super::*;

    fn empty_response() -> SearchResponse {
        SearchResponse {
            ok: true,
            query: "q".into(),
            collections: vec!["vault".into()],
            hits: Vec::new(),
            view: None,
            files: None,
            contexts: Vec::new(),
            notes: Vec::new(),
            took_ms: 3,
            off_topic: None,
            routing: None,
        }
    }

    fn one_hit() -> Hit {
        Hit {
            chunk_id: "ck_1".into(),
            seq: 0,
            collection: "vault".into(),
            path: "policy/a.md".into(),
            title: None,
            heading: None,
            line_start: 1,
            line_end: 4,
            score: 0.5,
            snippet: "text".into(),
            score_breakdown: None,
            neighbors: Vec::new(),
        }
    }

    #[test]
    fn parse_accepts_the_two_documented_spellings() {
        assert_eq!(SearchView::parse("hits").unwrap(), SearchView::Hits);
        assert_eq!(SearchView::parse("FILES").unwrap(), SearchView::Files);
        assert_eq!(SearchView::parse("  Files  ").unwrap(), SearchView::Files);
        for bad in ["", "file", "chunk", "snippets", "hits2"] {
            let err = SearchView::parse(bad).unwrap_err().to_string();
            assert!(err.contains("expected `hits` or `files`"), "{bad}: {err}");
        }
        assert_eq!(SearchView::default(), SearchView::Hits);
        assert_eq!(SearchView::Hits.as_str(), "hits");
        assert_eq!(SearchView::Files.as_str(), "files");
    }

    /// The default path must stay byte-identical to the pre-upgrade JSON:
    /// no `view`, no `files`, no `contexts`, and `hits` present.
    #[test]
    fn the_default_response_keeps_the_historical_shape() {
        let mut r = empty_response();
        r.hits.push(one_hit());
        let v = serde_json::to_value(&r).unwrap();
        assert!(v.get("hits").is_some(), "{v}");
        assert!(v.get("view").is_none(), "{v}");
        assert!(v.get("files").is_none(), "{v}");
        assert!(v.get("contexts").is_none(), "empty contexts must not be emitted: {v}");
        assert!(v.get("off_topic").is_none(), "{v}");
        assert!(v.get("routing").is_none(), "{v}");
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["took_ms"], serde_json::json!(3));

        let exact = serde_json::json!({
            "ok": true,
            "query": "q",
            "collections": ["vault"],
            "hits": [{
                "chunk_id": "ck_1",
                "collection": "vault",
                "path": "policy/a.md",
                "title": null,
                "heading": null,
                "line_start": 1,
                "line_end": 4,
                "score": 0.5,
                "snippet": "text"
            }],
            "notes": [],
            "took_ms": 3
        });
        assert_eq!(v, exact, "default view must not drift from the old JSON");
    }

    #[test]
    fn the_files_view_drops_hits_and_reports_view_and_files() {
        let mut r = empty_response();
        r.view = Some(SearchView::Files.as_str().to_string());
        r.files = Some(vec![FileHit {
            chunk_id: "ck_1".into(),
            collection: "vault".into(),
            path: "policy/a.md".into(),
            line_start: 2,
            line_end: 9,
            score: 0.75,
            score_breakdown: None,
        }]);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["view"], serde_json::json!("files"));
        assert_eq!(v["files"][0]["path"], serde_json::json!("policy/a.md"));
        assert_eq!(v["files"][0]["line_start"], serde_json::json!(2));
        assert!(v["files"][0].get("score_breakdown").is_none(), "{v}");
        assert!(v.get("hits").is_none(), "`view=files` must not emit hits: {v}");
        // A `Some(files)` that is `None` still serializes an (empty) array.
        let mut none_files = empty_response();
        none_files.view = Some("files".into());
        let v = serde_json::to_value(&none_files).unwrap();
        assert_eq!(v["files"], serde_json::json!([]));
        assert!(v.get("hits").is_none(), "{v}");
    }

    #[test]
    fn contexts_are_emitted_only_when_present() {
        let mut r = empty_response();
        r.contexts = vec![
            ContextNote {
                collection: "vault".into(),
                prefix: None,
                description: "Personal knowledge base".into(),
            },
            ContextNote {
                collection: "vault".into(),
                prefix: Some("policy".into()),
                description: "Current active decisions".into(),
            },
        ];
        let v = serde_json::to_value(&r).unwrap();
        let ctx = &v["contexts"];
        assert_eq!(ctx[0]["description"], serde_json::json!("Personal knowledge base"));
        assert!(ctx[0].get("prefix").is_none(), "collection-level note has no prefix: {v}");
        assert_eq!(ctx[1]["prefix"], serde_json::json!("policy"));
        assert_eq!(ctx[1]["description"], serde_json::json!("Current active decisions"));

        // On the files view the same key rides along.
        r.view = Some("files".into());
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["contexts"][1]["prefix"], serde_json::json!("policy"));
        assert_eq!(v["view"], serde_json::json!("files"));
        assert!(v.get("hits").is_none(), "{v}");
    }

    #[test]
    fn optional_trailers_serialize_only_when_set() {
        let mut r = empty_response();
        r.off_topic = Some("low".into());
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["off_topic"], serde_json::json!("low"));
        assert!(v.get("routing").is_none(), "{v}");
        r.routing = Some(Routing { mode: "lexical".into(), ..Routing::default() });
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["routing"]["mode"], serde_json::json!("lexical"));
    }
}
