<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**A fast, single-binary search knife for your Markdown folder and AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Architecture & Full Reference](docs/ARCHITECTURE.md)

</div>

Plain-text search (`grep`, `ripgrep`) only matches exact words, so it misses a note the moment you forget how you phrased it. Heavy RAG stacks and memory servers fix that, but force you to run Docker, PostgreSQL, or background daemons that eat gigabytes of RAM.

**`keen` sits cleanly in between.** Point it at any folder of `.md` files (an Obsidian vault, project docs, or exported chat logs) and search them from your terminal or inside your AI coding agent via MCP.

- **Your files stay yours:** 100% read-only over plain Markdown. Indexes are disposable local SQLite caches you can delete and rebuild anytime.
- **One binary, zero daemon:** A ~17 MB native executable for Linux, macOS, and Windows. Runs on demand, exits immediately (**0 MB idle RAM**).
- **Free offline, or full hybrid:** Works out of the box with no API key (keyword + phrase + YAML metadata search), or plugs into any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) for semantic search.
- **Built for AI agents, never competing with them:** `keen` never bundles a heavy local LLM to "think" for you. Your main agent handles reasoning and query expansion; `keen` focuses strictly on fast, grounded retrieval and returns clean JSON on every command.

---

## Quick Start (3 Steps)

### 1. Install

macOS / Linux:

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows (x86-64 PowerShell):

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Prebuilt packages with SHA-256 checksums for Linux (`x86_64` / `aarch64` static musl), macOS (`x86_64` / Apple Silicon), and Windows (`x86_64`) are on the [latest release page](https://github.com/bsbofmusic/keen/releases/latest). Open a new shell if your terminal has not picked up `~/.local/bin`. You can also build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+ and a C toolchain).

### 2. Point it at a folder and search

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow" --limit 3
```

`keen init` writes your config and builds an offline keyword index right away (re-running it on the same folder is safe and incremental). Every command outputs clean JSON ready for scripts or AI agents:

```json
{
  "hits": [
    {
      "collection": "notes",
      "path": "concepts/cashflow.md",
      "heading": "Cashflow > Operating Margin",
      "line_start": 12,
      "line_end": 28,
      "score": 0.9118,
      "snippet": "..."
    }
  ]
}
```

### 3. Connect to your AI agent (MCP)

`keen mcp` runs over clean `stdio` via the official Rust MCP SDK (`rmcp`) with zero stderr noise. Add it to Claude Code, Cursor, Codex, or any MCP host:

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

*(If your MCP host does not inherit your shell `PATH`, pass the absolute path to the `keen` binary.)*

The server exposes 5 read-only tools designed to work together:

| MCP Tool | What your agent uses it for |
| :--- | :--- |
| `keen_search` | Hybrid or lexical search across collections; returns ranked snippets with file paths and line ranges, and can trigger a detached background index refresh without blocking. |
| `keen_get` | Fetch indexed chunks by ID, or read an exact line window (`from_line` / `max_lines`) straight from the current Markdown file (flags `stale: true` if the file changed since indexing). |
| `keen_metadata` | Inspect which YAML frontmatter fields and values exist in a collection so the agent writes accurate `--filter` queries without guessing. |
| `keen_status` | Fast snapshot of document, chunk, and vector counts per collection. |
| `keen_doctor` | Health check covering credentials, provider reachability, and index integrity. |

---

## Two Ways to Run `keen`

Switch anytime in `config.toml` or per query with `--mode`:

| | Offline Mode (`--mode lexical`) | Full Hybrid Mode (`full_blood = true`) |
| :--- | :--- | :--- |
| **Cost & setup** | **$0**, no API key, works fully offline | Any OpenAI-compatible embedding/rerank endpoint (cloud or local Ollama/vLLM) |
| **What it feels like** | `ripgrep` with a brain: exact phrases (`"C++"`), exclusions (`-draft`), YAML frontmatter filters, `[[wikilink]]` boosts, business-date recency | Finds the right concept note even when you forget the exact wording, reranks top hits, deduplicates overlapping chunks, and flags off-topic queries |
| **Measured speed (21k docs / 458k chunks)** | **17 ms** single query · **355 ms p50** (8-thread) · **16.1 MB** peak RSS | **556 ms p50** (4-thread concurrent, all switches ON) · **0 MB** idle RAM |

---

## Configuration (Offline to Full-Blood)

Default paths: `~/.config/keen/config.toml` and `~/.local/state/keen` on Linux/macOS (`%APPDATA%\keen` and `%LOCALAPPDATA%\keen` on Windows). Override with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

Here is a complete, ready-to-edit `config.toml`. Start with `kind = "none"` for offline use, or fill in `[provider]` and `[reranker]` for full semantic hybrid search:

```toml
[provider]
# Offline: kind = "none"
# Hybrid:  kind = "openai-compatible"
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # Or local Ollama: http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # Or bge-m3 / Qwen3-Embedding
native_dims = 3072                         # Must match your model's output dimensions
api_key_file = "~/.config/keen/api.key"    # Omit for keyless local servers like Ollama

[reranker]
enabled = false                            # Set true with any compatible /rerank endpoint
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # DashScope uses "/reranks"
api_key_file = "~/.config/keen/api.key"

[search]
full_blood = true   # true = enable every wired retrieval mechanism; false = tune 18 switches individually
limit = 10
context_chunks = 0  # Set to 1 or 2 to include neighboring chunks around each hit
auto_sync = true    # Detached, windowless background refresh after search (never blocks your query)

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
quantization = "int8"                      # "int8" (4x smaller, default) or "f32"
```

After switching from offline to `openai-compatible`, run `keen index` once to embed your chunks (unchanged paragraphs reuse existing vectors automatically).

<details>
<summary>What <code>full_blood = true</code> turns on (and where to tune all 18 switches)</summary>

With `full_blood = true` (default), `keen` automatically activates every wired mechanism without faking missing credentials: BM25F field weighting, CJK/identifier tokenization, exact phrase & exclusion operators, YAML frontmatter pre-filtering inside `sqlite-vec`, `[[wikilink]]` backlink boost, business-date recency decay, RRF fusion, MMR diversity, per-document quota, adjacent-chunk dedup, AutoCut tail trimming, off-topic safety signaling, query cache, bounded parallel search, and detached background auto-sync.

Every switch can be toggled independently when `full_blood = false`. See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** for all 18 switches, multi-vendor endpoint examples (OpenAI, DashScope, SiliconFlow, Ollama), and design invariants.

</details>

---

## Command Reference

Every CLI command outputs JSON to `stdout` and structured errors (`{"ok":false,"error":"..."}`) to `stderr` (exit codes: `0` ok, `1` runtime error, `2` usage error):

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config for a Markdown folder and build its initial keyword index (idempotent). |
| `keen search --query <text>` | Search indexed collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`). |
| `keen get` | Read exact lines of a note (`--collection <c> --path <p> --from-line 1 --max-lines 80`) or fetch chunks by ID. |
| `keen index` | Build or incrementally refresh indexes (`--collection all`, or surgical `--path <file> --force`). |
| `keen miss` | Explain exactly why a specific note did not appear in a query's results (filtered out, excluded, unindexed, or ranked below cutoff). |
| `keen status` | Per-collection document, chunk, and vector counts plus profile hash. |
| `keen doctor` | Verify config, credentials, provider health, and index integrity (supports `--smoke-query`). |
| `keen prune` | List (and with `--apply` remove) orphaned SQLite files left behind by deleted collections. |
| `keen mcp` | Start the read-only MCP server over `stdio`. |

Everyday examples:

```bash
# Search with YAML frontmatter filters (pushed natively into sqlite-vec KNN)
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# Exact phrase & exclusion verified against original text ("C++" never matches plain "C")
keen search --query '"C++" -draft' --mode lexical

# Pass extra lexical hints (synonyms or translations) alongside your main query
keen search --query "cashflow" --lex "现金流" --lex "working capital"

# Read lines 1..80 of a matched note directly from disk
keen get --collection notes --path concepts/cashflow.md --from-line 1 --max-lines 80

# Debug why a note didn't show up for a query
keen miss --collection notes --path concepts/cashflow.md --query "margin"

# Check health with a live end-to-end smoke query
keen doctor --smoke-query "cashflow"
```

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
5. **Keep the custom CJK/mixed tokenizer (`tokenize.rs`)** ([`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)): `lindera-sqlite 7.4.2` (`default-features = false`, rusqlite `0.44`) supports in-process static FTS5 tokenizer registration on `x86_64-unknown-linux-musl`, so the integration path works. Over a 17.1 MB baseline a Jieba build weighs 69.64 MB as a whole file (+52,540,288 B), and a three-dictionary build adds +185.7 MB. Several dictionaries can be embedded, but each config picks one primary, so one config does not cover Chinese, Japanese and Korean at once. On a Korean-primary config a Chinese long query costs ~106 ms median in a fresh process at 55,516 KiB median peak RSS. CJK probes return no hits on existing `unicode61` indexes, so switching tokenizers needs a reindex, and `profile_hash`/`format_rev` do not cover the tokenizer. Keep the lightweight tokenizer for now and revisit when upstream ships something lighter or shared dictionaries.
6. **Unpin `cargo-dist` (`dist-workspace.toml`)**: Remove the `0.33.0` version pin once `cargo-dist 0.34.1+` fixes the invalid `$/.github` reusable workflow path bug.

---

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for the complete release history (`v0.1.0` through `v0.5.1`).

### v0.5.1

- **Source-aware wide windows:** candidates carry their real collection, path and line span, so pruning and de-duplication run before any hydration and a wide window no longer returns an empty collection or path for the tail of its candidates. Only returned hits need snippets and requested context. Six actual index snapshots over 42 replay probes return zero anonymous hits. No rebuild, the ranking formula is unchanged, though results touched by the old behaviour may differ.
- **`rusqlite 0.44`:** SQLite `3.55.0`. In a dependency-only control static musl build the binary grows 57,472 B (+0.34%, 17,098,896 → 17,156,368 B). Existing indexes keep working.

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
- **v0.1.0 – v0.4.0:** See the full history in [CHANGELOG.md](CHANGELOG.md).

</details>

## License

[MIT](LICENSE)
