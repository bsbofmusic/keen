<div align="center">

<img src="docs/assets/keen-logo.svg" width="92" height="92" alt="keen logo" />

# keen

**A fast, single-binary search knife for your Markdown folder and AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Architecture & Deep Reference](docs/ARCHITECTURE.md)

</div>

Plain-text search (`grep`, `ripgrep`) only matches exact words, so it misses notes the moment you forget how you phrased them. Heavy RAG stacks and memory servers fix that, but ask you to babysit Docker, PostgreSQL, or background daemons that eat gigabytes of RAM.

**`keen` sits cleanly in between.** Point it at any folder of `.md` files (an Obsidian vault, project docs, or exported chat logs) and search them from your terminal or inside your AI coding agent via MCP.

- **Your files stay yours:** 100% read-only over plain Markdown. Indexes are disposable local SQLite caches you can delete and rebuild anytime.
- **Zero daemon, zero idle RAM:** One ~14 MB native binary for Linux, macOS, and Windows. Runs on demand, exits immediately.
- **Free offline, or full hybrid:** Works out of the box with no API key (`lexical` keyword + metadata search), or plugs into any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) for semantic search.
- **Built for AI agents, not competing with them:** `keen` never bundles a heavy local LLM to "think" for you. Your main agent handles reasoning and query expansion; `keen` focuses strictly on fast, grounded retrieval.

---

## Quick Start (30 Seconds)

### 1. Install

macOS / Linux:

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows (x86-64 PowerShell):

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Prebuilt packages with SHA-256 checksums for Linux (`x86_64` / `aarch64` static musl), macOS (`x86_64` / Apple Silicon), and Windows (`x86_64`) are on the [latest release page](https://github.com/bsbofmusic/keen/releases/latest). You can also build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+).

### 2. Point it at a folder and search

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow"
```

`keen init` creates your config and builds an offline keyword index right away. Running it again on the same folder is safe and incremental.

### 3. Connect to your AI agent (MCP)

`keen mcp` exposes 5 read-only tools (`keen_search`, `keen_get`, `keen_metadata`, `keen_status`, `keen_doctor`) over clean `stdio` using the official Rust MCP SDK (`rmcp`). Add it to Claude Code, Cursor, Codex, or any MCP host:

```json
{
  "mcpServers": {
    "keen": {
      "command": "keen",
      "args": ["mcp"]
    }
  }
}
```

*(If your MCP host does not inherit your shell `PATH`, use the absolute path to the `keen` binary.)*

---

## Two Ways to Run `keen`

Switch anytime in config or per query with `--mode`:

| | Offline Mode (`--mode lexical`) | Full Hybrid Mode (`full_blood = true`) |
| :--- | :--- | :--- |
| **Cost & setup** | **$0**, no API key, works fully offline | Any OpenAI-compatible embedding/rerank API (cloud or local Ollama) |
| **What it feels like** | `ripgrep` with a brain: exact phrases (`"C++"`), exclusions (`-draft`), YAML frontmatter filters, `[[wikilink]]` boosts | Finds the right concept note even when you remember the idea but not the exact wording, reranks top hits, and flags off-topic queries |
| **Speed (21k docs / 458k chunks)** | **17 ms** single query · **16.1 MB** peak RSS | **556 ms p50** under 4-thread concurrency |

---

## Everyday Commands

```bash
# Search with YAML frontmatter filters (pushed natively into sqlite-vec)
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# Exact phrase matching and exclusions (verified against original text)
keen search --query '"C++" -draft' --mode lexical

# Re-index a single edited file surgically
keen index --collection notes --path concepts/example.md --force

# Check index health, vector coverage, and active switches
keen status && keen doctor
```

---

## Simple Config

Default locations: `~/.config/keen/config.toml` and `~/.local/state/keen` on Linux/macOS (`%APPDATA%\keen` and `%LOCALAPPDATA%\keen` on Windows). Override with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

```toml
[provider]
kind = "none"          # Free offline mode; set to "openai-compatible" for semantic + rerank

[search]
full_blood = true      # true = turn on every wired retrieval mechanism; false = tune 18 switches individually

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

Want to fine-tune chunking, quantization (`int8` / `f32`), recency half-life, synonyms, or all 18 independent switches? See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**.

---

## Why It Stays Tiny & Low-Maintenance

`keen` delegates every foundational layer to battle-tested public Rust crates and keeps custom code strictly to retrieval logic:

| Layer | Public Crate | Role |
| :--- | :--- | :--- |
| CLI & directory walk | `clap` · `ignore` | Argument validation and `.gitignore`-aware parallel traversal |
| YAML & Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | Safe frontmatter, code-fence-aware headings, optional AST chunking |
| Storage, FTS & vectors | `rusqlite` · SQLite FTS5 · `sqlite-vec` | Single-file ACID index, native pre-filtered KNN, 0 MB idle RAM |
| MCP & HTTP | `rmcp` · `ureq` · `rustls` | Official MCP `stdio` server and minimal synchronous HTTP/TLS |

Weekly Dependabot PRs track upstream stable releases automatically.

### Upstream Roadmap: Retiring Remaining Shims

The remaining custom glue and build shims are explicitly scheduled for retirement as upstream public crates ship stable fixes:

1. **Retire `scripts/musl-compat.h` musl build shim** ([`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)): Remove the musl BSD `u_int*_t` compatibility header and force-include once upstream fixes the embedded SQLite header build on musl.
2. **Adopt upstream `f64` cosine/normalization accuracy** ([`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)): Upgrade `sqlite-vec` once our precision fix for `float32` scalar cosine distance and `vec_normalize` merges and ships in a stable release.
3. **Scale past linear KNN to million-vector collections via `rescore` / `DiskANN`** ([`asg017/sqlite-vec` releases](https://github.com/asg017/sqlite-vec/releases), tracking [#308](https://github.com/asg017/sqlite-vec/issues/308)): Once `v0.1.10+` leaves alpha, switch `vector.rs` to native `rescore` (binary/int8 coarse scan + rescore) or `DiskANN` without adding a daemon or C++ FFI.
4. **Retire the default custom window chunker (`chunk.rs`)** ([`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)): Converge default chunking onto `text-splitter` once upstream exposes line/offset-friendly Markdown splitting with lighter CJK packaging.
5. **Retire the custom CJK/mixed tokenizer (`tokenize.rs`)** ([`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)): Replace the lightweight custom FTS5 tokenizer once upstream supports lean, statically linkable dictionaries without bloating the single binary.
6. **Unpin `cargo-dist` (`dist-workspace.toml`)**: Remove the `0.33.0` version pin once `cargo-dist 0.34.1+` fixes the invalid `$/.github` reusable workflow path bug.

---

## Changelog

### v0.5.0

- **Native metadata pre-filtering in `sqlite-vec`:** Filters run inside KNN before selecting top-k vectors, eliminating narrow-filter recall drops with zero index rebuild from `v0.4.5`.
- **Full Windows / macOS / Linux parity:** Native Windows config/index paths, windowless background refresh (`LockFileEx` + Win32 process liveness), and 3-OS native CI.
- **One-line native installers:** Unified `cargo-dist` release pipeline publishing 5 platform binaries, Shell/PowerShell installers, and SHA-256 checksums, plus idempotent `keen init` with automatic initial keyword indexing.

<details>
<summary>Previous releases (v0.4.0 – v0.4.5)</summary>

- **v0.4.5:** Preserve text around ultra-long base64 image lines; verify quoted phrases and exclusions against original text (`"C++"` no longer matches plain `C`); harden provider validation and single-file refresh.
- **v0.4.4:** Public-repo hygiene, modularized search pipeline, stderr-free `keen-core` library.
- **v0.4.3:** Deterministic CI tests, `keen init` hardening, poison-safe slot locks.
- **v0.4.2:** Introduced `keen init` subcommand and host-agnostic defaults.
- **v0.4.1:** Moved background refresh after retrieval, added `nice +10` child priority and strict input bounds.
- **v0.4.0:** See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#v040).

</details>

## License

[MIT](LICENSE)
