//! Optional proximity weighting.
//!
//! FTS5 has a `NEAR` operator, but using it as a *boost* rather than a filter
//! requires a second matching pass: run the normal query, then run a
//! NEAR-constrained variant and add a small bonus to documents both queries
//! return. Documents that only match the loose form keep their original score,
//! so proximity can never remove a result — it only promotes phrase-adjacent
//! hits inside the same candidate window.
//!
//! The bonus is capped well below the metadata budget: proximity is evidence
//! that two query terms co-occur closely, not proof that the passage answers the
//! question.

use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;

/// Upper bound on the proximity boost.
pub const MAX_PROXIMITY_BOOST: f32 = 0.06;

/// Build a NEAR expression from a multi-term query. Returns `None` when the
/// query has fewer than two usable terms.
pub fn near_expr(query: &str) -> Option<String> {
    near_expr_with(query, crate::tokenize::TokenizeOptions::default())
}

/// Build a NEAR expression with explicit tokenization options.
pub fn near_expr_with(
    query: &str,
    opts: crate::tokenize::TokenizeOptions,
) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for seg in query.split_whitespace() {
        let toks = crate::tokenize::index_text_with(seg, opts);
        if toks.is_empty() {
            continue;
        }
        terms.push(format!("\"{toks}\""));
    }
    if terms.len() < 2 {
        return None;
    }
    // Window of 10 tokens: two terms of a natural query are usually adjacent or
    // one clause apart; a wider window stops meaning "near".
    Some(format!("NEAR({}, 10)", terms.join(" ")))
}

/// Chunk ids that satisfy the NEAR expression, mapped to their rank.
pub fn near_hits(
    conn: &Connection,
    query: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
) -> Result<HashMap<String, usize>> {
    near_hits_with(conn, query, filter_sql, limit, None, true)
}

/// Chunk ids that satisfy the NEAR expression, honouring exclusions and the
/// caller's `identifier_split` setting.
pub fn near_hits_with(
    conn: &Connection,
    query: &str,
    filter_sql: Option<&crate::filter::CompiledFilter>,
    limit: usize,
    exclude: Option<&str>,
    identifier_split: bool,
) -> Result<HashMap<String, usize>> {
    let opts = crate::tokenize::TokenizeOptions { identifier_split };
    let Some(expr) = near_expr_with(query, opts) else {
        return Ok(HashMap::new());
    };
    let mut args: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Text(expr)];
    if let Some(ex) = exclude {
        args.push(rusqlite::types::Value::Text(ex.to_string()));
    }
    let sql = if let Some(f) = filter_sql {
        let mut sql = String::from(
            "SELECT c.chunk_id FROM fts JOIN chunks c ON c.id = fts.rowid WHERE fts MATCH ?1",
        );
        if exclude.is_some() {
            sql.push_str(" AND fts.rowid NOT IN (SELECT rowid FROM fts WHERE fts MATCH ?2)");
        }
        let offset = args.len();
        sql.push_str(" AND (");
        sql.push_str(&f.sql_at(offset));
        sql.push(')');
        args.extend(f.args.iter().cloned());
        // Rank by relevance, not rowid: the boost is derived from this rank, and
        // without an ORDER BY the first 80 NEAR matches are simply the oldest rows.
        let limit_ph = args.len() + 1;
        sql.push_str(&format!(
            " ORDER BY bm25(fts, {}) ASC, fts.rowid ASC LIMIT ?{limit_ph}",
            crate::lexical::WEIGHTS
        ));
        sql
    } else {
        let limit_ph = args.len() + 1;
        let ex_clause = if exclude.is_some() {
            " AND fts.rowid NOT IN (SELECT rowid FROM fts WHERE fts MATCH ?2)"
        } else {
            ""
        };
        format!(
            "SELECT c.chunk_id
             FROM (
                 SELECT rowid, bm25(fts, {}) AS score
                 FROM fts
                 WHERE fts MATCH ?1{ex_clause}
                 ORDER BY score ASC, rowid ASC
                 LIMIT ?{limit_ph}
             ) t
             JOIN chunks c ON c.id = t.rowid
             ORDER BY t.score ASC, t.rowid ASC",
            crate::lexical::WEIGHTS
        )
    };
    args.push(rusqlite::types::Value::Integer(limit as i64));

    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        r.get::<_, String>(0)
    })?;
    let mut out = HashMap::new();
    for (i, row) in rows.enumerate() {
        out.insert(row?, i + 1);
    }
    Ok(out)
}

/// Boost for a chunk at `rank` in the NEAR list, decaying with rank.
pub fn boost(rank: usize) -> f32 {
    let r = rank.max(1) as f32;
    (MAX_PROXIMITY_BOOST / r).min(MAX_PROXIMITY_BOOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_requires_two_terms() {
        assert!(near_expr("现金流").is_none());
        let e = near_expr("现金流 定义").unwrap();
        assert!(e.starts_with("NEAR("), "{e}");
        assert!(e.contains("\"现 金 流\""), "{e}");
    }

    #[test]
    fn near_uses_a_ten_token_window() {
        let e = near_expr("a b").unwrap();
        assert!(e.contains(", 10)"), "{e}");
    }

    #[test]
    fn boost_decays_and_is_capped() {
        assert!(boost(1) > boost(2));
        assert!(boost(2) > boost(5));
        assert!(boost(1) <= MAX_PROXIMITY_BOOST);
    }

    #[test]
    fn near_hits_deferred_join_matches_legacy_and_filtered() {
        let p = std::env::temp_dir().join(format!("keen-prox-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = crate::schema::open_rw(&p, 8, "int8").unwrap();
        for (i, body) in [
            (1i64, "现 金 流 定 义"),
            (2, "现 金 流 与 定 义 相 邻"),
            (3, "现 金 流 定 义 草 稿"),
        ] {
            let cid = format!("c{i}");
            let path = format!("p{i}.md");
            conn.execute(
                "INSERT INTO chunks(id, chunk_id, path, seq, line_start, line_end, heading, meta_json, text, text_hash)
                 VALUES(?1, ?2, ?3, 0, 1, 2, 'H', '{}', ?4, ?2)",
                rusqlite::params![i, cid, path, body],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO fts(rowid, chunk_id, path, title, heading, body, tags)
                 VALUES(?1, ?2, ?3, 'T', 'H', ?4, '')",
                rusqlite::params![i, cid, path, body],
            )
            .unwrap();
        }
        let got = near_hits_with(&conn, "现金流 定义", None, 10, Some("\"草 稿\""), true).unwrap();
        assert_eq!(got.len(), 2, "excluded row c3 must not appear: {got:?}");
        assert!(got.contains_key("c1") && got.contains_key("c2"));
        let filtered = crate::filter::compile("path startswith 'p2'", "c").unwrap();
        let fgot = near_hits_with(&conn, "现金流 定义", filtered.as_ref(), 10, None, true).unwrap();
        assert_eq!(fgot.get("c2"), Some(&1));
        assert_eq!(fgot.len(), 1);
        let _ = std::fs::remove_file(&p);
    }
}
