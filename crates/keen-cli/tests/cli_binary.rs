//! Black-box tests: run the real `keen` binary against a temp vault, a temp
//! config (`[provider] kind = "none"` unless a test says otherwise) and a temp
//! `--index-dir`, and assert on exit code, stdout and stderr only.
//!
//! The exit-code contract under test is the one documented on `main` in
//! `src/main.rs`:
//!
//! * 0: success, help, version, `doctor` with every check passing.
//! * 1: runtime error (well-formed command line, failed request).
//! * 2: usage error (clap could not parse the command line).
//!
//! In particular `search --limit abc` is a usage error (2): the text is not a
//! number, which is a parse failure. `search --limit 0` parses and is refused
//! by `helpers::validate_search`, so it is a runtime error (1).
//!
//! Nothing here can reach a paid API: every child gets `HOME`, `KEEN_CONFIG`
//! and `KEEN_INDEX_DIR` pointing into its sandbox, proxies are cleared, and the
//! only embedding endpoint ever configured is a loopback stub started below.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

static SEQ: AtomicUsize = AtomicUsize::new(0);

const VERSION: &str = env!("CARGO_PKG_VERSION");
const VERBS: [&str; 7] = ["index", "search", "get", "status", "doctor", "miss", "mcp"];

/// What one run of the binary produced.
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    /// stdout parsed as JSON; the whole stream must be one JSON document.
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {:?}\nstderr: {}", self.stdout, self.stderr))
    }

    /// stderr as the `{"ok":false,"error":"..."}` object every failure prints;
    /// returns the error message.
    fn error(&self) -> String {
        let v: Value = serde_json::from_str(&self.stderr)
            .unwrap_or_else(|e| panic!("stderr is not JSON ({e}): {:?}", self.stderr));
        assert_eq!(v["ok"], false, "{v}");
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 2, "only `ok` and `error` are expected: {v}");
        v["error"].as_str().unwrap_or_else(|| panic!("`error` is not a string: {v}")).to_string()
    }

    fn assert_code(&self, want: i32) -> &Self {
        assert_eq!(
            self.code, want,
            "exit code\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }
}

/// A temp vault, config and index directory, removed on drop.
struct Sandbox {
    root: PathBuf,
    config: PathBuf,
    index_dir: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    /// One collection `wiki` over the notes, offline (BM25F only).
    fn offline(tag: &str, notes: &[(&str, &str)]) -> Self {
        Self::build(tag, notes, "[provider]\nkind = \"none\"\n")
    }

    /// One collection `wiki` whose embeddings come from the loopback stub.
    fn with_stub(tag: &str, notes: &[(&str, &str)], stub_url: &str) -> Self {
        Self::build(
            tag,
            notes,
            &format!(
                "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{stub_url}\"\nmodel = \"stub-embed\"\n\
                 native_dims = 8\nbatch_size = 2\n"
            ),
        )
    }

    fn build(tag: &str, notes: &[(&str, &str)], provider: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "keen-bin-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        for (rel, body) in notes {
            let p = vault.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        let config = root.join("config.toml");
        std::fs::write(
            &config,
            format!(
                "{provider}\n[[collections]]\nname = \"wiki\"\npath = \"{}\"\ninclude_by_default = true\n",
                vault.display()
            ),
        )
        .unwrap();
        let index_dir = root.join("index");
        Self { root, config, index_dir }
    }

    /// Run `keen <args>` as given, with the sandbox environment.
    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(env!("CARGO_BIN_EXE_keen"))
            .args(args)
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("KEEN_CONFIG", &self.config)
            .env("KEEN_INDEX_DIR", &self.index_dir)
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .output()
            .expect("spawn keen");
        Out {
            code: output.status.code().expect("keen was killed by a signal"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Run `keen <verb> <rest>` with this sandbox's `--config` and `--index-dir`
    /// spelled out, as a real caller would.
    fn verb(&self, verb: &str, rest: &[&str]) -> Out {
        let config = self.config.display().to_string();
        let index_dir = self.index_dir.display().to_string();
        let mut args = vec![verb, "--config", &config, "--index-dir", &index_dir];
        args.extend_from_slice(rest);
        self.run(&args)
    }

    /// `keen index` that must succeed; returns the one collection's report.
    fn index(&self, rest: &[&str]) -> Value {
        let out = self.verb("index", rest);
        out.assert_code(0);
        assert_eq!(out.stderr, "", "a successful index prints nothing on stderr");
        let v = out.json();
        assert_eq!(v["ok"], true, "{v}");
        let reports = v["reports"].as_array().unwrap();
        assert_eq!(reports.len(), 1, "{v}");
        reports[0].clone()
    }
}

const ZYMURGY: &str = "# Cellar log\n\nThe quarterly zymurgy report covers fermentation vats and wort temperature logs.\n";
const GARDEN: &str = "# Garden\n\nA completely unrelated note about gardening, soil acidity and compost heaps.\n";

fn notes() -> Vec<(&'static str, &'static str)> {
    vec![("zym.md", ZYMURGY), ("garden.md", GARDEN)]
}

fn hit_paths(search: &Value) -> Vec<String> {
    search["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("no hits array: {search}"))
        .iter()
        .map(|h| h["path"].as_str().unwrap().to_string())
        .collect()
}

// ------------------------------------------------------------ version and help

#[test]
fn version_prints_exact_json_on_stdout() {
    let sb = Sandbox::offline("version", &notes());
    let want = format!("{{\"name\":\"keen\",\"version\":\"{VERSION}\"}}\n");
    for args in [&["--version"][..], &["-V"], &["version"]] {
        let out = sb.run(args);
        out.assert_code(0);
        assert_eq!(out.stdout, want, "{args:?}");
        assert_eq!(out.stderr, "", "{args:?}");
    }
    // What the release CI does: `keen --version | jq -r .version`.
    assert_eq!(sb.run(&["--version"]).json()["version"], VERSION);
}

#[test]
fn help_exits_zero_with_clap_help_on_stdout() {
    let sb = Sandbox::offline("help", &notes());
    for args in [&["--help"][..], &["-h"], &["help"]] {
        let out = sb.run(args);
        out.assert_code(0);
        assert_eq!(out.stderr, "", "{args:?}");
        assert!(out.stdout.contains("Usage:"), "{args:?}: {}", out.stdout);
        for verb in VERBS {
            assert!(out.stdout.contains(verb), "{args:?} must list `{verb}`: {}", out.stdout);
        }
        assert!(out.stdout.contains("Exit codes"), "{}", out.stdout);
    }
    for verb in VERBS {
        for args in [vec![verb, "--help"], vec![verb, "-h"], vec!["help", verb]] {
            let out = sb.run(&args);
            out.assert_code(0);
            assert_eq!(out.stderr, "", "{args:?}");
            assert!(out.stdout.contains(&format!("Usage: keen {verb}")), "{args:?}: {}", out.stdout);
        }
    }
}

#[test]
fn verb_help_documents_every_flag() {
    let sb = Sandbox::offline("help-flags", &notes());
    let expect: [(&str, &[&str]); 6] = [
        ("index", &["--collections", "--collection", "--path", "--force", "--no-embed", "--embed-limit", "--embed-all", "--config", "--index-dir"]),
        (
            "search",
            &[
                "--query", "--collections", "--limit", "--min-score", "--filter", "--context-chunks", "--rerank",
                "--explain", "--lex", "--config", "--index-dir",
            ],
        ),
        ("get", &["--ids", "--path", "--from-line", "--max-lines", "--collections", "--config"]),
        ("status", &["--config", "--index-dir"]),
        ("doctor", &["--smoke-query", "--config", "--index-dir"]),
        ("miss", &["--query", "--path", "--collections", "--filter", "--config"]),
    ];
    for (verb, flags) in expect {
        let help = sb.run(&[verb, "--help"]).stdout;
        for flag in flags {
            assert!(help.contains(flag), "`keen {verb} --help` must mention {flag}:\n{help}");
        }
    }
}

// ---------------------------------------------------------------- usage errors

#[test]
fn unknown_flag_is_exit_2_with_a_json_error_naming_it() {
    let sb = Sandbox::offline("unknown-flag", &notes());
    let out = sb.verb("search", &["--query", "x", "--bogus-flag", "1"]);
    out.assert_code(2);
    assert_eq!(out.stdout, "");
    let msg = out.error();
    assert!(msg.contains("--bogus-flag"), "{msg}");
    assert!(!msg.contains('\n') && !msg.contains('\u{1b}'), "one plain line: {msg:?}");
}

#[test]
fn every_usage_error_is_exit_2_json_on_stderr_and_nothing_on_stdout() {
    let sb = Sandbox::offline("usage", &notes());
    let cases: &[&[&str]] = &[
        // no command, unknown command
        &[],
        &["frobnicate"],
        // `--limit abc` does not parse as a number: usage error, not runtime
        &["search", "--query", "x", "--limit", "abc"],
        &["search", "--query", "x", "--limit", "2.5"],
        &["search", "--query", "x", "--limit", "-1"],
        &["search", "--query", "x", "--min-score", "high"],
        &["get", "--path", "zym.md", "--from-line", "x"],
        &["index", "--embed-limit", "many"],
        // missing value, missing required flag
        &["search", "--query"],
        &["search"],
        &["miss", "--query", "x"],
        &["search", "--query", "x", "--rerank", "maybe"],
        // a flag that exists, but for another verb
        &["status", "--query", "x"],
        &["doctor", "--collections", "wiki"],
        &["get", "--path", "zym.md", "--limit", "3"],
        &["index", "--vault", "/tmp"],
        // positional arguments
        &["search", "wiki"],
        &["status", "extra"],
        // switches take no value
        &["search", "--query", "x", "--explain=true"],
        // `--version` stands alone
        &["--version", "status"],
        &["status", "--version"],
        // spend-guard flags that contradict each other
        &["index", "--no-embed", "--embed-all"],
        &["index", "--no-embed", "--embed-limit", "10"],
        &["index", "--embed-all", "--embed-limit", "10"],
    ];
    for args in cases {
        let out = sb.run(args);
        out.assert_code(2);
        assert_eq!(out.stdout, "", "{args:?}");
        let msg = out.error();
        assert!(!msg.is_empty() && !msg.contains('\n') && !msg.contains("Usage:"), "{args:?}: {msg:?}");
    }
}

#[test]
fn a_value_may_start_with_one_hyphen_but_not_two() {
    let sb = Sandbox::offline("hyphen", &notes());
    sb.index(&[]);
    // `-draft` is a query, and finds nothing, which is a normal answer.
    let out = sb.verb("search", &["--query", "-draft"]);
    out.assert_code(0);
    assert!(hit_paths(&out.json()).is_empty());
    // `--limit` is the next flag, so `--query` has no value.
    sb.verb("search", &["--query", "--limit", "5"]).assert_code(2);
}

#[test]
fn a_repeated_single_valued_flag_keeps_the_last_value() {
    let sb = Sandbox::offline("last-wins", &notes());
    sb.index(&[]);
    let out = sb.verb("search", &["--query", "zymurgy", "--limit", "0", "--limit", "5"]);
    out.assert_code(0);
    assert_eq!(hit_paths(&out.json()), ["zym.md"]);
}

// -------------------------------------------------------------- runtime errors

#[test]
fn well_formed_requests_that_fail_are_exit_1_with_json_on_stderr() {
    let sb = Sandbox::offline("runtime", &notes());
    sb.index(&[]);
    let cases: &[(&str, &[&str], &str)] = &[
        ("search", &["--query", "x", "--collection", "nosuch"], "nosuch"),
        ("search", &["--query", "x", "--limit", "0"], "limit"),
        ("search", &["--query", "x", "--limit", "51"], "limit"),
        ("search", &["--query", "x", "--context-chunks", "4"], "context_chunks"),
        ("search", &["--query", "x", "--min-score", "2"], "min_score"),
        ("search", &["--query", "x", "--min-score", "-0.5"], "min_score"),
        ("search", &["--query", "   "], "--query"),
        ("get", &[], "--ids or --path"),
        ("get", &["--ids", "ck_x", "--path", "zym.md"], "not both"),
        ("get", &["--ids", "ck_x", "--from-line", "1"], "path lookups only"),
        ("get", &["--path", "zym.md", "--from-line", "0"], "from_line"),
        ("get", &["--path", "zym.md", "--max-lines", "2001"], "max_lines"),
        ("get", &["--path", "nope.md"], "not_found"),
        ("get", &["--path", "zym.md", "--collection", "nosuch"], "nosuch"),
        ("miss", &["--query", " ", "--path", "zym.md"], "--query"),
        ("index", &["--collection", "nosuch"], "nosuch"),
    ];
    for (verb, rest, needle) in cases {
        let out = sb.verb(verb, rest);
        out.assert_code(1);
        assert_eq!(out.stdout, "", "{verb} {rest:?}");
        let msg = out.error();
        assert!(msg.contains(needle), "{verb} {rest:?}: {msg}");
    }
}

#[test]
fn an_unreadable_config_is_exit_1() {
    let sb = Sandbox::offline("no-config", &notes());
    let out = sb.run(&["status", "--config", "/nonexistent/keen.toml"]);
    out.assert_code(1);
    assert!(out.error().contains("/nonexistent/keen.toml"));
}

// ---------------------------------------------------- index, search, get, doctor

#[test]
fn index_then_search_finds_the_note() {
    // The CI smoke test, in miniature.
    let sb = Sandbox::offline("smoke", &notes());
    let report = sb.index(&[]);
    assert_eq!(report["collection"], "wiki");
    assert_eq!(report["indexed"], 2);
    assert_eq!(report["errors"], 0);
    assert_eq!(report["embedded"], 0);
    assert!(report["pending_chunks"].is_u64(), "pending_chunks is always reported: {report}");
    assert!(report.get("embed_skipped").is_none(), "no skipped pass, no key: {report}");

    let out = sb.verb("search", &["--query", "zymurgy"]);
    out.assert_code(0);
    assert_eq!(out.stderr, "");
    let v = out.json();
    assert_eq!(v["ok"], true);
    assert_eq!(hit_paths(&v)[0], "zym.md", "{v}");

    // `--collection` and `--collections`, and a no-op `--json`, change nothing.
    for flag in ["--collection", "--collections"] {
        let out = sb.verb("search", &["--query", "zymurgy", flag, "wiki", "--json"]);
        out.assert_code(0);
        assert_eq!(hit_paths(&out.json())[0], "zym.md");
    }
    // status and miss run against the same index.
    sb.verb("status", &[]).assert_code(0);
    assert_eq!(sb.verb("status", &[]).json()["ok"], true);
    sb.verb("miss", &["--query", "zymurgy", "--path", "zym.md"]).assert_code(0);
}

#[test]
fn lex_hint_recalls_a_note_the_query_alone_misses() {
    let sb = Sandbox::offline("lex", &notes());
    sb.index(&[]);
    // "beer" appears nowhere in the vault; "zymurgy" is the note's own word.
    let alone = sb.verb("search", &["--query", "beer"]);
    alone.assert_code(0);
    assert!(hit_paths(&alone.json()).is_empty(), "{}", alone.stdout);

    let hinted = sb.verb("search", &["--query", "beer", "--lex", "zymurgy"]);
    hinted.assert_code(0);
    assert_eq!(hit_paths(&hinted.json())[0], "zym.md", "{}", hinted.stdout);

    // Repeated hints are all used; a hint that matches nothing does no harm.
    let twice = sb.verb("search", &["--query", "beer", "--lex", "nothingmatches", "--lex", "zymurgy"]);
    twice.assert_code(0);
    assert_eq!(hit_paths(&twice.json())[0], "zym.md");

    // More than eight hints is a range error, reported by helpers::validate_search.
    let many: Vec<String> = (0..9).flat_map(|i| ["--lex".to_string(), format!("h{i}")]).collect();
    let mut args = vec!["--query", "beer"];
    args.extend(many.iter().map(String::as_str));
    let out = sb.verb("search", &args);
    out.assert_code(1);
    assert!(out.error().contains("lex"), "{}", out.stderr);
}

#[test]
fn get_path_returns_the_exact_line_window() {
    let body: String = (1..=10).map(|i| format!("line {i} alpha beta gamma\n")).collect();
    let sb = Sandbox::offline("get-window", &[("lines.md", body.as_str())]);
    sb.index(&[]);

    let out = sb.verb("get", &["--path", "lines.md", "--from-line", "3", "--max-lines", "2"]);
    out.assert_code(0);
    let v = out.json();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["path"], "lines.md");
    assert_eq!(v["chunks"][0]["text"], "line 3 alpha beta gamma\nline 4 alpha beta gamma");
    assert_eq!(v["window"]["line_start"], 3);
    assert_eq!(v["window"]["line_end"], 4);
    assert_eq!(v["window"]["total_lines"], 10);
    assert_eq!(v["stale"], false);

    // The window stops at the end of the file instead of failing.
    let tail = sb.verb("get", &["--path", "lines.md", "--from-line", "9", "--max-lines", "50"]).json();
    assert_eq!(tail["window"]["line_end"], 10);
    // Past the end is an error.
    sb.verb("get", &["--path", "lines.md", "--from-line", "11"]).assert_code(1);
    // The same note by chunk id.
    let search = sb.verb("search", &["--query", "alpha"]).json();
    let id = search["hits"][0]["chunk_id"].as_str().unwrap().to_string();
    let by_id = sb.verb("get", &["--ids", &id]);
    by_id.assert_code(0);
    assert_eq!(by_id.json()["ok"], true);
}

#[test]
fn get_refuses_anything_that_is_not_an_indexed_note() {
    let sb = Sandbox::offline("get-escape", &notes());
    sb.index(&[]);
    for path in ["../../etc/passwd", "/etc/passwd", "zym.md/../../../etc/passwd", "missing.md"] {
        let out = sb.verb("get", &["--path", path]);
        out.assert_code(1);
        assert_eq!(out.stdout, "", "{path}");
        let msg = out.error();
        assert!(msg.starts_with("not_found"), "{path}: {msg}");
        assert!(!msg.contains("root:"), "no file content may leak: {msg}");
    }
    // The same through the windowed path.
    let out = sb.verb("get", &["--path", "../../etc/passwd", "--from-line", "1"]);
    out.assert_code(1);
    assert!(out.error().starts_with("not_found"), "{}", out.stderr);
}

#[test]
fn doctor_exits_1_until_the_collection_is_built() {
    let sb = Sandbox::offline("doctor", &notes());

    let before = sb.verb("doctor", &[]);
    before.assert_code(1);
    // The report is still on stdout; only the exit status carries the verdict.
    let report = before.json();
    assert_eq!(report["ok"], false, "{report}");
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "collection:wiki")
        .unwrap_or_else(|| panic!("no collection check: {report}"));
    assert_eq!(check["ok"], false);
    assert!(check["detail"].as_str().unwrap().contains("not built"), "{check}");
    assert_eq!(before.error(), "doctor: 1 check(s) failed, 0 degraded");

    sb.index(&[]);
    let after = sb.verb("doctor", &["--smoke-query", "zymurgy"]);
    after.assert_code(0);
    assert_eq!(after.stderr, "");
    let report = after.json();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["smoke"]["top_path"], "zym.md");

    // A smoke query that finds nothing fails the run.
    sb.verb("doctor", &["--smoke-query", "beer"]).assert_code(1);
}

#[test]
fn doctor_reports_a_vector_backlog_as_degraded_instead_of_green() {
    // K-DOC-04: a collection configured to embed but holding chunks with no
    // stored vector still answers (BM25F), so it used to pass `doctor` as
    // healthy. Vector recall is genuinely missing for those chunks, so the row
    // must say how many and the verdict must not be a clean pass.
    let stub = Stub::start();
    let sb = stub_sandbox("doctor-backlog", &stub);

    sb.index(&["--no-embed"]);

    // Readable but short of recall: `status` says so, the exit code does not.
    // A deliberate backlog (a spend guard declining a large embedding pass) is a
    // decision, not a breakage — a gate that stays red forever gets ignored.
    let behind = sb.verb("doctor", &[]);
    behind.assert_code(0);
    assert_eq!(behind.stderr, "", "degraded is reported in the JSON, not on stderr");
    let report = behind.json();
    assert_eq!(report["ok"], true, "the collection answers: {report}");
    assert_eq!(report["status"], "degraded", "degraded is not ok: {report}");
    assert_eq!(report["degraded"], 1, "{report}");
    assert_eq!(report["failed"], 0, "degraded is not a failure: {report}");
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "collection:wiki")
        .unwrap_or_else(|| panic!("no collection check: {report}"));
    assert_eq!(check["ok"], true, "the collection still answers: {check}");
    assert_eq!(check["degraded"], true, "{check}");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains("vectors_pending=4 (vector recall degraded)"), "{detail}");

    // Embedding the backlog clears it; nothing else about the report changes.
    sb.index(&[]);
    let healthy = run_doctor_ok(&sb);
    let check = healthy["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "collection:wiki")
        .unwrap()
        .clone();
    assert_eq!(check["degraded"], false, "{check}");
    assert!(!check["detail"].as_str().unwrap().contains("vectors_pending"), "{check}");

    // And an offline collection, which can never embed by design, is never
    // called degraded: "no provider" is a configuration, not a regression.
    let offline = Sandbox::offline("doctor-offline", &notes());
    offline.index(&[]);
    let report = run_doctor_ok(&offline);
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "collection:wiki")
        .unwrap()
        .clone();
    assert_eq!(check["degraded"], false, "{check}");
    assert_eq!(check["ok"], true, "{check}");
}

fn run_doctor_ok(sb: &Sandbox) -> Value {
    let out = sb.verb("doctor", &[]);
    out.assert_code(0);
    assert_eq!(out.stderr, "", "a healthy doctor prints nothing on stderr");
    let v = out.json();
    assert_eq!(v["status"], "ok", "{v}");
    v
}

#[test]
fn index_with_a_failing_document_is_not_reported_as_success() {
    // K-IDX-03: `ok: true` next to `errors > 0` is a trap - an automation that
    // checks `jq .ok` never sees `failed_documents`. Nothing is lost from the
    // report, but the verdict and the exit status have to agree with it.
    let sb = Sandbox::offline("index-partial", &notes());
    // Invalid UTF-8: it can be listed and stat'd, but never read as text, so
    // the pass records it in `failed_documents` without aborting the others.
    std::fs::write(sb.root.join("vault/broken.md"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();

    let out = sb.verb("index", &[]);
    out.assert_code(1);
    let report = out.json();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["partial"], true, "{report}");
    assert_eq!(report["errors"], 1, "{report}");
    let failed = report["reports"][0]["failed_documents"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{report}");
    assert_eq!(failed[0][0], "broken.md", "{report}");
    assert!(out.error().contains("1 document(s) could not be indexed"), "{}", out.error());
    // The healthy notes are still indexed and searchable: a partial pass is
    // reported, not rolled back.
    let found = sb.verb("search", &["--query", "zymurgy"]);
    found.assert_code(0);
    assert_eq!(hit_paths(&found.json())[0], "zym.md");

    // Removing the unreadable file returns the run to a clean success.
    std::fs::remove_file(sb.root.join("vault/broken.md")).unwrap();
    let clean = sb.index(&[]);
    assert_eq!(clean["errors"], 0, "{clean}");
}

// ------------------------------------------------------------- the spend guard

/// A loopback OpenAI-compatible `/embeddings` endpoint that logs every text it
/// is asked to embed. `keen-core`'s own stub is crate-private, so the CLI tests
/// carry a copy.
struct Stub {
    url: String,
    inputs: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let seen = inputs.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let seen = seen.clone();
                std::thread::spawn(move || serve(stream, &seen));
            }
        });
        Self { url, inputs }
    }

    fn embedded(&self) -> usize {
        self.inputs.lock().unwrap().len()
    }
}

/// Deterministic, non-zero 8-dimensional vector for a text.
fn fake_vector(text: &str) -> Vec<f32> {
    (0..8u64)
        .map(|i| {
            let mut h: u64 = 0xcbf29ce484222325 ^ i.wrapping_mul(0x9e3779b97f4a7c15);
            for b in text.bytes() {
                h = (h ^ b as u64).wrapping_mul(0x100000001b3);
            }
            (h % 255) as f32 - 127.5
        })
        .collect()
}

fn serve(mut stream: std::net::TcpStream, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let (mut len, mut chunked) = (0usize, false);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        let l = line.trim().to_ascii_lowercase();
        if let Some(v) = l.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if l.starts_with("transfer-encoding:") && l.contains("chunked") {
            chunked = true;
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).unwrap();
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            let mut part = vec![0u8; n + 2];
            reader.read_exact(&mut part).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&part[..n]);
        }
    } else {
        body.resize(len, 0);
        reader.read_exact(&mut body).unwrap();
    }
    let req: Value = serde_json::from_slice(&body).unwrap();
    let texts: Vec<String> = match &req["input"] {
        Value::Array(items) => items.iter().map(|t| t.as_str().unwrap().to_string()).collect(),
        Value::String(one) => vec![one.clone()],
        other => panic!("unexpected embeddings input: {other}"),
    };
    seen.lock().unwrap().extend(texts.iter().cloned());
    let data: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(i, t)| serde_json::json!({ "index": i, "embedding": fake_vector(t) }))
        .collect();
    let out = serde_json::json!({ "data": data }).to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        out.len(),
        out
    );
}

/// Four notes, one chunk each (each body is longer than the minimum chunk and
/// far shorter than the target).
fn four_notes() -> Vec<(String, String)> {
    ["alpha", "bravo", "charlie", "delta"]
        .iter()
        .map(|w| {
            (
                format!("{w}.md"),
                format!("# Note {w}\n\nThe {w} procedure describes how the {w} ledger is reconciled every quarter end.\n"),
            )
        })
        .collect()
}

fn stub_sandbox(tag: &str, stub: &Stub) -> Sandbox {
    let owned = four_notes();
    let notes: Vec<(&str, &str)> = owned.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    Sandbox::with_stub(tag, &notes, &stub.url)
}

#[test]
fn no_embed_builds_the_keyword_index_without_calling_the_provider() {
    let stub = Stub::start();
    let sb = stub_sandbox("no-embed", &stub);

    let first = sb.index(&["--no-embed"]);
    let chunks = first["chunks_written"].as_u64().unwrap();
    assert_eq!(chunks, 4, "{first}");
    assert_eq!(first["embedded"], 0);
    assert_eq!(first["pending_chunks"], chunks, "every chunk is still waiting for a vector: {first}");
    assert!(first.get("embed_skipped").is_none(), "--no-embed is a choice, not a skipped pass: {first}");
    assert_eq!(stub.embedded(), 0, "nothing may reach the provider");
    // The keyword index already answers.
    let found = sb.verb("search", &["--query", "ledger", "--rerank", "off"]);
    found.assert_code(0);
    assert_eq!(hit_paths(&found.json()).len(), 4, "{}", found.stdout);

    // (A query is embedded too, so count what the next index run adds.)
    let sent_before = stub.embedded();

    // A normal run afterwards embeds the backlog and re-chunks nothing: the
    // profile hash (provider and model identity) was the real one all along.
    let second = sb.index(&[]);
    assert_eq!(second["embedded"], chunks, "{second}");
    assert_eq!(second["pending_chunks"], 0);
    assert_eq!(second["chunks_written"], 0, "the structural pass must not be redone: {second}");
    assert_eq!(second["unchanged"], 4);
    assert_eq!((stub.embedded() - sent_before) as u64, chunks);
}

#[test]
fn embed_limit_skips_the_pass_and_says_so() {
    let stub = Stub::start();
    let sb = stub_sandbox("embed-limit", &stub);

    // Four chunks wait, the limit is two: skipped, visible, still exit 0.
    let skipped = sb.index(&["--embed-limit", "2"]);
    assert_eq!(skipped["embedded"], 0, "{skipped}");
    assert_eq!(skipped["pending_chunks"], 4);
    let why = skipped["embed_skipped"].as_str().unwrap_or_else(|| panic!("embed_skipped missing: {skipped}"));
    assert!(why.contains("4 chunks") && why.contains("limit of 2"), "{why}");
    assert_eq!(stub.embedded(), 0, "a skipped pass sends nothing");

    // A limit equal to the backlog is not "more than N": the pass runs.
    let exact = sb.index(&["--embed-limit", "4"]);
    assert_eq!(exact["embedded"], 4, "{exact}");
    assert_eq!(exact["pending_chunks"], 0);
    assert!(exact.get("embed_skipped").is_none(), "{exact}");
    assert_eq!(stub.embedded(), 4);
}

#[test]
fn embed_all_lifts_the_limit() {
    let stub = Stub::start();
    let sb = stub_sandbox("embed-all", &stub);

    let skipped = sb.index(&["--embed-limit", "1"]);
    assert!(skipped.get("embed_skipped").is_some(), "{skipped}");
    assert_eq!(stub.embedded(), 0);

    let all = sb.index(&["--embed-all"]);
    assert_eq!(all["embedded"], 4, "{all}");
    assert_eq!(all["pending_chunks"], 0);
    assert!(all.get("embed_skipped").is_none(), "{all}");
    assert_eq!(stub.embedded(), 4);

    // Hybrid search works against the vectors the stub produced.
    let out = sb.verb("search", &["--query", "ledger", "--rerank", "off"]);
    out.assert_code(0);
    assert!(!hit_paths(&out.json()).is_empty(), "{}", out.stdout);
}

#[test]
fn the_default_embed_limit_is_zero_and_config_cap_can_be_overridden() {
    let stub = Stub::start();
    let sb = stub_sandbox("default-limit", &stub);
    let report = sb.index(&[]);
    assert_eq!(report["embedded"], 4, "{report}");
    assert!(report.get("embed_skipped").is_none(), "{report}");
    assert!(sb.verb("index", &["--help"]).stdout.contains("[index].embed_limit (0)"));

    // Setting `[index].embed_limit = 2` turns the optional cap back on, and
    // `--embed-limit 0` lifts it cleanly for one run.
    let stub2 = Stub::start();
    let sb2 = stub_sandbox("config-limit", &stub2);
    let mut cfg = std::fs::read_to_string(&sb2.config).unwrap();
    cfg.push_str("\n[index]\nembed_limit = 2\n");
    std::fs::write(&sb2.config, cfg).unwrap();
    let skipped = sb2.index(&[]);
    assert_eq!(skipped["embedded"], 0, "{skipped}");
    assert!(skipped.get("embed_skipped").is_some(), "{skipped}");
    let lifted = sb2.index(&["--embed-limit", "0"]);
    assert_eq!(lifted["embedded"], 4, "{lifted}");
    assert!(lifted.get("embed_skipped").is_none(), "{lifted}");
}

// ---------------------------------------------------------------------------
// v0.2.0: spend guard, prune, capability report.
// ---------------------------------------------------------------------------

/// `index --no-embed` is a structural pass: offline it must succeed, report what
/// it wrote, and leave no phantom embedding backlog.
#[test]
fn index_no_embed_is_a_structural_pass() {
    let s = Sandbox::offline("noembed", &notes());
    let r = s.index(&["--no-embed"]);
    assert_eq!(r["indexed"], 2);
    assert_eq!(r["embedded"], 0);
    assert_eq!(r["pending_chunks"], 0, "offline nothing may be reported as waiting: {r}");
    assert!(r["embed_skipped"].is_null(), "{r}");
}

/// A collection dropped from the config leaves index files behind; `prune` lists
/// them, `--apply` deletes them, a configured collection is never touched, and a
/// second prune finds nothing.
#[test]
fn prune_lists_and_removes_orphans_only() {
    let s = Sandbox::offline("prune", &notes());
    s.index(&[]);
    std::fs::write(s.index_dir.join("collections/old.sqlite"), b"x").unwrap();
    std::fs::write(s.index_dir.join("collections/old.sqlite-wal"), b"wal").unwrap();

    let listed = s.verb("prune", &[]);
    listed.assert_code(0);
    let v = listed.json();
    let names: Vec<&str> = v["orphans"].as_array().unwrap().iter().map(|o| o["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["old"], "{v}");
    assert_eq!(v["applied"], false);
    assert!(s.index_dir.join("collections/old.sqlite").exists(), "a listing must not delete");

    let applied = s.verb("prune", &["--apply"]);
    applied.assert_code(0);
    let v = applied.json();
    assert_eq!(v["orphans"].as_array().unwrap().len(), 1, "{v}");
    assert!(!s.index_dir.join("collections/old.sqlite").exists());
    assert!(!s.index_dir.join("collections/old.sqlite-wal").exists());
    assert!(s.index_dir.join("collections/wiki.sqlite").exists(), "the configured collection stays");
    let again = s.verb("prune", &[]);
    assert!(again.json()["orphans"].as_array().unwrap().is_empty(), "pruning is idempotent");
}

/// `status` reports every optional capability, so "switched off" is distinct
/// from "broken".
#[test]
fn status_reports_capabilities() {
    let s = Sandbox::offline("caps", &notes());
    let out = s.verb("status", &[]);
    out.assert_code(0);
    let v = out.json();
    let caps = v["capabilities"].as_array().unwrap();
    let by = |n: &str| caps.iter().find(|c| c["name"] == n).cloned().unwrap_or_else(|| panic!("{n} missing: {v}"));
    assert_eq!(by("bm25f")["state"], "on");
    assert_eq!(by("vectors")["state"], "off", "kind = none is off, not degraded");
    assert_eq!(by("reranker")["state"], "off");
    // No provider means no query embedding, so there is nothing for the cache to
    // store. Reporting it "on" would advertise a capability that cannot run.
    assert_eq!(by("query_cache")["state"], "off", "no vectors, nothing to cache");
    assert!(
        by("query_cache")["detail"].as_str().unwrap().contains("vectors disabled"),
        "{v}"
    );
    assert!(v["orphans"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["full_blood"], true, "{v}");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"), "{v}");
    assert!(v["switches"].as_array().unwrap().len() >= 18, "{v}");
    assert!(
        v["switches"].as_array().unwrap().iter().any(|s| s["name"] == "auto_sync" && s["effective"] == true),
        "{v}"
    );
    let doc = s.verb("doctor", &[]);
    assert_eq!(doc.json()["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn mode_lexical_skips_the_embedding_provider_completely() {
    let stub = Stub::start();
    let sb = stub_sandbox("mode-lexical", &stub);
    sb.index(&[]);
    let calls_after_index = stub.embedded();

    // Pure lexical mode must not touch the embedding server at all.
    let out = sb.verb("search", &["--query", "ledger", "--mode", "lexical", "--explain"]);
    out.assert_code(0);
    let v = out.json();
    assert_eq!(stub.embedded(), calls_after_index, "lexical mode must make zero embed calls");
    assert_eq!(v["routing"]["mode"], "lexical", "{v}");
    assert_eq!(v["routing"]["alpha"], 0.0, "{v}");
    assert!(!v["hits"].as_array().unwrap().is_empty(), "{v}");

    // Combining `--mode lexical` with `--rerank on` is an explicit error.
    let conflict = sb.verb("search", &["--query", "ledger", "--mode", "lexical", "--rerank", "on"]);
    conflict.assert_code(1);
    assert!(conflict.error().contains("cannot be combined"));

    // An unknown mode is a usage error (exit 2).
    sb.verb("search", &["--query", "ledger", "--mode", "bogus"]).assert_code(2);
}

#[test]
fn full_blood_flag_overrides_config_for_one_call() {
    let sb = Sandbox::offline("full-blood-cli", &notes());
    let mut cfg = std::fs::read_to_string(&sb.config).unwrap();
    cfg.push_str("\n[search]\nfull_blood = false\nautocut_enabled = false\n");
    std::fs::write(&sb.config, cfg).unwrap();
    sb.index(&[]);

    let off = sb.verb("search", &["--query", "zymurgy", "--explain"]);
    off.assert_code(0);
    assert_eq!(off.json()["routing"]["full_blood"], false);

    let on = sb.verb("search", &["--query", "zymurgy", "--full-blood", "on", "--explain"]);
    on.assert_code(0);
    let v = on.json();
    assert_eq!(v["routing"]["full_blood"], true, "{v}");
    let notes_arr = v["notes"].as_array().unwrap();
    assert!(
        notes_arr.iter().any(|n| n.as_str().unwrap_or("").contains("full_blood_override:autocut")),
        "{v}"
    );
}

#[test]
fn index_path_targets_one_file_and_force_rebuilds_only_that_file() {
    let stub = Stub::start();
    let sb = stub_sandbox("index-path", &stub);

    // Build all 4 notes initially.
    let initial = sb.index(&[]);
    assert_eq!(initial["indexed"], 4, "{initial}");
    assert_eq!(initial["embedded"], 4, "{initial}");
    assert_eq!(initial["pending_chunks"], 0, "{initial}");
    assert_eq!(stub.embedded(), 4);

    // Invalid invocations are runtime errors (exit 1).
    let no_col = sb.verb("index", &["--path", "alpha.md"]);
    no_col.assert_code(1);
    assert_eq!(no_col.stdout, "");
    assert!(no_col.error().contains("--collection"), "{}", no_col.stderr);

    let all_col = sb.verb("index", &["--collection", "all", "--path", "alpha.md"]);
    all_col.assert_code(1);
    assert_eq!(all_col.stdout, "");
    assert!(all_col.error().contains("--collection all"), "{}", all_col.stderr);

    for bad_path in ["../escape.md", "missing.md"] {
        let out = sb.verb("index", &["--collection", "wiki", "--path", bad_path]);
        out.assert_code(1);
        assert_eq!(out.stdout, "", "{bad_path}");
        assert!(!out.error().is_empty(), "{bad_path}");
    }

    // `--force` without `--path` is a clap usage error (exit 2).
    let force_only = sb.verb("index", &["--collection", "wiki", "--force"]);
    force_only.assert_code(2);
    assert_eq!(force_only.stdout, "");
    assert!(force_only.error().contains("--path"), "{}", force_only.stderr);

    // Targeting an unchanged file without `--force` skips re-chunking and re-embedding.
    let before_noop = stub.embedded();
    let noop = sb.index(&["--collection", "wiki", "--path", "alpha.md"]);
    assert_eq!(noop["unchanged"], 1, "{noop}");
    assert_eq!(noop["embedded"], 0, "{noop}");
    assert_eq!(noop["pending_chunks"], 0, "{noop}");
    assert_eq!(stub.embedded(), before_noop, "unchanged --path must not call the embedder");

    // Targeting one file with `--force` rebuilds and re-embeds ONLY that file.
    let before_force = stub.embedded();
    let forced = sb.index(&["--collection", "wiki", "--path", "alpha.md", "--force"]);
    assert_eq!(forced["updated"], 1, "{forced}");
    assert_eq!(forced["chunks_reused"], 0, "{forced}");
    assert_eq!(forced["embedded"], 1, "{forced}");
    assert_eq!(forced["pending_chunks"], 0, "{forced}");
    assert_eq!(
        stub.embedded(),
        before_force + 1,
        "only alpha.md's single chunk may be re-embedded"
    );

    // Every note (including the other 3 untouched notes) remains intact and searchable,
    // with no vector backlog.
    let doctor = run_doctor_ok(&sb);
    let check = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "collection:wiki")
        .unwrap();
    assert!(
        check["detail"].as_str().unwrap().contains("docs=4 chunks=4 vectors=4"),
        "{check}"
    );
    for word in ["alpha", "bravo", "charlie", "delta"] {
        let out = sb.verb("search", &["--query", word, "--rerank", "off"]);
        out.assert_code(0);
        assert!(
            hit_paths(&out.json()).iter().any(|p| p == &format!("{word}.md")),
            "{word}.md must remain intact and searchable: {}",
            out.stdout
        );
    }
}

#[test]
fn doctor_reports_lagging_diagnostics_after_partial_autosync_and_clears_after_index() {
    let sb = Sandbox::build(
        "doctor-diag",
        &notes(),
        "[provider]\nkind = \"none\"\n[search]\nauto_sync_budget_ms = 0\n",
    );
    sb.index(&[]);

    // Initially clean: diagnostics check exists and is not degraded.
    let clean = run_doctor_ok(&sb);
    let diag = clean["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap_or_else(|| panic!("missing diagnostics check: {clean}"));
    assert_eq!(diag["ok"], true);
    assert_eq!(diag["degraded"], false, "{diag}");
    assert_eq!(diag["lagging_collections"].as_array().unwrap().len(), 0);

    // Search with 0ms auto_sync budget triggers auto_sync_partial and writes keen.log.
    let search = sb.verb("search", &["--query", "zymurgy"]);
    search.assert_code(0);
    assert_eq!(search.stderr, "");
    let sjson = search.json();
    assert!(
        sjson["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "auto_sync:partial:wiki"),
        "{sjson}"
    );
    assert!(
        sjson["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap_or("").starts_with("auto_sync_reminder:")),
        "{sjson}"
    );

    // Doctor now reports degraded=true with lagging_collections=["wiki"].
    let lag = sb.verb("doctor", &[]);
    lag.assert_code(0);
    assert_eq!(lag.stderr, "");
    let ljson = lag.json();
    assert_eq!(ljson["status"], "degraded", "{ljson}");
    let diag = ljson["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap();
    assert_eq!(diag["degraded"], true, "{diag}");
    assert_eq!(diag["lagging_collections"][0]["name"], "wiki", "{diag}");
    assert_eq!(diag["counts_24h"]["auto_sync_partial"], 1, "{diag}");
    assert!(
        diag["detail"].as_str().unwrap().contains("keen index --collection wiki"),
        "{diag}"
    );

    // Full `keen index` logs `index_complete`, clearing the lag back to degraded=false.
    sb.index(&[]);
    let cleared = run_doctor_ok(&sb);
    let diag = cleared["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap();
    assert_eq!(diag["degraded"], false, "{diag}");
    assert_eq!(diag["lagging_collections"].as_array().unwrap().len(), 0, "{diag}");
}

#[test]
fn no_embed_with_pending_vectors_does_not_clear_diaglog_lag() {
    let stub = Stub::start();
    let owned = four_notes();
    let notes: Vec<(&str, &str)> = owned.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let sb = Sandbox::build(
        "ops5-noembed",
        &notes,
        &format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"stub-embed\"\n\
             native_dims = 8\nbatch_size = 2\n[search]\nauto_sync_budget_ms = 0\n",
            stub.url
        ),
    );
    sb.index(&[]);

    // Search with 0ms budget triggers auto_sync_partial lag in keen.log.
    sb.verb("search", &["--query", "ledger", "--rerank", "off"]).assert_code(0);
    let lag_doc = sb.verb("doctor", &[]);
    lag_doc.assert_code(0);
    let diag = lag_doc.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag["degraded"], true, "{diag}");

    // Add a new note and run `keen index --no-embed`: pending_chunks > 0, so
    // `index_complete` must NOT be emitted and diagnostics lag stays degraded.
    std::fs::write(
        sb.root.join("vault/extra.md"),
        "# Extra\n\nThe extra procedure describes how the extra ledger is reconciled.\n",
    )
    .unwrap();
    let no_embed = sb.index(&["--no-embed"]);
    assert!(no_embed["pending_chunks"].as_u64().unwrap() > 0, "{no_embed}");

    let still_lag = sb.verb("doctor", &[]);
    still_lag.assert_code(0);
    let diag_after = still_lag.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag_after["degraded"], true, "{diag_after}");

    // Full `keen index` (with vectors) clears both pending vectors and lag.
    sb.index(&[]);
    let clean = run_doctor_ok(&sb);
    let diag_clean = clean["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag_clean["degraded"], false, "{diag_clean}");
}
