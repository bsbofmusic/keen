//! Transport-level tests: spawn the real `keen mcp` binary over piped stdio and
//! speak newline-delimited JSON-RPC to it, the way an MCP client does.

use keen_core::chunk::ChunkOptions;
use keen_core::writer::{index_collection, IndexMode, IndexPlan};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const TOOLS: [&str; 5] = ["keen_doctor", "keen_get", "keen_metadata", "keen_search", "keen_status"];

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// A temp vault with one offline collection `wiki`, indexed, and the config
/// that points at it. Removed on drop.
struct Env {
    root: PathBuf,
    config: PathBuf,
    index_dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Env {
    fn new() -> Env {
        Self::with_search("")
    }

    /// `search` is appended to the generated config as a `[search]` body.
    fn with_search(search: &str) -> Env {
        Self::with_notes(search, &[])
    }

    /// [`Env::with_search`] plus extra vault notes written before indexing.
    fn with_notes(search: &str, extra: &[(&str, &str)]) -> Env {
        let root = std::env::temp_dir().join(format!(
            "keen-mcp-stdio-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let long: String = (1..=30).map(|i| format!("line {i:02} zebra savannah notes\n")).collect();
        for (rel, body) in [
            ("stable.md", "---\nstatus: stable\ntags: [rust]\n---\n# Zebra stable\n\nzebra stripes graze here\n"),
            ("draft.md", "---\nstatus: draft\n---\n# Zebra draft\n\nzebra herds cross the plain\n"),
            ("quokka.md", "# Quokka\n\nthe quokka is a small smiling animal\n"),
            ("long.md", long.as_str()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            std::fs::write(vault.join(rel), body).unwrap();
        }
        let config = root.join("config.toml");
        let search = if search.is_empty() { String::new() } else { format!("\n[search]\n{search}\n") };
        std::fs::write(
            &config,
            format!(
                "[provider]\nkind = \"none\"\n{search}\n[[collections]]\nname = \"wiki\"\npath = {}\ninclude_by_default = true\n",
                serde_json::json!(vault)
            ),
        )
        .unwrap();
        let index_dir = root.join("idx");
        let db = index_dir.join("collections").join("wiki.sqlite");
        let plan = IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "wiki",
            scan: Default::default(),
            chunk: ChunkOptions { target_chars: 80, overlap_chars: 30, min_chars: 10, ..Default::default() },
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        };
        let report = index_collection(&plan, IndexMode::Manual).unwrap();
        assert_eq!(report.errors, 0, "{:?}", report.first_error);
        Env { root, config, index_dir }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_keen"));
        cmd.arg("mcp").arg("--config").arg(&self.config).arg("--index-dir").arg(&self.index_dir);
        cmd
    }
}

/// A running `keen mcp`. Killed on drop so a failed test leaves no process.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
    stderr: Option<std::process::ChildStderr>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    /// Spawn without any handshake.
    fn spawn(cmd: &mut Command) -> Client {
        Self::spawn_with(cmd, Stdio::inherit())
    }

    /// Spawn with stderr piped, so a test can assert the server printed nothing.
    fn spawn_captured(cmd: &mut Command) -> Client {
        Self::spawn_with(cmd, Stdio::piped())
    }

    fn spawn_with(cmd: &mut Command, err: Stdio) -> Client {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(err)
            .spawn()
            .expect("spawn keen mcp");
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if line.map(|l| tx.send(l)).is_err() {
                    break;
                }
            }
        });
        Client { child, stdin, lines, next_id: 1, stderr }
    }

    /// Everything the server wrote to stderr so far.
    fn stderr_text(&mut self) -> String {
        let mut out = String::new();
        if let Some(mut e) = self.stderr.take() {
            std::io::Read::read_to_string(&mut e, &mut out).unwrap();
        }
        out
    }

    /// Spawn and complete the initialize handshake.
    fn start(env: &Env) -> Client {
        let mut c = Client::spawn(&mut env.command());
        c.initialize("2025-06-18");
        c
    }

    fn initialize(&mut self, version: &str) -> Value {
        let r = self.request(
            "initialize",
            json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        r
    }

    fn send_raw(&mut self, line: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, msg: &Value) {
        self.send_raw(msg.to_string().as_bytes());
    }

    /// Next line from the server, parsed. Panics on timeout or EOF.
    fn recv(&mut self) -> Value {
        match self.lines.recv_timeout(TIMEOUT) {
            Ok(l) => serde_json::from_str(&l).unwrap_or_else(|e| panic!("server wrote non-JSON {l:?}: {e}")),
            Err(RecvTimeoutError::Timeout) => panic!("no reply within {TIMEOUT:?}"),
            Err(RecvTimeoutError::Disconnected) => panic!("server closed stdout"),
        }
    }

    /// Whether the server writes anything within `wait`.
    fn silent_for(&mut self, wait: Duration) -> bool {
        matches!(self.lines.recv_timeout(wait), Err(RecvTimeoutError::Timeout))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let reply = self.recv();
        assert_eq!(reply["id"], id, "reply for another request: {reply}");
        reply
    }

    /// `tools/call` that must reach the tool: returns its `result`.
    fn call(&mut self, tool: &str, args: Value) -> Value {
        let reply = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        assert!(reply.get("error").is_none(), "{tool} {args}: protocol error {reply}");
        reply["result"].clone()
    }

    /// Close stdin and wait for the process to exit.
    fn finish(&mut self) -> std::process::ExitStatus {
        self.stdin = None;
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "keen mcp did not exit after stdin EOF");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The payload of a successful tool result, after checking its shape: exactly
/// one text block that is the complete JSON document, mirrored in
/// `structuredContent`.
fn payload(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content.len(), 1, "one block only: {result}");
    assert_eq!(content[0]["type"], "text");
    let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).expect("content[0] is JSON");
    assert_eq!(text, result["structuredContent"], "content[0] must equal structuredContent");
    text
}

/// The `error` of a failed tool result, after checking its shape.
fn tool_error(result: &Value) -> String {
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["content"].as_array().map(Vec::len), Some(1), "{result}");
    assert_eq!(result["structuredContent"]["ok"], false, "{result}");
    let error = result["structuredContent"]["error"].as_str().expect("error text").to_string();
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, result["structuredContent"]);
    error
}

fn hit_paths(payload: &Value) -> Vec<&str> {
    payload["hits"].as_array().expect("hits").iter().map(|h| h["path"].as_str().unwrap()).collect()
}

fn notes_of(payload: &Value) -> Vec<String> {
    payload["notes"]
        .as_array()
        .expect("notes")
        .iter()
        .map(|n| n.as_str().unwrap_or_default().to_string())
        .collect()
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// Whether nobody holds the collection's sync lock right now.
fn lock_is_free(path: &std::path::Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(|f| f.try_lock().is_ok())
        .unwrap_or(false)
}

/// `(pid, state)` of every process whose parent is `parent`.
#[cfg(target_os = "linux")]
fn procs_of(parent: u32) -> Vec<(u32, char)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return out };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        // `pid (comm) state ppid ...`; comm may itself contain spaces and parens.
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next().and_then(|s| s.chars().next()) else { continue };
        let Some(ppid) = fields.next().and_then(|p| p.parse::<u32>().ok()) else { continue };
        if ppid == parent {
            out.push((pid, state));
        }
    }
    out
}

/// Wait until `<collection>.sqlite.sync` no longer advertises work in flight.
/// A child publishes its final stamp just before it releases the lock, and every
/// stamp write truncates the file first, so a settled stamp also has to come
/// with a free lock: an empty read is a write in flight, not a finished refresh.
fn wait_for_settled_stamp(index_dir: &std::path::Path) {
    let stamp = index_dir.join("collections/wiki.sqlite.sync");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(&stamp).unwrap_or_default();
        let in_flight = text.is_empty() || text.starts_with("running:") || text.starts_with("spawning:");
        if !in_flight && lock_is_free(&stamp) {
            return;
        }
        assert!(Instant::now() < deadline, "the background refresh never settled: {text}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn initialize_negotiates_the_protocol_version() {
    let env = Env::new();
    for (asked, want) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        // An unknown revision gets the newest one with an initialize handshake.
        ("1999-01-01", "2025-11-25"),
    ] {
        let mut c = Client::spawn(&mut env.command());
        let r = c.initialize(asked);
        assert_eq!(r["result"]["protocolVersion"], want, "asked {asked}: {r}");
        assert_eq!(r["result"]["serverInfo"]["name"], "keen");
        assert_eq!(r["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(r["result"]["capabilities"]["tools"].is_object(), "{r}");
        assert!(r["result"]["instructions"].as_str().unwrap().contains("keen_search"));
        // The negotiated session is usable.
        assert_eq!(payload(&c.call("keen_status", json!({})))["ok"], true);
    }
}

#[test]
fn tools_list_is_exactly_the_five_read_only_tools_with_bounded_schemas() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let r = c.request("tools/list", json!({}));
    let tools = r["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, TOOLS);
    for t in tools {
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{}", t["name"]);
        assert_eq!(t["annotations"]["destructiveHint"], false, "{}", t["name"]);
        assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        assert_eq!(t["inputSchema"]["additionalProperties"], false, "{}", t["name"]);
        assert!(t["description"].as_str().unwrap().contains("Read-only") || t["description"].as_str().unwrap().contains("Never writes"));
    }
    let schema = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"].clone();

    let search = schema("keen_search");
    let p = &search["properties"];
    assert_eq!(search["required"], json!(["query"]));
    assert_eq!((&p["limit"]["minimum"], &p["limit"]["maximum"]), (&json!(1), &json!(50)));
    assert_eq!((&p["context_chunks"]["minimum"], &p["context_chunks"]["maximum"]), (&json!(0), &json!(3)));
    assert_eq!((&p["min_score"]["minimum"], &p["min_score"]["maximum"]), (&json!(0), &json!(1)));
    assert_eq!(p["lex"]["maxItems"], 8);
    assert_eq!(p["query"]["type"], "string");
    assert_eq!(p["rerank"]["type"], "boolean");
    assert!(p["collections"].is_object() && p["collection"].is_object() && p["filter"].is_object());

    let get = schema("keen_get");
    let p = &get["properties"];
    assert_eq!(p["ids"]["maxItems"], 50);
    assert_eq!(p["from_line"]["minimum"], 1);
    assert_eq!((&p["max_lines"]["minimum"], &p["max_lines"]["maximum"]), (&json!(1), &json!(2000)));

    assert_eq!(schema("keen_metadata")["required"], json!(["collection"]));
    assert_eq!(schema("keen_status")["properties"], json!({}));
    assert_eq!(schema("keen_doctor")["properties"], json!({}));
}

#[test]
fn every_tool_succeeds_with_one_block_and_structured_content() {
    let env = Env::new();
    let mut c = Client::start(&env);

    let search = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    let hits = search["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "{search}");
    assert!(hits[0]["path"].is_string() && hits[0]["line_start"].is_number() && hits[0]["score"].is_number());

    let chunk_id = hits[0]["chunk_id"].as_str().unwrap();
    let get = payload(&c.call("keen_get", json!({ "ids": [chunk_id] })));
    assert_eq!(get["ok"], true);
    assert_eq!(get["chunks"].as_array().unwrap().len(), 1);

    let status = payload(&c.call("keen_status", json!({})));
    assert_eq!(status["ok"], true);
    assert_eq!(status["vector_backend"], "turso");
    assert_eq!(status["collections"][0]["name"], "wiki");
    assert_eq!(status["collections"][0]["vector_backend"], "turso");

    let doctor = payload(&c.call("keen_doctor", json!({})));
    assert_eq!(doctor["ok"], true, "{doctor}");

    let meta = payload(&c.call("keen_metadata", json!({ "collection": "wiki" })));
    assert_eq!(meta["documents"], 4);
    let status_field = meta["fields"]["status"].as_array().unwrap();
    assert_eq!(status_field.len(), 2, "stable and draft: {meta}");
    let only = payload(&c.call("keen_metadata", json!({ "collection": " wiki ", "key": "status" })));
    assert_eq!(only["fields"], json!({ "status": status_field }));

    // `null` means "not given", as it always has.
    let r = c.call("keen_search", json!({ "query": "zebra", "limit": null, "rerank": null, "lex": null }));
    assert!(!hit_paths(&payload(&r)).is_empty());
}

#[test]
fn offline_health_tracks_unreadable_notes_without_a_model_backlog() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let file = env.root.join("vault/draft.md");
    for (body, expected) in [(&[0xff][..], "degraded"), (b"Repaired draft", "ok")] {
        std::fs::write(&file, body).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_keen")).arg("index")
            .arg("--config").arg(&env.config).arg("--index-dir").arg(&env.index_dir).output().unwrap();
        assert_eq!(result.status.success(), expected == "ok", "{result:?}");
        let health = payload(&c.call("keen_doctor", json!({})));
        assert_eq!(health["status"], expected, "{health}");
        let stats = payload(&c.call("keen_status", json!({})));
        assert_eq!(stats["collections"][0]["failed_documents"], usize::from(expected != "ok"));
        assert_eq!(stats["collections"][0]["vectors_pending"], 0);
    }
}

#[test]
fn inactive_embedding_credentials_do_not_break_offline_health() {
    let env = Env::new();
    let cfg = std::fs::read_to_string(&env.config).unwrap();
    let key = json!(env.root.join("unused.key"));
    for provider in ["kind = 'none'", "kind = 'openai-compatible'\nmodel = 'unused'\nbase_url = 'http://127.0.0.1:9'"] {
        let cfg = cfg.replace("kind = \"none\"", &format!("{provider}\napi_key_file = {key}"));
        std::fs::write(&env.config, format!("{cfg}\nembed = false\n")).unwrap();
        let mut c = Client::start(&env);
        let health = payload(&c.call("keen_doctor", json!({})));
        assert_eq!(health["status"], "ok", "{health}");
        let status = payload(&c.call("keen_status", json!({})));
        assert!(status["capabilities"].as_array().unwrap().iter().any(|v|
            v["name"] == "vectors" && v["state"] == "off"));
    }
}

#[test]
fn status_and_doctor_accept_omitted_or_empty_arguments_but_reject_null() {
    let env = Env::new();
    let mut c = Client::start(&env);
    for tool in ["keen_status", "keen_doctor"] {
        for params in [json!({ "name": tool }), json!({ "name": tool, "arguments": {} })] {
            let reply = c.request("tools/call", params);
            assert!(reply.get("error").is_none(), "{tool}: {reply}");
            assert_eq!(payload(&reply["result"])["ok"], true, "{tool}");
        }
        let reply = c.request("tools/call", json!({ "name": tool, "arguments": null }));
        assert_eq!(reply["error"]["code"], -32602, "{tool}: {reply}");
    }
}

#[test]
fn help_after_forwarded_arguments_is_successful() {
    let env = Env::new();
    let out = env.command().arg("--help").output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(out.stderr.is_empty());
    assert!(String::from_utf8(out.stdout).unwrap().contains("--index-dir"));
}

#[test]
fn every_tool_rejects_unknown_arguments_with_a_structured_error() {
    let env = Env::new();
    let mut c = Client::start(&env);
    for (tool, args, unknown) in [
        ("keen_metadata", json!({ "collection": "wiki", "keys": null }), "keys"),
        ("keen_get", json!({ "path": "long.md", "line_start": 3 }), "line_start"),
        ("keen_search", json!({ "query": "zebra", "top_k": 2 }), "top_k"),
        ("keen_status", json!({ "collection": "wiki" }), "collection"),
        ("keen_doctor", json!({ "verbose": true }), "verbose"),
    ] {
        let error = tool_error(&c.call(tool, args));
        assert!(error.starts_with("invalid params: ") && error.contains(unknown), "{tool}: {error}");
    }
}

#[test]
fn empty_collections_never_expand_to_default_reads_or_model_calls() {
    use keen_core::{schema, vector};
    let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let url = format!("http://{}", endpoint.local_addr().unwrap());
    let env = Env::with_search(&format!(
        "auto_sync = false\n[reranker]\nbase_url = '{url}'\nmodel = 'rank'\ntimeout_secs = 1"
    ));
    let provider = format!(
        "kind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'embed'\nnative_dims = 8\nquery_timeout_secs = 1"
    );
    let cfg = std::fs::read_to_string(&env.config).unwrap();
    std::fs::write(&env.config, cfg.replace("kind = \"none\"", &provider)).unwrap();
    // A compatible vector makes the default collection eligible for query embedding.
    let db = schema::open_rw(&env.index_dir.join("collections/wiki.sqlite"), 8, "int8").unwrap();
    let profile = schema::profile_hash("openai-compatible", "embed", 8, "int8");
    schema::upsert_meta(&db, "profile_hash", &profile).unwrap();
    vector::write_embeddings(&db, 8, "int8", &[(1, vec![1.0; 8])]).unwrap();
    drop(db);

    let mut c = Client::start(&env);
    for (tool, args) in [
        ("keen_search", json!({ "query": "zebra", "collections": [], "rerank": true })),
        ("keen_search", json!({ "query": "zebra", "collection": " , ", "rerank": true })),
        ("keen_get", json!({ "path": "stable.md", "collections": [] })),
    ] {
        let result = c.call(tool, args);
        assert_eq!(endpoint.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(tool_error(&result), "invalid params: collections must name at least one collection");
    }
}

#[test]
fn invalid_arguments_are_tool_errors_not_empty_results() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let cases: Vec<(&str, Value, &str)> = vec![
        ("keen_search", json!({ "query": "zebra", "limit": "5" }), "limit"),
        ("keen_search", json!({ "query": "zebra", "limit": 0 }), "limit must be between 1 and 50"),
        ("keen_search", json!({ "query": "zebra", "limit": 51 }), "limit must be between 1 and 50"),
        ("keen_search", json!({ "query": "zebra", "limit": 2.5 }), "limit"),
        ("keen_search", json!({ "query": "zebra", "limit": -1 }), "limit"),
        ("keen_search", json!({ "query": "zebra", "rerank": "yes" }), "rerank"),
        ("keen_search", json!({ "query": "zebra", "explain": 1 }), "explain"),
        ("keen_search", json!({ "query": "zebra", "context_chunks": -1 }), "context_chunks"),
        ("keen_search", json!({ "query": "zebra", "context_chunks": 4 }), "context_chunks must be between 0 and 3"),
        ("keen_search", json!({ "query": "zebra", "min_score": 2 }), "min_score must be between 0.0 and 1.0"),
        ("keen_search", json!({ "query": "zebra", "min_score": -0.1 }), "min_score must be between 0.0 and 1.0"),
        ("keen_search", json!({ "query": "zebra", "min_score": "0.5" }), "min_score"),
        ("keen_search", json!({ "query": "zebra", "lex": "a" }), "lex"),
        ("keen_search", json!({ "query": "zebra", "lex": ["a", 1] }), "lex"),
        ("keen_search", json!({ "query": "zebra", "lex": vec!["h"; 9] }), "at most 8 lex hints"),
        ("keen_search", json!({ "query": "字".repeat(683) }), "query must be at most 2048 bytes, got 2049"),
        ("keen_search", json!({ "query": "zebra", "lex": ["a", "词".repeat(171)] }), "lex hint 1 must be at most 512 bytes, got 513"),
        ("keen_search", json!({ "query": "zebra", "collections": 3 }), "collections"),
        ("keen_search", json!({ "query": "zebra", "collections": ["wiki", 3] }), "collections"),
        ("keen_search", json!({ "query": "zebra", "collection": {} }), "collection"),
        ("keen_search", json!({ "query": "zebra", "filter": 1 }), "filter"),
        ("keen_search", json!({ "query": 3 }), "query"),
        ("keen_search", json!({}), "query is required"),
        ("keen_search", json!({ "query": "  " }), "query is required"),
        ("keen_get", json!({ "ids": "a" }), "ids"),
        ("keen_get", json!({ "path": 1 }), "path"),
        ("keen_get", json!({ "path": "long.md", "max_lines": 0 }), "max_lines must be between 1 and 2000"),
        ("keen_get", json!({ "path": "long.md", "max_lines": 2001 }), "max_lines must be between 1 and 2000"),
        ("keen_get", json!({ "path": "long.md", "from_line": 0 }), "from_line must be >= 1"),
        ("keen_get", json!({ "path": "long.md", "from_line": "2" }), "from_line"),
        ("keen_get", json!({ "ids": (0..51).map(|i| format!("ck_{i}")).collect::<Vec<_>>() }), "at most 50 distinct ids"),
        ("keen_get", json!({ "ids": ["ck_1"], "from_line": 2 }), "path lookups only"),
        ("keen_get", json!({ "ids": ["ck_1"], "path": "long.md" }), "either ids or path, not both"),
        ("keen_get", json!({}), "either ids or path"),
        ("keen_get", json!({ "ids": [" "], "path": " ", "collection": "nosuch" }), "either ids or path"),
        ("keen_metadata", json!({ "collection": 1 }), "collection"),
        ("keen_metadata", json!({ "collection": "wiki", "key": 1 }), "key"),
        ("keen_metadata", json!({}), "collection is required"),
        ("keen_metadata", json!({ "collection": "" }), "collection is required"),
        ("keen_metadata", json!({ "collection": "  " }), "collection is required"),
    ];
    for (tool, args, want) in cases {
        let error = tool_error(&c.call(tool, args.clone()));
        assert!(error.starts_with("invalid params: "), "{tool} {args}: {error}");
        assert!(error.contains(want), "{tool} {args}: wanted `{want}` in `{error}`");
    }
    // The server is still serving after every refusal.
    assert_eq!(payload(&c.call("keen_status", json!({})))["ok"], true);
}

#[test]
fn a_wrong_type_names_the_argument() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let error = tool_error(&c.call("keen_search", json!({ "query": "zebra", "limit": "5" })));
    assert!(error.starts_with("invalid params: limit: "), "{error}");
    let error = tool_error(&c.call("keen_search", json!({ "query": "zebra", "collections": 3 })));
    assert!(error.contains("collections: ") && error.contains("a string or an array of strings"), "{error}");
}

#[test]
fn lookups_that_find_nothing_are_tool_errors() {
    let env = Env::new();
    let mut c = Client::start(&env);
    for (tool, args, want) in [
        ("keen_get", json!({ "path": "nope.md" }), "not_found"),
        ("keen_get", json!({ "path": "../../etc/passwd" }), "not_found"),
        ("keen_get", json!({ "path": "../../etc/passwd", "max_lines": 5 }), "not_found"),
        ("keen_get", json!({ "path": "/etc/passwd" }), "not_found"),
        ("keen_get", json!({ "ids": ["ck_nope"] }), "not_found"),
        ("keen_get", json!({ "path": "long.md", "collection": "nosuch" }), "unknown collection `nosuch`"),
        ("keen_metadata", json!({ "collection": "nosuch" }), "unknown collection `nosuch`"),
        ("keen_search", json!({ "query": "zebra", "collections": "nosuch" }), "unknown collection `nosuch`"),
        ("keen_search", json!({ "query": "zebra", "collection": ["nosuch"] }), "unknown collection `nosuch`"),
        ("keen_search", json!({ "query": "zebra", "filter": "status ==" }), ""),
    ] {
        let error = tool_error(&c.call(tool, args.clone()));
        assert!(error.contains(want) && !error.is_empty(), "{tool} {args}: {error}");
        assert!(!error.starts_with("invalid params: "), "{tool} {args}: {error}");
    }
}

#[test]
fn an_unknown_tool_is_a_protocol_error() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let r = c.request("tools/call", json!({ "name": "keen_nosuch", "arguments": {} }));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(r.get("result").is_none());
    // Still serving.
    assert_eq!(payload(&c.call("keen_status", json!({})))["ok"], true);
}

#[test]
fn a_filter_narrows_the_search() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let all = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    let all_paths = hit_paths(&all);
    assert!(all_paths.contains(&"stable.md") && all_paths.contains(&"draft.md"), "{all_paths:?}");

    let stable = payload(&c.call("keen_search", json!({ "query": "zebra", "filter": "status == 'stable'" })));
    assert_eq!(hit_paths(&stable).iter().copied().collect::<std::collections::BTreeSet<_>>(), ["stable.md"].into());

    let draft = payload(&c.call("keen_search", json!({ "query": "zebra", "collection": "wiki", "filter": "status == 'draft'" })));
    assert_eq!(hit_paths(&draft).iter().copied().collect::<std::collections::BTreeSet<_>>(), ["draft.md"].into());
}

#[test]
fn lex_hints_recall_what_the_query_alone_misses() {
    let env = Env::new();
    let mut c = Client::start(&env);
    // No note says "marsupial"; one says "quokka".
    let alone = payload(&c.call("keen_search", json!({ "query": "marsupial" })));
    assert!(!hit_paths(&alone).contains(&"quokka.md"), "{alone}");
    let hinted = payload(&c.call("keen_search", json!({ "query": "marsupial", "lex": ["quokka"] })));
    assert!(hit_paths(&hinted).contains(&"quokka.md"), "{hinted}");
}

#[test]
fn a_path_window_returns_exactly_those_lines() {
    let env = Env::new();
    let mut c = Client::start(&env);
    let r = payload(&c.call("keen_get", json!({ "path": "long.md", "from_line": 3, "max_lines": 4, "collections": "wiki" })));
    let chunks = r["chunks"].as_array().unwrap();
    assert_eq!(chunks.len(), 1, "{r}");
    assert_eq!(
        chunks[0]["text"],
        "line 03 zebra savannah notes\nline 04 zebra savannah notes\nline 05 zebra savannah notes\nline 06 zebra savannah notes"
    );
    assert_eq!((&r["window"]["line_start"], &r["window"]["line_end"], &r["window"]["total_lines"]), (&json!(3), &json!(6), &json!(30)));
    assert_eq!(r["stale"], false);
    // A whole number written as a float is still an integer.
    let r = payload(&c.call("keen_get", json!({ "path": "long.md", "from_line": 29.0, "max_lines": 5.0 })));
    assert_eq!((&r["window"]["line_start"], &r["window"]["line_end"]), (&json!(29), &json!(30)));
}

#[test]
fn mcp_search_view_files_and_get_max_bytes() {
    // Chinese prose so a byte cap is exercised with three-byte characters.
    let zh: String = (1..=40)
        .map(|i| format!("第{i}行：中文笔记用于检验严格字节预算与断点续读。\n"))
        .collect();
    let body_a = format!("# 甲笔记\n\n{zh}");
    let body_b = format!("# 乙笔记\n\n{zh}");
    let env = Env::with_notes("", &[("zh_a.md", body_a.as_str()), ("zh_b.md", body_b.as_str())]);
    let mut c = Client::start(&env);

    // --- view = files ---------------------------------------------------
    let files = payload(&c.call("keen_search", json!({ "query": "中文", "view": "files", "limit": 10 })));
    assert_eq!(files["view"], "files", "{files}");
    assert!(files.get("hits").is_none(), "the files view must not emit hits: {files}");
    let arr = files["files"].as_array().expect("files array");
    assert!(!arr.is_empty(), "the files view must list the matching files: {files}");
    for f in arr {
        assert!(f["collection"].is_string() && f["path"].is_string(), "{f}");
        assert!(f.get("snippet").is_none(), "a file entry carries no snippet: {f}");
    }

    // --- an unknown view is a tool error naming the bad value -----------
    let invalid = c.call("keen_search", json!({ "query": "zebra", "view": "invalid" }));
    assert_eq!(invalid["isError"], true, "{invalid}");
    let msg = tool_error(&invalid);
    assert!(msg.contains("invalid params"), "must be an invalid-params error: {msg}");
    assert!(msg.contains("view"), "{msg}");

    // --- keen_get with a max_bytes cap, then resume ---------------------
    // Chunk ids come from search hits (path-mode chunks carry no id).
    let hits = payload(&c.call("keen_search", json!({ "query": "中文", "limit": 10 })));
    let id_for = |path_name: &str| -> String {
        hits["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["path"] == path_name)
            .unwrap_or_else(|| panic!("no hit for {path_name}: {hits}"))["chunk_id"]
            .as_str()
            .expect("a chunk id")
            .to_string()
    };
    let id1 = id_for("zh_a.md");
    let id2 = id_for("zh_b.md");
    let joined = vec![id1.clone(), id2.clone()];

    let one_len = serde_json::to_vec(&payload(&c.call("keen_get", json!({ "ids": [id1.clone()] })))).unwrap().len();
    let both_len = serde_json::to_vec(&payload(&c.call("keen_get", json!({ "ids": joined.clone() })))).unwrap().len();
    assert!(both_len > one_len, "two chunks must be bigger than one: {both_len} vs {one_len}");
    let cap = both_len - 40;
    assert!(cap > one_len, "the cap must still fit a single chunk: {cap} vs {one_len}");
    assert!(cap < both_len, "the cap must be below the two-chunk payload: {cap} vs {both_len}");

    let capped = payload(&c.call("keen_get", json!({ "ids": joined.clone(), "max_bytes": cap })));
    // The real compact UTF-8 length of the logical payload is within the budget.
    let ser_len = serde_json::to_vec(&capped).unwrap().len();
    assert!(ser_len <= cap, "payload is {ser_len} bytes, over the {cap}-byte cap: {capped}");
    assert_eq!(capped["truncated"], true, "{capped}");
    let next_id = capped["next_id"].as_str().expect("a resume cursor").to_string();
    assert_eq!(next_id, id2, "the cursor points at the chunk that did not fit: {capped}");

    // Resume from the cursor and confirm the second chunk now arrives.
    let resumed = payload(&c.call("keen_get", json!({ "ids": [next_id.clone()], "max_bytes": cap })));
    assert_eq!(resumed["chunks"][0]["chunk_id"], next_id.as_str(), "{resumed}");
    assert!(
        resumed["chunks"][0]["text"].as_str().map(|t| !t.is_empty()).unwrap_or(false),
        "the resumed chunk carries its text: {resumed}"
    );

    // --- max_bytes = 0 is a tool error ---------------------------------
    let zero = c.call("keen_get", json!({ "ids": joined, "max_bytes": 0 }));
    assert_eq!(zero["isError"], true, "{zero}");
    let zmsg = tool_error(&zero);
    assert!(zmsg.contains("max_bytes"), "must name max_bytes: {zmsg}");
}

#[test]
fn configured_search_defaults_apply_and_a_float_integer_is_accepted() {
    let env = Env::new();
    let mut config = std::fs::read_to_string(&env.config).unwrap();
    config.push_str("\n[search]\nfull_blood = false\nlimit = 1\nautocut_enabled = false\n");
    std::fs::write(&env.config, config).unwrap();
    let mut c = Client::start(&env);
    let r = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    let r = payload(&c.call("keen_search", json!({ "query": "zebra", "limit": 5.0 })));
    assert!(r["hits"].as_array().unwrap().len() > 1, "{r}");
}

#[test]
fn a_notification_gets_no_reply() {
    let env = Env::new();
    let mut c = Client::spawn(&mut env.command());
    c.initialize("2025-06-18");
    // Another notification, then a request: the next line must be the reply
    // to the request, nothing in between.
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 99 } }));
    c.send(&json!({ "jsonrpc": "2.0", "id": 41, "method": "ping" }));
    let reply = c.recv();
    assert_eq!(reply["id"], 41, "{reply}");
    assert_eq!(reply["result"], json!({}));
    assert!(c.silent_for(Duration::from_millis(300)));
}

#[test]
fn pipelined_requests_are_all_answered_before_the_process_exits() {
    let env = Env::new();
    let mut c = Client::spawn(&mut env.command());
    c.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } } }));
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    c.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    c.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "keen_search", "arguments": { "query": "zebra" } } }));
    c.send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }));
    c.stdin = None; // EOF straight after the last request, as `printf ... | keen mcp` does
    let mut seen: Vec<u64> = (0..4).map(|_| c.recv()["id"].as_u64().unwrap()).collect();
    seen.sort();
    assert_eq!(seen, [1, 2, 3, 4]);
    assert!(c.finish().success());
}

#[test]
fn the_process_exits_zero_on_stdin_eof() {
    let env = Env::new();
    let mut c = Client::start(&env);
    assert_eq!(payload(&c.call("keen_status", json!({})))["ok"], true);
    let status = c.finish();
    assert_eq!(status.code(), Some(0), "{status:?}");
}

#[test]
fn closing_stdin_before_any_message_is_a_clean_exit() {
    let env = Env::new();
    let mut c = Client::spawn(&mut env.command());
    assert_eq!(c.finish().code(), Some(0));
}

#[test]
fn a_malformed_line_does_not_end_the_session() {
    let env = Env::new();
    let mut c = Client::start(&env);
    c.send_raw(b"{ this is not json");
    c.send_raw(b"\xff\xfe not utf-8 \xc3\x28");
    c.send_raw(b"");
    assert_eq!(payload(&c.call("keen_status", json!({})))["ok"], true);
}

#[test]
fn a_bad_config_path_exits_nonzero_with_the_error_on_stderr() {
    let env = Env::new();
    let missing = env.root.join("nope").join("config.toml");
    let out = Command::new(env!("CARGO_BIN_EXE_keen"))
        .args(["mcp", "--config"])
        .arg(&missing)
        .arg("--index-dir")
        .arg(&env.index_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "stdout is the protocol channel: {:?}", String::from_utf8_lossy(&out.stdout));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nope") && stderr.contains("config.toml"), "{stderr}");
}

#[test]
fn unknown_flags_and_missing_values_are_errors() {
    for args in [
        vec!["--bogus"],
        vec!["--config"],
        vec!["--index-dir", "--config", "x"],
        vec!["extra-positional"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_keen"))
            .arg("mcp")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn mcp_search_supports_mode_and_full_blood_and_rejects_conflicts() {
    let env = Env::with_search("auto_sync = false\n[[collections]]\nname = 'old'\npath = 'unused'");
    rusqlite::Connection::open(env.index_dir.join("collections/old.sqlite")).unwrap()
        .execute_batch("PRAGMA application_id = 0x4B45454E").unwrap();
    let mut c = Client::start(&env);

    // Status and doctor expose version + full_blood + switches parity with the CLI.
    let st = payload(&c.call("keen_status", json!({})));
    assert_eq!(st["version"], env!("CARGO_PKG_VERSION"), "{st}");
    assert_eq!(st["full_blood"], true, "{st}");
    assert!(st["switches"].as_array().unwrap().len() >= 18, "{st}");
    let doc = payload(&c.call("keen_doctor", json!({})));
    assert_eq!(doc["version"], env!("CARGO_PKG_VERSION"), "{doc}");

    // An unreadable index is a tool error on its own, but a warning alongside a healthy hit.
    let err = tool_error(&c.call("keen_search", json!({ "query": "zebra", "mode": "lexical", "collection": "old" })));
    assert!(err.contains("collection_unavailable:old") && err.contains("fresh index directory"), "{err}");
    let lex = payload(&c.call(
        "keen_search",
        json!({ "query": "zebra", "mode": "lexical", "collections": ["old", "wiki"], "explain": true }),
    ));
    assert_eq!(lex["routing"]["mode"], "lexical", "{lex}");
    assert_eq!(lex["hits"][0]["collection"], "wiki", "{lex}");
    assert!(notes_of(&lex).iter().any(|n| n.starts_with("collection_unavailable:old")), "{lex}");

    // Per-call full_blood override works.
    let fb_off = payload(&c.call(
        "keen_search",
        json!({ "query": "zebra", "full_blood": false, "explain": true }),
    ));
    assert_eq!(fb_off["routing"]["full_blood"], false, "{fb_off}");

    // Conflicting mode=lexical + rerank=true and unknown mode are explicit tool errors.
    let conflict = c.call(
        "keen_search",
        json!({ "query": "zebra", "mode": "lexical", "rerank": true }),
    );
    assert_eq!(conflict["isError"], true, "{conflict}");
    let bogus = c.call("keen_search", json!({ "query": "zebra", "mode": "turbo" }));
    assert_eq!(bogus["isError"], true, "{bogus}");
}

#[test]
fn mcp_search_detaches_one_background_refresh_and_keeps_stdio_clean() {
    let env = Env::with_search("auto_sync_cooldown_secs = 0");
    let mut c = Client::spawn_captured(&mut env.command());
    c.initialize("2025-11-25");

    // A note written after the server started, without calling `keen index`.
    std::fs::write(
        env.root.join("vault/fresh_mcp.md"),
        "# Cobalt Beacon\n\nCobalt beacon links directly to [[stable]].\n",
    )
    .unwrap();

    // The answer comes from the index as it was, immediately, and the notes say
    // a detached refresh was started.
    let first = payload(&c.call("keen_search", json!({ "query": "Cobalt Beacon" })));
    assert!(hit_paths(&first).is_empty(), "the answer comes from the current index: {first}");
    let notes = notes_of(&first);
    assert!(notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    assert_eq!(
        notes.iter().filter(|n| n.starts_with("index_refresh_reminder:")).count(),
        1,
        "exactly one consolidated reminder: {notes:?}"
    );
    assert!(c.silent_for(Duration::from_millis(300)), "nothing else may reach stdout");

    // The detached child does the indexing; the next search sees the result.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let again = payload(&c.call("keen_search", json!({ "query": "Cobalt Beacon" })));
        if hit_paths(&again) == vec!["fresh_mcp.md"] {
            break;
        }
        assert!(Instant::now() < deadline, "the background refresh never indexed the note: {again}");
        std::thread::sleep(Duration::from_millis(100));
    }

    // A finished child is reaped by the gate, so the server never accumulates
    // zombies, and nothing it ran may touch the JSON-RPC stream.
    wait_for_settled_stamp(&env.index_dir);
    let _ = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    #[cfg(target_os = "linux")]
    assert!(procs_of(c.child.id()).iter().all(|(_, state)| *state != 'Z'), "no zombie children");
    assert!(c.finish().success(), "keen mcp exits zero on stdin EOF");
    // Only now is stderr at EOF: reading it while the server still runs would
    // block until the pipe closes.
    assert_eq!(c.stderr_text(), "", "MCP stdio must emit zero stderr");
}

#[cfg(unix)]
#[test]
fn mcp_search_reports_a_running_refresh_with_an_eta_and_launches_nothing() {
    let env = Env::with_search("auto_sync_cooldown_secs = 0");
    let mut c = Client::start(&env);

    // Another refresh owns the collection and published an estimate.
    let stamp = env.index_dir.join("collections/wiki.sqlite.sync");
    let holder = std::fs::OpenOptions::new().read(true).write(true).open(&stamp).unwrap();
    holder.try_lock().unwrap();
    std::fs::write(&stamp, format!("running:{}:30", now_ms())).unwrap();

    let r = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    assert!(!hit_paths(&r).is_empty(), "the current index still answers: {r}");
    let notes = notes_of(&r);
    assert!(
        notes.iter().any(|n| n.starts_with("index_refresh:wiki:running:eta~")),
        "{notes:?}"
    );
    assert!(!notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    #[cfg(target_os = "linux")]
    assert!(procs_of(c.child.id()).is_empty(), "a busy collection must not start a second refresh");
    drop(holder);
}

#[test]
fn mcp_search_never_trusts_a_running_stamp_when_the_lock_is_free() {
    // Default 60 s cooldown: only the crash-remnant rule can trigger a refresh.
    let env = Env::new();
    let mut c = Client::start(&env);

    // A refresh died without ever taking the lock: the stamp is a ghost.
    std::fs::write(
        env.index_dir.join("collections/wiki.sqlite.sync"),
        format!("running:{}:900", now_ms()),
    )
    .unwrap();

    let r = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    let notes = notes_of(&r);
    assert!(notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    wait_for_settled_stamp(&env.index_dir);

    // The gate reaps whatever finished, so a later search leaves neither a
    // running child nor a zombie behind (a fresh stamp keeps it silent).
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !procs_of(c.child.id()).is_empty() {
            assert!(Instant::now() < deadline, "a detached refresh was never reaped");
            let _ = payload(&c.call("keen_search", json!({ "query": "zebra" })));
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn mcp_search_stays_silent_when_the_background_kill_switch_is_set() {
    let env = Env::with_search("auto_sync_cooldown_secs = 0");
    let mut cmd = env.command();
    cmd.env("KEEN_NO_BG_SPAWN", "1");
    let mut c = Client::spawn(&mut cmd);
    c.initialize("2025-11-25");

    let r = payload(&c.call("keen_search", json!({ "query": "zebra" })));
    assert!(!hit_paths(&r).is_empty(), "{r}");
    let notes = notes_of(&r);
    assert!(
        notes.iter().all(|n| !n.starts_with("index_refresh")),
        "a switched-off gate must not add notes: {notes:?}"
    );
    #[cfg(target_os = "linux")]
    assert!(procs_of(c.child.id()).is_empty(), "no child may be detached");
}

#[test]
fn mcp_empty_config_and_index_dir_flags_fall_back_to_env_defaults() {
    let env = Env::new();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_keen"));
    cmd.args(["mcp", "--config", "", "--index-dir", ""])
        .env("KEEN_CONFIG", &env.config)
        .env("KEEN_INDEX_DIR", &env.index_dir);
    let mut c = Client::spawn_captured(&mut cmd);
    c.initialize("2025-11-25");
    let status = payload(&c.call("keen_status", json!({})));
    assert_eq!(status["ok"], true, "{status}");
    assert!(c.finish().success());
    assert_eq!(c.stderr_text(), "");
}
