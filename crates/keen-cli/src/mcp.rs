//! stdio MCP server.
//!
//! Five tools, all `readOnlyHint: true`. There is deliberately no tool that can
//! index, write, or mutate anything: indexing is a CLI concern, and an agent
//! must not be able to make the index inconsistent with the vault.
//!
//! Transport: newline-delimited JSON-RPC 2.0, plus `Content-Length` framing for
//! clients that use it. Both are sniffed from the first bytes, so a client's
//! choice is never something the operator has to configure.

use anyhow::{anyhow, bail, Result};
use keen_core::config::{default_config_path, default_index_dir, Config};
use keen_core::model::SearchResponse;
use keen_core::search::{Engine, SearchRequest};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;

/// Protocol revisions this server speaks, newest first. A client asking for
/// one of them gets it echoed; anything else gets the newest.
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The tool names `tools/call` accepts; must match [`tool_defs`].
const TOOL_NAMES: &[&str] = &["keen_search", "keen_get", "keen_status", "keen_doctor", "keen_metadata"];

pub fn serve(argv: &[String]) -> Result<()> {
    let mut config_path = default_config_path();
    let mut index_dir = default_index_dir();
    let mut i = 0usize;
    while i < argv.len() {
        let flag = argv[i].as_str();
        if !matches!(flag, "--config" | "--index-dir") {
            bail!("unknown mcp flag `{flag}`");
        }
        // A missing value used to fall back to the default path silently.
        let value = match argv.get(i + 1) {
            Some(v) if !(v.starts_with("--") && v.len() > 2) => PathBuf::from(v),
            _ => bail!("flag {flag} requires a value"),
        };
        if flag == "--config" {
            config_path = value;
        } else {
            index_dir = value;
        }
        i += 2;
    }
    let cfg = Config::load(&config_path)?;

    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());

    // Sniff the first header line to learn the framing the client chose.
    let first = loop {
        match read_line_lossy(&mut reader)? {
            None => return Ok(()), // clean EOF, no frames
            Some(l) if l.trim().is_empty() => continue,
            Some(l) => break l,
        }
    };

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
        let mut peek = 0usize;
        while let Some(line) = read_line_lossy(&mut reader)? {
            if line.trim().is_empty() {
                break;
            }
            peek += line.len();
            if peek > 4096 {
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
            match read_line_lossy(&mut reader) {
                Ok(None) | Err(_) => break,
                Ok(Some(line)) => line.trim().to_string(),
            }
        };
        if msg.trim().is_empty() {
            continue;
        }
        if let Some(response) = respond(&cfg, &index_dir, &msg) {
            emit(&response, framed)?;
        }
    }
    Ok(())
}

/// Read one line as bytes and decode it lossily. `read_line` fails on invalid
/// UTF-8, and that error used to end the whole server over one bad line.
fn read_line_lossy<R: BufRead>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    if reader.read_until(b'\n', &mut buf)? == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn read_framed<R: BufRead>(reader: &mut R) -> Result<Option<String>> {
    loop {
        let Some(len_line) = read_line_lossy(reader)? else {
            return Ok(None);
        };
        let lower = len_line.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("content-length:") else {
            continue;
        };
        let len: usize = rest.trim().parse().unwrap_or(0);
        // Consume the blank separator if present.
        while let Some(line) = read_line_lossy(reader)? {
            if line.trim().is_empty() {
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

/// Turn one inbound message into at most one reply.
fn respond(cfg: &Config, index_dir: &PathBuf, msg: &str) -> Option<Value> {
    let request: Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(e) => return Some(err(Value::Null, -32700, format!("parse error: {e}"))),
    };
    // A batch (array) or a bare scalar is not a request this server handles.
    // Without this check a batch was silently dropped as a "notification".
    let Some(obj) = request.as_object() else {
        return Some(err(
            Value::Null,
            -32600,
            "invalid request: expected a single JSON-RPC request object (batches are not supported)".into(),
        ));
    };
    // Notifications (no id) get no reply.
    if !obj.contains_key("id") {
        return None;
    }
    Some(handle(cfg, index_dir, &request))
}

/// The protocol revision to answer `initialize` with.
fn negotiate(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_PROTOCOLS.iter().copied().find(|p| *p == r))
        .unwrap_or(SUPPORTED_PROTOCOLS[0])
}

fn handle(cfg: &Config, index_dir: &PathBuf, req: &Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = req.get("method").and_then(|m| m.as_str()) else {
        return err(id, -32600, "invalid request: `method` must be a string".into());
    };
    match method {
        "initialize" => {
            let proto = negotiate(req.pointer("/params/protocolVersion").and_then(|v| v.as_str()));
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
    let Some(name) = req.pointer("/params/name").and_then(|v| v.as_str()) else {
        return err(id, -32602, "invalid params: `name` must be a string".into());
    };
    // An unknown tool is a protocol error, not a failed call of a real tool.
    if !TOOL_NAMES.contains(&name) {
        return err(id, -32602, format!("unknown tool `{name}`"));
    }
    let args = match req.pointer("/params/arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    let result = if args.is_object() {
        run_tool(cfg, index_dir, name, &args)
    } else {
        Err(bad("`arguments` must be an object"))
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

/// Run one known tool. Arguments are checked strictly before anything runs:
/// a wrong JSON type or an out-of-range value is `invalid params`, never a
/// silent fallback to the default (`"limit": "5"` used to return 10 hits).
fn run_tool(cfg: &Config, index_dir: &PathBuf, name: &str, args: &Value) -> Result<Value> {
    let engine = Engine::new(cfg, index_dir.clone());
    match name {
        "keen_search" => {
            let query = opt_str(args, "query")?.unwrap_or("");
            if query.trim().is_empty() {
                return Err(bad("query is required"));
            }
            // Accept both spellings and both shapes: an array (the schema)
            // and a comma-separated string (what a human types). Silently
            // falling back to every collection on a shape mismatch is how a
            // caller ends up searching six collections it explicitly excluded.
            let collections = parse_collections(args)?;
            let limit = opt_uint(args, "limit")?.unwrap_or(cfg.search.limit);
            let context_chunks = opt_uint(args, "context_chunks")?.unwrap_or(cfg.search.context_chunks);
            let min_score = opt_number(args, "min_score")?.map(|v| v as f32).unwrap_or(cfg.search.min_score);
            let lex_hints = opt_str_array(args, "lex")?.unwrap_or_default();
            let filter = opt_str(args, "filter")?.map(String::from);
            let rerank = opt_bool(args, "rerank")?;
            let explain = opt_bool(args, "explain")?.unwrap_or(false);
            crate::helpers::validate_search(limit, context_chunks, min_score, &lex_hints)
                .map_err(|e| bad(format!("{e:#}")))?;
            let r: SearchResponse = engine.search(&SearchRequest {
                query,
                collections,
                limit,
                min_score,
                filter,
                context_chunks,
                rerank,
                explain,
                lex_hints,
            })?;
            Ok(serde_json::to_value(&r)?)
        }
        "keen_get" => {
            let ids = opt_str_array(args, "ids")?.unwrap_or_default();
            let path = opt_str(args, "path")?.filter(|p| !p.trim().is_empty());
            let from_line = opt_uint(args, "from_line")?;
            let max_lines = opt_uint(args, "max_lines")?;
            let collections = parse_collections(args)?;
            let ids = crate::helpers::validate_get(ids, path, from_line, max_lines)
                .map_err(|e| bad(format!("{e:#}")))?;
            crate::helpers::get_windowed(cfg, index_dir, ids, path, from_line, max_lines, &collections)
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
                checks.push(crate::helpers::collection_check(&s));
            }
            let all_ok = checks.iter().all(|c| c["ok"].as_bool().unwrap_or(false));
            Ok(json!({ "ok": all_ok, "checks": checks }))
        }
        "keen_metadata" => {
            let collection = opt_str(args, "collection")?;
            opt_str(args, "key")?;
            if collection.is_none_or(|c| c.trim().is_empty()) {
                return Err(bad("collection is required"));
            }
            crate::helpers::metadata(cfg, index_dir, args)
        }
        other => Err(anyhow!("unknown tool `{other}`")),
    }
}

fn bad(msg: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("invalid params: {msg}")
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// Typed argument accessors: an absent or `null` argument is `None`, a wrong
// JSON type is an `invalid params` error naming the argument.

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(bad(format!("`{key}` must be a string, got {}", kind(other)))),
    }
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(bad(format!("`{key}` must be a boolean, got {}", kind(other)))),
    }
}

fn opt_number(args: &Value, key: &str) -> Result<Option<f64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(other) => Err(bad(format!("`{key}` must be a number, got {}", kind(other)))),
    }
}

/// A non-negative integer. `5.0` counts (JSON Schema `integer` allows it);
/// `5.5` and `-1` do not.
fn opt_uint(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                return Ok(Some(usize::try_from(u).unwrap_or(usize::MAX)));
            }
            match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f >= 0.0 => Ok(Some(f as usize)),
                _ => Err(bad(format!("`{key}` must be a non-negative integer, got {n}"))),
            }
        }
        Some(other) => Err(bad(format!("`{key}` must be an integer, got {}", kind(other)))),
    }
}

fn opt_str_array(args: &Value, key: &str) -> Result<Option<Vec<String>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| bad(format!("`{key}` must be an array of strings, found a {}", kind(x))))
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(other) => Err(bad(format!("`{key}` must be an array of strings, got {}", kind(other)))),
    }
}

/// Read the collection restriction out of tool arguments.
///
/// Both spellings (`collections`, `collection`) and both shapes (array, or a
/// comma-separated string — what a human types into a JSON tool field) are
/// accepted. Accepting only one shape used to mean a caller who passed a string
/// silently got **every** collection, which is the opposite of what they asked
/// for; any other JSON type is an error for the same reason.
fn parse_collections(args: &Value) -> Result<Vec<String>> {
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
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => push(s),
            Some(Value::Array(a)) => {
                for x in a {
                    match x.as_str() {
                        Some(s) => push(s),
                        None => return Err(bad(format!("`{key}` must be a string or an array of strings"))),
                    }
                }
            }
            Some(other) => {
                return Err(bad(format!(
                    "`{key}` must be a string or an array of strings, got {}",
                    kind(other)
                )))
            }
        }
    }
    Ok(out)
}

fn tool_defs() -> Value {
    let collections_schema = json!({
        "oneOf": [
            { "type": "array", "items": { "type": "string" } },
            { "type": "string" }
        ],
        "description": "Restrict to these collections. Accepts an array or a comma-separated string. An unknown name is an error."
    });
    json!([
        {
            "name": "keen_search",
            "description": "Read-only hybrid retrieval over the Markdown memory vault (BM25F + optional vector + optional rerank). Returns ranked passages with path, heading, line range, score breakdown and a snippet. Never writes anything.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Natural language or keyword query." },
                    "collections": collections_schema.clone(),
                    "collection": { "type": "string", "description": "Alias of `collections` for a single collection name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum hits. Default: the configured [search].limit (10 unless configured)." },
                    "min_score": { "type": "number", "minimum": 0, "maximum": 1, "description": "Drop results below this normalized score (0..1). Default: the configured [search].min_score." },
                    "filter": { "type": "string", "description": "Metadata filter, e.g. status == 'stable' && tag == 'rust'. Supports == != > >= < <= contains startswith and `field between 'A'..'B'`." },
                    "context_chunks": { "type": "integer", "minimum": 0, "maximum": 3, "description": "Attach this many neighbouring chunks per hit. Default: the configured [search].context_chunks (1 unless configured)." },
                    "rerank": { "type": "boolean", "description": "Force rerank on/off. Omit to use the configured default." },
                    "explain": { "type": "boolean", "default": false, "description": "Include per-stage score breakdown and routing timings." },
                    "lex": { "type": "array", "items": { "type": "string" }, "maxItems": 8, "description": "Optional explicit lexical sub-queries (caller-supplied query expansion: synonyms, translations, spellings). Each runs as its own BM25F query." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "keen_get",
            "description": "Read-only. Fetch indexed chunks by chunk id(s), or a document by its exact indexed vault-relative path (any other path is not_found). Without a window a path returns its indexed chunks, which overlap. With from_line and/or max_lines (path lookups only) it returns exactly one entry holding the exact lines from_line..from_line+max_lines-1 read from the current source file, clipped to the file (from_line defaults to 1, max_lines to 400, at most 2000), plus `window` {line_start, line_end, total_lines} and `stale: true` when the file changed since it was indexed.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": { "type": "array", "items": { "type": "string" }, "maxItems": 50, "description": "Chunk ids from keen_search hits; duplicates collapse. Ids that do not exist are listed in `missing_ids`; if none exists the call fails with not_found." },
                    "path": { "type": "string", "description": "Exact vault-relative path of an indexed document, as returned in search hits." },
                    "collections": collections_schema,
                    "collection": { "type": "string", "description": "Alias of `collections` for a single collection name. Default: every configured collection." },
                    "from_line": { "type": "integer", "minimum": 1, "description": "Path lookups only: first file line of the window (1-based). Default 1 when max_lines is given." },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Path lookups only: number of file lines in the window. Default 400 when from_line is given." }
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
            "description": "Health probe: credential readability, provider/reranker configuration, and whether each collection is built, readable and has content. Read-only.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "keen_metadata",
            "description": "Discover which frontmatter fields exist in a collection and their value distribution (counts are documents), so a filter can be written without guessing. Read-only.",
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
        assert_eq!(names, TOOL_NAMES.to_vec(), "TOOL_NAMES must match the schemas");
        for d in defs.as_array().unwrap() {
            assert_eq!(d["annotations"]["readOnlyHint"], true, "{}", d["name"]);
        }
        let get = &defs[1]["inputSchema"]["properties"];
        assert_eq!(get["ids"]["maxItems"], 50);
        assert!(get["collections"].is_object() && get["collection"].is_object());
        assert_eq!(defs[0]["inputSchema"]["properties"]["lex"]["maxItems"], 8);
        assert_eq!(defs[4]["inputSchema"]["required"], json!(["collection"]));
    }

    #[test]
    fn collections_accepts_array_and_comma_string() {
        // Both shapes must narrow the request; neither may silently widen to
        // every collection.
        let mut args = json!({ "collections": ["wiki", "brain"] });
        assert_eq!(super::parse_collections(&args).unwrap(), vec!["wiki", "brain"]);
        args = json!({ "collections": "wiki,brain" });
        assert_eq!(super::parse_collections(&args).unwrap(), vec!["wiki", "brain"]);
        args = json!({ "collection": "sessions" });
        assert_eq!(super::parse_collections(&args).unwrap(), vec!["sessions"]);
        args = json!({});
        assert!(super::parse_collections(&args).unwrap().is_empty());
        // Any other shape is an error rather than "every collection".
        assert!(super::parse_collections(&json!({ "collections": 3 })).is_err());
        assert!(super::parse_collections(&json!({ "collections": ["wiki", 3] })).is_err());
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use crate::helpers::testutil::{fixture, index, Fixture};

    fn rpc(f: &Fixture, cfg: &Config, msg: Value) -> Value {
        respond(cfg, &f.index_dir, &msg.to_string()).expect("a reply")
    }

    fn call(f: &Fixture, cfg: &Config, name: &str, args: Value) -> Value {
        rpc(
            f,
            cfg,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": name, "arguments": args } }),
        )
    }

    fn indexed() -> Fixture {
        let files: Vec<(String, String)> = (1..=3)
            .map(|i| (format!("z{i}.md"), format!("# Zebra {i}\n\nzebra stripes number {i} graze here\n")))
            .chain(std::iter::once((
                "long.md".to_string(),
                (1..=30).map(|i| format!("line {i:02} zebra savannah notes\n")).collect(),
            )))
            .collect();
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let f = fixture("mcp", &refs, false);
        index(&f);
        f
    }

    #[test]
    fn jsonrpc_envelope_errors() {
        let f = fixture("rpc", &[], false);
        let cfg = &f.cfg;
        let r = call(&f, cfg, "keen_nosuch", json!({}));
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains("unknown tool `keen_nosuch`"));
        assert_eq!(r["id"], 7);

        let batch = json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]);
        let r = rpc(&f, cfg, batch);
        assert_eq!(r["error"]["code"], -32600, "{r}");
        assert_eq!(r["id"], Value::Null);
        let r = respond(cfg, &f.index_dir, "5").unwrap();
        assert_eq!(r["error"]["code"], -32600);

        let r = rpc(&f, cfg, json!({ "jsonrpc": "2.0", "id": 3 }));
        assert_eq!(r["error"]["code"], -32600, "{r}");
        assert_eq!(r["id"], 3);
        let r = rpc(&f, cfg, json!({ "jsonrpc": "2.0", "id": 4, "method": 12 }));
        assert_eq!(r["error"]["code"], -32600, "{r}");

        let r = respond(cfg, &f.index_dir, "{not json").unwrap();
        assert_eq!(r["error"]["code"], -32700);
        assert!(respond(cfg, &f.index_dir, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        let r = rpc(&f, cfg, json!({ "jsonrpc": "2.0", "id": 5, "method": "nosuch/method" }));
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn initialize_negotiates_the_protocol_version() {
        let f = fixture("init", &[], false);
        let init = |v: Value| {
            rpc(&f, &f.cfg, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": v } }))
                ["result"]["protocolVersion"]
                .clone()
        };
        for v in SUPPORTED_PROTOCOLS {
            assert_eq!(init(json!(v)), json!(v));
        }
        assert_eq!(init(json!("1999-01-01")), "2025-11-25");
        assert_eq!(init(Value::Null), "2025-11-25");
        assert_eq!(init(json!(20250618)), "2025-11-25");
    }

    #[test]
    fn lossy_lines_survive_invalid_utf8() {
        let mut input: &[u8] = b"{\"a\":\xff}\nnext\n";
        let first = read_line_lossy(&mut input).unwrap().unwrap();
        assert!(first.contains('\u{fffd}'));
        assert_eq!(read_line_lossy(&mut input).unwrap().as_deref(), Some("next\n"));
        assert_eq!(read_line_lossy(&mut input).unwrap(), None);
    }

    #[test]
    fn mcp_flags_require_values() {
        let e = serve(&["--config".to_string()]).unwrap_err();
        assert!(format!("{e:#}").contains("--config requires a value"), "{e:#}");
        let e = serve(&["--index-dir".to_string(), "--config".to_string(), "x".to_string()]).unwrap_err();
        assert!(format!("{e:#}").contains("--index-dir requires a value"), "{e:#}");
    }

    #[test]
    fn invalid_params_are_tool_errors() {
        let f = indexed();
        let cfg = &f.cfg;
        let cases: Vec<(&str, Value, &str)> = vec![
            ("keen_search", json!({ "query": "zebra", "limit": "5" }), "limit"),
            ("keen_search", json!({ "query": "zebra", "rerank": "yes" }), "rerank"),
            ("keen_search", json!({ "query": "zebra", "limit": 0 }), "limit"),
            ("keen_search", json!({ "query": "zebra", "limit": 51 }), "limit"),
            ("keen_search", json!({ "query": "zebra", "limit": 2.5 }), "limit"),
            ("keen_search", json!({ "query": "zebra", "context_chunks": -1 }), "context_chunks"),
            ("keen_search", json!({ "query": "zebra", "context_chunks": 4 }), "context_chunks"),
            ("keen_search", json!({ "query": "zebra", "min_score": 2 }), "min_score"),
            ("keen_search", json!({ "query": "zebra", "min_score": "0.5" }), "min_score"),
            ("keen_search", json!({ "query": "zebra", "lex": "a" }), "lex"),
            ("keen_search", json!({ "query": "zebra", "lex": ["a", 1] }), "lex"),
            ("keen_search", json!({ "query": "zebra", "lex": vec!["h"; 9] }), "lex"),
            ("keen_search", json!({ "query": "zebra", "collections": 3 }), "collections"),
            ("keen_search", json!({ "query": 3 }), "query"),
            ("keen_search", json!({}), "query is required"),
            ("keen_get", json!({ "ids": "a" }), "ids"),
            ("keen_get", json!({ "path": "long.md", "max_lines": 0 }), "max_lines"),
            ("keen_get", json!({ "path": "long.md", "max_lines": 2001 }), "max_lines"),
            ("keen_get", json!({ "path": "long.md", "from_line": 0 }), "from_line"),
            ("keen_get", json!({ "ids": (0..51).map(|i| format!("ck_{i}")).collect::<Vec<_>>() }), "ids"),
            ("keen_get", json!({ "ids": ["ck_1"], "from_line": 2 }), "path lookups only"),
            ("keen_get", json!({}), "either ids or path"),
            ("keen_metadata", json!({ "collection": 1 }), "collection"),
            ("keen_metadata", json!({}), "collection is required"),
        ];
        for (tool, args, want) in cases {
            let r = call(&f, cfg, tool, args.clone());
            let res = &r["result"];
            assert_eq!(res["isError"], true, "{tool} {args}: {r}");
            let err = res["structuredContent"]["error"].as_str().unwrap();
            assert!(err.starts_with("invalid params: ") && err.contains(want), "{tool} {args}: {err}");
            assert_eq!(res["structuredContent"]["ok"], false);
            assert_eq!(res["content"].as_array().unwrap().len(), 1);
        }
        // Non-object arguments are invalid params too.
        let r = rpc(&f, cfg, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "keen_status", "arguments": [1] } }));
        assert_eq!(r["result"]["isError"], true, "{r}");
    }

    #[test]
    fn helper_failures_are_tool_errors() {
        let f = indexed();
        let cfg = &f.cfg;
        for (tool, args, want) in [
            ("keen_get", json!({ "path": "nope.md" }), "not_found"),
            ("keen_get", json!({ "path": "../../etc/passwd", "max_lines": 5 }), "not_found"),
            ("keen_get", json!({ "ids": ["ck_nope"] }), "not_found"),
            ("keen_get", json!({ "path": "long.md", "collection": "nosuch" }), "unknown collection `nosuch`"),
            ("keen_metadata", json!({ "collection": "nosuch" }), "unknown collection `nosuch`"),
            ("keen_search", json!({ "query": "zebra", "collections": "nosuch" }), "unknown collection `nosuch`"),
        ] {
            let r = call(&f, cfg, tool, args.clone());
            assert_eq!(r["result"]["isError"], true, "{tool} {args}: {r}");
            let err = r["result"]["structuredContent"]["error"].as_str().unwrap();
            assert!(err.contains(want), "{tool} {args}: {err}");
        }
    }

    #[test]
    fn valid_calls_use_configured_defaults_and_exact_windows() {
        let f = indexed();
        let mut cfg = f.cfg.clone();
        cfg.search.autocut_enabled = false;
        cfg.search.limit = 1;
        let r = call(&f, &cfg, "keen_search", json!({ "query": "zebra" }));
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert_eq!(r["result"]["structuredContent"]["hits"].as_array().unwrap().len(), 1, "{r}");
        let r = call(&f, &cfg, "keen_search", json!({ "query": "zebra", "limit": 5.0, "lex": ["stripes"], "collections": ["wiki"] }));
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert!(r["result"]["structuredContent"]["hits"].as_array().unwrap().len() > 1, "{r}");

        let r = call(&f, &cfg, "keen_get", json!({ "path": "long.md", "from_line": 3, "max_lines": 4, "collections": "wiki" }));
        let v = &r["result"]["structuredContent"];
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert_eq!(v["chunks"].as_array().unwrap().len(), 1);
        assert_eq!(
            v["chunks"][0]["text"],
            "line 03 zebra savannah notes\nline 04 zebra savannah notes\nline 05 zebra savannah notes\nline 06 zebra savannah notes"
        );
        assert_eq!(v["window"]["line_end"], 6);
        assert_eq!(v["stale"], false);

        let r = call(&f, &cfg, "keen_metadata", json!({ "collection": "wiki" }));
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert_eq!(r["result"]["structuredContent"]["documents"], 4);

        let r = call(&f, &cfg, "keen_doctor", json!({}));
        assert_eq!(r["result"]["structuredContent"]["ok"], true, "{r}");
    }
}
