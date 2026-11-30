//! BM25F over the contentless FTS5 table.
//!
//! Column order in the FTS table is `path, title, heading, body, tags`
//! (`chunk_id` is UNINDEXED and does not consume a weight slot), so the weights
//! below read as `bm25(fts, path, title, heading, body, tags)`.
//!
//! `path 3.0 / title 4.0 / heading 2.0 / body 1.0 / tags 0.5` puts a file whose
//! own title matches ahead of a long transcript that merely mentions the term,
//! which is the exact failure the old implementation had on a 600 MiB Chinese
//! corpus.

use crate::model::Hit;
use crate::tokenize::match_exprs;
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

/// Weight vector, kept in one place so `bm25()` and any test agree.
///
/// One entry per physical FTS column, in table order:
/// `chunk_id(UNINDEXED), path, title, heading, body, tags`.
///
/// `chunk_id` must be listed even though it is UNINDEXED: `bm25()` assigns
/// weights positionally over *all* columns. Passing five weights for six
/// columns silently shifts every weight one slot left (and passing six for
/// five is silently ignored — SQLite does not raise either way), which is how
/// the body column ends up carrying a 0.5 weight and exact matches lose to
/// incidental mentions.
pub const WEIGHTS: &str = "0.0, 3.0, 4.0, 2.0, 1.0, 0.5";

#[derive(Debug, Clone)]
pub struct LexicalCandidate {
    pub chunk_id: String,
    pub rank: usize,
    pub bm25_raw: f32,
    pub bm25_norm: f32,
    /// True when this hit came from the OR / bigram fallback rather than the
    /// strict AND tier. Such a hit is weaker evidence: it matched on *some* of
    /// the query, not all of it.
    pub fallback: bool,
}

/// Run BM25F and return ranked candidates.
///
/// Tries the strict (AND-of-phrases) form first and falls back to the loose
/// (OR-of-phrases) form only when strict yields nothing. Doing the reverse
/// would silently widen every query.
pub fn search(
    conn: &Connection,
    query: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
) -> Result<(Vec<LexicalCandidate>, bool)> {
    let ((strict, loose), long_cjk) = crate::tokenize::match_exprs_tiered(query);
    let Some(strict) = strict else {
        return Ok((Vec::new(), false));
    };

    let mut out = run_match(conn, &strict, filter_sql, limit)?;
    if !out.is_empty() {
        return Ok((out, false));
    }

    // Tier 2: OR the segments. Damped: a hit on one of three segments must not
    // outrank a document that matched all three.
    if let Some(loose) = loose {
        if loose != strict {
            out = run_match(conn, &loose, filter_sql, limit)?;
            if !out.is_empty() {
                damp(&mut out);
                return Ok((out, true));
            }
        }
    }

    // Tier 3: an unspaced CJK sentence whose phrase form is hopeless. OR the
    // character bigrams so a long question can still find partial matches.
    if let Some(bigrams) = long_cjk {
        out = run_match(conn, &bigrams, filter_sql, limit)?;
        if !out.is_empty() {
            damp(&mut out);
            return Ok((out, true));
        }
    }
    Ok((Vec::new(), false))
}

fn run_match(
    conn: &Connection,
    expr: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
) -> Result<Vec<LexicalCandidate>> {
    let mut sql = format!(
        "SELECT c.chunk_id, bm25(fts, {}) AS score
         FROM fts JOIN chunks c ON c.id = fts.rowid
         WHERE fts MATCH ?1",
        WEIGHTS
    );
    if let Some(f) = filter_sql {
        sql.push_str(" AND (");
        sql.push_str(&f.sql);
        sql.push(')');
    }
    sql.push_str(" ORDER BY score ASC LIMIT ?2");

    // Filter args are numbered from 2 because ?1 is the MATCH expression, so
    // the LIMIT placeholder must come after them.
    let mut args: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(expr.to_string())];
    if let Some(f) = filter_sql {
        args.extend(f.args.iter().cloned());
    }
    let limit_ph = args.len() + 1;
    let sql = sql.replace("LIMIT ?2", &format!("LIMIT ?{limit_ph}"));
    let mut stmt = conn.prepare(&sql)?;
    args.push(rusqlite::types::Value::Integer(limit as i64));

    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, f32>(1)?))
    })?;

    let mut out = Vec::new();
    for (i, row) in rows.enumerate() {
        let (chunk_id, raw) = row?;
        out.push(LexicalCandidate {
            chunk_id,
            rank: i + 1,
            bm25_raw: raw,
            bm25_norm: bm25_to_score(raw),
            fallback: false,
        });
    }
    Ok(out)
}

/// Damping factor applied to fallback-tier hits.
///
/// Without it, an OR query against a 209k-chunk collection floods the fused
/// pool with chunks that matched one word of a three-word query, and they
/// outrank a precise strict-tier hit from a 2.7k-chunk collection simply
/// because there are more of them. Cross-collection ranking then depends on
/// collection size rather than on relevance — measured on the real vault:
/// `现金流 定义` returned a 八字 note first because `libraries` fell back to OR.
pub const FALLBACK_DAMPING: f32 = 0.55;

fn damp(out: &mut [LexicalCandidate]) {
    for c in out.iter_mut() {
        c.bm25_norm *= FALLBACK_DAMPING;
        c.fallback = true;
    }
}

/// FTS5 returns negative scores, and **more negative is better**.
///
/// The monotonic map must therefore be increasing in `|raw|`:
/// `|raw| / (1 + |raw|)` sends a better match to a higher score.
///
/// The inverse form `1 / (1 + |raw|)` looks plausible and is what the previous
/// implementation used; it is *decreasing* in quality, so it systematically
/// put the worst matching chunk first. That single sign error is why an
/// exact-title match could rank below an incidental mention.
pub fn bm25_to_score(raw: f32) -> f32 {
    let m = raw.abs();
    m / (1.0 + m)
}

/// Fetch the hydrated hit for a chunk id, without scoring.
pub fn hydrate(
    conn: &Connection,
    chunk_ids: &[String],
    query: &str,
    context_chunks: usize,
) -> Result<HashMap<String, Hit>> {
    let mut out = HashMap::new();
    if chunk_ids.is_empty() {
        return Ok(out);
    }
    let terms = crate::snippet::terms(query);
    for cid in chunk_ids {
        let row: Option<(String, Option<String>, Option<String>, i64, i64, String)> = conn
            .query_row(
                "SELECT c.path, d.title, c.heading, c.line_start, c.line_end, c.text
                 FROM chunks c LEFT JOIN docs d ON d.path = c.path
                 WHERE c.chunk_id = ?1",
                [cid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .ok();
        let Some((path, title, heading, ls, le, text)) = row else {
            continue;
        };
        let neighbors = if context_chunks > 0 {
            load_neighbors(conn, &path, ls, le, context_chunks)?
        } else {
            Vec::new()
        };
        out.insert(
            cid.clone(),
            Hit {
                chunk_id: cid.clone(),
                path,
                title,
                heading,
                line_start: ls as usize,
                line_end: le as usize,
                score: 0.0,
                snippet: crate::snippet::build(&text, &terms),
                score_breakdown: None,
                neighbors,
            },
        );
    }
    Ok(out)
}

fn load_neighbors(
    conn: &Connection,
    path: &str,
    line_start: i64,
    line_end: i64,
    want: usize,
) -> Result<Vec<crate::model::Neighbor>> {
    let mut stmt = conn.prepare(
        "SELECT seq, line_start, line_end, text FROM chunks
         WHERE path = ?1 AND (line_end = ?2 OR line_start = ?3)
         ORDER BY seq ASC LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![path, line_start - 1, line_end + 1, want as i64], |r| {
        Ok(crate::model::Neighbor {
            seq: r.get::<_, i64>(0)? as usize,
            line_start: r.get::<_, i64>(1)? as usize,
            line_end: r.get::<_, i64>(2)? as usize,
            text: r.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("keen-lex-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(
            vault.join("a.md"),
            "# 现金流\n\n现金流是资金流入与流出的时间序列。\n",
        )
        .unwrap();
        fs::write(
            vault.join("b.md"),
            "# 检索底座\n\n第二大脑的检索底座切换记录。\n",
        )
        .unwrap();
        fs::write(
            vault.join("c.md"),
            "# 微信\n\n微信群里讨论奇门格局。\n",
        )
        .unwrap();
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_collection(&plan).unwrap();
        (root, db)
    }

    #[test]
    fn chinese_two_char_query_matches() {
        let (_root, db) = setup("zh");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, fallback) = search(&conn, "现金流", None, 10).unwrap();
        assert!(!hits.is_empty(), "现金流 must match");
        assert!(!fallback);
    }

    #[test]
    fn chinese_and_falls_back_to_or() {
        let (_root, db) = setup("andor");
        let conn = crate::schema::open_ro(&db).unwrap();
        // No chunk contains both phrases -> strict empty -> loose non-empty.
        let (hits, fallback) = search(&conn, "第二大脑 奇门", None, 10).unwrap();
        assert!(fallback, "must report the OR fallback");
        assert!(!hits.is_empty());
    }

    #[test]
    fn absent_phrase_returns_nothing_not_noise() {
        let (_root, db) = setup("absent");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, _) = search(&conn, "完全不存在的词语组合", None, 10).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn better_match_scores_higher() {
        // FTS5 bm25 is negative-better, so the map must be increasing in |raw|.
        assert!(bm25_to_score(-8.0) > bm25_to_score(-2.0));
        assert!(bm25_to_score(-4.5) > bm25_to_score(-4.0));
        assert!(bm25_to_score(0.0) < 0.001);
        assert!(bm25_to_score(-100.0) > 0.98);
    }

    #[test]
    fn results_are_ordered_by_decreasing_score() {
        let (_root, db) = setup("canon");
        let conn = crate::schema::open_ro(&db).unwrap();
        let (hits, _) = search(&conn, "现金流", None, 10).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].rank, 1);
        let mut prev = f32::INFINITY;
        for h in &hits {
            assert!(h.bm25_norm <= prev + 1e-6, "ranking must descend: {hits:?}");
            prev = h.bm25_norm;
        }
    }
}

#[cfg(test)]
mod weight_alignment_tests {
    use super::*;

    /// The weight string must have exactly as many entries as the FTS table has
    /// columns, counted positionally and including UNINDEXED ones.
    #[test]
    fn weight_count_matches_physical_column_count() {
        let p = std::env::temp_dir().join(format!("keen-wa-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8).unwrap();
        let cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(fts)").unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(1)).unwrap();
            rows.flatten().collect()
        };
        let n_weights = WEIGHTS.split(',').count();
        assert_eq!(
            n_weights,
            cols.len(),
            "WEIGHTS has {n_weights} entries but fts has {} columns: {cols:?}",
            cols.len()
        );
        let _ = std::fs::remove_file(&p);
    }

    /// A title match must beat a body-only mention. This is the regression that
    /// the mis-aligned weight vector caused.
    #[test]
    fn title_beats_body_mention() {
        let p = std::env::temp_dir().join(format!("keen-tb-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8).unwrap();
        conn.execute(
            "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
             VALUES('c1','concepts/复利.md',0,1,5,'复利','{}','复利是长期滚动增长的机制','h1')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO chunks(chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
             VALUES('c2','sources/x.md',0,1,5,'其他','{}','这段视频里提到了复利这个词而已','h2')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
             VALUES(1,'c1','concepts/复利.md','复利','复利','复 利 是 长 期 滚 动 增 长 的 机 制','')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
             VALUES(2,'c2','sources/x.md','其他','其他','这 段 视 频 里 提 到 了 复 利 这 个 词 而 已','')",
            [],
        ).unwrap();
        let (hits, _) = search(&conn, "复利", None, 10).unwrap();
        assert_eq!(hits[0].chunk_id, "c1", "title match must win: {hits:?}");
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod long_cjk_fallback_tests {
    use super::*;
    use crate::chunk::ChunkOptions;
    use crate::scan::ScanOptions;
    use crate::writer::{index_collection, IndexPlan};
    use std::fs;

    fn setup(name: &str, docs: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("keen-lq-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        for (f, body) in docs {
            fs::write(vault.join(f), body).unwrap();
        }
        let db = root.join("c.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        index_collection(&plan).unwrap();
        db
    }

    #[test]
    fn unspaced_sentence_finds_partial_matches() {
        // The document says the same idea in different words; a verbatim
        // phrase query cannot match it, bigrams can.
        let db = setup(
            "sentence",
            &[
                ("a.md", "# 精排\n\n阿里云的精排接口返回 400 时，先检查 endpoint 是否为复数 /reranks。\n"),
                ("b.md", "# 无关\n\n完全无关的一段文字，只提到天气。\n"),
            ],
        );
        let conn = crate::schema::open_ro(&db).unwrap();
        let q = "阿里云精排接口报错";
        // Tier 1+2 (single phrase) must miss.
        let ((strict, loose), third) = crate::tokenize::match_exprs_tiered(q);
        assert_eq!(strict, loose, "one segment means strict==loose");
        assert!(third.is_some(), "a 9-char CJK run must offer a bigram tier");

        let (hits, used_fallback) = search(&conn, q, None, 10).unwrap();
        assert!(used_fallback, "must report which tier answered");
        assert!(!hits.is_empty(), "bigram tier must find the document");
    }

    #[test]
    fn spaced_queries_do_not_get_a_bigram_sweep() {
        let (_s, _l) = crate::tokenize::match_exprs_tiered("现金流 定义");
        // Two segments: tiers 1 and 2 differ, no third tier needed.
        let ((strict, loose), third) = crate::tokenize::match_exprs_tiered("现金流 定义");
        assert_ne!(strict, loose);
        assert!(third.is_none());
    }

    #[test]
    fn short_cjk_queries_never_get_a_bigram_sweep() {
        let (_, third) = crate::tokenize::match_exprs_tiered("现金流");
        assert!(third.is_none(), "a 3-char query is fine as a phrase");
    }

    #[test]
    fn mixed_script_queries_keep_their_ascii_terms() {
        let (_, third) = crate::tokenize::match_exprs_tiered("阿里云精排接口报错 Qwen3");
        assert!(third.is_none(), "bigram sweep would drop the ASCII term");
    }
}

#[cfg(test)]
mod fallback_damping_tests {
    use super::*;

    #[test]
    fn damping_lowers_the_score_and_marks_the_hit() {
        let mut hits = vec![
            LexicalCandidate {
                chunk_id: "a".into(),
                rank: 1,
                bm25_raw: -8.0,
                bm25_norm: 0.9,
                fallback: false,
            },
            LexicalCandidate {
                chunk_id: "b".into(),
                rank: 2,
                bm25_raw: -4.0,
                bm25_norm: 0.4,
                fallback: false,
            },
        ];
        damp(&mut hits);
        assert!((hits[0].bm25_norm - 0.9 * FALLBACK_DAMPING).abs() < 1e-6);
        assert!(hits.iter().all(|h| h.fallback));
    }

    #[test]
    fn damping_preserves_relative_order() {
        let mut hits = vec![
            LexicalCandidate { chunk_id: "a".into(), rank: 1, bm25_raw: -8.0, bm25_norm: 0.9, fallback: false },
            LexicalCandidate { chunk_id: "b".into(), rank: 2, bm25_raw: -4.0, bm25_norm: 0.4, fallback: false },
        ];
        damp(&mut hits);
        assert!(hits[0].bm25_norm > hits[1].bm25_norm);
    }

    #[test]
    fn damping_factor_is_meaningfully_below_one() {
        assert!(FALLBACK_DAMPING < 0.7 && FALLBACK_DAMPING > 0.3, "{FALLBACK_DAMPING}");
    }
}
