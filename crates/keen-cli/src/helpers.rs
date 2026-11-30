//! Shared tool helpers used by both the CLI verbs and the MCP tools.

use keen_core::config::Config;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Fetch chunk text by ids or by path window. One implementation, called from
/// `keen get` and from the `keen_get` MCP tool.
pub fn get(cfg: &Config, index_dir: &PathBuf, ids: Vec<String>, path: Option<&str>) -> Value {
    let mut chunks = Vec::new();
    for c in &cfg.collections {
        let db = index_dir.join("collections").join(format!("{}.sqlite", c.name));
        if !db.exists() {
            continue;
        }
        let Ok(conn) = keen_core::schema::open_ro(&db) else { continue };
        if let Some(p) = path {
            let mut stmt = match conn.prepare(
                "SELECT seq, line_start, line_end, heading, text FROM chunks
                 WHERE path = ?1 ORDER BY seq ASC",
            ) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let rows = stmt.query_map([p], |r| {
                Ok(json!({
                    "seq": r.get::<_, i64>(0)?,
                    "line_start": r.get::<_, i64>(1)?,
                    "line_end": r.get::<_, i64>(2)?,
                    "heading": r.get::<_, Option<String>>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "collection": c.name,
                }))
            });
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    chunks.push(row);
                }
            }
            if !chunks.is_empty() {
                return json!({ "ok": true, "path": p, "chunks": chunks });
            }
            continue;
        }
        for id in &ids {
            let row: Option<(String, Option<String>, Option<String>, i64, i64, String)> = conn
                .query_row(
                    "SELECT c.path, d.title, c.heading, c.line_start, c.line_end, c.text
                     FROM chunks c LEFT JOIN docs d ON d.path = c.path WHERE c.chunk_id = ?1",
                    [id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .ok();
            if let Some((p, title, heading, ls, le, text)) = row {
                chunks.push(json!({
                    "chunk_id": id,
                    "collection": c.name,
                    "path": p,
                    "title": title,
                    "heading": heading,
                    "line_start": ls,
                    "line_end": le,
                    "text": text,
                }));
            }
        }
    }
    json!({
        "ok": true,
        "chunks": chunks,
        "missing": if path.is_some() { 0 } else { ids.len().saturating_sub(chunks.len()) },
    })
}

/// List frontmatter keys and their most common values in a collection.
pub fn metadata(cfg: &Config, index_dir: &PathBuf, args: &Value) -> Value {
    let name = args.get("collection").and_then(|v| v.as_str()).unwrap_or("");
    let only_key = args.get("key").and_then(|v| v.as_str());
    let Some(_c) = cfg.collection(name) else {
        return json!({ "ok": false, "error": format!("unknown collection `{name}`") });
    };
    let db = index_dir.join("collections").join(format!("{name}.sqlite"));
    if !db.exists() {
        return json!({ "ok": false, "error": format!("collection `{name}` is not built") });
    }
    let Ok(conn) = keen_core::schema::open_ro(&db) else {
        return json!({ "ok": false, "error": "cannot open collection" });
    };

    use std::collections::HashMap;
    let mut counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut stmt = match conn.prepare("SELECT meta_json FROM chunks") {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": format!("{e:#}") }),
    };
    let rows = stmt.query_map([], |r| r.get::<_, String>(0));
    if let Ok(rows) = rows {
        for mj in rows.flatten() {
            let Ok(v) = serde_json::from_str::<Value>(&mj) else { continue };
            if let Some(obj) = v.as_object() {
                for (k, val) in obj {
                    if matches!(k.as_str(), "extra") {
                        if let Some(arr) = val.as_array() {
                            for pair in arr {
                                if let Some(p) = pair.as_array() {
                                    if let (Some(pk), Some(pv)) = (p.first(), p.get(1)) {
                                        if let (Some(pk), Some(pv)) = (pk.as_str(), pv.as_str()) {
                                            *counts
                                                .entry(pk.to_string())
                                                .or_default()
                                                .entry(pv.to_string())
                                                .or_insert(0) += 1;
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if let Some(s) = val.as_str() {
                        *counts.entry(k.clone()).or_default().entry(s.to_string()).or_insert(0) += 1;
                    }
                    if let Some(a) = val.as_array() {
                        for e in a {
                            if let Some(s) = e.as_str() {
                                *counts.entry(k.clone()).or_default().entry(s.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut out = serde_json::Map::new();
    for (k, vals) in counts {
        if let Some(want) = only_key {
            if k != want {
                continue;
            }
        }
        let mut top: Vec<(String, usize)> = vals.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        top.truncate(20);
        out.insert(
            k,
            json!(top
                .into_iter()
                .map(|(v, n)| json!({ "value": v, "count": n }))
                .collect::<Vec<_>>()),
        );
    }
    json!({ "ok": true, "collection": name, "fields": out })
}
