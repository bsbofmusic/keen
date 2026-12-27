<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**Read-only Rust search for Markdown vaults: BM25, vectors, and reranking for you and your AI agents.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20ready-a371f7?style=flat-square)](#3-connect-to-your-ai-agent-mcp)

**English** · [简体中文](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Keen roadmap](#keen-roadmap) · [Upstream candidates](#upstream-candidates) · [Architecture & Full Reference](docs/ARCHITECTURE.md)

</div>

`keen` turns a folder of Markdown files into fast, read-only memory you and your AI agents can actually recall. It runs locally in Rust with SQLite FTS5 (BM25), optional vector search, and reranking, keeping your notes plain text and under your control.

**How many notes do you have to open to find the few lines you need?**

Say you remember “money I can’t get back” but your note says “sunk costs”. A keyword search might miss it. Searching by meaning alone might turn up a pile of overdue invoices.

`keen` can combine both searches. It finds passages that match your words or their meaning, ranks the most relevant ones first, and returns file paths and line numbers so you or your agent can check the source.

Point `keen` at a folder of `.md` files such as Obsidian notes, project docs or exported chats. **Keyword, phrase and YAML metadata searches work offline** without an API key. To search by meaning, connect an OpenAI-compatible embedding service. You can also add a Cohere-compatible reranker.

**Upgrading from v0.6.2 or v0.6.3 to v0.6.4?** Keep the same embedding profile and chunking strategy to reuse the index and its vectors immediately. Restart long-running `keen mcp` processes. If an older index split a source path at a comma, [refresh just the note declaring the link](docs/ARCHITECTURE.md#repair-a-missing-backlink). [Release notes](CHANGELOG.md#v064-2026-12-24)

If Linux filenames contain a literal `\`, run `keen index --collection <name>` once after upgrading. This incremental scan covers the whole collection and removes stale `/` entries that `--path` alone leaves behind.

### What the audit found

All 758 repository tests passed on v0.6.2. On Linux we also tried 216 switch combinations, made 251 MCP tool calls and checked 142 retrieval assertions across 10 synthetic collections with 155 notes. The eight fixes below cover data loss, unintended costs and misleading results.

| Situation | What v0.6.4 does |
| :--- | :--- |
| An unrelated SQLite backup sits beside the indexes | `keen prune` lists only recognizable orphan indexes and disabled query caches. Unidentified files stay in place. |
| A note awaiting embedding becomes unreadable | The last readable copy stays searchable. Its old text is excluded from embedding and the send limit until a successful retry. With `latest_release_only = true`, indexed older files still on disk stay searchable until unreadable files in the newest release are fixed or removed. |
| Keywords still work after a model change breaks semantic search | `doctor` and `keen_doctor` report degraded recall. Search skips query embedding when no selected collection has usable vectors. |
| A collection requests 16 dimensions from an 8-dimensional model | Keen checks the selected width against the known native width and the 8,192-dimension storage limit before creating the index or paying for a request. |
| You change chunking for one file or interrupt a collection-wide switch | The next full pass checks chunking again so a partial conversion cannot masquerade as a complete one. |
| The last collection in a batch has a typo or a missing directory | Manual indexing checks all selected names and roots before writing. Background refresh can still update healthy collections independently. |
| A keyword-only collection shares a config with hybrid collections | Indexing an `embed = false` collection alone needs no embedding credentials and reports zero pending vectors. |
| `sources.path` or `sources.resource` names `a,b.md` | The link resolves to one filename. Plain `sources` strings still support comma-separated entries. |

<details>
<summary>Retrieval results, seven remaining limits and upstream work</summary>

**Check the passage before relying on a high score.** In an eight-note offline test on v0.6.2, the right note ranked first for all 12 answerable questions. Three of four unanswerable questions still returned notes. Quoting those three queries cleared all three false positives.

We reused the [bilingual questions](docs/SEMANTIC-CHECK.md) in a separate v0.6.2 run. Each of the 128 questions ran with two embedding models (multilingual E5 small and BGE small zh v1.5), two storage types (int8 and f32) and three policies (default verification, verification off, or BGE reranker base). Across these 1,536 searches, the int8 runs with the reranker put the right note first on 20/32 answerable queries for each model. Both returned a passage on 7/96 unanswerable ones. A seven-kilogram weight limit scored 0.9907 for a question about bag dimensions. Verify numbers, units and conditions in the source. These small fixtures cannot predict accuracy on your notes.

| Remaining limit | Practical workaround |
| :--- | :--- |
| Raw YAML values named `title`, `path` or `tag` can differ from the built-in fields | Filter on the actual title, relative file path and `tags` list. Notes with only YAML have no chunks and may be absent from metadata counts. |
| Custom numbers compare as text | `seats > 9` can miss `12`. Use equality or compare numbers after retrieval. |
| Bare words like `path`, `heading` and `src` can match index labels | Quote the words, then read the matching lines. |
| A missing ID at the end can cause early truncation even if the complete response would fit | Retry with `next_chunk_bytes` to leave room for a resume cursor. |
| Moving text and leaving a redirect can cost an extra embedding | Index the new location before changing the old note to improve reuse. |
| The scanner can skip ordinary `releases/` subdirectories or equal-size edits preserving the exact timestamp | Disable `latest_release_only` for ordinary folders. Use `--force` on known edits, allowing for re-embedding costs. |
| A killed first `init` can leave an index of uncertain ownership | Inspect the files and retry with a different collection name or index directory. |

**Upstream review.** Single-file updates use the [incremental matcher in `ignore`](https://docs.rs/ignore/0.4.35/ignore/struct.WalkBuilder.html#method.build_matchers). `rusqlite` handles extension registration and schema column checks. Two overlaps still affect compatibility. SQLite already splits `_` and `-`, so removing repeated terms can change existing FTS rankings. Removing the extra normalization before sqlite-vec quantization can change stored bytes near a rounding boundary. Both require [comparison on existing indexes](#when-to-remove-local-code) before changing the defaults.

</details>

## Design Creed

| Practical question | How keen handles it |
| :--- | :--- |
| Which copy can I trust? | The Markdown files are the source of truth. Keen reads them without editing them. Each collection’s SQLite index is rebuildable. |
| What if the first pass misses the answer? | A reranker can only score what it sees. Combine exact words with semantic matches and apply filters before picking the nearest passages. |
| What if the top ten results repeat one paragraph? | Downrank copies. The CLI and MCP return snippets first. Fetch the lines you need within a byte budget. |
| Why pay to embed the same text twice? | Reuse vectors when the text and embedding profile match. You choose when to change models or chunking strategies. |
| What does it take to search a folder? | One executable. Upstream libraries handle storage, parsing, vector math and protocols. Remove local workarounds when upstream support arrives. |

Linux, macOS and Windows need no Docker or daemon. The [v0.6.1 Linux x86-64 binary](https://github.com/bsbofmusic/keen/releases/tag/v0.6.1) measured 16.28 MiB unpacked. [Latency and memory measurements](docs/ARCHITECTURE.md#measured-numbers)

## Quick Start (3 Steps)

### 1. Install

**macOS / Linux**

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

**Windows (x86-64 PowerShell)**

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Prebuilt binaries with SHA-256 checksums for Linux (`x86_64` / `aarch64` static musl), macOS (`x86_64` / Apple Silicon), and Windows (`x86_64`) are on the [latest release page](https://github.com/bsbofmusic/keen/releases/latest). Build from source with `cargo install --locked --path crates/keen-cli` (Rust 1.90+ and a C toolchain).

### 2. Index and search a folder

```bash
keen init --path "$HOME/notes"
keen search --query "cashflow" --limit 3
```

`keen init` creates `config.toml` and the offline keyword index. Repeating it for the same collection is incremental. When switching `--index-dir` with `init --force`, use a separate `--config` or keep passing the paths shown in `next`.

Here are selected fields from a sample search.

```json
{
  "hits": [
    {
      "collection": "notes",
      "chunk_id": "ck_3212ddb12a080863e39f89ca",
      "path": "cashflow.md",
      "heading": "Cashflow",
      "line_start": 1,
      "line_end": 3,
      "snippet": "# Cashflow Operating cashflow. 现金流。"
    }
  ]
}
```

### 3. Connect to your AI agent (MCP)

Add `keen mcp` to a `stdio` MCP host such as Cursor or Codex.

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

*(Pass the absolute path to `keen` if your MCP host does not inherit your shell `PATH`.)*

**DeepSeek Harness (DSH):** install the zero-runtime [`dsh-keen`](https://github.com/bsbofmusic/dsh-keen) MCP bridge directly:

```bash
dsh plugin --profile web add github:bsbofmusic/dsh-keen#main
```

| MCP Tool | Role |
| :--- | :--- |
| `keen_search` | Search across collections with snippets, paths and line ranges. A detached refresh may start once the answer is ready. Pass `view="files"` for one result per file. |
| `keen_get` | Fetch indexed chunks by `ids` (up to 50 distinct IDs) or `path`. Add `from_line` or `max_lines` to a path to read live lines from disk. Edits show `stale: true`. `max_bytes` caps the compact JSON payload, excluding the MCP envelope. |
| `keen_metadata` | Inspect actual YAML frontmatter fields and value distributions so agents write accurate `--filter` expressions. |
| `keen_status` | Inspect effective switches, counts and the embedding profile hash for each collection. |
| `keen_doctor` | Check key files, provider settings, index health and recent diagnostics. For a live query, use `keen doctor --smoke-query <text>` on the CLI. |

## Configuration

Linux and macOS use `~/.config/keen/config.toml` and `~/.local/state/keen`. Windows uses `%APPDATA%\keen\config.toml` and `%LOCALAPPDATA%\keen`. Override them with `KEEN_CONFIG` and `KEEN_INDEX_DIR`.

For offline use, keep `[provider]` at `kind = "none"` and omit `[reranker]`. For hybrid search, adapt the example below. Omit `[reranker]` if you only want embeddings. On Unix, set key file permissions to `0600`.

```toml
[provider]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # Local Ollama: http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # Or bge-m3 / Qwen3-Embedding
native_dims = 3072                         # Must match model output dimensions
api_key_file = "~/.config/keen/openai.key" # Omit for keyless local endpoints

[reranker]
enabled = true
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # DashScope uses "/reranks"
api_key_file = "~/.config/keen/siliconflow.key"
# instruct = ""                            # Disable the automatic Qwen3 instruction

[search]
full_blood = true   # Use available mechanisms with the exceptions below
limit = 10
context_chunks = 1  # 0–3 neighboring chunks on each side
auto_sync = true    # Detached, windowless background refresh after search

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
embed = true
quantization = "int8"                      # Default, one byte per component vs four for "f32"
description = "Personal knowledge base"    # Optional display-only note per collection
dir_descriptions = { policy = "Current active decisions" }  # Optional display-only per-dir notes
```

Offline initialization writes `embed = false`. To switch to hybrid, configure the provider and set `embed = true` for the collection. The old index has a different profile. Point `KEEN_INDEX_DIR` at a fresh directory for both indexing and search. This affects every collection. Run `keen index` for default collections or `keen index --collection all` for all of them.

With a compatible profile, incremental indexing reuses unchanged vectors. Descriptions appear in `contexts` only, with the most specific directory taking precedence.

**Control model costs.** A remote embedding service receives the text it embeds. A remote reranker receives the query and selected passages. For one offline search, use `--mode lexical`. This also prevents its background refresh from embedding new text. `keen index --no-embed` skips embedding for that run. A later hybrid refresh can fill missing vectors. [Embedding limits apply per collection](docs/ARCHITECTURE.md#indexing-and-background-refresh).

**Rerank instructions.** When `instruct` is absent from `[reranker]`, keen sends a retrieval instruction only for model names containing `qwen3` (case-insensitive). You can supply a custom string for any model. Set `instruct = ""` to omit the field if the endpoint rejects it.

**What if the keywords miss?** A note about a carry-on’s weight can rank first when you ask about its size. In a [test with 32 synthetic notes and 128 questions](docs/SEMANTIC-CHECK.md), a cosine cutoff of 0.62 would have kept just one correct BGE answer. With E5 it would have returned a hit for every question, including all 96 with no answer.

By default, keen hides vector-only hits unless a reranker verifies them. Try a term from the note with `--lex` or configure a reranker. To allow unverified matches at the risk of false positives, set `off_topic_lexical_grounding = false` under `[search]`. With `off_topic_signal` active, a vector-only search still stops if the best cosine is below `[provider.off_topic].low` (default 0.35). This setting leaves automatic reranking unchanged.

<details>
<summary>How <code>full_blood</code> resolves the 18 switches in <code>keen status</code></summary>

`[search].full_blood` defaults to `true`. Set it to `false` to follow individual settings. With a reranker URL and model configured, omitting `[reranker].enabled` follows `full_blood`. Explicit `true` or `false` takes precedence. For one hybrid search, `--rerank on` or `--rerank off` (MCP `rerank: true` or `false`) overrides that choice. `--mode lexical` skips both models and rejects `--rerank on`.

| Effective state names | Behaviour with `full_blood = true` |
| :--- | :--- |
| `vectors`, `rerank`, `margin_bypass`, `off_topic_signal`, `synonyms` | Require a configured provider, reranker or synonym groups as applicable. |
| `identifier_split`, `cjk_long_query_fallback`, `query_operators`, `proximity_boost`, `backlink_boost` | Enable lexical processing and ranking signals. |
| `autocut`, `per_document_quota`, `mmr`, `adjacent_dedup`, `neighbour_readback` | Enable result controls. `max_per_path = 0` removes the quota. |
| `auto_sync`, `query_cache`, `off_topic_lexical_grounding` | Respect explicit `false` for `auto_sync`, `query_cache_enabled` and `off_topic_lexical_grounding` in `[search]`. |

`[search].parallel` defaults to `true` and is independent of these 18 states. See the [configuration reference](docs/ARCHITECTURE.md#two-layers-of-switches) for the corresponding keys.

</details>

## CLI Cheat Sheet

Exit codes are `0` for success, `1` for runtime errors and `2` for argument parsing errors. Check `stderr` for JSON errors and `stdout` for `doctor` and partial indexing reports.

| Command | Purpose |
| :--- | :--- |
| `keen init --path <dir>` | Create config and build initial offline keyword index (idempotent). |
| `keen search --query <text>` | Search collections (`--mode`, `--filter`, `--lex`, `--collections`, `--context-chunks`, `--explain`, `--files`). |
| `keen get` | Read chunks by ID/path or disk line ranges (`--from-line`, `--max-lines`, `--max-bytes`). |
| `keen index` | Build or refresh indexes (`--collection all`, or `--collection notes --path <file> --force` to rebuild one file). |
| `keen miss` | Trace a note through one search with your configured defaults. Pass the same `--query`, `--collection` and `--filter` plus the expected `--path`. |
| `keen status` | Per-collection document, chunk, vector counts, and profile hash. |
| `keen doctor` | Check config, credentials, indexes and logs. Add `--smoke-query <text>` for a live test. |
| `keen prune` | List (or `--apply` remove) orphaned SQLite files from deleted collections. |
| `keen mcp` | Start the read-only `stdio` MCP server. |

```bash
# YAML frontmatter filter (pushed directly into sqlite-vec KNN)
keen search --query "architecture" --filter "status == 'stable' && has:tags"

# Lightweight per-file view (one entry per file, skips snippets and neighbors)
keen search --query "architecture" --files

# Quoted phrase and exclusion ("C++" matches "c++" but skips plain "C")
keen search --query '"C++" -draft' --mode lexical

# Extra lexical hints (synonyms or cross-language terms)
keen search --query "cashflow" --lex "现金流" --lex "working capital"

# Strict UTF-8 byte-capped read with resume cursor
keen get --collection notes --path cashflow.md --from-line 1 --max-bytes 8192

# Diagnose why a note did not rank, or run a live end-to-end check
keen miss --collection notes --path cashflow.md --query "margin"
keen doctor --smoke-query "cashflow"
```

Resume a truncated read with `--from-line <next_line>` or the remaining IDs starting at `next_id`. If one source line exceeds the budget, raise `--max-bytes` to `next_chunk_bytes` or use `keen get --ids <chunk_id>`. `keen doctor` reads up to 1 MiB of recent logs. When `counts_24h_truncated` is true, the 24-hour counts are lower bounds.

`keen miss` can incur the normal model costs of a search. It checks the index and filter first. An exclusion may require another local lookup using the same query vector. In `dropped_at`, `rerank_window` means the model never saw the file. `vector_verification` means it saw the file and scored it too low. In `notes`, `rerank_skipped:soft_budget_exhausted` means there was too little time left to start optional reranking. [How to read the trace](docs/ARCHITECTURE.md#diagnosing-a-missing-note)

## How a query becomes a result

Run `keen status` to inspect the **34 mechanisms and 18 switches**.

| What you want to do | How keen handles it |
| :--- | :--- |
| Keep the `++` in `C++` | Quote `"C++"` to require the symbols in both keyword and semantic matches. Quoted phrases ignore case and collapse whitespace. Spaces between CJK characters are optional. With no explicit mode, `E0425`, `/mcp/keen` and quoted phrases can skip model calls. `--mode hybrid` disables this shortcut. |
| Exclude a word | `-path` checks the path, title, heading, body and tags. A `path` label added by keen does not count. The same applies to `-status` and `-source`. |
| Mix scripts without spaces | If `Keen语义搜索` misses, keen retries as `Keen 语义搜索`. For long CJK queries it samples up to 32 distinct character pairs from both ends and tries rare pairs first. |
| Search only matching notes | Document filters run once per note. Heading, body and pushed-down exclusion filters still run per passage. In a [v0.6.1 benchmark](docs/ARCHITECTURE.md#measured-numbers), median filtered vector search time fell from 1,618 to 201 ms. The top 80 IDs, order and distances matched. |
| Use different words | “Irrecoverable expenditures” can find a note about “sunk costs”. By default, when keywords miss but vectors are close enough, keen can make one extra call to the configured reranker to check up to 16 hits. Unverified hits stay hidden. |
| Search several collections | Each collection’s top hit gets a rerank slot as space allows. The model sees the title, section and passage together. Identical inputs share a score. After a successful rerank, only scored hits can appear. |
| Request reranking | `margin_bypass` can skip reranking on a wide lead only if the leader matches the query terms directly. With `--rerank on`, even a wide lead triggers a rerank request. |
| See fewer copies | For multiple passages with MMR active (`mmr_lambda < 1`), keen checks for identical text among eligible passages and downranks similar ones. Only kept passages count toward file quotas and block adjacent chunks. AutoCut trims at a sharp score drop. Use `--files` to keep distinct files with identical text. |

<details>
<summary>How much of the score comes from the reranker?</summary>

Keen adapts [QMD](https://github.com/tobi/qmd)’s position-aware blending. The initial score combines lexical and vector relevance. Use the first matching row below.

| After a successful rerank | Initial weight | Rerank weight | Effect |
| :--- | ---: | ---: | :--- |
| No lexical hits, vector-only verification | 0% | 100% | The best rerank score must reach 0.55. Only scores of at least 0.35 survive. No bonuses apply. |
| Other candidates without a direct lexical hit or with a rerank score below 0.20 | 25% | 75% | Give the model more influence. Below 0.20, drop recency, proximity and backlink bonuses. |
| Direct hit, initial rank 1 to 3 | 75% | 25% | Protect strong literal matches near the top. |
| Direct hit, initial rank 4 to 10 | 60% | 40% | Balance initial relevance with the passage assessment. |
| Direct hit, initial rank 11 or lower | 40% | 60% | Give lower-ranked passages more room to move up. |

Run `keen search --query "cashflow" --explain`. Check `routing.switches` for this request’s rerank setting and `score_breakdown.rerank_applied` for each hit. Only hits with `rerank_applied` set to `true` show `rerank_weight`. [Full scoring rules](docs/ARCHITECTURE.md#fusion-reranking-and-verification)

</details>

## Benchmark: Lexical vs. Hybrid (v0.6.4)

A small read-only evaluation (`N = 10`: 9 answerable queries + 1 out-of-vocabulary distractor) on `keen v0.6.4` compared local-only BM25F/FTS5 (`--mode lexical`) against full default hybrid search (`--mode hybrid`, using Alibaba Bailian embedding + rerank). Tests ran against ~28k chunks across ~1,100 Markdown notes (~24.8k chunks in notes and ~3.2k in a curated wiki, excluding draft and chat collections). All 20 searches returned zero errors and no `degraded` flag (0.05% of the notes collection had pending vectors at the time of the run).

| Metric | Lexical (`--mode lexical`) | Hybrid (`--mode hybrid`) | Notes |
| :--- | ---: | ---: | :--- |
| Hit@1 (9 answerable) | 44.4% (4/9) | **100.0% (9/9)** | +55.6 pp |
| Hit@3 / Hit@5 | 66.7% (6/9) | **100.0% (9/9)** | +33.3 pp |
| MRR@5 | 0.556 | **1.000** | +0.444 |
| OOV distractor (S05) | 5 false positives | **0 false positives** | Hybrid abstains cleanly |
| Latency (avg / median) | **56.7 / 38.0 ms** | 1,469.6 / 1,516.2 ms | Lexical is 25.9× faster avg |
| Latency (min – max) | 13.7 – 148.2 ms | 948.9 – 1,707.9 ms | End-to-end CLI wall-clock |

<details>
<summary>Per-scenario breakdown (10 community RAG/memory archetypes)</summary>

| ID | Archetype | Lexical | Hybrid | Outcome |
| :--- | :--- | :--- | :--- | :--- |
| S01 | Exact ID lookup | #1 (0.943) | #1 (0.939) | Tie — lexical 64× faster |
| S02 | Paraphrase / semantic gap | #2 (0.522) | #1 (0.900) | Hybrid wins (rank + margin) |
| S03 | Cross-lingual EN↔ZH | Miss | #1 (0.874) | Hybrid wins (lexical miss) |
| S04 | Abbreviation / alias | #1 (1.000) | #1 (0.765) | Tie — lexical 69× faster |
| S05 | OOV distractor / abstention | 5 false positives | 0 hits | Hybrid wins (clean reject) |
| S06 | Multi-hop synthesis | Miss | #1 + #2 (0.866) | Hybrid wins (both targets top-2) |
| S07 | Temporal / recent change | #2 (0.534) | #1 (0.902) | Hybrid wins (promotes target) |
| S08 | Conceptual / pain-point | Miss | #1 (0.895) | Hybrid wins (lexical miss) |
| S09 | Procedural runbook | #1 (0.534) | #1 (0.889) | Tie — lexical 31× faster |
| S10 | Entity + status filter | #1 (0.509) | #1 (0.808) | Tie — lexical 51× faster |

</details>

**Takeaway and caveat.** Use `--mode lexical` when you already know an exact ID, flag, or technical alias—it ties at `#1` in tens of milliseconds with zero API cost. Use `--mode hybrid` by default for cross-lingual, paraphrased, multi-note, or conceptual queries, and whenever avoiding false positives on unanswerable lookups matters. Because `N = 10` is a small private-vault sample, treat these numbers as directional evidence rather than a general accuracy benchmark.

## Current components and roadmap

**Upstream components in v0.6.4.** Dependabot checks Cargo dependencies and GitHub Actions weekly. See the [dependency table](docs/ARCHITECTURE.md#upstream-dependencies) for exact versions of direct dependencies.

| Layer | Public Crate | Role |
| :--- | :--- | :--- |
| CLI & walk | `clap` · `ignore` | Argument validation and `.gitignore`-aware parallel scan |
| YAML & Markdown | `serde-saphyr 3.1` · `pulldown-cmark` · `text-splitter` | Frontmatter, fence-aware headings, optional structural chunking |
| Storage, FTS & vectors | `rusqlite 0.44` · SQLite FTS5 · `sqlite-vec 0.1.9` | One index per collection, weighted BM25 and pre-filtered KNN |
| MCP & HTTP | `rmcp 3.17` · `tokio 1.55` · `ureq` | Official MCP `stdio` server and synchronous HTTP. `ureq` uses `rustls` for TLS. |

### Keen roadmap

**Count how many results you have to read to reach the source.** Moving the right note from eighth to first saves seven checks. For a question the vault cannot answer, count the irrelevant hits instead. The tables below cover proposals. See the [changelog](CHANGELOG.md#v064-2026-12-24) for shipped features.

| Idea | Decision | Why |
| :--- | :--- | :--- |
| Compare releases on the same questions | Expand the [bilingual test](docs/SEMANTIC-CHECK.md) to full searches | Include exact names, paraphrases and unanswerable questions. Track the first correct rank, useful hits in the top ten, false positives and model calls. |
| Follow `[[wikilink]]` once | Try on a small sample | A search might find meeting minutes when the answer is in a linked decision. Follow one link and measure the extra answers and time. |
| Suggest synonyms automatically | Keep `--lex` and synonym groups | A nickname can miss a formal term. If this happens often, check how many useful and unrelated notes automatic suggestions add. |
| Rerank several notes together | Wait for stable APIs, keep it optional | Some answers need evidence from two notes. Check whether the model finds both and how much time and money the extra calls cost. |
| Include paths and titles in embeddings | Wait for a planned model change | A passage labelled “Scope” gives few clues about which contract it covers. Adding a title requires new vectors. Test it when re-embedding is already planned. |
| Build a scanner with [NumKong (formerly SimSIMD)](https://github.com/ashvardanian/NumKong) | Defer | Faster distance math would leave keen to handle reads, filters and top-k selection. Measure upstream gains first. |
| Prefilter with binary vectors | Defer | A 1,024-dimensional code takes 128 bytes at 1 bit per dimension. Rescoring cannot recover hits discarded in the first pass. A second index also needs updates. |

### Upstream candidates

**Check what gets searched before comparing speed.** Suppose you want published notes and the ten closest matches are drafts. Taking the top ten and then removing drafts leaves nothing. Filter first and the published note in eleventh place comes first. That’s one reason keen keeps exact search with [sqlite-vec 0.1.9](https://github.com/asg017/sqlite-vec/releases/tag/v0.1.9).

| Option | Decision | Benefit and trade-off |
| :--- | :--- | :--- |
| Newer `sqlite-vec` | Keep `0.1.9` | The `0.1.10-alpha.4` source archive lacks required files [#387](https://github.com/asg017/sqlite-vec/issues/387). Wait for a stable release that builds on all five targets and searches existing indexes. |
| int8 SIMD | Track AVX2 [#379](https://github.com/asg017/sqlite-vec/pull/379) and NEON [#377](https://github.com/asg017/sqlite-vec/pull/377) | Process several dimensions at once on x86 and ARM. Detect older CPUs and fall back to portable code [#307](https://github.com/asg017/sqlite-vec/pull/307). |
| Skip entire blocks | Track [#330](https://github.com/asg017/sqlite-vec/pull/330) | Skip reading a block of vectors if no rows match the filter. Test searches limited to a small subset of notes first. |
| Faster top-k selection | Track [#378](https://github.com/asg017/sqlite-vec/pull/378) | A heap keeps the best K results so far, saving repeated scans. Ties should keep their original order. |
| More accurate float32 distances | Track [#376](https://github.com/asg017/sqlite-vec/pull/376) | Accumulating in f64 can prevent extreme values from distorting distances and rankings. |
| DiskANN [#348](https://github.com/asg017/sqlite-vec/pull/348) and IVF [#350](https://github.com/asg017/sqlite-vec/pull/350) | Wait for filter fixes | Large collections could scan fewer vectors, but affected builds ignore `rowid IN`. Verify row filters and distance limits [#308](https://github.com/asg017/sqlite-vec/issues/308) and [#316](https://github.com/asg017/sqlite-vec/pull/316) before comparing speed and missed results. |
| [sqlite-vector](https://github.com/sqliteai/sqlite-vector/tree/1.2.0) | Candidate only, no integration yet | It can store smaller vectors but uses a different interface from `vec0`. Test migration on a copy, then compare speed and missed hits. |
| [Lindera dictionary tokenizer](https://github.com/lindera/lindera-sqlite) | Keep character tokens | Dictionaries may improve CJK compound searches but add download size and require a full-text index rebuild. Test short queries, names and mixed scripts first. |

### When to remove local code

| What could go | Upstream replacement | When to remove it |
| :--- | :--- | :--- |
| `scripts/musl-compat.h` and the forced include | sqlite-vec [#314](https://github.com/asg017/sqlite-vec/issues/314) | Both Linux x86-64 and ARM64 musl binaries build statically and run without the patch. |
| Inline image folding before structural splitting | [text-splitter #1434](https://github.com/benbrandt/text-splitter/issues/1434) | Upstream skips `data:image` without changing line numbers, chunk boundaries or `text_hash`. Keep folding for the default `window` strategy. |
| `actions/checkout` version override | [cargo-dist #2508](https://github.com/axodotdev/cargo-dist/pull/2508) has merged | The selected generator emits v7 by default and all five targets pass packaging and installation checks. |
| `diaglog::floor_char_slice` for log truncation | Rust 1.91’s [`str::floor_char_boundary`](https://doc.rust-lang.org/std/primitive.str.html#method.floor_char_boundary) | The minimum Rust version reaches 1.91 and byte limits still leave Chinese characters and emoji intact. |

[How to compare accuracy, latency and indexing costs](docs/ARCHITECTURE.md#upgrade-and-retirement-criteria)

## Changelog & License

See the [release history](CHANGELOG.md). Licensed under [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) (`SPDX-License-Identifier: LicenseRef-MITNC-1.0`). Section 2 defines excluded parties and the terms for independent users.
