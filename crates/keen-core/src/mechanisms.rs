//! The mechanisms report.
//!
//! Every behavioural switch in the engine is listed here with its *effective*
//! value for the current config, so `keen status` can answer "what is actually
//! running?" without an operator reading the source. A switch that is off says
//! so explicitly; a switch that is on reports the value it is using.
//!
//! This exists because the interesting failures are silent: a vector arm with
//! no provider, a recency half-life applied to a book library, or an MMR lambda
//! of 1.0 that quietly disables diversity all look like "search works".

use crate::config::{Collection, Config};
use crate::model::Mechanism;
use crate::switches::{Mode, Switches};

/// Build the global (non-collection) half of the report.
///
/// Every switchable mechanism is reported at its *effective* value from
/// [`crate::switches::Switches`], so `keen status` never disagrees with what
/// `Engine::search` actually executes.
pub fn global(cfg: &Config) -> Vec<Mechanism> {
    global_with_switches(cfg, &Switches::resolve(cfg, None, Mode::Hybrid))
}

pub fn global_with_switches(cfg: &Config, sw: &Switches) -> Vec<Mechanism> {
    let mut out = Vec::new();

    out.push(Mechanism {
        name: "full_blood".into(),
        layer: "default-on".into(),
        enabled: sw.full_blood,
        value: if sw.full_blood {
            let overridden = sw.overridden_names();
            if overridden.is_empty() {
                "on".into()
            } else {
                format!("on (overriding: {})", overridden.join(", "))
            }
        } else {
            "off (individual sub-switches govern)".into()
        },
        note: "Respects explicit opt-outs for reranking, query caching, lexical grounding and auto-sync.".into(),
    });

    out.push(Mechanism {
        name: "bm25f".into(),
        layer: "default-on".into(),
        enabled: true,
        value: crate::lexical::WEIGHTS.into(),
        note: "FTS5 weighted bm25 over path/title/heading/body/tags".into(),
    });

    out.push(Mechanism {
        name: "cjk_per_char_tokens".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "phrase + AND -> OR fallback".into(),
        note: "unicode61 cannot segment Han; every character becomes a token and query segments become phrases".into(),
    });

    out.push(Mechanism {
        name: "content_addressed_dedup".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "sha256(provider|model|dims|text_hash)".into(),
        note: "unchanged paragraphs are never re-embedded; within one collection, \
               identical body text reuses the stored vector across documents. Each \
               collection owns its own SQLite database, so nothing is shared between \
               collections".into(),
    });

    out.push(Mechanism {
        name: "metadata_prefilter".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "SQL pushdown, shared by BM25 and vector arms".into(),
        note: "a filter that narrowed only one arm would change the meaning of the fusion".into(),
    });

    out.push(Mechanism {
        name: "breadcrumb_header".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "[path]/[heading]/[date]/[src]".into(),
        note: "zero-LLM contextual chunking; the header is prepended to the FTS5 body \
               column only, so BM25 can match on path/heading/metadata. It is not part \
               of the chunk text and never enters the embedding input".into(),
    });

    // The strategy is per collection, so a single global claim would be a lie as
    // soon as one collection differs. The window sizes are global (they are the
    // same `ChunkOptions` default for every collection) but which of the two
    // strategies runs is not. The parenthesised form keeps the per-collection
    // list from running into the global sizes that follow it.
    let chunking_strategy = if cfg.collections.is_empty() {
        "strategy(window, the default)".to_string()
    } else {
        format!(
            "strategy({})",
            collection_values(cfg, |c| c.chunking.as_str().into())
        )
    };
    out.push(Mechanism {
        name: "chunking".into(),
        layer: "default-on".into(),
        enabled: true,
        value: format!(
            "{}, target={} chars, overlap={} chars, min={} chars",
            chunking_strategy,
            crate::chunk::TARGET_CHARS,
            crate::chunk::OVERLAP_CHARS,
            crate::chunk::MIN_CHARS
        ),
        note: "`window` cuts at heading-weighted break points with squared-distance \
               decay, preferring to avoid code fences (a fence longer than the target \
               still has to take a low-scored break inside it); `markdown` splits along \
               document structure instead".into(),
    });

    out.push(Mechanism {
        name: "convex_combination".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "alpha*vector + (1-alpha)*bm25, intent-weighted".into(),
        note: "alpha=0.0 when no vector provider, which is pure BM25".into(),
    });

    out.push(Mechanism {
        name: "rrf".into(),
        layer: "default-on".into(),
        enabled: true,
        value: format!("k={}, top1=+{}/(k+1), top2..3=+{}/(k+1)", crate::fuse::RRF_K, crate::fuse::TOP1_BONUS_UNITS, crate::fuse::TOP2_BONUS_UNITS),
        note: "Merges candidate lists before scoring.".into(),
    });

    out.push(Mechanism {
        name: "mmr".into(),
        layer: "default-on".into(),
        enabled: sw.mmr,
        value: if sw.mmr { format!("lambda={}", cfg.search.mmr_lambda) } else { "off (pure relevance order)".into() },
        note: "re-orders survivors so one file cannot monopolize the window".into(),
    });

    out.push(Mechanism {
        name: "per_document_quota".into(),
        layer: "default-on".into(),
        enabled: sw.per_document_quota,
        value: if sw.per_document_quota { format!("max {} chunks/file", cfg.search.max_per_path) } else { "disabled".into() },
        note: "a 1 MiB transcript yields hundreds of chunks; without a cap it fills every slot".into(),
    });

    out.push(Mechanism {
        name: "adjacent_dedup".into(),
        layer: "default-on".into(),
        enabled: sw.dedup_adjacent,
        value: if sw.dedup_adjacent { "on".into() } else { "off".into() },
        note: "drops a chunk whose line range touches an already-kept chunk from the same file".into(),
    });

    out.push(Mechanism {
        name: "relevance_floor".into(),
        layer: "default-on".into(),
        enabled: cfg.search.min_score > 0.0,
        value: if cfg.search.min_score > 0.0 { format!("min_score={}", cfg.search.min_score) } else { "min_score=0 (off)".into() },
        note: "set in config or per query; returns fewer results rather than bad ones".into(),
    });

    out.push(Mechanism {
        name: "neighbour_readback".into(),
        layer: "default-on".into(),
        enabled: sw.neighbour_readback && cfg.search.context_chunks > 0,
        value: if sw.neighbour_readback { format!("{} neighbour chunk(s)", cfg.search.context_chunks) } else { "off".into() },
        note: "recovers sentences cut at a chunk boundary".into(),
    });

    out.push(Mechanism {
        name: "identifier_split".into(),
        layer: "default-on".into(),
        enabled: sw.identifier_split,
        value: if sw.identifier_split { "snake_case/camelCase/kebab-case -> parts + whole".into() } else { "off (whole identifiers only)".into() },
        note: "searching `bypass` must find `margin_bypass`; the full identifier is kept too".into(),
    });

    out.push(Mechanism {
        name: "cjk_long_query_fallback".into(),
        layer: "default-on".into(),
        enabled: sw.cjk_long_query_fallback,
        value: if sw.cjk_long_query_fallback {
            "tier 3: character bigrams, rarest-first widening, only when tiers 1-2 return zero".into()
        } else {
            "off".into()
        },
        note: "an unspaced Chinese sentence is one phrase; without this it matches nothing. \
               Pair document frequencies come from the FTS index, so the widening stops before \
               BM25-scoring tens of thousands of rows that match one common bigram".into(),
    });

    out.push(Mechanism {
        name: "proximity_boost".into(),
        layer: "default-on".into(),
        enabled: sw.proximity_boost,
        value: if sw.proximity_boost { format!("FTS5 NEAR(.., 10), cap +{}", crate::proximity::MAX_PROXIMITY_BOOST) } else { "off".into() },
        note: "promotes passages where the query terms sit close together; can never drop a result".into(),
    });

    out.push(Mechanism {
        name: "backlink_boost".into(),
        layer: "default-on".into(),
        enabled: sw.backlink_boost,
        value: if sw.backlink_boost {
            format!("wikilinks + sources in-degree, log-damped cap +{}", crate::backlink::MAX_BOOST)
        } else {
            "off".into()
        },
        note: "tiebreaker bonus for structural notes linked by other documents; zero re-embedding cost".into(),
    });

    out.push(Mechanism {
        name: "query_operators".into(),
        layer: "default-on".into(),
        enabled: sw.query_operators,
        value: if sw.query_operators { "\"exact phrase\" and -exclusion on both arms".into() } else { "off (literal queries)".into() },
        note: "uses FTS5 to narrow lexical candidates and checks quoted wording in stored fields on both arms".into(),
    });

    out.push(Mechanism {
        name: "autocut".into(),
        layer: "default-on".into(),
        enabled: sw.autocut,
        value: if sw.autocut {
            format!("cut at the largest drop >= {} (min keep {})", cfg.search.autocut_ratio, cfg.search.autocut_min_keep)
        } else {
            "off (always fill to limit)".into()
        },
        note: "returns 3 good results rather than 10 padded ones".into(),
    });

    out.push(Mechanism {
        name: "off_topic_signal".into(),
        layer: "configured".into(),
        enabled: sw.off_topic_signal,
        value: if sw.off_topic_signal {
            format!("high>={}, low<{}", cfg.provider.off_topic.high, cfg.provider.off_topic.low)
        } else {
            "off".into()
        },
        note: "The confidence band reflects cosine similarity, keyword matches and rerank verification.".into(),
    });

    out.push(Mechanism {
        name: "business_date_recency".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "frontmatter.date -> started_at -> created -> path date -> frontmatter.updated -> mtime".into(),
        note: "a bulk re-clean rewrites old files with a fresh mtime; decaying on mtime would \
               make a 2022 chat tie with a 2026 one. The resolved source is reported per hit".into(),
    });

    out.push(Mechanism {
        name: "off_topic_lexical_grounding".into(),
        layer: "default-on".into(),
        enabled: sw.off_topic_lexical_grounding,
        value: if !sw.off_topic_lexical_grounding {
            "off".into()
        } else if sw.rerank {
            "Without keyword matches, the reranker must verify semantic hits.".into()
        } else {
            "Without keyword matches, results are hidden while reranking is off.".into()
        },
        note: "Set off_topic_lexical_grounding = false to skip verification above the cosine floor.".into(),
    });

    out.push(Mechanism {
        name: "query_embedding_cache".into(),
        layer: "default-on".into(),
        enabled: sw.query_cache,
        value: if sw.query_cache {
            // The capacity the cache actually runs with, not the number typed in
            // the config: below the floor the LRU policy cannot work, so the
            // cache clamps.
            format!(
                "{} entries in <index_dir>/query_cache.db",
                crate::qcache::effective_capacity(cfg.search.query_cache_max_entries)
            )
        } else {
            "off".into()
        },
        note: "keyed on provider|endpoint|model|dims|instruction-state|query, so switching models, servers or the query instruction cannot serve a stale vector".into(),
    });

    out.push(Mechanism {
        name: "synonyms".into(),
        layer: "configured".into(),
        enabled: sw.synonyms,
        value: if sw.synonyms {
            format!("{} synonym group(s)", cfg.synonyms.groups.len())
        } else if cfg.synonyms.groups.is_empty() {
            "off (no groups configured)".into()
        } else {
            "off".into()
        },
        note: "config-driven synonym groups injected into the damped lex-hint channel".into(),
    });

    out.push(Mechanism {
        name: "miss_analysis".into(),
        layer: "default-on".into(),
        enabled: true,
        value: "keen miss --query .. --path ..".into(),
        note: "traces one document through every elimination stage and names the one that dropped it".into(),
    });

    out.push(Mechanism {
        name: "auto_sync".into(),
        layer: "default-on".into(),
        enabled: sw.auto_sync,
        value: if sw.auto_sync {
            format!(
                "cooldown={}s, mode=detached-background, lock=nonblocking",
                cfg.search.auto_sync_cooldown_secs
            )
        } else {
            "off".into()
        },
        note: "O(1) gate that runs after the answer and detaches one `keen index --background` child (setsid, nice +10, null stdio); strictly read-only on the vault and silent on stdout".into(),
    });

    // --- model / corpus dependent layer --------------------------------


    out.push(Mechanism {
        name: "vector_search".into(),
        layer: "configured".into(),
        enabled: cfg.vectors_enabled(),
        value: if cfg.vectors_enabled() {
            format!("{} @ {}", cfg.provider.model, cfg.provider.base_url)
        } else {
            "off (provider.kind=none) -> pure BM25".into()
        },
        note: "without a provider every query still works, just lexically".into(),
    });

    out.push(Mechanism {
        name: "mrl_truncation".into(),
        layer: "configured".into(),
        enabled: cfg.collections.iter().any(|c| c.mrl_dimensions.is_some()),
        value: collection_values(cfg, |c| {
            c.mrl_dimensions.map(|d| d.to_string()).unwrap_or_else(|| "native".into())
        }),
        note: "only meaningful for models trained with Matryoshka; slicing a non-MRL model degrades recall".into(),
    });

    out.push(Mechanism {
        name: "quantization".into(),
        layer: "configured".into(),
        enabled: cfg.collections.iter().any(|c| c.quantization == "int8"),
        value: collection_values(cfg, |c| c.quantization.clone()),
        note: "int8 is ~4x smaller than f32 at a small recall cost; the fusion and rerank dominate the final order".into(),
    });

    let inst = cfg
        .provider
        .query_instruction
        .enabled
        .then(|| cfg.provider.query_instruction.template.clone());
    out.push(Mechanism {
        name: "query_instruction".into(),
        layer: "configured".into(),
        enabled: inst.is_some(),
        value: inst.unwrap_or_else(|| "off (raw query)".into()),
        note: "queries only; documents are never prefixed".into(),
    });

    out.push(Mechanism {
        name: "rerank".into(),
        layer: "configured".into(),
        enabled: sw.rerank,
        value: if sw.rerank {
            format!("{} @ {}{}", cfg.reranker.model, cfg.reranker.base_url, cfg.reranker.endpoint_path)
        } else {
            "off".into()
        },
        note: "Weight varies with initial rank, direct keyword matches and rerank score. Semantic verification uses only the rerank score.".into(),
    });

    out.push(Mechanism {
        name: "margin_bypass".into(),
        layer: "configured".into(),
        enabled: sw.margin_bypass,
        value: if sw.margin_bypass {
            format!("margin={}, floor={}", cfg.reranker.margin_bypass.margin, cfg.reranker.margin_bypass.floor)
        } else {
            "off".into()
        },
        note: "A clear lead with a direct keyword match can skip automatic reranking. Use --rerank on to force a call.".into(),
    });

    out.push(Mechanism {
        name: "recency_decay".into(),
        layer: "configured".into(),
        enabled: cfg.collections.iter().any(|c| c.recency_half_life_days.unwrap_or(0.0) > 0.0),
        value: collection_values(cfg, |c| {
            match c.recency_half_life_days {
                Some(d) if d > 0.0 => format!("half_life={d}d"),
                _ => "off".into(),
            }
        }),
        note: "must stay off for books: a recent edit says nothing about relevance".into(),
    });

    out
}

/// One optional part of the engine and whether it is serving.
///
/// Every optional capability can be removed (switched off in the config, or
/// failing) without touching the rest: BM25F keeps answering and each lost part
/// reports itself here instead of failing a search.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Capability {
    pub name: &'static str,
    /// `on`, `off` (configured away) or `degraded` (configured on, not working).
    pub state: &'static str,
    pub detail: String,
}

pub fn capabilities(cfg: &Config, index_dir: &std::path::Path) -> Vec<Capability> {
    capabilities_with_switches(cfg, index_dir, &Switches::resolve(cfg, None, Mode::Hybrid))
}

pub fn capabilities_with_switches(cfg: &Config, index_dir: &std::path::Path, sw: &Switches) -> Vec<Capability> {
    let mut out = vec![Capability {
        name: "bm25f",
        state: "on",
        detail: "SQLite FTS5, always available".into(),
    }];
    let vectors = sw.vectors && cfg.collections.iter().any(|c| c.embed);
    out.push(if !vectors {
        Capability { name: "vectors", state: "off", detail: "no collection configured to embed".into() }
    } else {
        match crate::provider::Embedder::from_config(cfg) {
            Ok(Some(e)) => Capability {
                name: "vectors",
                state: "on",
                detail: format!("{} @ {}", e.model_id(), e.endpoint()),
            },
            Ok(None) => Capability { name: "vectors", state: "off", detail: "no embedder configured".into() },
            Err(err) => Capability {
                name: "vectors",
                state: "degraded",
                detail: format!("searches fall back to BM25F: {err:#}"),
            },
        }
    });
    out.push(if !sw.rerank {
        Capability { name: "reranker", state: "off", detail: "reranker off or unconfigured".into() }
    } else {
        match crate::provider::RerankerClient::from_config_forced(cfg, true) {
            Ok(Some(_)) => Capability {
                name: "reranker",
                state: "on",
                detail: format!("{} @ {}", cfg.reranker.model, cfg.reranker.base_url),
            },
            Ok(None) => Capability { name: "reranker", state: "off", detail: "no reranker configured".into() },
            Err(err) => Capability {
                name: "reranker",
                state: "degraded",
                detail: format!("results keep the fused order: {err:#}"),
            },
        }
    });
    out.push(if !sw.query_cache || !vectors {
        Capability {
            name: "query_cache",
            state: "off",
            detail: if !cfg.search.query_cache_enabled {
                "search.query_cache_enabled = false".into()
            } else {
                "vectors disabled: there is no query embedding to cache".into()
            },
        }
    } else {
        match crate::qcache::QueryCache::check(&index_dir.join("query_cache.db")) {
            Ok(()) => Capability {
                name: "query_cache",
                state: "on",
                // Same clamp as the mechanism row: the operator asked for
                // `query_cache_max_entries`, the cache runs with the effective
                // capacity, and the report must show the number that governs.
                detail: format!(
                    "up to {} embeddings",
                    crate::qcache::effective_capacity(cfg.search.query_cache_max_entries)
                ),
            },
            Err(err) => Capability {
                name: "query_cache",
                state: "degraded",
                detail: format!("every query is embedded afresh: {err:#}"),
            },
        }
    });
    out
}

/// Per-collection summary rows (counts, profile, and whether it is embedded).
pub fn collections(cfg: &Config, stats: &[crate::model::CollectionStats]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for s in stats {
        let c = cfg.collection(&s.name);
        out.push(serde_json::json!({
            "name": s.name,
            "docs": s.docs,
            "chunks": s.chunks,
            "vectors": s.vectors,
            "vector_backend": if s.stale { None } else { Some(s.vector_backend) },
            // Every chunk owns one stored vector (identical text is embedded
            // once and then copied, not shared), so `chunks - vectors` is the
            // number of chunks still waiting for an embedding: fresh text or an
            // interrupted embed pass. `keen index --collection <name>` closes it.
            "vectors_pending": if cfg.vectors_enabled() && c.is_some_and(|c| c.embed) { (s.chunks - s.vectors).max(0) } else { 0 },
            "profile_hash": s.profile_hash,
            "profile_mismatch": s.profile_mismatch,
            "failed_documents": s.failed_documents,
            "built_at": s.built_at,
            "built": !s.stale,
            "error": s.error,
            "embedded": s.vectors > 0,
            "embed_configured": c.map(|c| c.embed).unwrap_or(false),
            "dims": c.map(|c| cfg.dims_for(c)).unwrap_or(0),
            "quantization": c.map(|c| c.quantization.clone()),
            "mrl_dimensions": c.and_then(|c| c.mrl_dimensions),
            "recency_half_life_days": c.and_then(|c| c.recency_half_life_days),
        }));
    }
    out
}

fn collection_values<F>(cfg: &Config, f: F) -> String
where
    F: Fn(&Collection) -> String,
{
    cfg.collections
        .iter()
        .map(|c| format!("{}={}", c.name, f(c)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        toml::from_str(
            r#"
[provider]
kind = "none"

[search]
full_blood = false
mmr_lambda = 0.5
max_per_path = 1
dedup_adjacent = false
min_score = 0.2

[[collections]]
name = "books"
path = "/v"
quantization = "int8"
recency_half_life_days = 0
"#,
        )
        .unwrap()
    }

    #[test]
    fn every_mechanism_carries_a_layer_and_note() {
        for m in global(&cfg()) {
            assert!(!m.name.is_empty());
            assert!(m.layer == "default-on" || m.layer == "configured", "{}", m.layer);
            assert!(!m.note.is_empty(), "{} has no note", m.name);
            if m.enabled {
                assert!(!m.value.is_empty(), "{} is enabled but reports no value", m.name);
            }
        }
    }

    #[test]
    fn configured_switches_report_off_when_unset() {
        let ms = global(&cfg());
        let find = |n: &str| ms.iter().find(|m| m.name == n).unwrap().clone();
        assert!(!find("vector_search").enabled);
        assert!(!find("rerank").enabled);
        assert!(!find("margin_bypass").enabled);
        assert!(!find("query_instruction").enabled);
        assert!(!find("recency_decay").enabled);
        assert!(!find("per_document_quota").enabled || find("per_document_quota").value.contains('1'));
        assert!(!find("adjacent_dedup").enabled);
        assert!(find("relevance_floor").enabled);
    }

    #[test]
    fn default_on_switches_stay_on() {
        let ms = global(&cfg());
        for name in ["bm25f", "cjk_per_char_tokens", "content_addressed_dedup", "metadata_prefilter", "breadcrumb_header", "chunking", "convex_combination", "rrf", "mmr"] {
            let m = ms.iter().find(|m| m.name == name).unwrap_or_else(|| panic!("missing {name}"));
            assert!(m.enabled, "{name} must default on");
        }
    }

    fn find<'a>(ms: &'a [Mechanism], name: &str) -> &'a Mechanism {
        ms.iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    /// Strategies are per collection, so mixing them must show both instead of
    /// picking one and describing it as the global truth.
    #[test]
    fn mixed_chunking_strategies_are_reported_per_collection() {
        let cfg: Config = toml::from_str(
            r#"
[provider]
kind = "none"

[[collections]]
name = "notes"
path = "/n"

[[collections]]
name = "books"
path = "/b"
chunking = "markdown"
"#,
        )
        .unwrap();
        let ms = global(&cfg);
        let m = find(&ms, "chunking");
        assert!(m.value.contains("notes=window"), "{}", m.value);
        assert!(m.value.contains("books=markdown"), "{}", m.value);
        // The window sizes are global defaults and are still reported.
        assert!(m.value.contains(&format!("target={}", crate::chunk::TARGET_CHARS)), "{}", m.value);
        assert!(m.value.contains(&format!("overlap={}", crate::chunk::OVERLAP_CHARS)), "{}", m.value);
        assert!(m.value.contains(&format!("min={}", crate::chunk::MIN_CHARS)), "{}", m.value);
    }

    /// With nothing configured there is no collection to describe, and the
    /// default strategy is what will run, so that is what the row must say.
    #[test]
    fn chunking_reports_the_default_strategy_without_collections() {
        let cfg: Config = toml::from_str("[provider]\nkind = \"none\"\n").unwrap();
        let ms = global(&cfg);
        assert!(find(&ms, "chunking").value.contains("window"), "{:?}", find(&ms, "chunking").value);
    }

    /// A pure-lexical install must not claim a vector-dependent mechanism is on.
    #[test]
    fn a_lexical_only_config_reports_the_vector_layer_as_off() {
        let cfg: Config = toml::from_str("[provider]\nkind = \"none\"\n").unwrap();
        let ms = global(&cfg);
        assert!(!find(&ms, "vector_search").enabled);
        assert!(!find(&ms, "query_embedding_cache").enabled);
        assert_eq!(find(&ms, "query_embedding_cache").value, "off");
        // BM25F still answers, so the local layer stays on.
        assert!(find(&ms, "bm25f").enabled);
        assert!(find(&ms, "convex_combination").enabled);
        let caps = capabilities(&cfg, &temp_index_dir("lexical"));
        let cache = caps.iter().find(|c| c.name == "query_cache").unwrap();
        assert_eq!(cache.state, "off", "{cache:?}");
        assert!(cache.detail.contains("no query embedding to cache"), "{}", cache.detail);
    }

    /// `auto_sync` spawns a process, so its switch must be reported as written
    /// instead of being overridden by `full_blood` or defaulted to on.
    #[test]
    fn auto_sync_off_is_reported_as_off() {
        let cfg: Config = toml::from_str(
            "[provider]\nkind = \"none\"\n[search]\nauto_sync = false\n",
        )
        .unwrap();
        let ms = global(&cfg);
        assert!(!find(&ms, "auto_sync").enabled);
        assert_eq!(find(&ms, "auto_sync").value, "off");
    }

    #[test]
    fn status_reports_a_disabled_wired_reranker_as_off() {
        let cfg = wired_cfg("[reranker]\nenabled = false\nbase_url = 'https://example.invalid/v1'\nmodel = 'r'");
        let ms = global(&cfg);
        assert!(!find(&ms, "rerank").enabled);
        assert!(!find(&ms, "margin_bypass").enabled);
        let caps = capabilities(&cfg, &temp_index_dir("rerank-off"));
        assert_eq!(caps.iter().find(|c| c.name == "reranker").unwrap().state, "off");
    }

    fn wired_cfg(extra: &str) -> Config {
        toml::from_str(&format!(
            r#"
[provider]
kind = "openai-compatible"
base_url = "https://example.invalid/v1"
model = "test-embed"
native_dims = 8
{extra}
"#
        ))
        .unwrap()
    }

    fn temp_index_dir(name: &str) -> std::path::PathBuf {
        // `QueryCache::check` only looks, so a path that never exists is enough
        // and nothing is created on disk.
        let dir = std::env::temp_dir().join(format!("keen-mech-{}-{name}", std::process::id()));
        // Leftover state from an interrupted earlier run must not decide whether
        // the cache "checks out"; the assertion is about the config, not the disk.
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The cache clamps its capacity to a floor so the LRU policy stays
    /// meaningful. Reporting the requested number would make `status` disagree
    /// with the cache that is actually running.
    #[test]
    fn a_tiny_cache_budget_is_reported_at_its_effective_capacity() {
        let cfg = wired_cfg("[search]\nquery_cache_max_entries = 4\n[[collections]]\nname='notes'\npath='/n'\n");
        let ms = global(&cfg);
        let m = find(&ms, "query_embedding_cache");
        assert!(m.enabled, "the cache runs");
        assert!(m.value.contains("16 entries"), "{}", m.value);
        assert!(!m.value.contains("4 entries"), "{}", m.value);

        let caps = capabilities(&cfg, &temp_index_dir("tiny-cache"));
        let cap = caps.iter().find(|c| c.name == "query_cache").unwrap();
        assert_eq!(cap.state, "on", "{cap:?}");
        assert!(cap.detail.contains("up to 16 embeddings"), "{}", cap.detail);
        assert!(!cap.detail.contains("up to 4 embeddings"), "{}", cap.detail);
    }

    /// Both the status page and the capability table used to describe behaviour
    /// the engine does not have: breadcrumbs do not reach the embedder, and code
    /// fences are not protected unconditionally. Guard the wording so the claim
    /// cannot quietly come back.
    #[test]
    fn status_text_does_not_claim_behaviour_the_engine_lacks() {
        let cfg = wired_cfg(
            r#"
[[collections]]
name = "notes"
path = "/n"
"#,
        );
        let ms = global(&cfg);
        let breadcrumb = find(&ms, "breadcrumb_header");
        assert!(!breadcrumb.note.contains("embedded with the text"), "{}", breadcrumb.note);
        assert!(breadcrumb.note.contains("FTS5"), "{}", breadcrumb.note);
        assert!(breadcrumb.note.contains("not part"), "{}", breadcrumb.note);

        let chunking = find(&ms, "chunking");
        assert!(!chunking.note.contains("never split"), "{}", chunking.note);
        assert!(chunking.note.contains("window"), "{}", chunking.note);
        assert!(chunking.note.contains("markdown"), "{}", chunking.note);

        let dedup = find(&ms, "content_addressed_dedup");
        assert!(!dedup.note.contains("across collections"), "{}", dedup.note);
        assert!(dedup.note.contains("collection"), "{}", dedup.note);
    }
}
