<div align="center">

# keen

**A pure-Rust, single-binary, read-only hybrid search blade for Markdown vaults & MCP.**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=f0883e)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-Official%20rmcp%20SDK-a371f7?style=flat-square)](#mcp-integration)

**English** · [简体中文](README.zh-CN.md) · [Deep Architecture & Reference](docs/ARCHITECTURE.md)

</div>

`keen` turns any local Markdown folder (Obsidian vaults, personal second brains, docs, chat/session logs) into a fast, hybrid keyword + semantic search engine for both humans (CLI) and AI agents (MCP) — with **zero daemon, 0 MB idle RAM, and zero write path into your notes**.

```mermaid
flowchart LR
    V["Markdown Vault (Read-Only)"] --> S["ignore + serde-saphyr + pulldown-cmark"]
    S --> DB[("Per-Collection SQLite<br/>FTS5 BM25F + sqlite-vec + Links")]
    DB --> F["34 Retrieval Mechanisms<br/>full_blood / 18 Switches / Rerank"]
    F --> C["CLI & Official rmcp MCP"]
```

## Why keen?

- **Zero Daemon, Tiny Footprint**: Single 14 MB `static-pie` Linux binary (no shared libraries, no background server). **0 MB idle RAM**, **16.1 MB peak RSS** under 56 concurrent queries on a 2-vCPU / 4 GB VPS.
- **Strictly Read-Only on Your Vault**: Your Markdown files are never modified. Each collection lives in its own isolated SQLite file with ACID durability.
- **Out-of-the-Box Full Blood (`full_blood = true`)**: One master switch enables all 18 wired mechanisms (34 total engine behaviors), or flip `full_blood = false` to toggle every mechanism independently (`0/1` or `true/false`).
- **Auto-Sync Without a Daemon**: Throttled in-process `auto_sync` catches up newly added/edited notes and `[[wikilink]]` backlinks right before querying (respecting cooldown, time budget, non-blocking locks, and 100% pure MCP `stdio`).
- **First-Class CJK / Chinese Search**: Per-character Han tokenization + phrase matching + rarest-first bigram fallback solves SQLite FTS5's classic 2-character Chinese and unspaced sentence blind spots.
- **Provider-Agnostic & Offline-Ready**: Plug in any OpenAI-compatible embedding or rerank endpoint (Qwen/DashScope, OpenAI, SiliconFlow, local Ollama/vLLM), or run `--mode lexical` / `provider.kind = "none"` completely offline.

## Measured Production Benchmarks

Measured on a **2-vCPU / 3.8 GiB VPS** over a real **21,073-document / 458,872-chunk** bilingual Markdown vault:

| Workload | Result | Notes |
| :--- | :--- | :--- |
| **Single Lexical Query** (`--mode lexical`) | **17 ms** | Pure BM25F, 0 API calls, 0 cost |
| **8-Thread Concurrent Lexical** (40 queries) | **355 ms p50** (17.7 QPS) | 40/40 pass, 0 SQLite lock errors |
| **4-Thread Concurrent Full-Blood** (16 queries, 18/18 ON) | **556 ms p50** (4.8 QPS) | BM25F + `sqlite-vec` + Rerank + Backlinks + Synonyms |
| **Incremental Header Refresh** (209k-chunk collection) | **~57,000 chunks/min** | `chunk_id` diffing + correlated point lookup (~184x faster, 0 re-embeds) |
| **Memory & Binary** | **0 MB idle / 16.1 MB peak RSS** | 14 MB static musl binary, runs on Ubuntu/Debian/Rocky/Alpine |

## Quick Start (3 Steps)

### 1. Install

Download the static Linux x86_64 binary from [Releases](https://github.com/bsbofmusic/keen/releases/latest):

```bash
curl -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-linux-x86_64 -o ~/.local/bin/keen
chmod +x ~/.local/bin/keen
keen --version
```

Or build from source (Rust 1.90+):

```bash
cargo install --path crates/keen-cli
```

### 2. Configure (`~/.config/keen/config.toml`)

```toml
[provider]
kind = "none" # or "openai-compatible" with base_url, model, api_key_file

[search]
full_blood = true # 1/true = enable every wired mechanism; 0/false = per-switch control

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

### 3. Index & Search

```bash
# Build the derived SQLite index (your vault stays 100% read-only)
keen index

# Hybrid search (auto_sync keeps new/edited notes fresh automatically)
keen search --query "memory architecture" --filter "status == 'stable'"

# Instant pure-lexical search (zero API calls) or query operators
keen search --query '"exact phrase" -noise' --mode lexical

# Surgical single-file re-index & re-embed without touching the rest of the collection
keen index --collection notes --path concepts/example.md --force

# Diagnostics & self-reporting status (all 34 mechanisms + 18 switches)
keen status
keen doctor
```

## MCP Integration

`keen mcp` serves 5 read-only tools (`keen_search`, `keen_get`, `keen_metadata`, `keen_status`, `keen_doctor`) over the official Rust MCP SDK (`rmcp`) with auto-generated JSON Schemas and strict `stdio` purity:

```json
{
  "mcpServers": {
    "keen": {
      "command": "/home/user/.local/bin/keen",
      "args": ["mcp"]
    }
  }
}
```

## Key Mechanisms (34 Built-In, 18 Independent Switches)

- **Retrieval & Fusion**: Weighted BM25F (`path`/`title`/`heading`/`body`/`tags`), `sqlite-vec` cosine search (MRL + `int8`/`f32`), RRF candidate merge + convex score fusion, optional cross-encoder reranker with `margin_bypass`.
- **Precision & Anti-Hallucination**: `"exact phrase"` & `-exclusion` operators enforced symmetrically on both arms, `off_topic_signal` + lexical grounding guard, `autocut` cliff detection, MMR diversity, per-document quota, adjacent chunk dedup, `keen miss` elimination tracer.
- **Knowledge Graph & Personalization**: Zero-re-embed `backlink_boost` (`[[wikilinks]]` + frontmatter `sources`, log-damped `+0.05` cap), business-date recency decay (never fooled by bulk `mtime` restamps), config-driven `[synonyms]` groups, SQL-pushdown OKF/YAML metadata filters.
- **Production Safety**: Content-addressed `vhash` dedup, per-run idempotency + consecutive-error circuit breaker, opt-in `embed_limit`, `keen prune` orphan cleanup, weekly Dependabot + CI.

For full configuration options, CJK tokenizer details, upstream crate registry, and architecture invariants, see **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**.

## License

[MIT](LICENSE)
