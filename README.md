<div align="center">

# keen

**Give your local Markdown notes & AI agents instant, zero-daemon hybrid search.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=f0883e)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-Official%20rmcp%20SDK-a371f7?style=flat-square)](#mcp-integration)

**English** · [简体中文](README.zh-CN.md) · [Deep Reference](docs/ARCHITECTURE.md)

</div>

Think of `keen` as a **14 MB pocket search engine** for your Obsidian vault, docs, or personal second brain.
It never runs a background server (**0 MB idle RAM**), never edits your Markdown files (**100% read-only**), and works equally well from the terminal (CLI) or inside Claude Code / Cursor / Windsurf via official **MCP**.

```mermaid
flowchart LR
    V["Your Markdown Vault<br/>(100% Read-Only)"] --> S["Battle-Tested Crates<br/>ignore + serde-saphyr + pulldown-cmark"]
    S --> DB[("Single-File SQLite / Collection<br/>FTS5 BM25F + sqlite-vec + Backlinks")]
    DB --> B["34 Retrieval Mechanisms<br/>full_blood = 1 or 18 Switches"]
    B --> O["CLI & Official rmcp MCP<br/>(0 MB Idle RAM)"]
```

---

## Two Ways to Drive `keen`: Zero-Cost Mechanical vs. Full-Blood

You don't need an API key or GPU to start. Pick the mode that fits your moment, or switch per query with `--mode`:

| | Zero-Cost Mechanical Mode (`--mode lexical` / `provider.kind = "none"`) | Full-Blood Mode (`full_blood = true`, Default) |
| :--- | :--- | :--- |
| **Plain-English Feel** | Like `ripgrep` with a brain: exact keywords, phrases, exclusions, metadata filters, and `[[wikilink]]` graph boost. | Understands vague questions even when you forget the exact words, reranks top hits, and warns when a query is off-topic. |
| **API Cost & Network** | **$0, 100% offline** (zero external requests) | Uses any OpenAI-compatible Embedding & Rerank API (DashScope/Qwen, OpenAI, SiliconFlow, or local Ollama/vLLM) |
| **Measured Speed** *(2-vCPU VPS, 458k chunks)* | **17 ms** single query · **355 ms p50** under 8 concurrent threads (17.7 QPS) | **556 ms p50** under 4 concurrent threads (4.8 QPS), with local query cache & `margin_bypass` |
| **Best For** | Exact terms, code identifiers (`margin_bypass`), filenames, offline laptops, instant A/B baseline | Conversational questions, fuzzy memories, cross-language concepts, anti-hallucination AI agent recall |

---

## 100% Public-Crate Foundation (Zero Reinvented Wheels)

`keen` follows a strict **"public crates for the chassis, thin Rust glue for the retrieval brain"** philosophy. Every foundational layer is delegated to a battle-tested upstream Rust crate (**100% of infrastructure slots, >95% of the 14 MB binary, 275 crates in `Cargo.lock`**), keeping long-term maintenance tax near zero:

| Layer | Upstream Public Crate | Why We Use It (Plain English) |
| :--- | :--- | :--- |
| **CLI & Validation** | `clap` | De facto Rust CLI standard; zero hand-rolled flag bugs. |
| **Directory Walker** | `ignore` (from `ripgrep`) | Respects `.gitignore` / `.ignore` natively with fast parallel traversal. |
| **Frontmatter (OKF / YAML)** | `serde-saphyr` | Pure-Rust YAML 1.2 (`#![deny(unsafe_code)]`), replaces deprecated `serde_yaml`. |
| **Markdown Parsing & Chunking** | `pulldown-cmark` + `text-splitter` | Code-fence-safe headings & optional AST structure-aware chunking. |
| **MCP Server Protocol** | `rmcp` (Official Rust MCP SDK) | Auto-generated JSON Schemas, spec-compliant `stdio` transport. |
| **Storage, Full-Text & Vectors** | `rusqlite` + SQLite FTS5 + `sqlite-vec` | Single-file ACID durability, 0 MB idle RAM, zero daemon to babysit. |
| **HTTP & TLS** | `ureq` + `rustls` | Lightweight synchronous HTTP client for any OpenAI-compatible provider. |

Upstream dependencies are tracked automatically via **weekly Dependabot PRs** (`.github/dependabot.yml`) verified by GitHub Actions CI.

### Upstream Roadmap: Retiring Remaining Shims

The remaining custom glue and build shims are explicitly scheduled for retirement as upstream public crates ship stable fixes:

1. **Retire `scripts/musl-compat.h` musl build shim** ([`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)): Remove the musl BSD `u_int*_t` compatibility header and force-include once upstream fixes the embedded SQLite header build on musl.
2. **Adopt upstream `f64` cosine/normalization accuracy** ([`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)): Upgrade `sqlite-vec` once our precision fix for `float32` scalar cosine distance and `vec_normalize` merges and ships in a stable release.
3. **Scale past linear KNN to million-vector collections via `rescore` / `DiskANN`** ([`asg017/sqlite-vec` releases](https://github.com/asg017/sqlite-vec/releases), tracking [#308](https://github.com/asg017/sqlite-vec/issues/308)): Once `v0.1.10+` leaves alpha, switch `vector.rs` to native `rescore` (binary/int8 coarse scan + rescore) or `DiskANN` without adding a daemon or C++ FFI.
4. **Retire the default custom window chunker (`chunk.rs`)** ([`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)): Converge default chunking onto `text-splitter` once upstream exposes line/offset-friendly Markdown splitting with lighter CJK packaging.
5. **Retire the custom CJK/mixed tokenizer (`tokenize.rs`)** ([`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)): Replace the lightweight custom FTS5 tokenizer once upstream supports lean, statically linkable dictionaries without bloating the single binary.
6. **Unpin `cargo-dist` (`dist-workspace.toml`)**: Remove the `0.33.0` version pin once `cargo-dist 0.34.1+` fixes the invalid `$/.github` reusable workflow path bug.

---

## Dynamic Control: One Master Switch or 18 Independent Knobs

- **`full_blood = true` (or `1`, Default)**: One-click full power. Automatically activates every wired mechanism (without faking missing credentials) so beginners get the best recall out of the box.
- **`full_blood = false` (or `0`)**: Hands control back to **18 independent `0/1` (`true/false`) switches**, letting power users toggle every single mechanism individually.
- **`keen status` Self-Reporting**: Always prints the live `version`, `full_blood` state, all **18 resolved switches** (`configured` vs. `available` vs. `effective` vs. `overridden`), and all **34 mechanisms**.

<details>
<summary><b>Click to view all 18 Independent Dynamic Switches</b></summary>

| Switch | What It Controls | Default (with `full_blood = true`) |
| :--- | :--- | :--- |
| `vectors` | Semantic vector search (`sqlite-vec`) | On (when provider configured) |
| `rerank` | Cross-encoder reranking over top candidates | On (when reranker configured) |
| `margin_bypass` | Skip reranker call when #1 already leads #2 decisively | On |
| `query_cache` | Local LRU cache for query embeddings (`query_cache.db`) | On |
| `auto_sync` | O(1) gate that runs after the answer and detaches one `keen index --background` refresh (no daemon, no waiting) | On |
| `backlink_boost` | Log-damped tiebreaker bonus for notes linked by `[[wikilinks]]` / `sources` | On |
| `query_operators` | `"exact phrase"` and `-exclusion` enforced on both lexical & vector arms | On |
| `synonyms` | Config-driven personal synonym groups injected as damped `lex` hints | On (when `[synonyms].groups` set) |
| `proximity_boost` | Bonus when query terms appear close together (`FTS5 NEAR`) | On |
| `autocut` | Cliff detection that trims low-relevance tail hits automatically | On |
| `mmr` | Maximal Marginal Relevance diversity re-ordering | On |
| `per_document_quota` | Caps chunks per file so one huge transcript can't flood results | On |
| `adjacent_dedup` | Drops overlapping neighboring chunks from the same file | On |
| `neighbour_readback` | Attaches surrounding context chunks cleanly | On |
| `identifier_split` | Splits `snake_case` / `camelCase` / `kebab-case` while keeping exact tokens | On |
| `cjk_long_query_fallback` | Rarest-first character-bigram fallback for unspaced Chinese sentences | On |
| `off_topic_signal` | Absolute cosine similarity band (`high` / `medium` / `low`) to flag off-topic queries | On |
| `off_topic_lexical_grounding` | Forces `low` confidence if vector hits have zero lexical support | On |

</details>

<details>
<summary><b>Click to view all 34 Built-In Retrieval & Safety Mechanisms</b></summary>

1. **Weighted BM25F** (`path`/`title`/`heading`/`body`/`tags`, FTS5 deferred `JOIN` + bounded parallel search)
2. **CJK Per-Char Tokenization** (fixes SQLite FTS5's 2-character Chinese zero-hit blind spot)
3. **CJK Long-Query Rarest-First Fallback** (cuts unspaced sentence BM25 from ~2.5 s to ~150 ms)
4. **Identifier Splitting** (`margin_bypass` matches both `bypass` and `margin_bypass`)
5. **Query Operators** (`"exact phrase"` + `-exclusion` symmetrically on both arms)
6. **Personal Synonym Groups** (`[synonyms]` zero-LLM query expansion)
7. **Caller Lexical Hints** (`--lex` / MCP `lex` damped BM25F sub-queries)
8. **Metadata Prefilter Pushdown** (YAML/OKF filters shared by both BM25 and vector arms)
9. **Breadcrumb Headers** (`[path]/[heading]/[date]/[src]` zero-LLM contextual chunking)
10. **Fence-Safe Chunking** (never splits inside code blocks; opt-in Markdown AST mode)
11. **Content-Addressed Vector Dedup** (`vhash` skips re-embedding unchanged text)
12. **Per-Run `vhash` Idempotency & Error Circuit Breaker** (prevents bug loops from burning API quota)
13. **Opt-In Spend Guard** (`embed_limit = 0` off by default; `--embed-limit N` / `--no-embed` on demand)
14. **184x Header-Only Diff Refresh** (`chunk_id` diff touches zero vectors when only frontmatter changes)
15. **Surgical Single-File Re-Index** (`keen index --collection X --path file.md --force`)
16. **O(1) `auto_sync` Gate + Detached Refresh** (two stats + one non-blocking lock per collection, then one `setsid` child; the query never waits)
17. **Backlink Graph Boost** (`[[wikilinks]]` + `sources` in-degree, `+0.05` cap, zero re-embedding)
18. **Business-Date Recency Decay** (prefers frontmatter `date`/`started_at`/`created` over `mtime`)
19. **Vector Search (`sqlite-vec`)** (single-file ACID, embed/BM25F overlap & parallel KNN behind a swappable adapter)
20. **Matryoshka (MRL) Dimension Truncation** (configurable per collection)
21. **Scalar Quantization** (`int8` 4x smaller or `f32`)
22. **Query Instruction Prefix** (opt-in for Qwen3 / instruction-tuned embedding models)
23. **Query Embedding LRU Cache** (keyed on endpoint + model + dims + instruction, throttled LRU writes)
24. **RRF Candidate Merge** (rank-based candidate pooling with top-rank bonuses)
25. **Intent-Weighted Convex Fusion** (blends normalized BM25 and cosine similarity honestly)
26. **Proximity Boost** (`FTS5 NEAR` bonus up to `+0.06`, never drops hits)
27. **Optional Cross-Encoder Rerank** (0.4 fused + 0.6 rerank via shared keep-alive HTTP pool; skips single-candidate sets)
28. **Reranker Margin Bypass** (skips rerank HTTP round-trip when top-1 is already decisive)
29. **MMR Diversity Re-Ordering** (prevents near-duplicate passages from crowding the window)
30. **Per-Document Quota** (default max 2 chunks per file)
31. **Adjacent Chunk Dedup** (removes touching line ranges from the same document)
32. **AutoCut Cliff Detection** (trims padded tail results automatically)
33. **Off-Topic Signal & Lexical Grounding** (anti-hallucination safety net for AI agents)
34. **Diagnostic Suite** (O(1) `keen status` stats cache, `keen doctor` with bounded `keen.log` diagnostics, `embed_ms`/`hydrate_ms` routing, `keen miss`, `keen prune`)

</details>

---

## Measured Production Benchmarks

Tested on a **2-vCPU / 3.8 GiB Linux VPS** over a real **21,073-document / 458,872-chunk** bilingual Markdown vault (6 isolated SQLite collections):

| Workload | Measured Result | Conditions |
| :--- | :--- | :--- |
| **Single Lexical Query** (`--mode lexical`) | **17 ms** | Single-threaded, 0 API calls, 0 cost |
| **8-Thread Concurrent Lexical** (40 queries) | **355 ms p50** (17.7 QPS) | 40/40 pass, 0 SQLite lock errors |
| **4-Thread Concurrent Full-Blood** (16 queries) | **556 ms p50** (4.8 QPS) | 18/18 switches ON, 16/16 pass |
| **Header-Only Refresh** (209k chunks) | **~57,000 chunks/min** | `chunk_id` diff + point lookup (~184x faster, 0 re-embeds) |
| **Footprint** | **0 MB idle · 16.1 MB peak RSS** | 14 MB static musl binary (Ubuntu/Debian/Rocky/Alpine) |

---

## Quick Start (3 Steps)

### 1. Install

On macOS or Linux:

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

On Windows x86‑64, in PowerShell:

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

The [release](https://github.com/bsbofmusic/keen/releases/latest) provides SHA‑256 files for the Windows x86‑64 package and for both the macOS and static Linux packages on x86‑64 and ARM64. Open a new terminal if the current one has not picked up the install directory. You can also build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+ and a C toolchain).

### 2. Initialize and index

```bash
keen init --path "$HOME/notes"
```

The same command works in PowerShell. It creates the config and indexes the notes for offline keyword search. Repeating it for the same directory and collection keeps your config and indexes incrementally. To add semantic search, supply `--base-url`, `--model`, and `--dims` when setting up the config, then run `keen index` when the embedding service is ready.

The default config and index live under `~/.config/keen` and `~/.local/state/keen` on Linux and macOS. On Windows they are in `%APPDATA%\keen` and `%LOCALAPPDATA%\keen`. `KEEN_CONFIG` and `KEEN_INDEX_DIR` override the defaults. If you write the config by hand, run `keen index` to build its index.

```toml
[provider]
kind = "none" # Zero-cost offline mode. Switch to "openai-compatible" for full-blood semantic search.

[search]
full_blood = true # 1/true = all wired mechanisms ON; 0/false = control each of the 18 switches

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

### 3. Run

```bash
keen search --query "memory architecture" --filter "status == 'stable'"  # Search immediately after init
keen search --query '"exact phrase" -draft' --mode lexical               # Instant $0 lexical search + operators
keen index --collection notes --path concepts/example.md --force         # Surgical single-file re-index
keen status && keen doctor                                               # Inspect all 18 switches & health
```

## MCP Integration

`keen mcp` serves 5 read-only tools (`keen_search`, `keen_get`, `keen_metadata`, `keen_status`, `keen_doctor`) over the official Rust MCP SDK (`rmcp`) with strict `stdio` purity:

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

Use the absolute executable path if the MCP host does not inherit your terminal's `PATH`.

For full config reference, CJK tokenizer math, and architecture invariants, see **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**.

## Changelog

### v0.5.0

- Apply metadata filters inside sqlite-vec before selecting vector neighbors. Existing v0.4.5 indexes work without a rebuild.
- Add native Windows paths and detached background refresh. Run the complete test suite on Linux, macOS, and Windows.
- Publish five native builds with cargo-dist installers and SHA‑256 files. `keen init` now builds the keyword index and can be rerun for the same collection.

### v0.4.5

- **Keep text around large inline images searchable.** Window chunking no longer drops text before a long line. Both chunking modes replace long inline base64 image payloads with `[omitted]` in the index and preserve source line numbers. Existing indexes are still compatible. To apply the fix to a note that was already indexed, run `keen index --collection <name> --path <relative-path> --force` for that note.
- **Match quoted text as written.** Both retrieval arms check quoted phrases and quoted exclusions against the stored text. For example, `"C++"` no longer matches a note containing only `C`. A punctuation-only phrase needs an indexed word elsewhere in the query.
- **Handle incomplete or invalid provider replies.** Keen rejects duplicate embedding positions, unusable vectors after dimension truncation, and incomplete or non-finite rerank scores. Search uses the available retrieval results. Malformed cached embeddings are replaced on the next successful request. `keen doctor --smoke-query` uses the effective retrieval settings, probes providers without the cache, and reports `degraded` when a provider fails but hits remain.
- **Keep refreshes accurate.** Same-size edits within one second are detected, incomplete directory walks preserve the existing index, and root-level `releases/` follows the configured latest-version policy. The first refresh of an older index checks note hashes to fill the new timestamp field. Unchanged notes keep their chunks and embeddings.
- **Tighten tool and filter behavior.** All five MCP tools reject unknown arguments. A custom multivalued frontmatter field matches `!=` only if it has a value and none equal the operand. `keen miss` names the exclusion that dropped the candidate, `keen get` bounds source reads, and filter errors identify the invalid operator. Setting only the rerank margin retains the default bypass, and `keen init` reserves `all` in any case.

### v0.4.4

Public-repo hygiene, modular search pipeline decomposition, and stderr-free `keen-core`.

- **Clean public-repo examples.** Removed the legacy hidden-directory entry from `SKIP_DIRS` and replaced the remaining early private folder/codename examples in comments, tests, `docs/ARCHITECTURE.md`, and `skills/keen/SKILL.md` with generic examples (and `KEEN_BENCH_DIRS` for the ignored parser parity benchmark).
- **Decomposed `Engine::search_inner`.** Split the 768-line search orchestrator into focused private pipeline stages (`prepare_search`, `recall_candidates`, `fuse_and_score`, `maybe_rerank`, `hydrate_and_prune`, `finalize_response`) with zero scoring, filter, JSON, or public API changes.
- **Zero direct `eprintln!` in `keen-core`.** Removed direct stderr prints from `scan::scan` and `writer::run_full_index`; scan warnings now travel cleanly in `IndexReport::scan_warnings`, surfaced by `keen index` under `reports[].scan_warnings` (when non-empty) and recorded to `keen.log` for background refreshes without polluting stderr or MCP stdio.

### v0.4.3

Deterministic CI release, out-of-the-box edge hardening, and mutex hygiene.

- **Deterministic parallel & timing tests.** Fixed a cross-test race in `serial_vs_parallel_equivalence_and_worker_budget` (which polled the process-global `ACTIVE_SEARCH_WORKERS` counter while sibling tests were searching), synchronized `rerank_bounded_times_out_promptly_on_slow_server` via a channel instead of a tight wall-clock sleep, and replaced sleep overlap in `multi_collection_background_refresh_does_not_duplicate_when_first_is_slow` with a deterministic barrier.
- **`keen init` edge hardening.** Auto-derived collection names hitting the reserved keyword `all` now fall back to `notes`, explicit `--name all` fails loudly, and temp-file creation uses `O_CREAT | O_EXCL` (`create_new(true)`) to block pre-planted temp symlink TOCTOU.
- **Out-of-the-box Docker & path/env parity.** `Dockerfile`'s baked `/etc/keen/config.toml` now enables `[search] full_blood = true`; `keen mcp` filters blank `--config`/`--index-dir` flags the same way as the CLI; `expand_home` handles bare `"~"` and ignores blank `HOME=""`.
- **Poison-safe slot locks.** All 6 `slots[idx].lock()` calls in `search.rs` recover cleanly via `unwrap_or_else(|e| e.into_inner())`.

### v0.4.2

Out-of-the-box initialization and host-agnostic polish.

- **`keen init` subcommand.** `keen init --path <dir>` validates the directory, generates a validated full-blood `config.toml` atomically (offline BM25F by default, or `openai-compatible` hybrid when `--base-url`, `--model`, and `--dims` are provided), refuses to overwrite existing files without `--force`, and rejects symlink targets.
- **Host-agnostic repo.** Removed host-specific paths from ignored local benchmark tests (`KEEN_CONFIG` / `KEEN_VAULT`) and `skills/keen/SKILL.md`.

### v0.4.1

The refresh is scheduled after the answer, not before it, and the child is deprioritised.

- **Gate after retrieval.** `autosync::request_background_refresh` moved from
  before the BM25F/vector stages to the post-retrieval exits (hit-returning and
  post-retrieval empty returns). On a 2-vCPU host the detached sweep used to
  starve the query that fired it (`vector_ms` 15.9-28.7 s against ~1 s of real
  vector work). `took_ms` is now frozen before the gate, and the parent's
  read-only handles are closed before the hand-off.
- **Child at `nice +10`.** `spawn_refresh`'s Unix `pre_exec` calls
  `libc::setpriority(PRIO_PROCESS, 0, 10)` after `setsid()`; non-fatal, so a
  kernel that refuses cannot abort the spawn.
- **Early-failure ghost retry.** `mark_background_error` retries `try_lock`
  across the parent's `spawning:` re-stamp instead of losing that race and
  leaving a dead stamp behind.
- **Cooldown.** The reference host config uses `auto_sync_cooldown_secs = 1800`;
  the code default stays 60.

Input bounds, all of them refusals rather than silent truncation:

- **Query and hint size.** `MAX_QUERY_BYTES = 2048` and
  `MAX_LEX_HINT_BYTES = 512`, enforced by both the CLI and the engine.
- **Bounded bigram probing.** The selective-bigram tier deduplicates and caps
  probing, fallback, and narrow-result widening at 32 pairs.
- **Stricter filters.** Only `has:` may use the `:` prefix, and nesting is
  capped at 64 levels.
- **Read-only mmap.** Read-only opens request a 256 MiB mmap.

### v0.4.0

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#v040).

## License

[MIT](LICENSE)
