# keen architecture and reference

`keen` reads Markdown and keeps a local SQLite index per collection. The CLI and five read-only MCP tools share the Rust search engine. SQLite FTS5 provides offline weighted BM25. Keen embeds Turso Core 0.8.4 for exact vector search in new and migrated indexes. Storage needs no cloud account or service. Embedding and reranking providers remain optional.

**Upgrading to 0.7.1.** Keep the current model settings and chunking strategy. Restart long-running MCP processes. Turso indexes from 0.7.0 work unchanged. Keen can search legacy and current collections together. [Migrate legacy collections](#migrate-an-existing-index) before refreshing them, including keyword-only indexes.

### Migrate an existing index

Check `vector_backend` in `keen status` or `keen_status`. Each built collection reports `sqlite-vec` (schema 1, read-only) or `turso` (schema 2, writable). The summary can report `mixed`. Search and background refresh never convert a collection. Stop older writers and keep a consistent backup outside the index directory before converting in place.

```bash
keen status
keen migrate --collection notes
keen status
keen doctor
```

Migration is CLI-only. Specify one or more names with `--collection` or `--collections` (repeat or comma-separate), or use `keen migrate --collection all` for all existing configured indexes. A missing explicitly named index fails. Each collection commits separately. If a later one fails, earlier conversions stand. `collections[].converted` counts vectors. Zero can mean a keyword-only conversion or an already current index. Check the backend to confirm.

Under the collection lock, Keen validates the legacy profile, `vec0` declaration and chunk mappings. It imports stored vectors, reads them back and checks the decoded bytes before replacing `vec0` and updating both format markers in one SQLite transaction. A failure rolls back that collection. Migration reads no notes, makes no model calls and preserves FTS, chunk IDs, links and pending embeddings. Run `keen index` separately to pick up source edits. Older binaries cannot open schema 2. To downgrade, restore the pre-migration backup or rebuild separately with the older binary.

If conversion reports a zero or non-finite embedding, keep the backup. Using the old binary and original profile, run `keen index --collection notes --path relative/note.md --force --no-embed` for the reported note. This discards that note’s derived vectors and leaves them pending. Retry migration, then run a targeted index with embeddings enabled when ready to pay for replacement vectors. A `vector_skipped` search note on a current index also identifies the first affected note. Use the current binary to refresh that path with `--force`. For structural damage to an index, restore a known-good backup.

## Install

The [Quick Start](../README.md#quick-start-3-steps) covers the shell and PowerShell installers. Linux builds use static musl on x86-64 and ARM64. macOS supports Intel and Apple Silicon. Windows uses x86-64 MSVC.

Building from source requires a Rust toolchain compatible with the locked dependencies and a C toolchain for bundled SQLite and legacy `sqlite-vec` support.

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

`keen init --path ~/notes` creates an offline config (`kind = "none"`, `embed = false`) and builds the keyword index. To start a new hybrid collection, supply `--base-url`, `--model`, `--dims` and, if needed, `--api-key-file` at initialization. `init` still skips embedding. Run `keen index` to fill the vectors. Repeating `init` for the same collection accepts a provider URL with or without trailing slashes. A different endpoint, model, dimension or key file still prevents config reuse.

`init --force` requires a fresh index. When switching `--index-dir`, also switch `--config` or keep passing the paths shown in `next` (POSIX quoting). The config does not store the index directory.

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

Model settings determine which capabilities are available. `[search].full_blood` defaults to `true` and enables available mechanisms, subject to the exceptions below. Use `full_blood = false` to follow individual settings. Override it for one call with `--full-blood on|off` or MCP `full_blood`.

With a reranker `base_url` and `model` configured, the following settings control automatic reranking. A remote reranker receives the query and selected passages and may charge per request.

| `[reranker].enabled` | `full_blood = true` (default) | `full_blood = false` |
|---|---|---|
| Omitted | On | Off |
| `false` | Off | Off |
| `true` | On | On |

`--rerank on` or MCP `rerank: true` requests reranking for one hybrid search even when automatic reranking is off. `--rerank off` or `rerank: false` skips it. `--mode lexical` rejects a request to rerank. `keen doctor` skips the key check for a disabled reranker and reports an explicitly enabled one with a missing URL or model as misconfigured.

`keen status` shows 18 `switches` with `configured`, `effective`, `overridden` and `available` values. `search --explain` reports the current request’s settings under `routing.switches`, including the rerank override. Check `score_breakdown.rerank_applied` to see whether the model scored a hit. Unqualified keys below belong to `[search]`.

| State | Setting or prerequisite |
|---|---|
| `vectors` | `[provider]` with an embedding model. Only collections with `embed = true` can use it. |
| `rerank` | Requires `base_url` and `model`. Only an omitted `[reranker].enabled` follows `full_blood`. |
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

At most four multi-collection searches run concurrently. CLI and MCP processes share four empty `.search-*.lock` files per index directory. If file locks are unavailable, `search_limit:process_only` reports the process-local limit. Single-collection queries bypass this queue. `took_ms` includes queue time. The 16-second optional rerank budget excludes it.

Each collection uses `BEGIN DEFERRED` for local reads. Before waiting on a model, the engine releases WAL readers. It checks `data_version` on the same connections when resuming. Concurrent commits can trigger local recall again, with no second model call. If the rerank input changed, the previous scores are discarded and normal confidence checks still apply. Separate collection databases have independent snapshots.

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

CLI data goes to stdout as JSON. Top-level argument parsing errors such as `--limit abc` exit 2. A parsed request outside its bounds, such as `--limit 0`, exits 1. Runtime failures, including invalid arguments forwarded to `keen mcp`, also exit 1. Read JSON errors on stderr. `doctor` and partial `index` runs still print reports on stdout. The MCP server uses stdout for JSON-RPC.

| Input | Bound |
|---|---|
| Query and `--lex` | 2,048 UTF-8 bytes per query, up to 8 hints of 512 bytes each. Repeated hints count toward the input limit. |
| Search | `limit` 1–50, `min_score` 0–1, `context_chunks` 0–3 |
| Operators and filters | Up to 16 exclusions, filter nesting depth 64 |
| Get | At most 50 distinct IDs, `from_line` ≥ 1, `max_lines` 1–2,000 (default 400), `max_bytes` ≥ 1 when supplied |

### Reading under a byte budget

`keen get` and MCP `keen_get` validate each lookup once. Choose IDs or a path. Keen trims IDs, discards blanks and keeps the first occurrence of each ID. `keen get --ids <chunk_id>` returns indexed text. `--path` alone returns overlapping indexed chunks. Add `--from-line` or `--max-lines` to a path to read a window from the current Markdown file. Only indexed paths are eligible. `stale: true` indicates a change since indexing.

`--max-bytes` bounds the compact UTF-8 JSON response, including the CLI newline and excluding the MCP envelope. A partial response keeps whole lines or chunks and supplies `truncated: true` with `next_line` or `next_id`. Resume with `--from-line` or the remaining IDs. If a single line cannot fit, raise the budget to `next_chunk_bytes` or use the search hit’s `chunk_id` with `--ids`. Reducing `max_lines` cannot split a line. A budget too small even for the minimal response produces an error. The reader reuses open connections and avoids repeatedly serializing the entire response to size it.

## Retrieval pipeline

For budgeted document reads, Keen counts chunks and orders their IDs and line starts on one snapshot. It fetches bodies through the first chunk that cannot fit. Narrow metadata still has to be sorted on existing indexes.

### Local vector storage

SQLite holds documents, chunks, links, FTS5, the `vectors` mapping and the IDs with stored embeddings in `vec`. Turso owns the native SQL table `embeddings(id INTEGER PRIMARY KEY, embedding BLOB NOT NULL)` and its B-tree. A file adapter stores Turso’s persistent pages in the outer SQLite table `turso_pages(pos, data)`. A collection can remain empty of Turso pages until the first vector write.

Keen computes embeddings outside the write transaction. It validates and normalizes the configured prefix, then encodes dense `f32` or signed `int8` values. Turso Float8 represents the signed bytes with a bias, preserving existing quantized values during migration. Turso checkpoints its writes inside the outer collection transaction so the vector pages and membership changes commit together. Reads use the same collection snapshot for filters, chunk mappings and vector pages.

### Exact lookup and lexical recall

With mode omitted, pure quoted phrases, error codes like `E0425`, paths like `a/b/c` and rooted routes like `/mcp/keen` qualify for the strict exact shortcut. It skips query embedding, cache, KNN and reranking while preserving the configured background refresh. `--mode hybrid`, `--rerank on` and live smoke queries opt out. `--mode lexical` skips all model calls and rejects `--rerank on`.

SQLite FTS5 uses `bm25(fts, 0.0, 3.0, 4.0, 2.0, 1.0, 0.5)` over `chunk_id` (unindexed), path, title, heading, body and tags. The leading zero keeps the weights aligned. Lower raw scores rank higher. The normalized score is `abs(raw) / (1 + abs(raw))`. The status key `bm25f` is the existing API name for this weighted SQLite function. The contentless FTS index holds tokens. Rust builds snippets from `chunks.text`.

An FTS match for `a/b/c` can also find `a b c`. The lexical arm verifies strict tokens and single ASCII tokens ending in `+` or `#` against original fields. Bare `C++` remains eligible for semantic retrieval. Quote `"C++"` to require the symbols in both searches. Quoted phrases preserve punctuation, ignore case and collapse whitespace. Spaces between CJK characters are optional. Each pass of a quoted lookup ranks IDs and scores in a single query, then streams rows for field verification until enough survive. This avoids re-sorting every page.

Quoted phrases and exclusions use **path, title, heading, body and tags**. Lexical, vector and proximity searches share the exclusion checks. Safe bare exclusions can run before KNN selection. A generated breadcrumb label such as `path`, `status` or `source` alone cannot exclude a chunk. The original fields still count. `--lex` and `[synonyms].groups` supply additional, damped lexical evidence.

### CJK and mixed queries

FTS5 `unicode61` can treat a whole run of Han characters as one token. Keen indexes individual CJK characters and groups query characters into phrases, so `现金流` looks for `"现 金 流"`. It tries AND across segments first. If a mixed query such as `Keen语义搜索` misses, it separates ASCII letters and digits from CJK at each boundary and retries. A successful AND match keeps full weight.

If strict matching fails, OR can widen the search. For long unspaced CJK queries the final fallback deduplicates bigrams and keeps up to 32. Above that limit it takes the first 16 and last 16. It probes rare pairs first, using FTS document frequency. The full OR and any wider window use the same bounded set. Quoted phrases remain mandatory.

### Filtering and candidate windows

Filters apply to both recall arms. `path`, `title`, `heading`, `text`, `tag`/`tags`, typed frontmatter (`status`, `confidence`, `source_type`, `date`, `updated`, `valid_from`, `valid_until`) and other frontmatter keys are available. `keen_metadata` lists actual keys and values. Use `has:created` for existence and `status == 'stable'` for equality.

SQLite determines eligible vector IDs **before** top-k selection. A simple `path == 'note.md'` can use `idx_chunks_path` directly. Document-only predicates can check one representative chunk per path and expand matching paths. `heading`, `text` and pushed-down exclusions require per-chunk checks.

On schema 2, SQLite excludes pending embeddings. Turso looks up short or sparse ID lists in one `json_each` join. For more than 512 matches covering over 10% of stored vectors, Keen scans in key order and checks membership before scoring. Both paths keep the nearest k by exact cosine distance, breaking ties by ID. Schema 1 uses `sqlite-vec` MATCH with `rowid IN` for filtered queries. If query embedding or vector lookup fails, check `notes` for `vector_unavailable`. FTS5 results can still be returned. A profile mismatch skips vector retrieval for the affected collection.

The usual window is 80 per arm per collection. With operators, vector search can fetch up to 400 eligible neighbours for original-field checks before retaining 80. If a full lexical window covers fewer than `min(window, 8)` files, keen retries at eight times the window size, capped at 800, and keeps the wider result only if it covers more files.

### Fusion, reranking and verification

Reciprocal rank fusion (RRF) merges lists by `(collection, chunk_id)`. The base relevance score uses `alpha × vec_sim + (1 − alpha) × bm25_norm`. RRF is reported separately. Exact, short, general and descriptive intents use vector weights of 0, 0.35, 0.55 and 0.70. Without vector evidence the run reports `routing.alpha = 0`. Collections without vectors get zero vector weight. The vector-only verification pass uses a candidate weight of 1.

1. **Choose the pool.** Rank by relevance before bonuses. Automatic `margin_bypass` requires a direct main-query lexical match in first place, a score of at least `floor` (0.60) and a lead of at least `margin` (0.15). A single direct hit with `min_score = 0` can also skip an optional call. `--rerank on` bypasses both shortcuts. An optional call can be skipped when its time budget runs out.
2. **Reserve a place per collection.** The ordinary pool starts with `candidates` (default 40) and can grow to accommodate the requested limit or collection count. Reserve the highest-ranked hit from each collection while space remains, then fill by relevance. Keep initial ranks for blending.
3. **Prepare inputs.** Read `docs.title`, `chunks.heading` and `chunks.text` from SQLite without opening source files. Prepend `Title:` and a distinct `Section:` when available, followed by the passage. Long inline `data:image` base64 payloads are folded during chunking and in rendered titles and headings. Identical rendered inputs are scored once and mapped back to the original candidates. Collection descriptions never enter this text.
4. **Blend scores.** For direct lexical matches the QMD-style rerank weight is 0.25 at ranks 1–3, 0.40 at 4–10 and 0.60 afterwards. A candidate lacking direct evidence or scoring below 0.20 on rerank uses 0.75. Below 0.20 it receives no bonuses. After a successful rerank, only scored hits remain eligible. `keen miss` observes that same decision.
5. **Apply bonuses.** Add bounded recency, proximity and backlink contributions after reranking. Empty `links` tables skip per-path in-degree queries. The `[[wikilink]]` and frontmatter `sources` graph contributes at most 0.05. `--explain` shows `rerank_applied`, `rerank_weight`, the individual boosts and final score.

**Zero lexical hits.** With the default confidence signal, `vector_only_no_lexical_support` identifies a vector-only pool. A best cosine below `[provider.off_topic].low` (default 0.35) stops the search with `vector_only_low_cosine`. Otherwise, with lexical grounding enabled, at most 16 candidates go to the reranker. This check can admit cross-language matches and paraphrases. It uses rerank scores alone, with no bonuses.

| Verification result | Response |
|---|---|
| No score, or best score below 0.55 | Suppress hits with `suppressed:low_confidence_vector_only`. |
| Best score at least 0.55 | Emit `vector_only_rerank_verified` and keep only judged hits scoring at least 0.35 before normal pruning. `off_topic` is `medium` or, from 0.70, `high`. |
| Only fallback or hint matches, no direct lexical hit, best rerank score below 0.35 | With both signal and grounding enabled, suppress these weak matches with `suppressed:low_confidence_fallback`. |

`off_topic` appears at the top level when available, even without `--explain`. The `high` setting (default 0.62) labels cosine similarity. It cannot establish that a passage answers the question. In the [bilingual test](SEMANTIC-CHECK.md), a cutoff of 0.62 would have kept one correct BGE answer out of 32 answerable queries. E5 would have returned hits on all 96 unanswerable queries, including a weight limit for a question about bag dimensions.

If you want to inspect unverified matches, set `off_topic_lexical_grounding = false` under `[search]`. This can return irrelevant hits and also relaxes the fallback check. With `off_topic_signal` active the `low` guard still applies. Ordinary reranking can still run. To avoid reranking costs, turn it off separately.

### Recency uses a business date

A bulk rewrite can give an old note a new modification time. With a positive `recency_half_life_days`, keen resolves dates in this order for each collection and path.

1. Frontmatter `date`, then `started_at`, then `created`. Timestamps retain their calendar date.
2. `YYYY-MM-DD` or `YYYY-MM` in a path, or a whole `YYYY/` or `YYYY.md` segment. Years must be in 1900–2100.
3. Frontmatter `updated`, then filesystem `mtime`.

Omit the half-life or set it to zero to disable decay. `--explain` includes `recency_date`, `recency_date_source` and `recency_boost` when available.

### Diversity and result views

Keen drops hits below `min_score`, then checks candidates in score order. Only a passage that passes all active filters can occupy a slot for its file, block an adjacent passage or reserve a `chunks.text_hash`. Adjacency means the same collection and path with `seq` values at most one apart. Identical bodies collapse across files when MMR is enabled, `mmr_lambda < 1` and `limit > 1`.

For example, two files each contain paragraphs A and B. With one result per file, keeping A from the first file rules out B there. B is still eligible in the second file. Rejecting its copy of A leaves the second file’s slot free.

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

`collections` accepts an array or a comma-separated string. `collection` is an alias on search and get. A result carries one text `content` item and matching `structuredContent`. Invalid tool inputs and failed lookups return `isError: true` and `{"ok": false, "error": "..."}`. Oversized queries and hints report `invalid params`. A lookup that finds no requested IDs reports `not_found`. For `keen_status` and `keen_doctor` omit `arguments` or pass `{}`. Explicit `arguments: null` fails at the JSON-RPC layer with `-32602`. A live smoke query and a miss trace are CLI operations.

## Design invariants

- **Read-only vault.** Search opens collection indexes read-only. Keen checks `application_id` and `schema_version` together (`0x4B45454E` for schema 1, `0x4B454532` for schema 2). Each database lives under `collections/` in the index directory. Query caching, logs and detached indexing operate outside the source notes.
- **Compatible vector spaces.** `profile_hash` binds provider, model, dimensions and quantization. A mismatch refuses indexing and skips that collection’s vector arm during search. Restore the previous settings or build into a fresh `KEEN_INDEX_DIR` and use it for subsequent calls. To switch an offline collection to hybrid, also set `embed = true`.
- **Content-addressed vectors.** `chunk_id` depends on path, sequence and `text_hash`. Compatible identical text is embedded once and copied to separate vector rows. An edit that only shifts line numbers preserves vectors and avoids rewriting FTS entries. The query-cache key includes the endpoint and effective query instruction. The LRU cache uses `query_cache.db` with a minimum capacity of 16.

### Structure-aware chunking (opt-in)

The default `window` strategy targets 340 characters with 51 characters of overlap. `chunking = "markdown"` uses `text-splitter` for structural breaks at headings, lists, tables and fences. Changing strategy can change many text hashes and incur embedding costs. Test on a copy or use `--no-embed` first to inspect the backlog.

Use a full collection pass to finish a strategy change. A partial or interrupted conversion leaves the format unconfirmed until a full pass, even if you switch back. If a pre-v0.6.3 index already has mixed boundaries under a matching strategy marker, force the affected paths or rebuild separately. The upgrade cannot infer how those files were originally split.

The writer shares `doc_hash_of` and a CommonMark pass for headings and links. Inline and fenced code do not contribute wikilinks. Both chunkers fold long inline base64 image payloads and preserve source line numbering. `line_end` uses the last byte before trailing CR/LF, preventing an extra line without changing chunk text. Existing unchanged documents retain their stored ranges until processed again.

### Indexing and background refresh

`keen index` compares file size and modification timestamps, then uses content hashes to avoid redundant work. `.gitignore`, `.ignore` and `.keenignore` apply inside the collection root when `respect_ignore` is enabled. `exclude_globs` always apply. A manual full index lists affected Markdown files in `ignored_by_ignore_files`. Background refreshes apply the same rules and log warnings but skip the extra walk to list ignored paths and the unused CLI report. An incomplete directory walk stops the update before unseen files can count as deletions.

Manual batches check all selected names, directories and storage dimensions before starting the first collection. The stored prefix must fit both the known native width and Keen’s limit of 8,192 dimensions. A wider model can still use a supported MRL prefix. While `embed = false`, local copies of moved passages retain the original vector encoding. Background refresh handles each collection independently. Writes are incremental across collections, so a runtime error can leave completed work in place.

`failed_documents` records unreadable, invalid UTF-8 or oversized files (64 MiB limit) for retry. A partial manual pass reports `ok: false`, `partial: true` and exits nonzero. The previous indexed copy can remain searchable. Neither embedding dispatch nor the send limit includes that failed path until it is successfully refreshed. Repeated `--path` flags require one named collection and follow its scan rules. `--force` clears only the selected files’ chunks, links and vectors before rebuilding them.

With `latest_release_only = true`, indexed files from an older release stay searchable if they still exist on disk and the newest release contains unreadable files. Fix or remove the unreadable files, then refresh the collection.

Keen ignores the old `auto_sync_pending_embed` path list. A targeted pass considers only the requested paths for embedding. `--no-embed` keeps the configured profile and skips embedding for this run. A later embedding pass can still fill the gaps.

`[index].embed_limit` defaults to `0` (unlimited). A positive limit in the config or `--embed-limit N` applies **per collection**. Before sending the first batch, keen checks how many chunks in scope lack vectors. If more than N are waiting, it skips embedding for that collection. Two collections with N each can send 2N chunks in one run. `--embed-all` overrides the cap. Check `embed_skipped` and `pending_chunks`. Keen reuses identical vectors within a run and stops scheduling batches after three consecutive embedding failures.

Once the answer is ready, search closes collection readers before checking each built collection’s `.sqlite.sync` stamp and non-blocking lock. The default cooldown is 60 seconds. One detached `keen index --background` process handles eligible collections with null stdio, a separate session and best-effort `nice +10` on Unix, or no console window on Windows. An explicit lexical search passes `--no-embed` to the child. `auto_sync = false` or `KEEN_NO_BG_SPAWN=1` prevents spawning.

The stamp records a clean timestamp, `spawning`, `running` or `backoff`. A live lock prevents a duplicate refresh. `notes` reports `index_refresh:<collection>:requested`, `:running` or `:skipped:<reason>`. Results reflect the index available to the foreground request. `keen prune` previews recognized orphan indexes and a disabled query cache. `--apply` removes eligible groups while skipping locked collections. Files of uncertain ownership, including sidecars without their primary database, stay in place. Keep backups outside the index directory because a copy of a Keen index can still carry the Keen identifier.

### Repair a missing backlink

Suppose `a.md` consists entirely of YAML frontmatter with `sources: b`, pointing to `b.md`. There is no paragraph to search in `a.md`, but the reference contributes to the backlink count for `b.md`. A fresh full or targeted index now resolves the targets collected while reading each note. It skips a second extraction pass that could lose links from notes without chunks.

For `sources: [{resource: b, kind: msg}, {path: "a,b.md"}]`, keen links to `b.md` and the single file `a,b.md`. With `resource` or `path` present, it ignores sibling attributes such as `kind`. Use separate entries for multiple paths. Plain `sources: "a,b"` still means two targets.

`links_rev` stays at `2`. A v0.6.1 index missing such a link will keep skipping the unchanged source. **Only for an affected frontmatter-only source**, substitute its collection and relative path here.

```bash
keen index --collection notes --path a.md --force --no-embed
```

Select the file containing `sources`. The command sends no embedding request and leaves other files’ vectors intact. For a note with a body, use `keen index --collection notes --path a.md --force` when ready to pay for replacement vectors. `--force` removes that file’s previous vectors and `--no-embed` would leave the replacements pending.

### Diagnostics

`keen status` reports 34 mechanisms, 18 switch states and four capabilities (`bm25f`, `vectors`, `reranker`, `query_cache`). Each collection includes its `failed_documents` count and a `profile_mismatch` flag. For collections with embedding enabled, `vectors_pending` estimates the gap as `max(0, chunks - vectors)`. It can include stale copies of failed notes or undercount if there are stray vector rows. The indexer's `pending_chunks` excludes failed paths. With `embed = false` or no active provider the gap is reported as zero, even if the database retains old vectors. `--no-embed` defers a pass and leaves the gap visible.

`keen doctor` and `keen_doctor` report degraded recall if a searchable collection has failed documents, a vector backlog or an incompatible profile. CLI `degraded` exits 0. Failed checks such as an impossible embedding width yield `failing` and exit 1. `keen doctor --smoke-query <text>` runs a live query without the query cache, margin bypass or background refresh. A hit with a provider error or a profile mismatch counts as degraded. No hits fail the check. Search skips query embedding if no selected collection has compatible vectors. A separately configured reranker can still incur costs.

`diaglog` stores JSON lines in `keen.log` and one backup, `keen.log.1`, each capped at 1 MiB (2 MiB combined). Every append takes a non-blocking `try_lock` before checking size, including after rotation. Contention can drop an event. `doctor` scans up to 1 MiB **total** across both files, starting with the active log, to count refreshes and slow searches over 24 hours. `tail_bytes_scanned` reports coverage. If `counts_24h_truncated` is true, treat the counts as lower bounds.

### Diagnosing a missing note

```bash
keen miss --collection notes --path cashflow.md --query 'cashflow -draft' --filter "status == 'stable'"
```

Give the expected collection-relative path, the original query and any filter. `keen miss` checks indexed chunks and the filter before spending a model request. If the file is eligible, it traces one search with the configured defaults, including `limit` and `min_score`. It does not inherit flags from an earlier search or launch a background refresh. An exclusion can require extra local retrieval without the exclusion, reusing the query vector when available. The diagnosis adds no repeat model call.

Read `found`, `dropped_at`, `stages[].detail` and `notes`. A miss is a successful diagnosis. The file survives a stage if any of its chunks survives. In `notes`, `rerank_skipped:soft_budget_exhausted` indicates there was too little time to start optional reranking. A `rerank_unavailable` error indicates a problem preparing or running the request.

| `dropped_at` | What happened |
|---|---|
| `index_presence` or `metadata_filter` | No indexed chunks for that path in the selected collections, or none matched the filter. |
| `query_exclusion` | Removing an exclusion revealed a matching chunk. The detail identifies the exclusion. |
| `rrf_fusion` | Neither keyword nor vector retrieval returned a chunk of this file. |
| `off_topic_suppression` | The entire batch was hidden. Check the detail for low cosine, unavailable or failed verification, or weak scores. |
| `rerank_window` | The file had candidates, but none reached the reranker. |
| `vector_verification` | The vector-only batch passed. This file’s best rerank score fell below 0.35. |
| `relevance_floor` | The best eligible score fell below `min_score`. |
| `prune_or_limit` | The detail distinguishes duplicate and quota filtering from missing the final selection. |
| `autocut` | The file made the selection but fell below a sharp score drop. |

## Measured numbers

The [historical benchmark](https://github.com/bsbofmusic/keen/blob/38c266eb6fe9cd334a181ffe12a17361dd4ba9b1/README.md#measured-production-benchmarks) predates Turso support. For a backend comparison, use the same Keen binary against a legacy collection and a migrated copy. Keep the query vectors, filters and candidate limits fixed. Report local vector lookup and end-to-end search separately.

## Upstream dependencies

Direct external dependencies from [Cargo.lock](../Cargo.lock), including target-specific crates. [Dependabot](../.github/dependabot.yml) checks Cargo and GitHub Actions weekly.

| Crate | Locked version | Role |
|---|---|---|
| `rusqlite` | 0.44.0 | Bundled SQLite, FTS5 and index access |
| `turso_core` | 0.8.4 (exact pin) | Embedded SQL vector table, vector encoding and cosine distance |
| `scoped-tls` | 1.0.1 | Scope page access to the active collection connection |
| `sqlite-vec` | 0.1.9 (exact pin) | Legacy vector reads and migration |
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

The [bilingual questions](SEMANTIC-CHECK.md) isolate one failure mode. Include ordinary keyword matches and actual end-to-end searches when comparing releases.

| Change under evaluation | Hold constant | Compare before deciding |
| --- | --- | --- |
| Ranking, expansion or reranking | Same notes, filters and labelled queries. Group identifiers, paraphrases, mixed scripts and unanswerable queries separately. | Measure first-hit rank (MRR), order of relevant results (nDCG), false positives, model calls and latency. For one-hop links, check the query plan on a fresh database without `idx_links_src`. |
| Exact vector scan | Same vectors, distance metric, filter and K. Test unfiltered, sparse, dense and empty selections. Include ties and a case where all global top K rows fail the filter. | Compare eligible IDs, distance values and ordering with exact filtered KNN. Investigate numerical changes separately. Time both the vector step and the whole query. |
| Approximate or quantized search | Use exact KNN on the eligible rows as the reference. Include inserts, edits and deletes. | Reject out-of-filter rows first. Measure how many exact neighbours survive, latency, disk use, index build time and recovery after an interrupted update. |
| Tokenizer, chunker or embedding inputs | Keep the original index available. Use a separate `KEEN_INDEX_DIR` for any incompatible experiment. | Distinguish an FTS rebuild from re-embedding. Compare source lines, `text_hash`, `chunk_id`, vector reuse and the cost of changed inputs. A new embedding recipe needs its own compatibility check before reuse. |
| Build and packaging | Start with the [cargo-dist configuration](../dist-workspace.toml) and remove one workaround at a time. | Build the five release targets. Check static linkage on both musl targets, offline search, and root `LICENSE`, `README.md` and `CHANGELOG.md` in every archive. |

See the [MIT + NO CLAUDE License (MITNC-1.0)](../LICENSE) for redistribution terms and exclusions.
