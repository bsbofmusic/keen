//! stdio MCP server.
//!
//! Five tools, all `readOnlyHint: true`. There is deliberately no tool that can
//! index, write, or mutate anything: indexing is a CLI concern, and an agent
//! must not be able to make the index inconsistent with the vault.
//!
//! Transport: newline-delimited JSON-RPC 2.0, plus `Content-Length` framing for
//! clients that use it. Both are sniffed from the first bytes, so a client's
//! choice is never something the operator has to configure.

use anyhow::{bail, Result};
use keen_core::config::{default_config_path, default_index_dir, Config};
use keen_core::model::SearchResponse;
use keen_core::search::{Engine, SearchRequest};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;

const PROTOCOL_FALLBACK: &str = "2024-11-05";

pub fn serve(argv: &[String]) -> Result<()> {
    let mut config_path = default_config_path();
    let mut index_dir = default_index_dir();
    let mut i = 0usize;
    while i < argv.len() {
        match argv[i].as_str() {
            "--config" => {
                if let Some(v) = argv.get(i + 1) {
                    config_path = PathBuf::from(v);
                }
                i += 2;
            }
            "--index-dir" => {
                if let Some(v) = argv.get(i + 1) {
                    index_dir = PathBuf::from(v);
                }
                i += 2;
            }
            other => bail!("unknown mcp flag `{other}`"),
        }
    }
    let cfg = Config::load(&config_path)?;

    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());

    // Sniff the first header line to learn the framing the client chose.
    let mut first = String::new();
    loop {
        first.clear();
        let n = reader.read_line(&mut first)?;
        if n == 0 {
            return Ok(()); // clean EOF, no frames
        }
        if !first.trim().is_empty() {
            break;
        }
    }

    let framed = first.to_ascii_lowercase().starts_with("content-length:");
    let pending_first: Option<String>;
    if framed {
        let len: usize = first
            .split(':')
            .nth(1)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let mut buf = vec![0u8; len];
        // Read the blank separator line, tolerating both CRLF and LF, and
        // tolerate its absence entirely: some clients emit the body right
        // after the header line.
        let mut peek = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if line.trim().is_empty() {
                break;
            }
            peek.extend_from_slice(line.as_bytes());
            if peek.len() > 4096 {
                bail!("MCP header section is unreasonably large");
            }
        }
        let got = read_lenient(&mut reader, &mut buf)?;
        buf.truncate(got);
        pending_first = Some(String::from_utf8_lossy(&buf).to_string());
    } else {
        pending_first = Some(first.trim().to_string());
    }

    let mut first_msg = pending_first;
    loop {
        let msg = if let Some(m) = first_msg.take() {
            m
        } else if framed {
            match read_framed(&mut reader)? {
                Some(m) => m,
                None => break,
            }
        } else {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => line.trim().to_string(),
            }
        };
        if msg.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&msg) {
            Ok(v) => v,
            Err(e) => {
                emit(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {e}") }
                    }),
                    framed,
                )?;
                continue;
            }
        };
        // Notifications (no id) get no reply.
        if request.get("id").is_none() {
            continue;
        }
        let response = handle(&cfg, &index_dir, &request);
        emit(&response, framed)?;
    }
    Ok(())
}

fn read_framed<R: BufRead>(reader: &mut R) -> Result<Option<String>> {
    loop {
        let mut len_line = String::new();
        let n = reader.read_line(&mut len_line)?;
        if n == 0 {
            return Ok(None);
        }
        let lower = len_line.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("content-length:") else {
            continue;
        };
        let len: usize = rest.trim().parse().unwrap_or(0);
        // Consume the blank separator if present.
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line.trim().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; len];
        let got = read_lenient(reader, &mut buf)?;
        buf.truncate(got);
        return Ok(Some(String::from_utf8_lossy(&buf).to_string()));
    }
}

/// Read up to `buf.len()` bytes, stopping early at EOF.
///
/// `read_exact` would fail with "failed to fill whole buffer" whenever a client
/// under-reports `Content-Length` or the pipe closes at a frame boundary. A
/// short frame is still a parsable JSON object, so treat it as one instead of a
/// fatal transport error.
fn read_lenient<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(filled)
}

fn emit(v: &Value, framed: bool) -> Result<()> {
    let mut out = std::io::stdout();
    let body = serde_json::to_string(v)?;
    if framed {
        let _ = writeln!(out, "Content-Length: {}", body.len());
        let _ = writeln!(out);
        let _ = out.write_all(body.as_bytes());
    } else {
        let _ = writeln!(out, "{body}");
    }
    let _ = out.flush();
    Ok(())
}

fn handle(cfg: &Config, index_dir: &PathBuf, req: &Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    match method {
        "initialize" => {
            let proto = req
                .pointer("/params/protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_FALLBACK);
            ok(id, json!({
                "protocolVersion": proto,
                "serverInfo": { "name": "keen", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "tools": {} },
                "instructions": "Read-only hybrid retrieval over the Markdown vault. \
                 Use keen_search to find passages, keen_get to read them, keen_metadata to \
                 discover filterable fields. All tools are read-only; indexing is a CLI action.",
            }))
        }
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({ "tools": tool_defs() })),
        "tools/call" => call_tool(cfg, index_dir, id, req),
        other => err(id, -32601, format!("method not found: {other}")),
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// One MCP tool result carrying the whole payload.
///
/// Exactly one `content` item, and that item is the complete JSON document —
/// the same bytes a CLI caller sees, `notes` included. An earlier version
/// appended a second text item holding only the degradation notes, so a client
/// that displays the last `content` block (or concatenates them into a preview)
/// showed `notes: lexical_or_fallback:wechat` and no hits at all, even though
/// the hits were present in the first item and in `structuredContent`. Notes
/// belong *inside* the payload, where they are already serialized; duplicating
/// them as a sibling block only creates a second, partial view of the answer.
fn text_result(value: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(value).unwrap_or_default() }],
        "structuredContent": value,
        "isError": false,
    })
}

fn call_tool(cfg: &Config, index_dir: &PathBuf, id: Value, req: &Value) -> Value {
    let name = req.pointer("/params/name").and_then(|v| v.as_str()).unwrap_or("");
    let args = req.pointer("/params/arguments").cloned().unwrap_or(json!({}));
    let engine = Engine::new(cfg, index_dir.clone());

    let result: Result<Value> = match name {
        "keen_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            if query.trim().is_empty() {
                Err(anyhow::anyhow!("query is required"))
            } else {
                // Accept both spellings and both shapes: an array (the
                // schema) and a comma-separated string (what a human types).
                // Silently falling back to every collection on a shape
                // mismatch is how a caller ends up searching six collections
                // it explicitly excluded.
                let collections = parse_collections(&args);
                let rerank = args.get("rerank").and_then(|v| v.as_bool());
                engine
                    .search(&SearchRequest {
                        query,
                        collections,
                        limit: args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize,
                        min_score: args
                            .get("min_score")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as f32,
                        filter: args.get("filter").and_then(|v| v.as_str()).map(String::from),
                        context_chunks: args
                            .get("context_chunks")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(1) as usize,
                        rerank,
                        explain: args.get("explain").and_then(|v| v.as_bool()).unwrap_or(false),
                        lex_hints: args
                            .get("lex")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                    })
                    .map(|r: SearchResponse| serde_json::to_value(&r).unwrap_or_default())
            }
        }
        "keen_get" => {
            let ids: Vec<String> = args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let path = args.get("path").and_then(|v| v.as_str());
            if ids.is_empty() && path.is_none() {
                Err(anyhow::anyhow!("either ids or path is required"))
            } else {
                Ok(crate::helpers::get_windowed(
                    cfg,
                    index_dir,
                    ids,
                    path,
                    args.get("from_line").and_then(|v| v.as_u64()).map(|v| v as usize),
                    args.get("max_lines").and_then(|v| v.as_u64()).map(|v| v as usize),
                    &parse_collections(&args),
                ))
            }
        }
        "keen_status" => {
            let stats = engine.status();
            Ok(json!({
                "ok": true,
                "index_dir": index_dir.display().to_string(),
                "vectors_enabled": cfg.vectors_enabled(),
                "reranker_enabled": cfg.reranker.enabled,
                "mechanisms": keen_core::mechanisms::global(cfg),
                "collections": keen_core::mechanisms::collections(cfg, &stats),
            }))
        }
        "keen_doctor" => {
            let mut checks = Vec::new();
            for (n, o, d) in keen_core::provider::probe(cfg) {
                checks.push(json!({ "component": n, "ok": o, "detail": d }));
            }
            for s in engine.status() {
                checks.push(json!({
                    "component": format!("collection:{}", s.name),
                    "ok": s.chunks > 0,
                    "detail": format!("docs={} chunks={} vectors={}", s.docs, s.chunks, s.vectors),
                }));
            }
            let all_ok = checks.iter().all(|c| c["ok"].as_bool().unwrap_or(false));
            Ok(json!({ "ok": all_ok, "checks": checks }))
        }
        "keen_metadata" => Ok(crate::helpers::metadata(cfg, index_dir, &args)),
        other => Err(anyhow::anyhow!("unknown tool `{other}`")),
    };

    match result {
        Ok(v) => ok(id, text_result(&v)),
        Err(e) => {
            // A tool-level failure is reported as an error result, not as a
            // successful call whose body happens to say `ok: false`. MCP
            // clients branch on `isError`; without it a broken query and an
            // empty result are indistinguishable.
            let payload = json!({ "ok": false, "error": format!("{e:#}") });
            let mut r = text_result(&payload);
            r["isError"] = json!(true);
            ok(id, r)
        }
    }
}

/// Read the collection restriction out of tool arguments.
///
/// Both spellings (`collections`, `collection`) and both shapes (array, or a
/// comma-separated string — what a human types into a JSON tool field) are
/// accepted. Accepting only one shape used to mean a caller who passed a string
/// silently got **every** collection, which is the opposite of what they asked
/// for.
fn parse_collections(args: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        for part in s.split(',') {
            let t = part.trim();
            if !t.is_empty() && !out.iter().any(|o| o == t) {
                out.push(t.to_string());
            }
        }
    };
    for key in ["collections", "collection"] {
        match args.get(key) {
            Some(Value::Array(a)) => {
                for x in a {
                    if let Some(s) = x.as_str() {
                        push(s);
                    }
                }
            }
            Some(Value::String(s)) => push(s),
            _ => {}
        }
    }
    out
}

fn tool_defs() -> Value {
    json!([
        {
            "name": "keen_search",
            "description": "Read-only hybrid retrieval over the Markdown memory vault (BM25F + optional vector + optional rerank). Returns ranked passages with path, heading, line range, score breakdown and a snippet. Never writes anything.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Natural language or keyword query." },
                    "collections": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "string" } },
                            { "type": "string" }
                        ],
                        "description": "Restrict to these collections (default: all include_by_default). Accepts an array or a comma-separated string."
                    },
                    "collection": { "type": "string", "description": "Alias of `collections` for a single collection name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 },
                    "min_score": { "type": "number", "description": "Drop results below this normalized score (0..1)." },
                    "filter": { "type": "string", "description": "Metadata filter, e.g. status == 'stable' && tag == 'rust'. Supports == != > >= < <= contains startswith and `field between 'A'..'B'`." },
                    "context_chunks": { "type": "integer", "minimum": 0, "maximum": 3, "default": 1, "description": "Attach this many neighbouring chunks per hit." },
                    "rerank": { "type": "boolean", "description": "Force rerank on/off. Omit to use the configured default." },
                    "explain": { "type": "boolean", "default": false, "description": "Include per-stage score breakdown and routing timings." },
                    "lex": { "type": "array", "items": { "type": "string" }, "description": "Optional explicit lexical sub-queries (caller-supplied query expansion)." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "keen_get",
            "description": "Fetch stored chunk text by chunk id(s) or by vault-relative path with a line window. Read-only.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "path": { "type": "string", "description": "Vault-relative path." },
                    "from_line": { "type": "integer", "minimum": 1, "default": 1 },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 400 }
                }
            }
        },
        {
            "name": "keen_status",
            "description": "Per-collection index snapshot: document/chunk/vector counts, profile hash, build time. Read-only.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "keen_doctor",
            "description": "Health probe: credential readability, provider/reranker configuration, and whether each collection has content. Read-only.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "keen_metadata",
            "description": "Discover which frontmatter fields exist in a collection and their value distribution, so a filter can be written without guessing. Read-only.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "collection": { "type": "string" },
                    "key": { "type": "string", "description": "Optional: only report this key." }
                },
                "required": ["collection"]
            }
        }
    ])
}

#[cfg(test)]
mod result_shape_tests {
    use super::*;

    fn payload() -> Value {
        json!({
            "ok": true,
            "query": "火花",
            "hits": [
                { "chunk_id": "ck_1", "path": "a.md", "line_start": 1, "line_end": 9, "score": 0.9 },
                { "chunk_id": "ck_2", "path": "b.md", "line_start": 3, "line_end": 12, "score": 0.8 }
            ],
            "notes": ["query_cache_hit", "lexical_or_fallback:wechat"],
            "took_ms": 42
        })
    }

    #[test]
    fn a_result_carries_exactly_one_content_block() {
        // The previous shape appended a second text item holding only the
        // degradation notes. A client that renders the last block, or joins
        // them, showed `notes: ...` and lost every hit.
        let r = text_result(&payload());
        let items = r["content"].as_array().expect("content array");
        assert_eq!(items.len(), 1, "one block only, got {items:?}");
        assert_eq!(items[0]["type"], "text");
    }

    #[test]
    fn the_content_block_is_the_complete_payload() {
        let r = text_result(&payload());
        let text = r["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).expect("content[0] must be JSON");
        assert_eq!(parsed, payload(), "content[0] must equal structuredContent");
        assert_eq!(parsed["hits"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["notes"].as_array().unwrap().len(), 2);
        assert_eq!(r["structuredContent"], payload());
    }

    #[test]
    fn hits_keep_path_line_and_score() {
        let r = text_result(&payload());
        let parsed: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        let h = &parsed["hits"][0];
        assert_eq!(h["path"], "a.md");
        assert_eq!(h["line_start"], 1);
        assert_eq!(h["line_end"], 9);
        assert!(h["score"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn the_tool_list_contains_all_five_read_only_tools() {
        let defs = tool_defs();
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["keen_search", "keen_get", "keen_status", "keen_doctor", "keen_metadata"]
        );
        for d in defs.as_array().unwrap() {
            assert_eq!(d["annotations"]["readOnlyHint"], true, "{}", d["name"]);
        }
    }

    #[test]
    fn collections_accepts_array_and_comma_string() {
        // Both shapes must narrow the request; neither may silently widen to
        // every collection.
        let mut args = json!({ "collections": ["wiki", "brain"] });
        assert_eq!(super::parse_collections(&args), vec!["wiki", "brain"]);
        args = json!({ "collections": "wiki,brain" });
        assert_eq!(super::parse_collections(&args), vec!["wiki", "brain"]);
        args = json!({ "collection": "sessions" });
        assert_eq!(super::parse_collections(&args), vec!["sessions"]);
        args = json!({});
        assert!(super::parse_collections(&args).is_empty());
    }
}
