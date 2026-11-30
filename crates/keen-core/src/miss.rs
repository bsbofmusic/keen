//! Miss analysis: trace one document through every elimination stage.
//!
//! "Why didn't it find my note?" is the only question that matters when search
//! disappoints, and it has eleven possible answers. Guessing wastes hours.
//! This module re-runs the pipeline for a single target path and records, at
//! each stage, whether the document survived, what its score was, and — when it
//! was dropped — which rule dropped it.
//!
//! Stage order is the same list the engine executes, so a reader can line the
//! report up against `search.rs`.

use crate::config::Config;
use crate::filter;
use crate::fuse::{self, RrfInput};
use crate::lexical;
use crate::schema;
use crate::vector;
use anyhow::Result;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize)]
pub struct StageReport {
    pub stage: String,
    pub survived: bool,
    /// Score at this stage, when the stage assigns one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    /// Rank among the candidates that reached this stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MissReport {
    pub ok: bool,
    pub query: String,
    pub target: String,
    pub found: bool,
    /// The first stage where the target disappeared.
    pub dropped_at: Option<String>,
    pub stages: Vec<StageReport>,
    pub notes: Vec<String>,
}

pub struct MissRequest<'a> {
    pub query: &'a str,
    pub target_path: &'a str,
    pub collections: Vec<String>,
    pub filter: Option<String>,
}

/// Run the trace. Never fails the caller for a miss: a miss is the answer.
pub fn analyze(cfg: &Config, index_dir: &PathBuf, req: &MissRequest<'_>) -> Result<MissReport> {
    let mut stages: Vec<StageReport> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let names = if req.collections.is_empty() {
        cfg.default_collections()
    } else {
        req.collections.clone()
    };

    // Stage 1: does the document exist in an index at all?
    let mut target_chunks: Vec<(String, i64, i64, String, Option<String>)> = Vec::new();
    let mut home: Option<String> = None;
    for name in &names {
        let db = index_dir.join("collections").join(format!("{name}.sqlite"));
        if !db.exists() {
            continue;
        }
        let Ok(conn) = schema::open_ro(&db) else { continue };
        let mut stmt = conn.prepare(
            "SELECT chunk_id, line_start, line_end, text, heading FROM chunks
             WHERE path = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([req.target_path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows.flatten() {
            target_chunks.push(row);
            home.get_or_insert_with(|| name.clone());
        }
    }

    stages.push(StageReport {
        stage: "index_presence".into(),
        survived: !target_chunks.is_empty(),
        score: None,
        rank: None,
        detail: if target_chunks.is_empty() {
            format!(
                "`{}` has no chunks in any searched collection ({}). Check the path is \
                 vault-relative, the collection covers it, and `include_prefixes`/\
                 `exclude_prefixes` do not drop it.",
                req.target_path,
                names.join(", ")
            )
        } else {
            format!("{} chunk(s) indexed, collection `{}`", target_chunks.len(), home.clone().unwrap_or_default())
        },
    });
    if target_chunks.is_empty() {
        return Ok(MissReport {
            ok: true,
            query: req.query.to_string(),
            target: req.target_path.to_string(),
            found: false,
            dropped_at: Some("index_presence".into()),
            stages,
            notes,
        });
    }

    // Stage 2: metadata filter.
    let filter_sql = filter::compile(req.filter.as_deref().unwrap_or(""), "c")?;
    let mut filter_ok = true;
    if let Some(f) = &filter_sql {
        let name = home.clone().unwrap_or_default();
        let db = index_dir.join("collections").join(format!("{name}.sqlite"));
        let conn = schema::open_ro(&db)?;
        let sql = format!("SELECT COUNT(*) FROM chunks c WHERE c.path = ?1 AND ({})", f.sql);
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(req.target_path.to_string())];
        args.extend(f.args.iter().cloned());
        let n: i64 = conn
            .query_row(&sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))
            .unwrap_or(0);
        filter_ok = n > 0;
    }
    stages.push(StageReport {
        stage: "metadata_filter".into(),
        survived: filter_ok,
        score: None,
        rank: None,
        detail: match &req.filter {
            Some(f) if filter_ok => format!("matches filter `{f}`"),
            Some(f) => format!("excluded by filter `{f}`"),
            None => "no filter applied".into(),
        },
    });
    if !filter_ok {
        return Ok(MissReport {
            ok: true,
            query: req.query.to_string(),
            target: req.target_path.to_string(),
            found: false,
            dropped_at: Some("metadata_filter".into()),
            stages,
            notes,
        });
    }

    // Stage 3: BM25 candidate generation.
    let mut target_ranks: Vec<(String, usize, f32)> = Vec::new();
    let mut bm25_pool: Vec<(String, usize)> = Vec::new();
    let mut vec_pool: Vec<(String, usize)> = Vec::new();
    let mut target_vec_sim: Option<f32> = None;
    let mut target_bm25: Option<f32> = None;

    for name in &names {
        let db = index_dir.join("collections").join(format!("{name}.sqlite"));
        if !db.exists() {
            continue;
        }
        let Ok(conn) = schema::open_ro(&db) else { continue };

        let (hits, fallback) = lexical::search(&conn, req.query, filter_sql.as_ref(), 80)?;
        if fallback {
            notes.push(format!("lexical_or_fallback:{name}"));
        }
        for h in &hits {
            let path: Option<String> = conn
                .query_row("SELECT path FROM chunks WHERE chunk_id = ?1", [h.chunk_id.as_str()], |r| r.get(0))
                .ok();
            if let Some(p) = path {
                if p == req.target_path {
                    target_ranks.push((name.clone(), h.rank, h.bm25_norm));
                    target_bm25 = Some(h.bm25_raw);
                }
            }
            bm25_pool.push((h.chunk_id.clone(), h.rank));
        }

        let embedder = crate::provider::Embedder::from_config(cfg)?;
        if let (Some(e), _) = (&embedder, ()) {
            let Some(c) = cfg.collection(name) else { continue };
            if let Ok(qv) = e.embed_query(req.query) {
                let dims = cfg.dims_for(c);
                if let Ok(rows) = vector::knn(&conn, &qv, dims, &c.quantization, 80) {
                    for (rank, (rowid, distance)) in rows.iter().enumerate() {
                        let cid: Option<String> = conn
                            .query_row("SELECT chunk_id FROM vectors WHERE rowid = ?1", [rowid], |r| r.get(0))
                            .ok();
                        if let Some(cid) = cid {
                            if let Ok(p) = conn.query_row(
                                "SELECT path FROM chunks WHERE chunk_id = ?1",
                                [cid.as_str()],
                                |r| r.get::<_, String>(0),
                            ) {
                                if p == req.target_path && target_vec_sim.is_none() {
                                    target_vec_sim = Some(vector::distance_to_sim(*distance));
                                }
                            }
                            vec_pool.push((cid, rank + 1));
                        }
                    }
                }
            }
        }
    }

    let in_bm25 = !target_ranks.is_empty();
    stages.push(StageReport {
        stage: "bm25_candidates".into(),
        survived: in_bm25,
        score: target_bm25.map(lexical::bm25_to_score),
        rank: target_ranks.iter().map(|(_, r, _)| *r).min(),
        detail: if in_bm25 {
            let where_: Vec<String> = target_ranks
                .iter()
                .map(|(c, r, s)| format!("{c}:rank {r},norm {s:.3}"))
                .collect();
            format!("entered the candidate pool ({})", where_.join("; "))
        } else if bm25_pool.is_empty() {
            "no BM25 hits at all for this query (term absent or below the candidate cutoff)".into()
        } else {
            format!(
                "BM25 returned {} candidates but none were this document. \
                 Its text may not contain the query terms adjacent as phrases.",
                bm25_pool.len()
            )
        },
    });

    let in_vec = target_vec_sim.is_some();
    stages.push(StageReport {
        stage: "vector_candidates".into(),
        survived: in_vec,
        score: target_vec_sim.filter(|s| *s > 0.0),
        rank: None,
        detail: if !cfg.vectors_enabled() {
            "vector arm disabled (provider.kind=none); this stage cannot contribute".into()
        } else if in_vec {
            format!("nearest-chunk similarity {:.3}", target_vec_sim.unwrap_or(0.0))
        } else if vec_pool.is_empty() {
            "vector arm returned nothing (collection may not be embedded)".into()
        } else {
            format!(
                "vector arm returned {} candidates, none from this document; \
                 its chunk is further than the k={} cutoff",
                vec_pool.len(),
                80
            )
        },
    });

    // Stage 4: fusion.
    let fused = fuse::rrf(&RrfInput { keyword: bm25_pool.clone(), vector: vec_pool.clone() });
    let fused_rank = fused.iter().position(|c| {
        target_chunks.iter().any(|(cid, ..)| cid == &c.chunk_id)
    });
    stages.push(StageReport {
        stage: "rrf_fusion".into(),
        survived: fused_rank.is_some(),
        score: None,
        rank: fused_rank.map(|i| i + 1),
        detail: if fused_rank.is_some() {
            format!("entered the fused pool at rank {}", fused_rank.unwrap() + 1)
        } else if bm25_pool.is_empty() && vec_pool.is_empty() {
            "no candidates to fuse".into()
        } else {
            "not present in either candidate list, so it cannot appear after fusion".into()
        },
    });
    if fused_rank.is_none() {
        return Ok(MissReport {
            ok: true,
            query: req.query.to_string(),
            target: req.target_path.to_string(),
            found: false,
            dropped_at: Some("rrf_fusion".into()),
            stages,
            notes,
        });
    }

    // Stage 5: relevance floor + pruning (adjacent dedup, quota, MMR, autocut).
    let floor = cfg.search.min_score;
    let target_score_norm = target_ranks
        .iter()
        .map(|(_, _, s)| *s)
        .fold(f32::NEG_INFINITY, f32::max)
        .max(target_vec_sim.unwrap_or(f32::NEG_INFINITY));
    let target_score_norm = if target_score_norm.is_finite() {
        target_score_norm.max(0.0)
    } else {
        0.0
    };
    let above_floor = target_score_norm >= floor;
    stages.push(StageReport {
        stage: "relevance_floor".into(),
        survived: above_floor,
        score: Some(target_score_norm),
        rank: None,
        detail: if above_floor {
            format!("{target_score_norm:.3} >= min_score {floor:.3}")
        } else {
            format!("{target_score_norm:.3} < min_score {floor:.3}")
        },
    });

    stages.push(StageReport {
        stage: "prune".into(),
        survived: true,
        score: None,
        rank: None,
        detail: format!(
            "mmr_lambda={}, max_per_path={}, dedup_adjacent={}, autocut={} (ratio {}); \
             these run after scoring and can drop a surviving candidate when a \
             higher-scored chunk from the same file is kept first",
            cfg.search.mmr_lambda,
            cfg.search.max_per_path,
            cfg.search.dedup_adjacent,
            cfg.search.autocut_enabled,
            cfg.search.autocut_ratio
        ),
    });

    Ok(MissReport {
        ok: true,
        query: req.query.to_string(),
        target: req.target_path.to_string(),
        found: true,
        dropped_at: None,
        stages,
        notes,
    })
}
