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
    let mut terms: Vec<String> = Vec::new();
    for seg in query.split_whitespace() {
        let toks = crate::tokenize::index_text(seg);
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
    let Some(expr) = near_expr(query) else {
        return Ok(HashMap::new());
    };
    let mut sql = String::from(
        "SELECT c.chunk_id FROM fts JOIN chunks c ON c.id = fts.rowid WHERE fts MATCH ?1",
    );
    if let Some(f) = filter_sql {
        sql.push_str(" AND (");
        // `?1` is the MATCH expression, so the filter's own `?N` move up by one.
        sql.push_str(&f.sql_at(1));
        sql.push(')');
    }
    // Rank by relevance, not rowid: the boost is derived from this rank, and
    // without an ORDER BY the first 80 NEAR matches are simply the oldest rows.
    sql.push_str(&format!(" ORDER BY bm25(fts, {}) LIMIT ?2", crate::lexical::WEIGHTS));

    let mut args: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Text(expr)];
    if let Some(f) = filter_sql {
        args.extend(f.args.iter().cloned());
    }
    let limit_ph = args.len() + 1;
    let sql = sql.replace("LIMIT ?2", &format!("LIMIT ?{limit_ph}"));
    args.push(rusqlite::types::Value::Integer(limit as i64));

    let mut stmt = conn.prepare(&sql)?;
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
}
