use keen_core::config::Config;
use keen_core::model::SearchResponse;
use keen_core::provider::Embedder;
use keen_core::qcache::{self, QueryCache};
use keen_core::query::Operators;
use keen_core::schema;
use keen_core::search::{Engine, SearchRequest};
use keen_core::vector;
use rusqlite::params;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const QUERY: &str = "semantic lookup";
const OPS_QUERY: &str = r#"semantic lookup "exact phrase" -draft -"amber veil""#;

struct Fixture {
    root: PathBuf,
    cfg: Config,
}

impl Fixture {
    fn new(name: &str, quant: &str) -> Self {
        Self::with_corpus(name, quant, 406, 8)
    }

    fn with_corpus(name: &str, quant: &str, count: i64, dims: usize) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "keen-{name}-{quant}-{nonce}-{}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "http://127.0.0.1:1/v1"
model = "fixture"
native_dims = {dims}
query_timeout_secs = 1

[search]
full_blood = false
autocut_enabled = false
mmr = false
backlink_boost = false
off_topic_signal = false
proximity_boost = false
auto_sync = false
parallel = false

[[collections]]
name = "wiki"
path = "."
include_by_default = true
quantization = "{quant}"
"#
        ))
        .unwrap();
        let fixture = Self { root, cfg };
        let engine = Engine::new(&fixture.cfg, fixture.root.clone());
        let mut conn = schema::open_rw(&engine.db_path("wiki"), dims, quant).unwrap();
        let embedder = Embedder::from_config(&fixture.cfg).unwrap().unwrap();
        schema::upsert_meta(
            &conn,
            "profile_hash",
            &schema::profile_hash(embedder.provider_id(), embedder.model_id(), dims, quant),
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        let mut query_vector = vec![0.; dims];
        query_vector[0] = 1.;
        let mut rng_state = 42_u32;
        for i in 0..count {
            let stable = i == count - 1;
            let path = if stable {
                "approved/reference.md".into()
            } else {
                format!("working/{i:03}.md")
            };
            let cid = format!("chunk-{i}");
            let status = if stable {
                "stable"
            } else if dims > 8 && i % 10 == 9 {
                "archived"
            } else {
                "draft"
            };
            let extra = if stable {
                json!([["scope", "allowed"]])
            } else if i == 91 {
                json!([])
            } else {
                json!([["scope", "blocked"], ["scope", "allowed"]])
            };
            let (text, tags) = match i {
                0..=29 => ("An exact phrase with amber veil.", json!([])),
                30..=59 => (
                    "An exact phrase matching a frontmatter tag.",
                    json!(["draft"]),
                ),
                60..=89 => ("An exact near phrase.", json!([])),
                _ if stable || i == 90 => {
                    ("An exact phrase with drafting and amber cloth.", json!([]))
                }
                _ => ("Unrelated document.", json!([])),
            };
            let meta = json!({"status": status, "extra": extra, "tags": tags}).to_string();
            tx.execute(
                "INSERT INTO docs(path, title, doc_hash, mtime, size, indexed_at)
                 VALUES(?1, ?2, '', 0, 0, '')",
                params![path, if stable { "Reference" } else { "Working note" }],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, meta_json, text, text_hash)
                 VALUES(?1, ?2, 0, 1, 1, ?3, ?4, '')",
                params![cid, path, meta, text],
            )
            .unwrap();
            // Vector rowids deliberately differ from chunk ids. FTS stays empty
            // so each result proves this test reached the vector arm.
            let rowid = 2 * count - i;
            tx.execute(
                "INSERT INTO vectors(rowid, chunk_id, vhash) VALUES(?1, ?2, '')",
                params![rowid, cid],
            )
            .unwrap();
            let mut embedding = query_vector.clone();
            (embedding[0], embedding[1]) = if stable {
                (0.5, 0.866)
            } else {
                match i {
                    0..=89 => (1., 0.),
                    90 => (0.8, 0.6),
                    _ => (0.7, 0.714),
                }
            };
            // Exercise dense, varying distances in the manual benchmark while
            // preserving the hand-calculated ordering of the 8-D regressions.
            if dims > 8 {
                for value in &mut embedding[2..] {
                    rng_state ^= rng_state << 13;
                    rng_state ^= rng_state >> 17;
                    rng_state ^= rng_state << 5;
                    *value = (rng_state as f32 / u32::MAX as f32 - 0.5) * 0.12;
                }
            }
            vector::put(
                &tx,
                rowid,
                &vector::f32_blob(&embedding),
                embedding.len(),
                quant,
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let cache = QueryCache::open(&fixture.root.join("query_cache.db"), 16).unwrap();
        for query in [QUERY, OPS_QUERY] {
            let key = qcache::key(
                embedder.provider_id(),
                &embedder.endpoint(),
                embedder.model_id(),
                embedder.native_dims(),
                embedder.instruction_template(),
                &Operators::parse(query).unwrap().snippet_query(),
            );
            cache.put(&key, dims, &query_vector).unwrap();
        }
        fixture
    }

    fn search(&self, query: &str, filter: Option<&str>) -> SearchResponse {
        let response = Engine::new(&self.cfg, self.root.clone())
            .search(&SearchRequest {
                query,
                collections: Vec::new(),
                limit: 100,
                min_score: 0.0,
                filter: filter.map(str::to_owned),
                context_chunks: 0,
                rerank: Some(false),
                explain: true,
                lex_hints: Vec::new(),
                mode: Default::default(),
                full_blood: None,
            })
            .unwrap();
        assert!(
            response.routing.as_ref().unwrap().cache_hit,
            "{:?}",
            response.notes
        );
        assert!(
            response
                .notes
                .iter()
                .all(|n| !n.starts_with("vector_unavailable")),
            "{:?}",
            response.notes
        );
        response
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn narrow_filter_recalls_a_vector_behind_405_closer_drafts() {
    for quant in ["int8", "f32"] {
        let fixture = Fixture::new("narrow", quant);
        let response = fixture.search(
            QUERY,
            Some("status == 'stable' && title == 'Reference' && path startswith 'approved/'"),
        );
        assert_eq!(response.hits.len(), 1, "{quant}: {:?}", response.notes);
        assert_eq!(response.hits[0].path, "approved/reference.md");
        assert_eq!(
            response.hits[0]
                .score_breakdown
                .as_ref()
                .unwrap()
                .vector_rank,
            Some(1)
        );
    }
}

#[test]
fn wide_filter_preserves_the_arm_limit_and_zero_matches_are_valid() {
    for quant in ["int8", "f32"] {
        let fixture = Fixture::new("wide-zero", quant);
        let wide = fixture.search(QUERY, Some("has:status"));
        assert_eq!(wide.hits.len(), 80, "{quant}: {:?}", wide.notes);
        assert_eq!(wide.routing.unwrap().candidates, 80);
        assert!(wide.hits.iter().all(|hit| hit.path.starts_with("working/")));
        assert!(fixture
            .search(QUERY, Some("status == 'missing'"))
            .hits
            .is_empty());
    }
}

#[test]
fn extra_field_inequality_excludes_a_row_with_both_values_or_no_value() {
    for quant in ["int8", "f32"] {
        let fixture = Fixture::new("multi-value", quant);
        let response = fixture.search(QUERY, Some("scope != 'blocked'"));
        assert_eq!(response.hits.len(), 1, "{quant}: {:?}", response.notes);
        assert_eq!(response.hits[0].path, "approved/reference.md");
    }
}

#[test]
fn query_operators_reject_90_closer_filtered_vectors_by_original_fields() {
    for quant in ["int8", "f32"] {
        let fixture = Fixture::new("operators", quant);
        let response = fixture.search(OPS_QUERY, Some("status == 'draft'"));
        assert_eq!(response.hits.len(), 1, "{quant}: {:?}", response.notes);
        assert_eq!(response.hits[0].path, "working/090.md");
        assert_eq!(
            response.hits[0]
                .score_breakdown
                .as_ref()
                .unwrap()
                .vector_rank,
            Some(1)
        );
    }
}

// Run on base and candidate with the same release build settings and idle CPU:
// cargo test --release -p keen-core --test vector_filter -- --ignored --nocapture
#[test]
#[ignore = "manual latency measurement"]
fn measure_filtered_vector_search_p95() {
    let fixture = Fixture::with_corpus("p95", "int8", 12_000, 768);
    let filters = [
        ("unfiltered", None),
        ("narrow 1/12000", Some("status == 'stable'")),
        ("broad 90%", Some("status == 'draft'")),
        ("broad 100%", Some("has:status")),
    ];
    let mut samples: [_; 4] = std::array::from_fn(|_| Vec::new());
    let mut counts = [0; 4];
    for i in 0..120 {
        for j in 0..filters.len() {
            let j = (i + j) % filters.len();
            let start = Instant::now();
            counts[j] = fixture.search(QUERY, filters[j].1).hits.len();
            if i >= 20 {
                samples[j].push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
    for ((label, _), (samples, count)) in filters.into_iter().zip(samples.iter_mut().zip(counts)) {
        samples.sort_by(f64::total_cmp);
        println!("{label}: p95={:.3} ms, hits={count}", samples[94]);
    }
}
