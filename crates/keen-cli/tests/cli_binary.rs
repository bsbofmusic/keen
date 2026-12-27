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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

static SEQ: AtomicUsize = AtomicUsize::new(0);

const VERSION: &str = env!("CARGO_PKG_VERSION");
const VERBS: [&str; 9] = ["init", "index", "search", "get", "status", "doctor", "miss", "prune", "mcp"];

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
                "{provider}\n[[collections]]\nname = \"wiki\"\npath = {}\ninclude_by_default = true\n",
                serde_json::json!(vault)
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
        self.verb_env(verb, rest, &[])
    }

    /// [`Sandbox::verb`] with extra environment variables.
    fn verb_env(&self, verb: &str, rest: &[&str], env: &[(&str, &str)]) -> Out {
        let config = self.config.display().to_string();
        let index_dir = self.index_dir.display().to_string();
        let mut args = vec![verb, "--config", &config, "--index-dir", &index_dir];
        args.extend_from_slice(rest);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_keen"));
        cmd.args(&args)
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("KEEN_CONFIG", &self.config)
            .env("KEEN_INDEX_DIR", &self.index_dir)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .stdin(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let output = cmd.output().expect("spawn keen");
        Out {
            code: output.status.code().expect("keen was killed by a signal"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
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

/// Build a one-collection `wiki` sandbox whose config carries collection and
/// directory descriptions, using an arbitrary provider block (offline unless a
/// test supplies one).
fn described_sandbox(tag: &str, provider: &str, notes: &[(&str, &str)]) -> Sandbox {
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
            "{provider}\n[[collections]]\nname = \"wiki\"\npath = {}\ninclude_by_default = true\n\
             description = \"Vault-wide scope note\"\n\
             [collections.dir_descriptions]\n\
             policy = \"Governance and decision records\"\n\
             api = \"Public interface contracts\"\n",
            serde_json::json!(vault)
        ),
    )
    .unwrap();
    let index_dir = root.join("index");
    Sandbox { root, config, index_dir }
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
            let usage = out.stdout.lines().find_map(|line| line.strip_prefix("Usage: "))
                .unwrap_or_else(|| panic!("{args:?}: {}", out.stdout));
            let mut words = usage.split_whitespace();
            assert!(matches!(words.next(), Some("keen" | "keen.exe")), "{usage}");
            assert_eq!(words.next(), Some(verb), "{usage}");
        }
    }
}

#[test]
fn verb_help_documents_every_flag() {
    let sb = Sandbox::offline("help-flags", &notes());
    let expect: [(&str, &[&str]); 6] = [
        ("index", &["--collections", "--collection", "--path", "--force", "--no-embed", "--embed-limit", "--embed-all", "--background", "--config", "--index-dir"]),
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
        ("search", &["--query", &"字".repeat(683)], "query must be at most 2048 bytes, got 2049"),
        ("search", &["--query", "x", "--lex", &"词".repeat(171)], "lex hint 0 must be at most 512 bytes, got 513"),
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
fn sqlite_optimize_requires_an_opted_in_successful_manual_batch() {
    let sb = Sandbox::offline("optimize", &notes());
    let has_stats = || {
        let db = rusqlite::Connection::open(sb.index_dir.join("collections/wiki.sqlite")).unwrap();
        db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='sqlite_stat1')", [],
            |r| r.get::<_, bool>(0)).unwrap()
    };
    let run = |args: &[&str], enabled: &str| {
        sb.verb_env("index", args, &[("KEEN_OPTIMIZE", enabled)]).assert_code(0);
    };
    run(&[], "0");
    assert!(!has_stats());
    run(&[], "1"); // idle
    std::fs::write(sb.root.join("vault/new.md"), "one").unwrap();
    run(&[], "1");
    assert!(!has_stats());
    let targeted = ["--collection", "wiki", "--path", "x.md", "--path", "y.md"];
    for (i, args) in [targeted.as_slice(), &["--background"], &[]].iter().enumerate() {
        for path in ["x.md", "y.md"] {
            std::fs::write(sb.root.join("vault").join(path), "change".repeat(i + 1)).unwrap();
        }
        run(args, "1");
        assert_eq!(has_stats(), i == 2, "{args:?}");
    }
    sb.verb("search", &["--query", "zymurgy"]).assert_code(0);
}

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
fn index_folds_inline_image_payload_and_keeps_surrounding_text_searchable() {
    let payload = "A".repeat(200_000);
    let body = format!(
        "---\nstatus: stable\n---\n# Drawing\n\nbase64_before_sentinel\n\n![diagram](data:image/png;base64,{payload})\n\nbase64_after_sentinel\n"
    );
    let sb = Sandbox::offline("inline-image", &[("drawing.md", &body)]);
    sb.index(&[]);
    let status = sb.verb("status", &[]).assert_code(0).json();
    assert_eq!(status["collections"][0]["chunks"], 1, "{status}");
    for query in ["base64_before_sentinel", "base64_after_sentinel"] {
        let result = sb.verb("search", &["--mode", "lexical", "--query", query]).assert_code(0).json();
        assert_eq!(hit_paths(&result), ["drawing.md"], "{query}: {result}");
    }
    let window = sb.verb("get", &["--path", "drawing.md", "--from-line", "10", "--max-lines", "1"])
        .assert_code(0).json();
    assert_eq!(window["chunks"][0]["text"], "base64_after_sentinel");
    assert_eq!(window["stale"], false);
}

#[test]
fn index_keeps_searchable_text_before_an_ordinary_long_line() {
    let body = format!("# Log\n\nlongline_before_sentinel\n\n{}\nlongline_after_sentinel\n", "A".repeat(200_000));
    let sb = Sandbox::offline("long-line", &[("log.md", &body)]);
    sb.index(&[]);
    for query in ["longline_before_sentinel", "longline_after_sentinel"] {
        let result = sb.verb("search", &["--mode", "lexical", "--query", query]).assert_code(0).json();
        assert!(hit_paths(&result).iter().any(|path| path == "log.md"), "{query}: {result}");
    }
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

    // The byte limits are inclusive and the CLI counts raw hints, even duplicates.
    sb.verb("search", &["--query", &"a".repeat(2048), "--lex", &"b".repeat(512)]).assert_code(0);
    let mut args = vec!["--query", "beer"];
    for _ in 0..9 {
        args.extend(["--lex", "zymurgy"]);
    }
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

// ---------------------------------------------------- files view / fast path / byte cap

#[test]
fn search_files_view_and_dir_contexts() {
    // A collection whose multi-chunk policy/ note proves per-file dedup, an
    // api-old/ file that must NOT pick up the `api` directory description
    // (whole-segment matching) and instead falls back to the collection-wide
    // note, plus unrelated filler so IDF behaves like a real vault.
    let pad = "Background governance procedures and quarterly archival notes.\n".repeat(35);
    let policy = format!(
        "# Retention policy index\n\nThe retention policy governs how long records survive.\n\n\
         {pad}\n## Review cadence\n\nRetention policy review happens each quarter for the policy set.\n"
    );
    let api_old = "# Retention policy for legacy API\n\nThe retired api surface follows the retention policy for history and retention policy audits.\n";
    let filler = "# Unrelated kitchen log\n\nBrewing notes for espresso and pour-over extraction.\n";
    let weak_tail = format!(
        "# Archive appendix\n\n{}\nOne passing mention of retention at the end.\n",
        "General administrative remarks without matching terms.\n".repeat(20)
    );
    let sb = described_sandbox(
        "files-view",
        "[provider]\nkind = \"none\"\n\n[search]\nfull_blood = false\nautocut_enabled = false\n",
        &[
            ("policy/doc.md", &policy),
            ("api-old/note.md", api_old),
            ("misc/coffee.md", filler),
            ("misc/appendix.md", &weak_tail),
        ],
    );
    sb.index(&[]);

    // Sanity check: default hits view yields multiple chunks for policy/doc.md.
    let hits_out = sb.verb("search", &["--query", "retention policy", "--limit", "10"]).json();
    let policy_hits = hits_out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["path"] == "policy/doc.md")
        .count();
    assert!(policy_hits >= 2, "expected >=2 chunks for policy/doc.md before dedup: {hits_out}");

    let out = sb.verb("search", &["--query", "retention policy", "--files", "--limit", "10"]);
    out.assert_code(0);
    let v = out.json();
    assert_eq!(v["ok"], true, "{v}");
    // File projection: a `view` marker and a `files` array, never `hits`.
    assert_eq!(v["view"], "files", "{v}");
    assert!(v.get("hits").is_none(), "the files view must not emit hits: {v}");
    let files = v["files"].as_array().unwrap_or_else(|| panic!("no files array: {v}"));
    assert!(!files.is_empty(), "the files view must list the matching files: {v}");
    // Deduplicated by collection and path: exactly one entry per file.
    let mut seen = std::collections::BTreeSet::new();
    for f in files {
        let key = (
            f["collection"].as_str().unwrap().to_string(),
            f["path"].as_str().unwrap().to_string(),
        );
        assert!(seen.insert(key.clone()), "a file appears twice: {key:?} in {v}");
        // Lightweight: no snippet hydration.
        assert!(f.get("snippet").is_none(), "a file entry carries no snippet: {f}");
        assert!(f["chunk_id"].is_string(), "{f}");
        assert!(f["line_start"].is_u64() && f["line_end"].is_u64(), "{f}");
    }
    assert!(seen.iter().any(|(_, p)| p == "policy/doc.md"), "policy/doc.md must be listed: {seen:?}");
    assert!(seen.iter().any(|(_, p)| p == "api-old/note.md"), "api-old/note.md must be listed: {seen:?}");

    // Contexts: one display note per matched scope. The policy/ file is
    // described by its directory; api-old/note.md falls back to the collection
    // description (the `api` prefix must not match `api-old`).
    let contexts = v["contexts"].as_array().unwrap_or_else(|| panic!("no contexts: {v}"));
    let described = |d: &str| contexts.iter().any(|c| c["description"] == d);
    // The policy/ directory description is shown, exactly once.
    assert_eq!(
        contexts.iter().filter(|c| c["description"] == "Governance and decision records").count(),
        1,
        "the policy directory note must appear exactly once: {contexts:?}"
    );
    assert!(described("Governance and decision records"), "{contexts:?}");
    // `api` must not match `api-old/`: its description never appears, and the
    // api-old file falls back to the collection-wide description instead.
    assert!(!described("Public interface contracts"), "api must not match api-old: {contexts:?}");
    assert!(described("Vault-wide scope note"), "{contexts:?}");
}

#[test]
fn search_strict_exact_fast_path_skips_dead_provider_while_explicit_hybrid_tries_it() {
    // A provider that cannot be reached: with the default (omitted) mode a
    // strict-exact query answers from BM25F alone, so the dead provider is never
    // contacted and no `vector_unavailable` note appears. An explicit
    // `--mode hybrid` must actually try it and report the outage.
    let stub = Stub::start();
    let body = "# Compiler errors\n\nWhen you see E0425 it means an unresolved name in Rust.\n";
    let sb = Sandbox::with_stub("fastpath", &[("errors.md", body)], &stub.url);
    // A hybrid request needs stored vectors before it can use the provider.
    sb.index(&[]);
    stub.unavailable.store(true, Ordering::SeqCst);

    // Default mode: strict-exact fast path, answered instantly, no degradation.
    let quick = sb.verb("search", &["--query", "E0425"]);
    quick.assert_code(0);
    let qv = quick.json();
    let notes = notes_of(&qv);
    assert!(
        notes.iter().any(|n| n == "fast_path:strict_exact"),
        "the strict-exact fast path must be named: {notes:?}"
    );
    assert!(
        !notes.iter().any(|n| n.starts_with("vector_unavailable")),
        "the fast path must not contact (and so not degrade on) the dead provider: {notes:?}"
    );

    // Explicit hybrid: the provider is tried and its outage is reported.
    let hybrid = sb.verb("search", &["--query", "E0425", "--mode", "hybrid"]);
    hybrid.assert_code(0);
    let hv = hybrid.json();
    let hnotes = notes_of(&hv);
    assert!(
        !hnotes.iter().any(|n| n == "fast_path:strict_exact"),
        "an explicit hybrid request must not take the fast path: {hnotes:?}"
    );
    assert!(
        hnotes.iter().any(|n| n.starts_with("vector_unavailable")),
        "an explicit hybrid request must try (and report) the dead provider: {hnotes:?}"
    );
}

#[test]
fn large_get_matches_the_original_pretty_and_compact_json_bytes() {
    let text = (0..500).map(|n| format!("{n} \"{}\"\n", "内容".repeat(100))).collect::<String>();
    let sb = Sandbox::offline("large-json", &[("large.md", &text)]);
    sb.index(&[]);
    let result = sb.verb("get", &["--path", "large.md"]);
    let v = result.assert_code(0).json();
    assert!(v["chunks"].as_array().unwrap().len() >= 128);
    assert_eq!(result.stdout, format!("{v:#}\n"));
    let compact = format!("{v}\n");
    let capped = sb.verb("get", &["--path", "large.md", "--max-bytes", &compact.len().to_string()]);
    assert_eq!(capped.assert_code(0).stdout, compact);
}

#[test]
fn get_max_bytes_caps_utf8_json_and_resumes_cleanly() {
    // Two notes of multi-chunk Chinese prose. A CJK character is three UTF-8
    // bytes, so a byte cap is exercised the way a real caller sees it.
    let long: String = (1..=40)
        .map(|i| format!("第{i}行：知识库中的中文笔记用于测试严格字节预算与断点续读。\n"))
        .collect();
    let body_a = format!("# 甲笔记\n\n{long}");
    let body_b = format!("# 乙笔记\n\n{long}");
    let sb = Sandbox::offline("max-bytes", &[("a.md", body_a.as_str()), ("b.md", body_b.as_str())]);
    sb.index(&[]);

    // One chunk id per file from search hits (path-mode chunks carry no id), so
    // the requested pair is guaranteed distinct.
    let search = sb.verb("search", &["--query", "知识库", "--limit", "10"]).assert_code(0).json();
    let id_for = |path: &str| -> String {
        search["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["path"] == path)
            .unwrap_or_else(|| panic!("no hit for {path}: {search}"))["chunk_id"]
            .as_str()
            .expect("a chunk id")
            .to_string()
    };
    let id1 = id_for("a.md");
    let id2 = id_for("b.md");
    let joined = format!("{id1},{id2}");

    // Measure the uncapped payloads: one chunk alone, and both together.
    let one_len = serde_json::to_vec(&sb.verb("get", &["--ids", &id1]).assert_code(0).json()).unwrap().len();
    let both_len = serde_json::to_vec(&sb.verb("get", &["--ids", &joined]).assert_code(0).json()).unwrap().len();
    assert!(both_len > one_len, "two chunks must be bigger than one: {both_len} vs {one_len}");
    // A cap that fits exactly one chunk but never both.
    let cap = both_len - 40;
    assert!(cap > one_len, "the cap must still fit a single chunk: {cap} vs {one_len}");
    assert!(cap < both_len, "the cap must be below the two-chunk payload: {cap} vs {both_len}");

    let out = sb.verb("get", &["--ids", &joined, "--max-bytes", &cap.to_string()]);
    out.assert_code(0);
    let first = out.json();
    // The hard invariant: the compact UTF-8 JSON is within the budget. A CJK
    // character costs three bytes here, not one.
    let compact = serde_json::to_vec(&first).unwrap();
    assert!(
        compact.len() <= cap,
        "response is {} bytes, over the {cap}-byte cap: {}",
        compact.len(),
        out.stdout
    );
    // End to end: a budgeted response is printed compactly, so what the caller
    // actually reads (stdout, trailing newline included) also honours the cap.
    assert!(
        out.stdout.len() <= cap,
        "printed {} bytes, over the {cap}-byte cap: {}",
        out.stdout.len(),
        out.stdout
    );
    assert_eq!(first["truncated"], true, "a capped response must say so: {first}");
    let next_id = first["next_id"].as_str().expect("a resume cursor").to_string();
    assert_eq!(next_id, id2, "the cursor must point at the chunk that did not fit: {first}");
    // Exactly one chunk fit, and it is whole (never a half-line).
    let first_chunks = first["chunks"].as_array().unwrap();
    assert_eq!(first_chunks.len(), 1, "{first}");
    assert!(first_chunks[0]["text"].as_str().map(|t| !t.is_empty()).unwrap_or(false), "{first}");

    // Resume from the cursor: the one remaining chunk now fits whole and the
    // response is complete (no further cursor).
    let more = sb.verb("get", &["--ids", &next_id, "--max-bytes", &cap.to_string()]).assert_code(0).json();
    let resumed = more["chunks"].as_array().unwrap();
    assert_eq!(resumed.len(), 1, "{more}");
    assert_eq!(resumed[0]["chunk_id"], next_id.as_str(), "{more}");
    assert_eq!(resumed[0]["path"], "b.md", "{more}");
    assert!(
        resumed[0]["text"].as_str().map(|t| !t.is_empty()).unwrap_or(false),
        "the resumed chunk carries its text: {more}"
    );
    assert!(more.get("truncated").is_none(), "the final page is not truncated: {more}");

    // A zero budget is refused loudly (validate_get), never silently ignored.
    let zero = sb.verb("get", &["--ids", &joined, "--max-bytes", "0"]);
    zero.assert_code(1);
    assert_eq!(zero.stdout, "", "a refused request prints nothing on stdout");
    assert!(zero.error().contains("max_bytes"), "{}", zero.stderr);
}

#[test]
fn oversized_first_line_suggests_chunk_id_without_a_looping_cursor() {
    let body = format!("intro\n{}\nlast", "正文".repeat(5000));
    let sb = Sandbox::offline("long-line", &[("a.md", &body)]);
    sb.index(&[]);
    let get = |cap: &str| sb.verb("get", &["--path", "a.md", "--from-line", "2", "--max-bytes", cap]);
    let page = get("512").assert_code(0).json();
    assert!(page.get("next_line").is_none(), "{page}");
    assert_eq!(page["chunks"], serde_json::json!([]));
    let error = get("1").assert_code(1).error();
    for message in [page["hint"].as_str().unwrap(), &error] {
        assert!(message.contains("chunk_id"), "{message}");
        assert!(!message.contains("max_lines"), "{message}");
    }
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
fn doctor_and_search_agree_when_the_embedding_model_changes() {
    let stub = Stub::start();
    let sb = stub_sandbox("changed-model", &stub);
    sb.index(&[]);
    let original = std::fs::read_to_string(&sb.config).unwrap();
    std::fs::write(&sb.config, original.replace("stub-embed", "replacement")).unwrap();
    let before = stub.embedded();
    for args in [&[][..], &["--smoke-query", "alpha"][..]] {
        let report = sb.verb("doctor", args).json();
        assert_eq!(report["status"], "degraded", "{report}");
        assert!(report["checks"].as_array().unwrap().iter().any(|row|
            row["component"] == "collection:wiki" && row["detail"].as_str().unwrap().contains("profile_mismatch")));
        if !args.is_empty() {
            assert_eq!(report["smoke"]["top_path"], "alpha.md");
            assert!(report["checks"].as_array().unwrap().iter().any(|r| r["component"] == "smoke" && r["degraded"] == true));
        }
    }
    let status = sb.verb("status", &[]).json();
    assert_eq!(status["collections"][0]["profile_mismatch"], true);
    assert!(status["capabilities"].as_array().unwrap().iter().any(|v|
        v["name"] == "vectors" && v["state"] == "degraded"));
    assert_eq!(stub.embedded(), before, "no compatible collection could use this query vector");
    // The stored width still matches, but the new provider can't supply it.
    let narrow = original.replace("native_dims = 8", "native_dims = 4");
    std::fs::write(&sb.config, format!("{narrow}\nmrl_dimensions = 8\n")).unwrap();
    assert_eq!(sb.verb("doctor", &[]).json()["status"], "failing");
    std::fs::write(&sb.config, original).unwrap();
    run_doctor_ok(&sb);
}

#[test]
fn doctor_smoke_reports_a_provider_outage_with_cold_and_warm_queries() {
    let stub = Stub::start();
    let sb = stub_sandbox("doctor-smoke-provider", &stub);
    sb.index(&[]);
    sb.verb("search", &["--query", "alpha"]).assert_code(0);
    let cache_hit = sb.verb("search", &["--query", "alpha", "--explain"]);
    assert_eq!(cache_hit.json()["routing"]["cache_hit"], true);

    // A warm smoke must validate the provider even when search already has a vector.
    let before = stub.embedded();
    let healthy = sb.verb("doctor", &["--smoke-query", "alpha"]);
    healthy.assert_code(0);
    assert_eq!(healthy.json()["status"], "ok");
    assert_eq!(stub.embedded(), before + 1);

    stub.unavailable.store(true, Ordering::Relaxed);
    run_doctor_ok(&sb);
    for (query, path) in [("alpha", "alpha.md"), ("bravo", "bravo.md")] {
        let out = sb.verb("doctor", &["--smoke-query", query]);
        out.assert_code(0);
        assert_eq!(out.stderr, "");
        let report = out.json();
        assert_eq!(report["status"], "degraded", "{report}");
        assert_eq!(report["smoke"]["top_path"], path, "{report}");
        let check = report["checks"].as_array().unwrap().iter()
            .find(|c| c["component"] == "smoke").unwrap();
        assert_eq!(check["degraded"], true, "{report}");
        assert!(check["detail"].as_str().unwrap().contains("HTTP 503"), "{check}");
    }

    // Full blood automatically enables a wired reranker when enabled is omitted.
    let mut config = std::fs::read_to_string(&sb.config).unwrap();
    config.push_str(&format!("\n[reranker]\nbase_url = {:?}\nmodel = \"stub-rerank\"\n", stub.url));
    std::fs::write(&sb.config, config).unwrap();
    let out = sb.verb("doctor", &["--smoke-query", "ledger"]);
    out.assert_code(0);
    let report = out.json();
    assert_eq!(report["status"], "degraded", "{report}");
    assert!(report["smoke"]["notes"].as_array().unwrap().iter().any(|note| {
        note.as_str().unwrap_or_default().starts_with("rerank_unavailable: rerank HTTP 503")
    }), "{report}");
}

#[test]
fn doctor_smoke_retains_full_blood_synonyms() {
    let stub = Stub::start();
    stub.unavailable.store(true, Ordering::Relaxed);
    let sb = Sandbox::build(
        "doctor-smoke-synonyms",
        &[("patrol.md", "# Patrol\n\nbluejay nesting record.\n"),
          ("ledger.md", "# Bird ledger\n\nSeasonal bluejay sightings.\n")],
        &format!(r#"
[provider]
kind = "none"
[search]
full_blood = true
[synonyms]
enabled = false
groups = [["corvidprobe", "bluejay"]]
[reranker]
base_url = {:?}
model = "stub-rerank"
"#, stub.url),
    );
    sb.index(&[]);
    // Probe both the lexical synonym expansion and the single-candidate shortcut.
    for query in ["corvidprobe", "patrol"] {
        let out = sb.verb("doctor", &["--smoke-query", query]);
        let report = out.assert_code(0).json();
        assert!(report["smoke"]["hits"].as_u64().unwrap() > 0, "{report}");
        assert_eq!(report["status"], "degraded", "{report}");
        assert!(report["smoke"]["notes"].as_array().unwrap().iter().any(|note| {
            note.as_str().unwrap_or_default().starts_with("rerank_unavailable: rerank HTTP 503")
        }), "{report}");
    }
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

    let out = sb.verb_env("index", &[], &[("KEEN_OPTIMIZE", "1")]);
    out.assert_code(1);
    let db = rusqlite::Connection::open(sb.index_dir.join("collections/wiki.sqlite")).unwrap();
    let stats: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='sqlite_stat1')",
        [], |r| r.get(0)).unwrap();
    assert!(!stats, "a partial batch must not update planner statistics");
    drop(db);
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

#[test]
fn index_provider_errors_point_to_the_embedding_report() {
    let stub = Stub::start();
    let notes: Vec<_> = ["a.md", "b.md", "c.md", "d.md", "e.md", "f.md"]
        .iter().map(|&path| (path, format!("# {path}\n\nUnique content for {path}."))).collect();
    let refs: Vec<_> = notes.iter().map(|(path, text)| (*path, text.as_str())).collect();
    for with_broken_document in [false, true] {
        let sb = Sandbox::with_stub("index-provider-error", &refs, &stub.url);
        // Each real response has 8 dimensions. A wrong configured dimension
        // fails after HTTP success and trips the breaker without retries.
        let cfg = std::fs::read_to_string(&sb.config).unwrap().replace("native_dims = 8", "native_dims = 7");
        std::fs::write(&sb.config, cfg).unwrap();
        if with_broken_document {
            std::fs::write(sb.root.join("vault/broken.md"), [0xff]).unwrap();
        }
        let out = sb.verb("index", &[]);
        out.assert_code(1);
        let report = &out.json()["reports"][0];
        assert_eq!(report["failed_documents"].as_array().unwrap().len(), usize::from(with_broken_document));
        assert!(report["embed_skipped"].as_str().unwrap().contains("provider failures"), "{report}");
        let error = out.error();
        assert!(error.contains("reports[].first_error") && error.contains("reports[].embed_skipped"), "{error}");
        assert_eq!(error.contains("reports[].failed_documents"), with_broken_document, "{error}");
    }
}

// ------------------------------------------------------------- the spend guard

/// A loopback OpenAI-compatible `/embeddings` endpoint that logs every text it
/// is asked to embed. `keen-core`'s own stub is crate-private, so the CLI tests
/// carry a copy.
struct Stub {
    url: String,
    inputs: Arc<Mutex<Vec<String>>>,
    unavailable: Arc<AtomicBool>,
}

/// Shared `(arrived, released)` barrier state for [`StubGate`].
type GateState = Arc<(Mutex<(bool, bool)>, Condvar)>;

/// Deterministic barrier for `/embeddings` requests whose input contains
/// `needle`. Replaces sleep-based overlap in multi-collection refresh tests.
struct StubGate {
    needle: &'static str,
    state: GateState,
}

impl StubGate {
    fn wait_arrived(&self, timeout: std::time::Duration) {
        let (lock, cv) = &*self.state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |s| !s.0)
            .unwrap_or_else(|e| e.into_inner());
        let (arrived, released) = *guard;
        drop(guard);
        assert!(arrived, "timed out waiting for stub request matching {:?}", self.needle);
        assert!(!released, "the foreground response did not return while the background worker was blocked");
    }

    fn release(&self) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = true;
        cv.notify_all();
    }
}

impl Drop for StubGate {
    fn drop(&mut self) {
        self.release();
    }
}

impl Stub {
    fn start() -> Self {
        Self::spawn(None)
    }

    /// Stub that pauses any `/embeddings` request containing `needle` until the
    /// caller invokes `gate.release()`.
    fn start_gated(needle: &'static str) -> (Self, StubGate) {
        let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let stub = Self::spawn(Some((needle, state.clone())));
        (stub, StubGate { needle, state })
    }

    fn spawn(gate: Option<(&'static str, GateState)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let seen = inputs.clone();
        let unavailable = Arc::new(AtomicBool::new(false));
        let fail = unavailable.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let seen = seen.clone();
                let gate = gate.clone();
                let fail = fail.clone();
                std::thread::spawn(move || serve(stream, &seen, gate, &fail));
            }
        });
        Self { url, inputs, unavailable }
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

fn serve(
    mut stream: std::net::TcpStream,
    seen: &Mutex<Vec<String>>,
    gate: Option<(&'static str, GateState)>,
    unavailable: &AtomicBool,
) {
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
    if unavailable.load(Ordering::Relaxed) {
        let _ = write!(stream, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let req: Value = serde_json::from_slice(&body).unwrap();
    let texts: Vec<String> = match &req["input"] {
        Value::Array(items) => items.iter().map(|t| t.as_str().unwrap().to_string()).collect(),
        Value::String(one) => vec![one.clone()],
        other => panic!("unexpected embeddings input: {other}"),
    };
    if let Some((needle, state)) = gate {
        if texts.iter().any(|t| t.contains(needle)) {
            let (lock, cv) = &*state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.0 = true;
            cv.notify_all();
            let (mut guard, timeout) = cv
                .wait_timeout_while(guard, std::time::Duration::from_secs(30), |s| !s.1)
                .unwrap_or_else(|e| e.into_inner());
            if timeout.timed_out() {
                // Release the whole fixture if a regression holds up the client.
                guard.1 = true;
                cv.notify_all();
            }
        }
    }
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
fn empty_collections_never_expand_to_default_reads_or_model_calls() {
    let stub = Stub::start();
    let sb = stub_sandbox("empty-selection", &stub);
    assert_eq!(sb.index(&[])["embedded"], 4);
    let rerank = TcpListener::bind("127.0.0.1:0").unwrap();
    rerank.set_nonblocking(true).unwrap();
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    let url = rerank.local_addr().unwrap();
    std::fs::write(&sb.config, format!(
        "{cfg}\n[search]\nauto_sync = false\n[reranker]\nbase_url = 'http://{url}'\nmodel = 'stub-rerank'\ntimeout_secs = 1\n"
    )).unwrap();
    for args in [
        &["search", "--query", "ledger", "--rerank", "on"][..],
        &["get", "--path", "alpha.md"],
        &["miss", "--query", "ledger", "--path", "alpha.md"],
    ] {
        let out = sb.run(&[args, &["--collections", ""]].concat());
        assert_eq!(stub.embedded(), 4, "{args:?}");
        assert_eq!(rerank.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(out.assert_code(1).error(), "--collection must name at least one collection");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn index_preflights_the_whole_selection_before_writing_or_spending() {
    let stub = Stub::start();
    let sb = stub_sandbox("preflight", &stub);
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    for (selection, extra, bad) in [
        ("", "", "collection"),
        (" , ", "", "collection"),
        ("wiki,typo", "", "typo"),
        ("all,typo", "", "typo"),
        ("all", "path = 'missing'", "second"),
        ("wiki,second", "path = 'vault'\nmrl_dimensions = 0", "second"),
        ("wiki,second", "path = 'vault'\nmrl_dimensions = 16", "second"),
    ] {
        if !extra.is_empty() {
            std::fs::write(&sb.config, format!("{cfg}[[collections]]\nname = 'second'\n{extra}\n")).unwrap();
        }
        let out = sb.verb("index", &["--collections", selection]);
        assert!(out.assert_code(1).error().contains(bad), "{}", out.stderr);
        assert_eq!(stub.embedded(), 0, "{selection}: {extra}");
        assert!(!sb.index_dir.join("collections/wiki.sqlite").exists());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn storage_limit_applies_to_the_selected_prefix_before_starting_a_batch() {
    let stub = Stub::start();
    let sb = stub_sandbox("vec-width", &stub);
    let cfg = std::fs::read_to_string(&sb.config).unwrap().replace("native_dims = 8", "native_dims = 16384");
    let cfg = format!("{cfg}mrl_dimensions=8192\n[[collections]]\nname='second'\npath='vault'\n");
    std::fs::write(&sb.config, format!("{cfg}mrl_dimensions=8193\n")).unwrap();
    let args = ["--collections", "all", "--no-embed"];
    let error = sb.verb("index", &args).assert_code(1).error();
    assert!(error.contains("second") && error.contains("8192"), "{error}");
    assert!(!sb.index_dir.join("collections/wiki.sqlite").exists());
    std::fs::write(&sb.config, format!("{cfg}embed=false\n")).unwrap();
    let output = sb.verb("index", &args);
    let batch = output.assert_code(0).json();
    assert_eq!(batch["reports"].as_array().unwrap().len(), 2);
    assert_eq!(batch["reports"][1]["pending_chunks"], 0);
    assert_eq!(stub.embedded(), 0);
}

#[test]
fn lexical_edits_keep_moved_vectors_in_the_original_encoding() {
    let stub = Stub::start();
    let section = |i| format!("# Week {i}\n\n{}\n\n", format!("第 {i} 周记录现金流的变化。 ").repeat(14));
    let body: String = (1..=8).map(section).collect();
    let sb = Sandbox::with_stub("move-disabled", &[("notes.md", &body)], &stub.url);
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    let original = format!("{cfg}chunking='markdown'\nmrl_dimensions=4\nquantization='f32'\n");
    std::fs::write(&sb.config, &original).unwrap();
    let n = sb.index(&[])["embedded"].as_u64().unwrap();
    assert!(n >= 4);
    let disabled = format!("{cfg}chunking='markdown'\nembed=false\n").replace("stub-embed", "other");
    std::fs::write(&sb.config, disabled).unwrap();
    std::fs::write(sb.root.join("vault/notes.md"), section(0) + &body).unwrap();
    let report = sb.index(&[]);
    assert_eq!(report["chunks_reused"], n, "{report}");
    assert_eq!(stub.embedded(), n as usize);
    std::fs::write(&sb.config, original).unwrap();
    assert_eq!(sb.index(&["--embed-limit", "1"])["embedded"], 1);
    assert_eq!(stub.embedded(), n as usize + 1);
}

#[test]
fn index_rejects_impossible_mrl_without_pinning_a_bad_profile() {
    let stub = Stub::start();
    let sb = stub_sandbox("mrl", &stub);
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    std::fs::write(&sb.config, format!("{cfg}mrl_dimensions = 16\n")).unwrap();
    let health = sb.verb("doctor", &[]).json();
    assert!(health.to_string().contains("mrl_dimensions"), "{health}");
    for flags in [&[][..], &["--no-embed"]] {
        let out = sb.verb("index", flags);
        let error = out.assert_code(1).error();
        assert_eq!(stub.embedded(), 0);
        assert!(error.contains("mrl_dimensions") && error.contains("native_dims"), "{error}");
        assert!(!sb.index_dir.join("collections/wiki.sqlite").exists());
    }
    let fixed = format!("{cfg}mrl_dimensions = 4\n");
    std::fs::write(&sb.config, &fixed).unwrap();
    assert_eq!(sb.index(&[])["embedded"], 4);
    // The native size may be unknown when a usable MRL width is supplied.
    std::fs::write(&sb.config, fixed.replace("native_dims = 8", "")).unwrap();
    assert_eq!(sb.index(&[])["unchanged"], 4);
}

#[test]
fn index_preserves_completed_reports_on_later_database_failure() {
    let sb = Sandbox::offline("partial-batch", &notes());
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    std::fs::write(&sb.config, format!("{cfg}[[collections]]\nname = 'second'\npath = 'vault'\n")).unwrap();
    std::fs::create_dir_all(sb.index_dir.join("collections/second.sqlite")).unwrap();
    let out = sb.verb("index", &["--collections", "all"]);
    assert!(out.assert_code(1).error().contains("second"), "{}", out.stderr);
    let result = out.json();
    assert_eq!(result["ok"], false);
    assert_eq!(result["partial"], true);
    assert_eq!(result["failed_collection"], "second");
    assert_eq!(result["reports"][0]["collection"], "wiki");
    assert_eq!(result["reports"][0]["indexed"], 2);
}

#[test]
fn index_background_isolates_unknown_and_unusable_collections() {
    let stub = Stub::start();
    let sb = stub_sandbox("bg-preflight", &stub);
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    std::fs::write(&sb.config, format!(
        "{cfg}[[collections]]\nname = 'bad'\npath = 'vault'\nmrl_dimensions = 16\n\
         [[collections]]\nname = 'gone'\npath = 'missing'\n"
    )).unwrap();
    let out = sb.verb("index", &["--background", "--collections", "typo,bad,gone,wiki"]);
    out.assert_code(0);
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    for name in ["typo", "bad", "gone"] {
        assert_eq!(diag_events_for(&sb, "index_refresh_error", name), 1, "{name}");
        assert!(!sb.index_dir.join(format!("collections/{name}.sqlite")).exists());
    }
    assert_eq!(diag_events_for(&sb, "index_complete", "wiki"), 1);
    assert_eq!(stub.embedded(), 4);

    // If the config itself is unreadable, only valid names may identify sync files.
    std::fs::write(&sb.config, "[broken").unwrap();
    sb.verb("index", &["--background", "--collections", "../outside,wiki"]).assert_code(0);
    assert_eq!(diag_events_for(&sb, "index_refresh_error", "wiki"), 1);
    assert_eq!(diag_events_for(&sb, "index_refresh_error", "../outside"), 0);
}

#[test]
fn index_lexical_collection_ignores_provider_key_and_model_changes() {
    let stub = Stub::start();
    let sb = stub_sandbox("lexical-index", &stub);
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    let lexical = format!("{cfg}embed = false\n[[collections]]\nname = 'paid'\npath = 'vault'\n");
    std::fs::write(&sb.config, &lexical).unwrap();
    let first = sb.index(&[]);
    assert_eq!(first["pending_chunks"], 0, "{first}");
    assert!(stamp_text(&sb).trim().parse::<u128>().is_ok(), "{}", stamp_text(&sb));
    assert_eq!(stub.embedded(), 0);
    std::fs::write(&sb.config, &cfg).unwrap();
    assert_eq!(sb.index(&[])["embedded"], 4);

    let changed = lexical.replace("stub-embed", "other-model")
        .replace("native_dims = 8", "native_dims = 16\napi_key_file = 'missing.key'");
    std::fs::write(&sb.config, changed).unwrap();
    std::fs::write(sb.root.join("vault/new.md"), ZYMURGY).unwrap();
    assert_eq!(sb.index(&["--collection", "wiki"])["indexed"], 1);
    sb.verb("index", &["--background", "--collections", "paid,wiki"]).assert_code(0);
    assert_eq!(diag_events_for(&sb, "index_refresh_error", "paid"), 1);
    assert_eq!(diag_events_for(&sb, "index_complete", "wiki"), 4);

    // Only the original model may reuse these vectors and fill the new gap.
    std::fs::write(&sb.config, cfg.replace("stub-embed", "other-model")).unwrap();
    assert!(sb.verb("index", &[]).assert_code(1).error().contains("profile"));
    assert_eq!(stub.embedded(), 4);
    std::fs::write(&sb.config, cfg).unwrap();
    assert_eq!(sb.index(&[])["embedded"], 1);
}

#[test]
fn no_embed_builds_the_keyword_index_without_calling_the_provider() {
    let stub = Stub::start();
    // The background gate is off here on purpose: this test counts exactly what
    // `keen index` sends to the provider, and a hybrid search would otherwise
    // detach a refresh that embeds the backlog it just left behind.
    let sb = stub_sandbox("no-embed", &stub);

    let first = sb.index(&["--no-embed"]);
    let chunks = first["chunks_written"].as_u64().unwrap();
    assert_eq!(chunks, 4, "{first}");
    assert_eq!(first["embedded"], 0);
    assert_eq!(first["pending_chunks"], chunks, "every chunk is still waiting for a vector: {first}");
    assert!(first.get("embed_skipped").is_none(), "--no-embed is a choice, not a skipped pass: {first}");
    assert_eq!(stub.embedded(), 0, "nothing may reach the provider");
    // The keyword index already answers. The background gate stays off for
    // this test: it counts exactly what `keen index` sends to the provider.
    let found = sb.verb_env(
        "search",
        &["--query", "ledger", "--rerank", "off"],
        &[("KEEN_NO_BG_SPAWN", "1")],
    );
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
    let cfg = std::fs::read_to_string(&s.config).unwrap();
    std::fs::write(&s.config, cfg.replace("\"wiki\"", "\"old\"")).unwrap();
    s.index(&[]);
    std::fs::write(&s.config, cfg).unwrap();
    assert!(stamp_path_of(&s, "old").exists());
    let other = s.index_dir.join("collections/other.sqlite");
    let lonely = s.index_dir.join("collections/lonely.sqlite-wal");
    std::fs::write(&other, b"x").unwrap();
    std::fs::write(&lonely, b"wal").unwrap();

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
    assert!(!stamp_path_of(&s, "old").exists());
    assert_eq!(std::fs::read(&other).unwrap(), b"x");
    assert_eq!(std::fs::read(&lonely).unwrap(), b"wal");
    assert!(s.index_dir.join("collections/wiki.sqlite").exists(), "the configured collection stays");
    let again = s.verb("prune", &[]);
    assert!(again.json()["orphans"].as_array().unwrap().is_empty(), "pruning is idempotent");
}

/// `status` reports every optional capability, so "switched off" is distinct
/// from "broken".
#[test]
fn migration_is_explicit_and_idempotent_without_embedding() {
    let stub = Stub::start();
    let sb = stub_sandbox("migrate", &stub);
    sb.verb("migrate", &[]).assert_code(2);
    sb.verb("migrate", &["--collection", "wiki"]).assert_code(1);
    assert!(!sb.index_dir.join("collections/wiki.sqlite").exists());
    sb.index(&["--no-embed"]);
    sb.verb("migrate", &["--collection", "all,typo"]).assert_code(1);
    for selection in ["wiki", "all"] {
        let report = sb.verb("migrate", &["--collection", selection]).assert_code(0).json();
        assert_eq!(report["vector_backend"], "turso");
        assert_eq!(report["collections"][0]["converted"], 0);
    }
    let status = sb.verb("status", &[]).assert_code(0).json();
    assert_eq!(status["collections"][0]["vector_backend"], "turso");
    assert_eq!(stub.embedded(), 0);
}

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


// ------------------------------------------------------ detached background refresh

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn stamp_path(sb: &Sandbox) -> PathBuf {
    stamp_path_of(sb, "wiki")
}

fn stamp_path_of(sb: &Sandbox, name: &str) -> PathBuf {
    sb.index_dir.join("collections").join(format!("{name}.sqlite.sync"))
}

fn stamp_text(sb: &Sandbox) -> String {
    std::fs::read_to_string(stamp_path(sb)).unwrap_or_default()
}

/// Whether nobody holds `<collection>.sqlite.sync` right now.
fn lock_is_free(path: &std::path::Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(|f| f.try_lock().is_ok())
        .unwrap_or(false)
}

/// A stale stamp is what a vault edited outside the cooldown looks like.
fn age_the_stamp(sb: &Sandbox) {
    std::fs::write(stamp_path(sb), "1").unwrap();
}

/// A detached child publishes `running:` while it works and its final stamp
/// just before it releases the lock, and every stamp write truncates the file
/// first. "Settled" therefore means a final stamp is on disk *and* the lock is
/// free: an empty read is a write in flight, not a finished refresh.
fn wait_for_settled_stamp(sb: &Sandbox) {
    wait_for_settled_stamp_of(sb, "wiki");
}

fn wait_for_settled_stamp_of(sb: &Sandbox, name: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(stamp_path_of(sb, name)).unwrap_or_default();
        let in_flight = text.is_empty() || text.starts_with("running:") || text.starts_with("spawning:");
        if !in_flight && lock_is_free(&stamp_path_of(sb, name)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background refresh never settled: {text}\nlog: {}",
            std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn notes_of(search: &Value) -> Vec<String> {
    search["notes"]
        .as_array()
        .unwrap_or_else(|| panic!("no notes array: {search}"))
        .iter()
        .map(|n| n.as_str().unwrap_or_default().to_string())
        .collect()
}

fn diag_events(sb: &Sandbox, event: &str) -> usize {
    let log = std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default();
    log.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|ev| ev["event"] == event)
        .count()
}

/// The same, for one collection only.
fn diag_events_for(sb: &Sandbox, event: &str, collection: &str) -> usize {
    let log = std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default();
    log.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|ev| ev["event"] == event && ev["collection"] == collection)
        .count()
}

#[test]
fn search_answers_from_the_current_index_and_detaches_one_refresh() {
    let sb = Sandbox::build(
        "bg-refresh",
        &notes(),
        "[provider]\nkind = \"none\"\n[search]\nauto_sync_cooldown_secs = 0\n",
    );
    sb.index(&[]);
    std::fs::write(
        sb.root.join("vault/cobalt.md"),
        "# Cobalt\n\nThe cobalt beacon marks the harbour entrance.\n",
    )
    .unwrap();

    // The search answers immediately from the index as it was, says a detached
    // refresh was started, and prints nothing on stderr.
    let first = sb.verb("search", &["--query", "cobalt beacon"]);
    first.assert_code(0);
    assert_eq!(first.stderr, "", "the detached child must not write to the parent's stderr");
    let json = first.json();
    assert!(hit_paths(&json).is_empty(), "no synchronous indexing: {json}");
    let notes = notes_of(&json);
    assert!(notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    assert_eq!(
        notes.iter().filter(|n| n.starts_with("index_refresh_reminder:")).count(),
        1,
        "{notes:?}"
    );

    // The child finishes on its own and the next search finds the new note.
    wait_for_settled_stamp(&sb);
    let second = sb.verb("search", &["--query", "cobalt beacon"]);
    second.assert_code(0);
    assert_eq!(hit_paths(&second.json()), vec!["cobalt.md".to_string()], "{}", second.stdout);

    // The refresh leaves a clean stamp and a complete index behind.
    let status = sb.verb("status", &[]);
    status.assert_code(0);
    let collections = status.json()["collections"].as_array().unwrap().clone();
    assert_eq!(collections[0]["docs"], 3, "{collections:?}");
    assert_eq!(collections[0]["chunks"], 3, "{collections:?}");
    assert_eq!(collections[0]["vectors"], 0, "an offline index stores no vectors: {collections:?}");
}

#[test]
fn a_hybrid_search_pays_the_deferred_backlog_in_the_background() {
    let stub = Stub::start();
    let owned = four_notes();
    let notes: Vec<(&str, &str)> = owned.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let sb = Sandbox::build(
        "bg-embed",
        &notes,
        &format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"stub-embed\"\n\
             native_dims = 8\nbatch_size = 2\n",
            stub.url
        ),
    );
    // `--no-embed` leaves an `embed_deferred` backoff and a vector backlog.
    let first = sb.index(&["--no-embed"]);
    assert!(first["pending_chunks"].as_u64().unwrap() > 0, "{first}");
    assert!(stamp_text(&sb).starts_with("backoff:"), "{}", stamp_text(&sb));

    // A hybrid search is allowed to bypass that single backoff and pay for it.
    let out = sb.verb("search", &["--query", "ledger", "--rerank", "off"]);
    out.assert_code(0);
    assert!(notes_of(&out.json()).iter().any(|n| n == "index_refresh:wiki:requested"), "{}", out.stdout);

    wait_for_settled_stamp(&sb);
    let status = sb.verb("status", &[]);
    status.assert_code(0);
    let collections = status.json()["collections"].as_array().unwrap().clone();
    assert_eq!(collections[0]["vectors_pending"], 0, "the detached refresh embedded the backlog: {collections:?}");
    assert!(stub.embedded() > 0, "the refresh really did call the provider");
}

#[test]
fn a_held_sync_lock_reports_a_running_refresh_with_an_eta_and_spawns_nothing() {
    let (stub, gate) = Stub::start_gated("An extra note");
    let sb = Sandbox::build(
        "bg-busy",
        &notes(),
        &format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"stub-embed\"\n\
             native_dims = 8\n[search]\nauto_sync_cooldown_secs = 0\n",
            stub.url
        ),
    );
    sb.index(&["--no-embed"]);
    // Seed a previous duration so even a fast fixture has an estimate.
    {
        let db = sb.index_dir.join("collections/wiki.sqlite");
        let conn = keen_core::schema::open_rw(&db, 8, "int8").unwrap();
        keen_core::schema::upsert_meta(&conn, "sync_last_secs", "30").unwrap();
    }
    std::fs::write(sb.root.join("vault/extra.md"), "# Extra\n\nAn extra note about the extra ledger.\n").unwrap();
    let first = sb.verb("search", &["--query", "zymurgy"]);
    first.assert_code(0);
    assert!(notes_of(&first.json()).iter().any(|n| n == "index_refresh:wiki:requested"));
    gate.wait_arrived(std::time::Duration::from_secs(10));

    let out = sb.verb("search", &["--query", "zymurgy", "--mode", "lexical"]);
    out.assert_code(0);
    let json = out.json();
    assert!(!hit_paths(&json).is_empty(), "the current index still answers: {json}");
    let notes = notes_of(&json);
    assert!(
        notes.iter().any(|n| n.starts_with("index_refresh:wiki:running:eta~")),
        "{notes:?}"
    );
    assert!(!notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    assert_eq!(diag_events(&sb, "index_refresh_requested"), 1, "no second child may be started");
    assert_eq!(diag_events(&sb, "index_refresh_running"), 1);
    gate.release();
    wait_for_settled_stamp(&sb);
}

#[test]
fn a_crashed_running_stamp_is_refreshed_at_once() {
    // Default 60 s cooldown: only the crash-remnant rule can trigger a refresh.
    let sb = Sandbox::offline("bg-crashed", &notes());
    sb.index(&[]);
    std::fs::write(stamp_path(&sb), format!("running:{}:900", now_ms())).unwrap();

    let out = sb.verb("search", &["--query", "zymurgy"]);
    out.assert_code(0);
    let notes = notes_of(&out.json());
    assert!(notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    wait_for_settled_stamp(&sb);
}

#[test]
fn two_adjacent_searches_start_exactly_one_background_refresh() {
    let sb = Sandbox::offline("bg-once", &notes());
    sb.index(&[]);
    age_the_stamp(&sb);
    std::fs::write(
        sb.root.join("vault/extra.md"),
        "# Extra\n\nAn extra note about the extra ledger.\n",
    )
    .unwrap();

    let first = sb.verb("search", &["--query", "extra ledger"]);
    first.assert_code(0);
    assert!(notes_of(&first.json()).iter().any(|n| n == "index_refresh:wiki:requested"));

    // The second search either sees the child holding the lock, or a live
    // `spawning:` stamp, or a clean stamp inside the cooldown. Never a second run.
    let second = sb.verb("search", &["--query", "extra ledger"]);
    second.assert_code(0);
    assert!(
        !notes_of(&second.json()).iter().any(|n| n == "index_refresh:wiki:requested"),
        "{}",
        second.stdout
    );
    assert_eq!(diag_events(&sb, "index_refresh_requested"), 1, "exactly one child");
    wait_for_settled_stamp(&sb);
}

#[test]
fn an_unbuilt_collection_or_a_missing_vault_is_reported_not_refreshed() {
    let sb = Sandbox::offline("bg-skips", &notes());
    // A second and third collection that are configured but unusable.
    let cfg = std::fs::read_to_string(&sb.config).unwrap();
    std::fs::write(
        &sb.config,
        format!(
            "{cfg}\n[[collections]]\nname = \"ghost\"\npath = {}\ninclude_by_default = true\n\
             [[collections]]\nname = \"gone\"\npath = {}\ninclude_by_default = true\n",
            serde_json::json!(sb.root.join("ghost")),
            serde_json::json!(sb.root.join("gone"))
        ),
    )
    .unwrap();
    for name in ["ghost", "gone"] {
        std::fs::create_dir_all(sb.root.join(name)).unwrap();
        std::fs::write(sb.root.join(name).join("n.md"), "# N\n\na note\n").unwrap();
    }
    let built = sb.verb("index", &["--collections", "all"]);
    built.assert_code(0);
    assert_eq!(built.json()["reports"].as_array().unwrap().len(), 3, "{}", built.stdout);
    std::fs::remove_file(sb.index_dir.join("collections/ghost.sqlite")).unwrap();
    std::fs::remove_file(sb.index_dir.join("collections/ghost.sqlite.sync")).unwrap();
    std::fs::remove_dir_all(sb.root.join("gone")).unwrap();
    age_the_stamp(&sb);

    let out = sb.verb("search", &["--query", "note", "--collections", "wiki,ghost,gone"]);
    out.assert_code(0);
    let notes = notes_of(&out.json());
    assert!(notes.iter().any(|n| n == "index_refresh:ghost:skipped:not_built"), "{notes:?}");
    assert!(notes.iter().any(|n| n == "index_refresh:gone:skipped:vault_missing"), "{notes:?}");
    assert!(notes.iter().any(|n| n == "index_refresh:wiki:requested"), "{notes:?}");
    assert!(!sb.index_dir.join("collections/ghost.sqlite.sync").exists(), "an unbuilt collection gets no lock file");
    wait_for_settled_stamp(&sb);
}

#[test]
fn a_lexical_search_refreshes_in_the_background_without_calling_the_provider() {
    let stub = Stub::start();
    let sb = Sandbox::build(
        "bg-lexical",
        &notes(),
        &format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"stub-embed\"\n\
             native_dims = 8\nbatch_size = 2\n[search]\nauto_sync_cooldown_secs = 0\n",
            stub.url
        ),
    );
    sb.index(&["--no-embed"]);
    let before = stub.embedded();
    std::fs::write(
        sb.root.join("vault/lexical.md"),
        "# Lexical\n\nA purely lexical note about the lexical beacon.\n",
    )
    .unwrap();

    let out = sb.verb("search", &["--query", "lexical beacon", "--mode", "lexical"]);
    out.assert_code(0);
    assert!(notes_of(&out.json()).iter().any(|n| n == "index_refresh:wiki:requested"), "{}", out.stdout);

    // `--mode lexical` passes `--no-embed` to the detached child: the keyword
    // index is refreshed, and not one request reaches the provider.
    wait_for_settled_stamp(&sb);
    assert_eq!(stub.embedded(), before, "a lexical refresh must cost zero embeddings");
    let found = sb.verb("search", &["--query", "lexical beacon", "--mode", "lexical"]);
    found.assert_code(0);
    assert_eq!(hit_paths(&found.json()), vec!["lexical.md".to_string()], "{}", found.stdout);
}

#[test]
fn the_removed_auto_sync_budget_key_is_refused() {
    let sb = Sandbox::build(
        "bg-budget-key",
        &notes(),
        "[provider]\nkind = \"none\"\n[search]\nauto_sync_budget_ms = 3000\n",
    );
    let out = sb.verb("search", &["--query", "zymurgy"]);
    out.assert_code(1);
    assert!(out.error().contains("auto_sync_budget_ms"), "{}", out.stderr);
}

#[test]
fn the_background_kill_switch_keeps_the_gate_silent_and_spawns_nothing() {
    let sb = Sandbox::build(
        "bg-killswitch",
        &notes(),
        "[provider]\nkind = \"none\"\n[search]\nauto_sync_cooldown_secs = 0\n",
    );
    sb.index(&[]);
    std::fs::write(sb.root.join("vault/quiet.md"), "# Quiet\n\na quiet note\n").unwrap();
    age_the_stamp(&sb);

    let out = Command::new(env!("CARGO_BIN_EXE_keen"))
        .args(["search", "--query", "quiet note"])
        .current_dir(&sb.root)
        .env("HOME", sb.root.join("home"))
        .env("KEEN_CONFIG", &sb.config)
        .env("KEEN_INDEX_DIR", &sb.index_dir)
        .env("KEEN_NO_BG_SPAWN", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn keen");
    assert_eq!(out.status.code(), Some(0));
    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let notes = notes_of(&json);
    assert!(
        notes.iter().all(|n| !n.starts_with("index_refresh")),
        "a switched-off gate must not add notes: {notes:?}"
    );
    assert_eq!(diag_events(&sb, "index_refresh_requested"), 0, "no child may be started");
    // The stamp is still the stale one: nothing ran at all.
    assert_eq!(stamp_text(&sb), "1");
}
#[test]
fn doctor_reports_a_failed_background_refresh_and_clears_after_index() {
    let sb = Sandbox::offline("doctor-diag", &notes());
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

    // A detached refresh that could not start is an issue, and the stamp it
    // left behind is a `backoff:`: doctor must report the collection as lagging.
    std::fs::write(
        sb.index_dir.join("keen.log"),
        "{\"ts\":\"2026-01-01T00:00:00Z\",\"ts_ms\":1,\"level\":\"error\",\"event\":\"index_refresh_error\",\"collection\":\"wiki\",\"detail\":\"boom\"}\n",
    )
    .unwrap();
    std::fs::write(stamp_path(&sb), "backoff:2:spawn_failed").unwrap();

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
    assert_eq!(diag["counts_24h"]["index_refresh_error"], 0, "the forged line is older than 24h: {diag}");
    assert!(
        diag["detail"].as_str().unwrap().contains("keen index --collection wiki"),
        "{diag}"
    );

    // Full `keen index` logs `index_complete` and stamps clean, clearing the lag.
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
fn a_background_refresh_names_the_collection_it_could_not_index() {
    let sb = Sandbox::offline("bg-doc-error", &notes());
    sb.index(&[]);
    // Invalid UTF-8: it can be listed and stat'd, but never read as text, so
    // the detached child records it without touching the healthy notes.
    std::fs::write(sb.root.join("vault/broken.md"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();
    age_the_stamp(&sb);

    let out = sb.verb("search", &["--query", "zymurgy"]);
    out.assert_code(0);
    assert!(notes_of(&out.json()).iter().any(|n| n == "index_refresh:wiki:requested"), "{}", out.stdout);
    wait_for_settled_stamp(&sb);

    let stamp = stamp_text(&sb);
    assert!(stamp.starts_with("backoff:") && stamp.ends_with(":error"), "{stamp}");

    // The failure is logged per collection, not as one anonymous event.
    let log = std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default();
    let event = log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|ev| ev["event"] == "index_refresh_error")
        .unwrap_or_else(|| panic!("the failing collection never reached the log: {log}"));
    assert_eq!(event["collection"], "wiki", "{event}");
    assert_eq!(event["level"], "error", "{event}");
    assert!(!event["detail"].as_str().unwrap_or_default().is_empty(), "{event}");

    let lag = sb.verb("doctor", &[]);
    lag.assert_code(0);
    let diag = lag.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag["degraded"], true, "{diag}");
    assert_eq!(diag["lagging_collections"][0]["name"], "wiki", "{diag}");
    assert!(diag["counts_24h"]["index_refresh_error"].as_u64().unwrap() >= 1, "{diag}");

    // Repairing the document and running a full index clears the lag.
    std::fs::write(sb.root.join("vault/broken.md"), "# Broken\n\nnow readable again.\n").unwrap();
    sb.index(&[]);
    let cleared = sb.verb("doctor", &[]);
    cleared.assert_code(0);
    let diag = cleared.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag["degraded"], false, "{diag}");
    assert_eq!(diag["lagging_collections"].as_array().unwrap().len(), 0, "{diag}");
}

#[test]
fn an_explicit_auto_sync_false_stays_silent_under_default_full_blood() {
    // The background gate spawns processes, so full_blood respects an explicit opt-out.
    let sb = Sandbox::build(
        "bg-kill-switch",
        &notes(),
        "[provider]\nkind = \"none\"\n[search]\nauto_sync = false\n",
    );
    sb.index(&[]);
    std::fs::write(sb.root.join("vault/extra.md"), "# Extra\n\nAn extra note about the extra ledger.\n").unwrap();
    age_the_stamp(&sb);

    let out = sb.verb("search", &["--query", "extra ledger"]);
    out.assert_code(0);
    let notes = notes_of(&out.json());
    assert!(notes.iter().all(|n| !n.starts_with("index_refresh")), "a switched-off gate adds no notes: {notes:?}");
    assert!(!notes.iter().any(|n| n == "full_blood_override:auto_sync"), "the kill switch is never reported as overridden: {notes:?}");
    assert_eq!(diag_events(&sb, "index_refresh_requested"), 0, "no child may be detached");
    assert_eq!(stamp_text(&sb), "1", "the stale stamp is left alone");
}

#[test]
fn multi_collection_background_refresh_does_not_duplicate_when_first_is_slow() {
    // Hold `big`'s chunk embedding deterministically at a barrier while the
    // spawning grace window expires, so `second` never races `big` finishing.
    let (stub, gate) = Stub::start_gated("Section");
    let sb = Sandbox::build("bg-batch", &[], "");
    std::fs::write(
        &sb.config,
        format!(
            "[provider]\nkind = \"openai-compatible\"\nbase_url = \"{}\"\nmodel = \"stub-embed\"\n\
             native_dims = 8\nbatch_size = 1\nconcurrency = 1\n[search]\nauto_sync_cooldown_secs = 0\n\
             [[collections]]\nname = \"big\"\npath = {}\ninclude_by_default = true\n\
             [[collections]]\nname = \"small\"\npath = {}\nembed = false\ninclude_by_default = true\n",
            stub.url,
            serde_json::json!(sb.root.join("big")),
            serde_json::json!(sb.root.join("small")),
        ),
    )
    .unwrap();
    // `big` embeds through a stub that answers late, so it stays busy for
    // seconds; `small` never embeds at all.
    let big_body: String = (0..3).map(|i| format!("## Section {i}\n\n{}\n", "ledger ".repeat(160))).collect();
    std::fs::create_dir_all(sb.root.join("big")).unwrap();
    std::fs::write(sb.root.join("big/n.md"), format!("# Big\n\n{big_body}")).unwrap();
    std::fs::create_dir_all(sb.root.join("small")).unwrap();
    std::fs::write(sb.root.join("small/n.md"), "# Small\n\nThe small ledger is reconciled monthly.\n").unwrap();

    let built = sb.verb("index", &["--collections", "all", "--no-embed"]);
    built.assert_code(0);
    assert_eq!(built.json()["reports"].as_array().unwrap().len(), 2, "{}", built.stdout);
    std::fs::write(stamp_path_of(&sb, "small"), "1").unwrap();
    std::fs::write(sb.root.join("small/extra.md"), "# Extra\n\nAn extra small ledger note.\n").unwrap();

    // One child is detached for both collections.
    let completes_before = diag_events_for(&sb, "index_complete", "small");
    let first = sb.verb("search", &["--query", "ledger", "--collections", "big,small"]);
    first.assert_code(0);
    let notes = notes_of(&first.json());
    assert!(notes.iter().any(|n| n == "index_refresh:big:requested"), "{notes:?}");
    assert!(notes.iter().any(|n| n == "index_refresh:small:requested"), "{notes:?}");

    // Wait until the detached child has pre-locked both collections and entered
    // `big`'s embedding pass, then wait past the 2 s `spawning:` window while
    // `big` remains held at the barrier.
    gate.wait_arrived(std::time::Duration::from_secs(10));
    std::thread::sleep(std::time::Duration::from_millis(2200));
    let second = sb.verb("search", &["--query", "ledger", "--collections", "small", "--mode", "lexical"]);
    second.assert_code(0);
    let notes = notes_of(&second.json());
    assert!(notes.iter().any(|n| n == "index_refresh:small:running"), "{notes:?}");
    assert!(!notes.iter().any(|n| n == "index_refresh:small:requested"), "{notes:?}");

    gate.release();
    wait_for_settled_stamp_of(&sb, "small");
    wait_for_settled_stamp_of(&sb, "big");
    assert_eq!(diag_events_for(&sb, "index_refresh_requested", "small"), 1, "exactly one refresh for small");
    assert_eq!(
        diag_events_for(&sb, "index_complete", "small") - completes_before,
        1,
        "and that one refresh ran exactly once"
    );
}

#[test]
fn lexical_background_refresh_succeeds_even_with_missing_provider_key() {
    let sb = Sandbox::build(
        "bg-nokey",
        &notes(),
        "[provider]\nkind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"stub-embed\"\n\
         native_dims = 8\napi_key_file = \"/nonexistent/keen-test-key\"\n[search]\nauto_sync_cooldown_secs = 0\n",
    );
    // `--no-embed` builds the keyword index without ever reading the credential.
    sb.index(&["--no-embed"]);
    std::fs::write(
        sb.root.join("vault/lexical.md"),
        "# Lexical\n\nA purely lexical note about the lexical beacon.\n",
    )
    .unwrap();

    let out = sb.verb("search", &["--query", "lexical beacon", "--mode", "lexical"]);
    out.assert_code(0);
    assert!(notes_of(&out.json()).iter().any(|n| n == "index_refresh:wiki:requested"), "{}", out.stdout);
    wait_for_settled_stamp(&sb);
    let stamp = stamp_text(&sb);
    assert!(!stamp.ends_with(":error"), "the detached child must not fail on the missing key: {stamp}");

    let found = sb.verb("search", &["--query", "lexical beacon", "--mode", "lexical"]);
    found.assert_code(0);
    assert_eq!(hit_paths(&found.json()), vec!["lexical.md".to_string()], "{}", found.stdout);
}

#[test]
fn early_background_failure_sets_backoff_and_surfaces_in_doctor() {
    let sb = Sandbox::build(
        "bg-early-fail",
        &notes(),
        "[provider]\nkind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"stub-embed\"\n\
         native_dims = 8\napi_key_file = \"/nonexistent/keen-test-key\"\n",
    );
    // `--no-embed` builds without the credential and leaves the `embed_deferred`
    // backoff a hybrid search is allowed to bypass.
    sb.index(&["--no-embed"]);

    let out = sb.verb("search", &["--query", "zymurgy"]);
    out.assert_code(0);
    assert!(notes_of(&out.json()).iter().any(|n| n == "index_refresh:wiki:requested"), "{}", out.stdout);

    // The child dies in `Embedder::from_config`, before it ever takes a lock:
    // its `spawning:` ghost becomes a real backoff, named in the log.
    wait_for_settled_stamp(&sb);
    let stamp = stamp_text(&sb);
    assert!(stamp.starts_with("backoff:") && stamp.ends_with(":error"), "{stamp}");
    let log = std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default();
    let event = log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|ev| ev["event"] == "index_refresh_error")
        .unwrap_or_else(|| panic!("the early failure never reached the log: {log}"));
    assert_eq!(event["collection"], "wiki", "{event}");

    // The unreadable credential is a failing check of its own, so `doctor`
    // exits 1 here; the report it prints is what matters.
    let lag = sb.verb("doctor", &[]);
    let diag = lag.json()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == "diagnostics")
        .unwrap()
        .clone();
    assert_eq!(diag["degraded"], true, "{diag}");
    assert_eq!(diag["lagging_collections"][0]["name"], "wiki", "{diag}");
}

#[test]
fn no_embed_with_pending_vectors_does_not_clear_diaglog_lag() {
    let stub = Stub::start();
    let owned = four_notes();
    let notes: Vec<(&str, &str)> = owned.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let sb = Sandbox::with_stub("ops5-noembed", &notes, &stub.url);
    sb.index(&[]);

    // A refresh that failed leaves the collection lagging.
    std::fs::write(
        sb.index_dir.join("keen.log"),
        "{\"ts\":\"2026-01-01T00:00:00Z\",\"ts_ms\":1,\"level\":\"error\",\"event\":\"index_refresh_error\",\"collection\":\"wiki\",\"detail\":\"boom\"}\n",
    )
    .unwrap();
    std::fs::write(stamp_path(&sb), "backoff:2:spawn_failed").unwrap();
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
    // `index_complete` must NOT be emitted and the lag stays degraded.
    std::fs::write(
        sb.root.join("vault/extra.md"),
        "# Extra\n\nThe extra procedure describes how the extra ledger is reconciled.\n",
    )
    .unwrap();
    let no_embed = sb.index(&["--no-embed"]);
    assert!(no_embed["pending_chunks"].as_u64().unwrap() > 0, "{no_embed}");
    assert!(stamp_text(&sb).starts_with("backoff:"), "a deferred backlog is a backoff, not a clean stamp");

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

#[test]
fn init_offline_creates_valid_config_and_runs_end_to_end() {
    let sb = Sandbox::offline("init-offline", &[]);
    let cfg_path = sb.root.join("fresh/config.toml");
    let vault_path = sb.root.join("笔记 vault");
    std::fs::create_dir(&vault_path).unwrap();
    let note = "# Local Search\n\n复利按期累计。Zero-config markdown recall works.\n";
    std::fs::write(vault_path.join("hello.md"), note).unwrap();
    let init = [
        "init",
        "--path",
        vault_path.to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
    ];
    let out = sb.run(&init);
    out.assert_code(0);
    let v = out.json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["mode"], "offline");
    assert_eq!(v["collection"], "vault");

    // The first search needs no separate `index` invocation.
    let search = sb.run(&["search", "--query", "复利", "--config", cfg_path.to_str().unwrap()]);
    search.assert_code(0);
    assert_eq!(hit_paths(&search.json()), ["hello.md"]);
    assert_eq!(std::fs::read_to_string(vault_path.join("hello.md")).unwrap(), note);

    let config = std::fs::read_to_string(&cfg_path).unwrap() + "\n# user comment\n";
    std::fs::write(&cfg_path, &config).unwrap();
    let dup = sb.run(&init);
    dup.assert_code(0);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), config);
    assert_eq!(dup.json()["reports"][0]["chunks_written"], 0);

    let other = sb.run(&[
        "init", "--path", sb.root.join("vault").to_str().unwrap(),
        "--config", cfg_path.to_str().unwrap(),
    ]);
    other.assert_code(1);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), config);

    // --force overwrites cleanly with a custom collection name.
    let forced = sb.run(&[
        "init",
        "--path",
        vault_path.to_str().unwrap(),
        "--name",
        "my_notes",
        "--force",
        "--config",
        cfg_path.to_str().unwrap(),
    ]);
    forced.assert_code(0);
    assert_eq!(forced.json()["collection"], "my_notes");

    let srch = sb.run(&[
        "search",
        "--query",
        "markdown recall",
        "--config",
        cfg_path.to_str().unwrap(),
        "--index-dir",
        sb.index_dir.to_str().unwrap(),
    ]);
    srch.assert_code(0);
    assert!(!srch.json()["hits"].as_array().unwrap().is_empty());

    let doc = sb.run(&[
        "doctor",
        "--config",
        cfg_path.to_str().unwrap(),
        "--index-dir",
        sb.index_dir.to_str().unwrap(),
    ]);
    doc.assert_code(0);
    assert_eq!(doc.json()["ok"], true);
}

#[test]
fn init_does_not_publish_config_when_indexing_cannot_start() {
    let sb = Sandbox::offline("init-index-error", &notes());
    sb.index(&[]);
    let original_config = std::fs::read(&sb.config).unwrap();
    let invalid_index = sb.root.join("state-is-a-file");
    std::fs::write(&invalid_index, b"not a directory").unwrap();

    let out = sb.run(&[
        "init", "--path", sb.root.join("vault").to_str().unwrap(),
        "--name", "replacement", "--force", "--config", sb.config.to_str().unwrap(),
        "--index-dir", invalid_index.to_str().unwrap(),
    ]);
    out.assert_code(1);
    assert_eq!(std::fs::read(&sb.config).unwrap(), original_config);

    let other_vault = sb.root.join("other vault");
    std::fs::create_dir(&other_vault).unwrap();
    std::fs::write(other_vault.join("new.md"), "# New\n\nThere are other notes here.\n").unwrap();
    let switch = sb.run(&[
        "init", "--path", other_vault.to_str().unwrap(), "--name", "wiki", "--force",
    ]);
    switch.assert_code(1);
    assert!(switch.error().contains("--index-dir"));
    assert_eq!(std::fs::read(&sb.config).unwrap(), original_config);

    let search = sb.verb("search", &["--query", "zymurgy"]);
    search.assert_code(0);
    assert!(!hit_paths(&search.json()).is_empty());

    // A partial scan is also an indexing failure, even though it has a report.
    let fresh_config = sb.root.join("fresh.toml");
    std::fs::write(sb.root.join("vault/broken.md"), [0xff, 0xfe]).unwrap();
    let partial = sb.run(&[
        "init", "--path", sb.root.join("vault").to_str().unwrap(),
        "--name", "fresh", "--config", fresh_config.to_str().unwrap(),
    ]);
    partial.assert_code(1);
    assert_eq!(partial.json()["partial"], true);
    assert!(!fresh_config.exists());
    std::fs::write(sb.root.join("vault/broken.md"), "# Repaired\n\nThis note is readable.\n").unwrap();
    sb.run(&[
        "init", "--path", sb.root.join("vault").to_str().unwrap(),
        "--name", "fresh", "--config", fresh_config.to_str().unwrap(),
    ]).assert_code(0);
}

#[test]
fn init_force_preserves_existing_documents_and_vectors() {
    let stub = Stub::start();
    let old = "releases/1.0/book.md";
    let sb = Sandbox::with_stub("init-force", &[(old, ZYMURGY), ("releases/2.0/book.md", GARDEN)], &stub.url);
    let config = std::fs::read_to_string(&sb.config).unwrap()
        + "latest_release_only = false\n[search]\nauto_sync = false\n";
    std::fs::write(&sb.config, &config).unwrap();
    assert_eq!(sb.index(&[])["embedded"], 2);
    std::fs::write(sb.root.join("vault/broken.md"), [0xff, 0xfe]).unwrap();

    let init = ["init", "--path", "vault", "--name", "wiki", "--force"];
    let provider = ["--base-url", &stub.url, "--model", "stub-embed", "--dims", "8"];
    for args in [&init[..], &[init, provider].concat()] {
        let out = sb.run(args);
        out.assert_code(1);
        assert_eq!(std::fs::read_to_string(&sb.config).unwrap(), config);
        assert!(!std::fs::read_dir(&sb.root).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().starts_with("config.toml.tmp.")
        }));
        let status = sb.run(&["status"]).assert_code(0).json();
        let wiki = &status["collections"][0];
        assert_eq!(wiki["docs"], 2, "{wiki}");
        assert_eq!(wiki["vectors"], 2, "{wiki}");
        let search = sb.run(&["search", "--mode", "lexical", "--query", "zymurgy"]);
        assert_eq!(hit_paths(&search.assert_code(0).json()), [old]);
        let error = out.error();
        assert!(error.contains("--name") && error.contains("--index-dir") && error.contains("--config"), "{error}");
    }
}

#[test]
fn init_next_keeps_a_leading_dash_in_the_collection_name() {
    let sb = Sandbox::offline("init-dash", &[("note.md", ZYMURGY)]);
    let stub = Stub::start();
    let init = sb.run(&[
        "init", "--path", "vault", "--name=-dash", "--force",
        "--base-url", &stub.url, "--model", "stub-embed", "--dims", "8",
    ]).assert_code(0).json();
    for i in [0, 2] {
        let command = init["next"][i].as_str().unwrap();
        assert!(command.split_whitespace().any(|s| s == "--collection=-dash"), "{command}");
    }
}

#[cfg(unix)]
#[test]
fn init_force_next_commands_use_the_new_index_with_a_shared_config() {
    let sb = Sandbox::offline("init next's", &[("old.md", ZYMURGY)]);
    sb.index(&[]);
    let old_db = sb.index_dir.join("collections/wiki.sqlite");
    let before = std::fs::read(&old_db).unwrap();
    std::fs::create_dir(sb.root.join("other")).unwrap();
    std::fs::write(sb.root.join("other/new.md"), ZYMURGY).unwrap();
    let stub = Stub::start();
    let init = sb.run(&[
        "init", "--path", "other", "--name", "wiki", "--force",
        "--config", sb.config.to_str().unwrap(), "--index-dir", "new $HOME's index",
        "--base-url", &stub.url, "--model", "stub-embed", "--dims", "8",
    ]).assert_code(0).json();
    let run = |command: &str| -> Value {
        assert!(command.contains("--config") && command.contains("--index-dir"), "{command}");
        let out = Command::new("/bin/sh").args(["-c", command])
            .current_dir(&sb.root)
            .env("PATH", std::path::Path::new(env!("CARGO_BIN_EXE_keen")).parent().unwrap())
            .env("HOME", sb.root.join("home"))
            .env("KEEN_CONFIG", sb.root.join("missing.toml"))
            .env("KEEN_INDEX_DIR", &sb.index_dir)
            .env("KEEN_NO_BG_SPAWN", "1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .output().unwrap();
        assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let next = init["next"].as_array().unwrap();
    assert_eq!(next.len(), 3);
    let search = next[0].as_str().unwrap();
    assert!(!hit_paths(&run(search)).iter().any(|path| path == "old.md"));
    assert_eq!(hit_paths(&run(&search.replacen("...", "zymurgy", 1))), ["new.md"]);
    let doctor = run(next[1].as_str().unwrap());
    assert!(doctor["checks"].as_array().unwrap().iter().any(|check| {
        check["log_path"].as_str().is_some_and(|path| path.contains("new $HOME's index/"))
    }), "{doctor}");
    assert_eq!(run(next[2].as_str().unwrap())["reports"][0]["embedded"], 1);
    assert_eq!(std::fs::read(old_db).unwrap(), before);
}

#[test]
fn init_cannot_reuse_an_index_owned_by_another_config() {
    let sb = Sandbox::offline("init-index-owner", &notes());
    sb.index(&[]);
    let other = sb.root.join("another vault");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("other.md"), "# Other\n\nZymurgy from a different vault.\n").unwrap();
    let cfg = sb.root.join("other.toml");
    let out = sb.run(&[
        "init", "--path", other.to_str().unwrap(), "--name", "wiki",
        "--config", cfg.to_str().unwrap(),
    ]);
    out.assert_code(1);
    assert!(out.error().contains("--index-dir"));
    assert!(!cfg.exists());
    let search = sb.verb("search", &["--query", "zymurgy"]);
    search.assert_code(0);
    assert!(!hit_paths(&search.json()).iter().any(|path| path == "other.md"));
}

#[test]
fn concurrent_init_only_indexes_the_published_vault() {
    let sb = Sandbox::offline("init-concurrent", &[]);
    let left = sb.root.join("left/notes");
    let right = sb.root.join("right/notes");
    for (vault, note) in [(&left, "left.md"), (&right, "right.md")] {
        std::fs::create_dir_all(vault).unwrap();
        std::fs::write(vault.join(note), "# Ledger\n\nA ledger note.\n").unwrap();
    }
    let cfg = sb.root.join("new.toml");
    let run_init = |vault: &std::path::Path| {
        sb.run(&["init", "--path", vault.to_str().unwrap(), "--config", cfg.to_str().unwrap()])
    };
    let (a, b) = std::thread::scope(|s| {
        let t = s.spawn(|| run_init(&left));
        let b = run_init(&right);
        (t.join().unwrap(), b)
    });
    let expected = match (a.code, b.code) {
        (0, 1) => "left.md",
        (1, 0) => "right.md",
        pair => panic!("expected one successful init, got {pair:?}"),
    };
    let search = sb.run(&["search", "--query", "ledger", "--config", cfg.to_str().unwrap()]);
    search.assert_code(0);
    assert_eq!(hit_paths(&search.json()), [expected]);
}

#[test]
fn init_validates_provider_completeness_and_inputs() {
    let sb = Sandbox::offline("init-validate", &[("a.md", "# A\n\nA ledger note that can be indexed.\n")]);
    let cfg_path = sb.root.join("hybrid/config.toml");
    let vault_path = sb.root.join("vault");

    // Partial provider flags fail loudly (no silent fallback).
    let partial = sb.run(&[
        "init",
        "--path",
        vault_path.to_str().unwrap(),
        "--base-url",
        "http://127.0.0.1:11434/v1",
        "--config",
        cfg_path.to_str().unwrap(),
    ]);
    partial.assert_code(1);
    assert!(partial.error().contains("--model"));

    // Missing vault directory fails loudly.
    let missing = sb.run(&[
        "init",
        "--path",
        sb.root.join("does-not-exist").to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
    ]);
    missing.assert_code(1);

    // Invalid collection name fails loudly.
    let bad_name = sb.run(&[
        "init",
        "--path",
        vault_path.to_str().unwrap(),
        "--name",
        "bad name!",
        "--config",
        cfg_path.to_str().unwrap(),
    ]);
    bad_name.assert_code(1);

    // Hybrid setup builds the keyword index without contacting the provider.
    let init = [
        "init",
        "--path",
        vault_path.to_str().unwrap(),
        "--base-url",
        "http://127.0.0.1:1/v1",
        "--model",
        "bge-m3",
        "--dims",
        "1024",
        "--config",
        cfg_path.to_str().unwrap(),
    ];
    let ok = sb.run(&init);
    ok.assert_code(0);
    assert_eq!(ok.json()["mode"], "hybrid");
    assert_eq!(ok.json()["reports"][0]["pending_chunks"], 1);
    assert_eq!(ok.json()["reports"][0]["embedded"], 0);
    sb.run(&init).assert_code(0);
    let config = std::fs::read(&cfg_path).unwrap();
    let mut equivalent = init;
    equivalent[4] = "http://127.0.0.1:1/v1//";
    sb.run(&equivalent).assert_code(0);
    for (index, value) in [(4, "http://127.0.0.1:1/v2/"), (6, "incompatible-model"), (8, "512")] {
        let mut mismatch = equivalent;
        mismatch[index] = value;
        let refused = sb.run(&mismatch);
        refused.assert_code(1);
        assert!(refused.error().contains("provider differs"));
    }
    let mut changed_key = equivalent.to_vec();
    changed_key.extend(["--api-key-file", "another-key"]);
    assert!(sb.run(&changed_key).assert_code(1).error().contains("provider differs"));
    assert_eq!(std::fs::read(&cfg_path).unwrap(), config);
}

#[test]
fn init_handles_reserved_all_dir_spaces_blank_env_and_symlinks() {
    let sb = Sandbox::offline("init-edge", &[]);

    // 1. Directory literally named `all` falls back to `notes` and works end-to-end.
    let all_dir = sb.root.join("all");
    std::fs::create_dir_all(&all_dir).unwrap();
    std::fs::write(all_dir.join("note.md"), "# All Dir\n\nReserved directory fallback works.\n").unwrap();
    let all_cfg = sb.root.join("all-cfg/config.toml");
    let out = sb.run(&["init", "--path", all_dir.to_str().unwrap(), "--config", all_cfg.to_str().unwrap()]);
    out.assert_code(0);
    assert_eq!(out.json()["collection"], "notes");
    let srch = sb.run(&["search", "--query", "Reserved directory", "--config", all_cfg.to_str().unwrap(), "--index-dir", sb.index_dir.to_str().unwrap()]);
    srch.assert_code(0);
    assert!(!srch.json()["hits"].as_array().unwrap().is_empty());

    // 2. Explicit `--name all` fails loudly.
    let explicit_all = sb.run(&[
        "init",
        "--path",
        all_dir.to_str().unwrap(),
        "--name",
        "all",
        "--config",
        sb.root.join("explicit-all.toml").to_str().unwrap(),
    ]);
    explicit_all.assert_code(1);
    assert!(explicit_all.error().contains("reserved"), "{}", explicit_all.stderr);

    // Windows uses the OS known folders, so a temporary HOME isolates only Unix.
    #[cfg(unix)]
    {
        let clean_home = sb.root.join("clean-home");
        let space_dir = clean_home.join("my notes");
        std::fs::create_dir_all(&space_dir).unwrap();
        std::fs::write(space_dir.join("sp.md"), "# Space Vault\n\nBlank env vars fall back to HOME.\n").unwrap();
        let run_clean = |args: &[&str]| -> Out {
            let out = Command::new(env!("CARGO_BIN_EXE_keen"))
                .args(args)
                .env("HOME", &clean_home)
                .env("KEEN_CONFIG", "")
                .env("KEEN_INDEX_DIR", "")
                .output()
                .expect("spawn keen");
            Out {
                code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8(out.stdout).unwrap(),
                stderr: String::from_utf8(out.stderr).unwrap(),
            }
        };
        let init_sp = run_clean(&["init", "--path", space_dir.to_str().unwrap()]);
        init_sp.assert_code(0);
        assert_eq!(init_sp.json()["collection"], "my-notes");
        assert!(clean_home.join(".config/keen/config.toml").is_file());
        assert!(clean_home.join(".local/state/keen/collections/my-notes.sqlite").is_file());
        let srch_sp = run_clean(&["search", "--query", "Blank env vars"]);
        srch_sp.assert_code(0);
        assert_eq!(hit_paths(&srch_sp.json()), ["sp.md"]);

        // A symlinked target config is rejected even with `--force`.
        let victim = sb.root.join("victim.toml");
        std::fs::write(&victim, "keep-me").unwrap();
        let sym_cfg = sb.root.join("link.toml");
        std::os::unix::fs::symlink(&victim, &sym_cfg).unwrap();
        let sym_out = sb.run(&[
            "init",
            "--path",
            all_dir.to_str().unwrap(),
            "--force",
            "--config",
            sym_cfg.to_str().unwrap(),
        ]);
        sym_out.assert_code(1);
        assert!(sym_out.error().contains("symlink"), "{}", sym_out.stderr);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
    }
}

#[test]
fn index_reports_scan_warnings_in_json_without_polluting_stderr() {
    let clean = Sandbox::offline("scan-clean", &[("keep.md", "# Keep\n\nIndexed body.\n")]);
    let clean_out = clean.run(&["index"]);
    clean_out.assert_code(0);
    assert_eq!(clean_out.stderr, "");
    assert!(
        clean_out.json()["reports"][0].get("scan_warnings").is_none(),
        "clean index must omit scan_warnings"
    );

    let sb = Sandbox::offline(
        "scan-warn",
        &[
            (".gitignore", "{broken-glob\n"),
            ("keep.md", "# Keep\n\nIndexed body.\n"),
        ],
    );
    let out = sb.run(&["index"]);
    out.assert_code(0);
    assert_eq!(out.stderr, "", "scan warnings must not leak raw text to stderr");
    let v = out.json();
    assert_eq!(v["ok"], true);
    let warnings = v["reports"][0]["scan_warnings"]
        .as_array()
        .expect("scan_warnings present in report JSON");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].as_str().unwrap().contains(".gitignore"), "{warnings:?}");

    // Background mode also keeps stdout/stderr silent and records scan_warning in keen.log
    // without flagging the collection as degraded in doctor.
    let bg = sb.run(&["index", "--background"]);
    bg.assert_code(0);
    assert_eq!(bg.stdout, "");
    assert_eq!(bg.stderr, "");
    let log_text = std::fs::read_to_string(sb.index_dir.join("keen.log")).unwrap_or_default();
    assert!(log_text.contains("\"event\":\"scan_warning\""), "{log_text}");
    let doc = sb.run(&["doctor"]);
    doc.assert_code(0);
    assert_eq!(doc.json()["ok"], true);
    assert_eq!(doc.json()["status"], "ok");
}

#[cfg(unix)]
#[test]
fn index_preserves_prior_hits_when_the_vault_walk_is_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    let sb = Sandbox::offline("scan-incomplete", &[("sub/note.md", "# Orchidsteel\n\nIndexed body.\n")]);
    sb.run(&["index"]).assert_code(0);
    let sub = sb.root.join("vault/sub");
    let permissions = std::fs::metadata(&sub).unwrap().permissions();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged test process can still read chmod 000 directories.
    let blocked = std::fs::read_dir(&sub).is_err();
    let refresh = blocked.then(|| sb.run(&["index"]));
    std::fs::set_permissions(&sub, permissions).unwrap();
    let Some(refresh) = refresh else { return };
    refresh.assert_code(1);
    assert!(refresh.error().contains("incomplete vault scan"), "{}", refresh.stderr);

    let find = || sb.run(&["search", "--mode", "lexical", "--query", "Orchidsteel"]);
    assert_eq!(find().json()["hits"][0]["path"], "sub/note.md");
    std::fs::remove_file(sub.join("note.md")).unwrap();
    let reindexed = sb.run(&["index"]);
    reindexed.assert_code(0);
    assert_eq!(reindexed.json()["reports"][0]["removed"], 1);
    assert!(find().json()["hits"].as_array().unwrap().is_empty());
}
