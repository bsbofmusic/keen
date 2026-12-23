# keen architecture and reference

`keen` reads Markdown and keeps a derived SQLite index for each collection. The CLI and the five read-only MCP tools share the same Rust search engine. SQLite FTS5 weighted BM25 works offline. An embedding provider adds exact vector search through `sqlite-vec`. A reranker can score passages from either source.

**Upgrading from v0.6.0 to v0.6.1.** Keep the same embedding profile and default `window` strategy. `FORMAT_REV` stays at `3`, and the FTS and link revisions are unchanged. The upgrade preserves `profile_hash`, `text_hash` and `chunk_id`. All existing vectors remain reusable. A normal `keen index` skips unchanged documents, including their stored line ranges. No migration or re-embedding is required. See the [changelog](../CHANGELOG.md) for release history.

## Install

The [Quick Start](../README.md#quick-start-3-steps) covers the shell and PowerShell installers. Linux builds use static musl on x86-64 and ARM64. macOS supports Intel and Apple Silicon. Windows uses x86-64 MSVC.

Building from source requires Rust 1.90+ and a C toolchain for bundled SQLite and `sqlite-vec`.

```bash
cargo build --release --locked
install -m 0755 target/release/keen ~/.local/bin/keen
# With the x86_64 musl Rust target and a musl toolchain installed
CFLAGS_x86_64_unknown_linux_musl="-include $PWD/scripts/musl-compat.h" \
  cargo build --release --locked --target x86_64-unknown-linux-musl
```

## Config

| Location | Linux and macOS | Windows | Override |
|---|---|---|---|
| Config | `~/.config/keen/config.toml` | `%APPDATA%\keen\config.toml` | `--config` or `KEEN_CONFIG` |
| Index directory | `~/.local/state/keen` | `%LOCALAPPDATA%\keen` | `--index-dir` or `KEEN_INDEX_DIR` |

`keen init --path ~/notes` creates an offline config (`kind = "none"`, `embed = false`) and builds the keyword index. To start a new hybrid collection, supply `--base-url`, `--model`, `--dims` and, if needed, `--api-key-file` at initialization. `init` still skips embedding. Run `keen index` to fill the vectors.

Here is a hybrid example. Omit `[reranker]` and its subtable to run without a reranker. Use a separate key file for each service. On Unix, group or other permissions on a key file are rejected. Use mode `0600`. Omit the key for local services that need no authentication.

```toml
[provider]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"
model = "text-embedding-3-large"
native_dims = 3072
api_key_file = "~/.config/keen/openai.key"
endpoint_path = "/embeddings"
timeout_secs = 30
query_timeout_secs = 10
batch_size = 64
concurrency = 4

[provider.query_instruction]
enabled = false
template = "Instruct: Retrieve relevant passages\nQuery: {q}"

[provider.off_topic]
enabled = true
low = 0.35
high = 0.62

[reranker]
enabled = true
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"
api_key_file = "~/.config/keen/siliconflow.key"
candidates = 40
timeout_secs = 30
# instruct = ""  # Omit this key for automatic Qwen3 instructions

[reranker.margin_bypass]
enabled = true
margin = 0.15
floor = 0.60

[search]
full_blood = true
limit = 10
min_score = 0.0
context_chunks = 1
mmr_lambda = 0.72
max_per_path = 2
dedup_adjacent = true
autocut_ratio = 0.25
autocut_min_keep = 1
query_cache_enabled = true
query_cache_max_entries = 512
off_topic_lexical_grounding = true
auto_sync = true
auto_sync_cooldown_secs = 60
parallel = true

[index]
embed_limit = 0

[synonyms]
enabled = true
groups = [["K8s", "Kubernetes"]]

[[collections]]
name = "notes"
path = "~/notes"
include_by_default = true
embed = true
quantization = "int8"
chunking = "window"
respect_ignore = true
latest_release_only = true
exclude_globs = ["drafts/**", "*.tmp.md"]
include_prefixes = []
exclude_prefixes = []
recency_half_life_days = 0
description = "Project notes"
dir_descriptions = { policy = "Current decisions" }
```

### Offline and local

- For offline use, keep only `kind = "none"` under `[provider]` and leave the reranker unconfigured. For a single offline search use `--mode lexical`.
- Local OpenAI-compatible servers use the same `/embeddings` request. For example, an Ollama endpoint can use `base_url = "http://127.0.0.1:11434/v1"` and `model = "bge-m3"`. Set `native_dims` to the actual model output. Specify `mrl_dimensions` per collection only for models trained for truncation.
- Rerank requests use Cohere-style JSON. SiliconFlow uses `/rerank`. DashScope’s compatible rerank base is `https://dashscope.aliyuncs.com/compatible-api/v1` with `endpoint_path = "/reranks"`. Its embedding base is `https://dashscope.aliyuncs.com/compatible-mode/v1`.
- `[provider.query_instruction]` substitutes `{q}` in the query embedding template only when enabled. `[reranker].instruct` is a separate, top-level request field. If omitted, keen sends a retrieval instruction for model names containing `qwen3` (ASCII case-insensitive) and leaves it out for all others. A nonblank value overrides the instruction for any model. An empty or whitespace-only string omits the field.
- Indexing makes up to three attempts for transient transport errors, HTTP 408, 429 or 5xx. Query embedding makes one attempt with a default 10-second timeout. Connection setup is bounded at 5 seconds. The shared `ureq` agent uses environment proxy settings, `rustls` and `webpki-roots`.

### Two layers of switches

Model settings determine which capabilities are available. `[search].full_blood` defaults to `true` and enables available mechanisms, subject to the exceptions below. A configured reranker URL and model can activate reranking even with `[reranker].enabled = false`. Use `full_blood = false` to follow individual settings, or override the master switch for one call with `--full-blood on|off` or MCP `full_blood`.

`keen status` shows 18 `switches` with `configured`, `effective`, `overridden` and `available` values. `search --explain` reports the request’s states under `routing.switches`. Unqualified keys below belong to `[search]`.

| State | Setting or prerequisite |
|---|---|
| `vectors` | `[provider]` with an embedding model. Only collections with `embed = true` can use it. |
| `rerank` | `[reranker].enabled` defaults to `false`. Requires `base_url` and `model`. |
| `margin_bypass` | `[reranker.margin_bypass].enabled` defaults to `true`. Requires the reranker. |
| `query_cache` | `query_cache_enabled` requires vectors. Explicit `false` wins. |
| `proximity_boost` | `proximity_boost` enables FTS5 NEAR evidence. |
| `autocut` | `autocut_enabled` trims results at a score cliff. |
| `per_document_quota` | `per_document_quota` caps chunks per collection and path. `max_per_path = 0` disables it. |
| `mmr` | `mmr` enables diversity ranking. `mmr_lambda = 1.0` preserves relevance order. |
| `adjacent_dedup` | `dedup_adjacent` collapses adjacent chunk sequence numbers. |
| `identifier_split` | `identifier_split` adds identifier parts alongside the original token. |
| `cjk_long_query_fallback` | `cjk_long_query_fallback` enables selective bigrams. |
| `off_topic_signal` | `off_topic_signal` and `[provider.off_topic].enabled` control confidence reporting with vectors. |
| `off_topic_lexical_grounding` | `off_topic_lexical_grounding` requires the confidence signal. Explicit `false` wins. |
| `neighbour_readback` | `neighbour_readback` attaches up to `context_chunks` on each side. |
| `backlink_boost` | `backlink_boost` uses document in-degree. |
| `query_operators` | `query_operators` enables quoted phrases and exclusions. |
| `synonyms` | `[synonyms].enabled` defaults to `true` and requires nonempty `groups`. |
| `auto_sync` | `auto_sync` controls detached refreshes. Explicit `false` wins. |

These `[search]` booleans default to `true`. `parallel` also defaults to `true` and is independent of the 18 states. It overlaps query embedding with lexical retrieval and distributes collection work across bounded standard-library threads. The shared helper budget is capped at the smaller of the available CPU count and four. Results merge in collection order.

## CLI

```bash
keen init --path ~/notes --name notes
keen index --collection notes
keen index --collection notes --path cashflow.md --force
keen search --query '"C++" -draft' --mode lexical
keen search --query '/mcp/keen' --explain
keen search --query 'cashflow' --filter "status == 'stable' && has:tags" --files
keen search --query 'cashflow' --lex '现金流' --lex 'working capital' --rerank on
keen get --collection notes --path cashflow.md --from-line 1 --max-lines 40 --max-bytes 8192
keen status
keen doctor --smoke-query 'cashflow'
keen miss --collection notes --query 'cashflow' --path cashflow.md
keen prune
keen mcp
```

`--collection` and `--collections` are aliases for `search`, `miss`, `get` and `index`. Repeat the flag or pass comma-separated names. By default `search`, `miss` and `index` use collections with `include_by_default = true`. `get` searches all configured collections by default. `index --collection all` includes every configured collection.

CLI data goes to stdout as JSON. Top-level argument parsing errors exit 2. Runtime errors exit 1 and normally emit JSON on stderr. `doctor` and partial `index` runs still print reports on stdout. The MCP command uses stdout for JSON-RPC.

| Input | Bound |
|---|---|
| Query and `--lex` | 2,048 UTF-8 bytes per query, up to 8 hints of 512 bytes each |
| Search | `limit` 1–50, `min_score` 0–1, `context_chunks` 0–3 |
| Operators and filters | Up to 16 exclusions, filter nesting depth 64 |
| Get | At most 50 IDs, `from_line` ≥ 1, `max_lines` 1–2,000 (default 400), `max_bytes` ≥ 1 when supplied |

### Reading under a byte budget

`keen get --ids <chunk_id>` returns indexed text. `--path` alone returns overlapping indexed chunks. Add `--from-line` or `--max-lines` to read a window from the current Markdown file. Only indexed paths are eligible. `stale: true` indicates a change since indexing.

`--max-bytes` bounds the compact UTF-8 JSON response, including the CLI newline and excluding the MCP envelope. A partial response keeps whole lines or chunks and supplies `truncated: true` with `next_line` or `next_id`. Resume with `--from-line` or the remaining IDs. If a single line cannot fit, raise the budget to `next_chunk_bytes` or use the search hit’s `chunk_id` with `--ids`. Reducing `max_lines` cannot split a line. A budget too small even for the minimal response produces an error. The reader reuses open connections and avoids repeatedly serializing the entire response to size it.

## Retrieval pipeline

### Exact lookup and lexical recall

With mode omitted, pure quoted phrases, error codes like `E0425`, paths like `a/b/c` and rooted routes like `/mcp/keen` qualify for the strict exact shortcut. It skips query embedding, cache, KNN and reranking while preserving the configured background refresh. `--mode hybrid`, `--rerank on` and live smoke queries opt out. `--mode lexical` skips all model calls and rejects `--rerank on`.

SQLite FTS5 uses `bm25(fts, 0.0, 3.0, 4.0, 2.0, 1.0, 0.5)` over `chunk_id` (unindexed), path, title, heading, body and tags. The leading zero keeps the weights aligned. Lower raw scores rank higher. The normalized score is `abs(raw) / (1 + abs(raw))`. The status key `bm25f` is the existing API name for this weighted SQLite function. The contentless FTS index holds tokens. Rust builds snippets from `chunks.text`.

An FTS match for `a/b/c` can also find `a b c`. The lexical arm verifies strict tokens and single ASCII tokens ending in `+` or `#` against original fields. Bare `C++` remains eligible for semantic retrieval. Quote `"C++"` to require literal spelling across both arms. Each pass of a quoted lookup ranks IDs and scores in a single query, then streams rows for field verification until enough survive. This avoids re-sorting every page.

Quoted phrases and exclusions use **path, title, heading, body and tags**. Lexical, vector and proximity searches share the exclusion checks. Safe bare exclusions can run before KNN selection. A generated breadcrumb label such as `path`, `status` or `source` alone cannot exclude a chunk. The original fields still count. `--lex` and `[synonyms].groups` supply additional, damped lexical evidence.

### CJK and mixed queries

FTS5 `unicode61` can treat a whole run of Han characters as one token. Keen indexes individual CJK characters and groups query characters into phrases, so `现金流` looks for `"现 金 流"`. It tries AND across segments first. If a mixed query such as `Keen语义搜索` misses, it separates ASCII letters and digits from CJK at each boundary and retries. A successful AND match keeps full weight.

If strict matching fails, OR can widen the search. For long unspaced CJK queries the final fallback deduplicates bigrams and keeps up to 32. Above that limit it takes the first 16 and last 16. It probes rare pairs first, using FTS document frequency. The full OR and any wider window use the same bounded set. Quoted phrases remain mandatory.

### Filtering and candidate windows

Filters apply to both recall arms. `path`, `title`, `heading`, `text`, `tag`/`tags`, typed frontmatter (`status`, `confidence`, `source_type`, `date`, `updated`, `valid_from`, `valid_until`) and other frontmatter keys are available. `keen_metadata` lists actual keys and values. Use `has:created` for existence and `status == 'stable'` for equality.

The vector arm passes eligible row IDs to `sqlite-vec` through `rowid IN` **before** top-k selection. For predicates using only document fields and no pushed-down exclusions, `docs` drives a lookup of one representative chunk per path. Keen evaluates its metadata JSON once per document and expands matching paths through `idx_chunks_path`. `heading`, `text` or pushed-down exclusions require per-chunk checks. Both paths use the existing schema.

The usual window is 80 per arm per collection. With operators, vector search can fetch up to 400 eligible neighbours for original-field checks before retaining 80. If a full lexical window covers fewer than `min(window, 8)` files, keen retries at eight times the window size, capped at 800, and keeps the wider result only if it covers more files.

### Fusion, reranking and verification

Reciprocal rank fusion (RRF) merges lists by `(collection, chunk_id)`. The base relevance score uses `alpha × vec_sim + (1 − alpha) × bm25_norm`. RRF is reported separately. Exact, short, general and descriptive intents use vector weights of 0, 0.35, 0.55 and 0.70. Without vector evidence the run reports `routing.alpha = 0`. Collections without vectors get zero vector weight. The vector-only verification pass uses a candidate weight of 1.

1. **Choose the pool.** Rank by relevance before bonuses. Automatic `margin_bypass` requires a direct main-query lexical match in first place, a score of at least `floor` (0.60) and a lead of at least `margin` (0.15). A single direct hit with `min_score = 0` can also skip an optional call. `--rerank on` bypasses both shortcuts. An optional call can be skipped when its time budget runs out.
2. **Reserve a place per collection.** The ordinary pool starts with `candidates` (default 40) and can grow to accommodate the requested limit or collection count. Reserve the highest-ranked hit from each collection while space remains, then fill by relevance. Keep initial ranks for blending.
3. **Prepare inputs.** Read `docs.title`, `chunks.heading` and `chunks.text` from SQLite without opening source files. Prepend `Title:` and a distinct `Section:` when available, followed by the passage. Long inline `data:image` base64 payloads are folded during chunking and in rendered titles and headings. Identical rendered inputs are scored once and mapped back to the original candidates. Collection descriptions never enter this text.
4. **Blend scores.** For direct lexical matches the QMD-style rerank weight is 0.25 at ranks 1–3, 0.40 at 4–10 and 0.60 afterwards. A candidate lacking direct evidence or scoring below 0.20 on rerank uses 0.75. Below 0.20 it receives no bonuses. A successful rerank admits only judged hits to normal results. The diagnostic pool keeps judged hits ahead of the unjudged tail.
5. **Apply bonuses.** Add bounded recency, proximity and backlink contributions after reranking. Empty `links` tables skip per-path in-degree queries. The `[[wikilink]]` and frontmatter `sources` graph contributes at most 0.05. `--explain` shows `rerank_applied`, `rerank_weight`, the individual boosts and final score.

**Zero lexical hits.** With the default confidence signal, `vector_only_no_lexical_support` identifies a vector-only pool. A best cosine below `[provider.off_topic].low` (default 0.35) stops the search with `vector_only_low_cosine`. Otherwise, with lexical grounding enabled, at most 16 candidates go to the reranker. This check can admit cross-language matches and paraphrases. It uses rerank scores alone, with no bonuses.

| Verification result | Response |
|---|---|
| No score, or best score below 0.55 | Suppress hits with `suppressed:low_confidence_vector_only`. |
| Best score at least 0.55 | Emit `vector_only_rerank_verified` and keep only judged hits scoring at least 0.35 before normal pruning. `off_topic` is `medium` or, from 0.70, `high`. |
| Only fallback or hint matches, no direct lexical hit, best rerank score below 0.35 | With both signal and grounding enabled, suppress these weak matches with `suppressed:low_confidence_fallback`. |

`off_topic` appears at the top level when available, even without `--explain`. Setting `off_topic_lexical_grounding = false` disables the rerank verification requirement. The low-cosine guard still applies while `off_topic_signal` is enabled. `keen miss` distinguishes low cosine from missing lexical support without a successful rerank.

### Recency uses a business date

A bulk rewrite can give an old note a new modification time. With a positive `recency_half_life_days`, keen resolves dates in this order for each collection and path.

1. Frontmatter `date`, then `started_at`, then `created`. Timestamps retain their calendar date.
2. `YYYY-MM-DD` or `YYYY-MM` in a path, or a whole `YYYY/` or `YYYY.md` segment. Years must be in 1900–2100.
3. Frontmatter `updated`, then filesystem `mtime`.

Omit the half-life or set it to zero to disable decay. `--explain` includes `recency_date`, `recency_date_source` and `recency_boost` when available.

### Diversity and result views

For multiple chunk results with MMR enabled and `mmr_lambda < 1`, keep the first candidate per `chunks.text_hash`. Apply the score floor, adjacent deduplication and per-document quota in order. Two hits from the same collection and path count as adjacent when their `seq` values differ by at most one. This protects nonadjacent windows sharing a single long source line.

After quotas, MMR considers up to `max(limit, 40)` survivors. It reuses passages read for reranking and loads only missing bodies. Similarity is the Jaccard index of character trigram sets. Each selection weighs relevance against maximum similarity to passages already chosen. AutoCut trims at a score cliff. Only the remaining hits need snippets and neighbour windows.

`--files` or MCP `view="files"` returns `files` with one result per `(collection, path)` and skips content deduplication, MMR, snippets and neighbours. Optional reranking can still read passages. `contexts` carries display-only collection and directory descriptions. The longest matching directory prefix wins at path-segment boundaries.

## MCP

`keen mcp` uses `rmcp` over `stdio`. Each tool advertises `readOnlyHint: true` and generates its input schema from Rust argument types.

| Tool | Purpose |
|---|---|
| `keen_search` | `query`, `collections`, `limit`, `filter`, `context_chunks`, `min_score`, `rerank`, `explain`, `lex`, `mode`, `full_blood` and `view` |
| `keen_get` | `ids` or an indexed `path`, optional `collections`, `from_line`, `max_lines` and `max_bytes` |
| `keen_status` | Counts, profile hashes, effective switches, capabilities and orphans |
| `keen_doctor` | Local configuration, credentials, collection health and diagnostic log summary |
| `keen_metadata` | Frontmatter fields and value distributions for a required `collection` and optional `key` |

`collections` accepts an array or a comma-separated string. `collection` is an alias on search and get. A result carries one text `content` item and matching `structuredContent`. Tool failures use `isError: true` and a JSON error object. For parameterless calls omit `arguments` or pass `{}`. Explicit `arguments: null` fails at the JSON-RPC layer with `-32602`.

## Design invariants

- **Read-only vault.** Search opens collection indexes read-only. Indexing checks `application_id = 0x4B45454E` before writing. Each database lives under `collections/` in the index directory. Query caching, logs and detached indexing operate outside the source notes.
- **Compatible vector spaces.** `profile_hash` binds provider, model, dimensions and quantization. A mismatch refuses indexing and skips that collection’s vector arm during search. Restore the previous settings or build into a fresh `KEEN_INDEX_DIR` and use it for subsequent calls. To switch an offline collection to hybrid, also set `embed = true`.
- **Content-addressed vectors.** `chunk_id` depends on path, sequence and `text_hash`. Compatible identical text is embedded once and copied to separate vector rows. An edit that only shifts line numbers preserves vectors and avoids rewriting FTS entries. The query-cache key includes the endpoint and effective query instruction. The LRU cache uses `query_cache.db` with a minimum capacity of 16.

### Structure-aware chunking (opt-in)

The default `window` strategy targets 340 characters with 51 characters of overlap. `chunking = "markdown"` uses `text-splitter` for structural breaks at headings, lists, tables and fences. Changing strategy can change many text hashes and incur embedding costs. Test on a copy or use `--no-embed` first to inspect the backlog.

The writer shares `doc_hash_of` and a CommonMark pass for headings and links. Inline and fenced code do not contribute wikilinks. Both chunkers fold long inline base64 image payloads and preserve source line numbering. `line_end` uses the last byte before trailing CR/LF, preventing an extra line without changing chunk text. Existing unchanged documents retain their stored ranges until processed again.

### Indexing and background refresh

`keen index` compares file size and modification timestamps, then uses content hashes to avoid redundant work. `.gitignore`, `.ignore` and `.keenignore` apply inside the collection root when `respect_ignore` is enabled. `exclude_globs` always apply. `ignored_by_ignore_files` reports affected Markdown files. `failed_documents` records unreadable, invalid UTF-8 or oversized files (64 MiB limit) for retry. A partial pass reports `ok: false`, `partial: true` and exits nonzero.

`--no-embed` keeps the configured profile and skips the embedding pass. A positive `[index].embed_limit` or `--embed-limit N` skips that pass when more than N chunks are waiting. The default 0 is unlimited. `--embed-all` overrides the cap. Check `embed_skipped` and `pending_chunks`. Same-run vector reuse and a three-consecutive-failure circuit breaker bound repeated requests. Repeated `--path` flags require one named collection. `--force` clears and rebuilds only those files’ chunks, links and vectors.

Once the answer is ready, search closes collection readers before checking each built collection’s `.sqlite.sync` stamp and non-blocking lock. The default cooldown is 60 seconds. One detached `keen index --background` process handles eligible collections with null stdio, a separate session and best-effort `nice +10` on Unix, or no console window on Windows. An explicit lexical search passes `--no-embed` to the child. `auto_sync = false` or `KEEN_NO_BG_SPAWN=1` prevents spawning.

The stamp records a clean timestamp, `spawning`, `running` or `backoff`. A live lock prevents a duplicate refresh. `notes` reports `index_refresh:<collection>:requested`, `:running` or `:skipped:<reason>`. Results reflect the index available to the foreground request. `keen prune` lists orphans, and `--apply` removes eligible ones while skipping locked collections.

### Diagnostics

`keen status` reports 34 mechanisms, the 18 switch states and capabilities (`bm25f`, `vectors`, `reranker`, `query_cache`). `vectors_pending` indicates missing vector rows for collections configured to embed. A backlog can make `doctor` report `degraded` with exit 0. A failed check yields `failing` and exit 1. `keen doctor --smoke-query <text>` runs a live query without the query cache, margin bypass or background refresh and requires a hit.

`diaglog` stores JSON lines in `keen.log` and one backup, `keen.log.1`, each capped at 1 MiB (2 MiB combined). Every append takes a non-blocking `try_lock` before checking size, including after rotation. Contention can drop an event. `doctor` scans up to 1 MiB **total** across both files, starting with the active log, to count refreshes and slow searches over 24 hours. `tail_bytes_scanned` reports coverage. If `counts_24h_truncated` is true, treat the counts as lower bounds.

## Measured numbers

- **v0.6.1 document filtering.** On a 157,933-chunk reference collection, one metadata filter selected 9,122 chunks. Four alternating runs of the old and new SQL with the same query vector reduced median filtered KNN time from 1,618 to 201 ms (about 8×). All 80 row IDs and distances matched in order each time. This measures the filtered KNN step only.
- **[Historical benchmark, 2026-12-02](https://github.com/bsbofmusic/keen/blob/38c266eb6fe9cd334a181ffe12a17361dd4ba9b1/README.md#measured-production-benchmarks).** On a 2-vCPU host with 21,073 documents and 458,872 chunks, a single lexical query took 17 ms. Hybrid search with reranking measured 556 ms median over 16 queries at four-way concurrency. Reported peak RSS was 16.1 MB. These timings depend on the corpus, hardware and provider.
- **[v0.6.0 Linux assets](https://github.com/bsbofmusic/keen/releases/tag/v0.6.0).** Unpacked static binaries measured 16,951,488 bytes on x86-64 and 14,014,680 bytes on ARM64.

## Upstream dependencies

Direct external dependencies from [Cargo.lock](../Cargo.lock) for v0.6.1, including target-specific crates. [Dependabot](../.github/dependabot.yml) checks Cargo and GitHub Actions weekly.

| Crate | Locked version | Role |
|---|---|---|
| `rusqlite` | 0.44.0 | Bundled SQLite, FTS5 and index access |
| `sqlite-vec` | 0.1.9 (exact pin) | Exact filtered KNN |
| `ureq` | 3.6.0 | Shared synchronous HTTP/TLS client |
| `serde` | 1.0.230 | Serialization and deserialization |
| `serde_json` | 1.0.157 | CLI, MCP and provider payloads |
| `serde_path_to_error` | 0.1.20 | MCP argument error paths |
| `serde-saphyr` | 3.1.0 | YAML frontmatter |
| `toml` | 1.2.3+spec-1.1.0 | Configuration |
| `regex` | 1.13.2 | Identifier and date patterns |
| `chrono` | 0.4.46 | Timestamps and recency |
| `sha2` | 0.11.3 | Content hashes and cache keys |
| `hex` | 0.4.3 | Digest encoding |
| `anyhow` | 1.0.105 | Error context |
| `clap` | 4.6.10 | CLI parsing and help |
| `ignore` | 0.4.35 | Parallel Markdown discovery and ignore rules |
| `pulldown-cmark` | 0.13.6 | CommonMark headings and links |
| `text-splitter` | 0.33.6 | Optional structural Markdown splitting |
| `rmcp` | 3.17.0 | MCP server, macros and stdio transport |
| `tokio` | 1.55.0 | Current-thread MCP runtime |
| `libc` | 0.2.192 | Unix detached refresh and process checks |
| `dirs` | 7.0.0 | Windows platform directories |
| `windows-sys` | 0.101.0 | Windows file and process APIs |

### Upgrade and retirement criteria

- **Packaging.** `sqlite-vec = "=0.1.9"` remains pinned. The `0.1.10-alpha.4` amalgamation references split C sources absent from the archive ([#387](https://github.com/asg017/sqlite-vec/issues/387)). Remove `scripts/musl-compat.h` and its forced include once a stable package builds on both musl targets without the BSD aliases ([#314](https://github.com/asg017/sqlite-vec/issues/314)).
- **Exact scan.** Benchmark int8 SIMD on [x86 AVX2 #379](https://github.com/asg017/sqlite-vec/pull/379) and [ARM NEON #377](https://github.com/asg017/sqlite-vec/pull/377), [skipping blocks with no eligible rows #330](https://github.com/asg017/sqlite-vec/pull/330), [heap-based top-k #378](https://github.com/asg017/sqlite-vec/pull/378) and [runtime CPU dispatch #307](https://github.com/asg017/sqlite-vec/pull/307). Check [f64 accumulation #376](https://github.com/asg017/sqlite-vec/pull/376) for float32 cosine and normalization.
- **Approximate search.** DiskANN and IVF can ignore `rowid IN` in the affected upstream builds. Track [#348](https://github.com/asg017/sqlite-vec/pull/348) and [#350](https://github.com/asg017/sqlite-vec/pull/350), plus distance constraints [#308](https://github.com/asg017/sqlite-vec/issues/308) and [#316](https://github.com/asg017/sqlite-vec/pull/316). Require filter correctness before evaluating recall, speed and migration cost against exact KNN.
- **Markdown.** [text-splitter#1434](https://github.com/benbrandt/text-splitter/issues/1434) tracks folding inline `data:image` base64 while preserving offsets. Verify source offsets and content hashes before retiring any local folding. `window` remains the default.
- **Release builds.** [cargo-dist 0.34.0 configuration](../dist-workspace.toml) disables automatic includes and explicitly packages root `LICENSE`, `README.md` and `CHANGELOG.md` for all five targets. Drop the `actions/checkout = "v7"` override when the selected version includes the [generator update #2508](https://github.com/axodotdev/cargo-dist/pull/2508).
- **Rust minimum.** Once the minimum reaches 1.91, use [`str::floor_char_boundary`](https://doc.rust-lang.org/std/primitive.str.html#method.floor_char_boundary) to replace `diaglog::floor_char_slice`.

See the [MIT + NO CLAUDE License (MITNC-1.0)](../LICENSE) for redistribution terms and exclusions.
