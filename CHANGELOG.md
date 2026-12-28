# Changelog

All notable changes to `keen` are documented here, ordered from newest to oldest.

Future work · [Keen roadmap](README.md#keen-roadmap) · [Evaluation criteria](docs/ARCHITECTURE.md#upgrade-and-retirement-criteria)

## [v0.8.2](https://github.com/bsbofmusic/keen/releases/tag/v0.8.2) (2026-12-28)

[Changes since v0.8.1](https://github.com/bsbofmusic/keen/compare/v0.8.1...v0.8.2)

## [v0.8.1](https://github.com/bsbofmusic/keen/releases/tag/v0.8.1) (2026-12-28)

**Breaking change.** Keen now runs on Linux x86-64 and ARM64 and opens only complete Turso collections in the current KEE2 format. If you have a current 0.7.x Turso index, replace the executable and restart `keen mcp`. You can keep your vectors and configuration. If the format check fails, preserve the old directory and [rebuild from Markdown](https://github.com/bsbofmusic/keen/blob/v0.8.1/docs/ARCHITECTURE.md#rebuild-from-markdown) in a new one. Generating new embeddings can incur charges.

- Both Linux archives contain static musl executables. Each runs an offline indexing and search check on its native architecture before publication. The shell installer covers both architectures. The [v0.8.0 source tag](https://github.com/bsbofmusic/keen/tree/v0.8.0) has no binary release.
- Remove `--json` from scripts. CLI commands already return JSON.
- Removed the sqlite-vec extension, legacy reader, migration command, old tokenizer and link upgrades, and the custom Linux build step.
- Switched to the published [Turso core](https://crates.io/crates/turso_core/0.9.0-pre.10) and SQLite dialect at `0.9.0-pre.10`. Reused chunks copy the original Turso BLOB. A bad projection no longer discards valid embeddings from the same request.
- Removed the 8,192-dimension ceiling. The model width and the 32 MiB embedding response budget still apply. Reduce batch size for wide models.
- `keen prune` skips nonempty write-ahead logs. Keen checks page coverage before writes and pruning. Search reports an error when every selected index is unreadable. Mixed searches and ID lookups keep results from healthy collections.
- Building from source requires Rust 1.91 or later. Rust callers using vector BLOBs now pass native Turso bytes. Backlink lookups return `Result`.

## [v0.7.1](https://github.com/bsbofmusic/keen/releases/tag/v0.7.1) (2026-12-28)

**Upgrading from 0.7.0.** Replace the executable and restart any running `keen mcp` processes. Keep your configuration, indexes and vectors. No migration or re-embedding is needed for Turso collections. For older `sqlite-vec` collections, follow the [migration guide](https://github.com/bsbofmusic/keen/blob/v0.7.1/docs/ARCHITECTURE.md#migrate-an-existing-index) before indexing.

- Fixed a large-batch rollback bug. Keen now controls when Turso writes pages back to the collection. A failed checkpoint or a silently skipped page or membership write fails the batch.
- Filtered searches skip pending embeddings. Turso looks up sparse matches in one query, so a list just over 512 IDs no longer forces a full scan of a large collection.
- Keen validates the query once and skips malformed vector values while keeping healthy matches. Exact cosine scoring and ID tie-breaking are unchanged.

## [v0.7.0](https://github.com/bsbofmusic/keen/releases/tag/v0.7.0) (2026-12-28)

Version 0.7.0 introduced local conversion of older indexes. See the [archived instructions](https://github.com/bsbofmusic/keen/blob/v0.7.0/docs/ARCHITECTURE.md#migrate-an-existing-index) for that release.

- New collections store vectors in an embedded [Turso 0.8.4](https://github.com/tursodatabase/turso/releases/tag/v0.8.4) database. Keen commits its pages together with the collection’s FTS5 index and chunk IDs. No additional server or cloud account is required.
- Local conversion checked each vector against its original bytes in a transaction per collection, without calling a model.
- Search filters eligible IDs before exact cosine ranking. Ties use ascending vector IDs. Floating-point rounding and ties can affect order. The legacy reader stays available for v0.6 indexes.
- `keen status` and `keen_status` report the vector backend for each collection. The [DSH setup guide](https://github.com/bsbofmusic/dsh-keen#readme) covers folder, configuration and gateway connections.

## [v0.6.5](https://github.com/bsbofmusic/keen/releases/tag/v0.6.5) (2026-12-27)

**Upgrading from v0.6.4.** Reuse your existing index and vectors with the same profile and chunking settings. Restart long-running `keen mcp` processes to load the new executable. No new dependencies or index migration are required.

- Multi-collection searches share four slots per writable index directory. Queue time no longer reduces the optional rerank budget. Single-collection searches bypass the queue.
- Exact path filters on up to 80 chunks can use direct int8 vector reads. Ties and complex filters keep the original nearest-neighbor search.
- Search and `get` keep related reads consistent during concurrent writes. Budgeted reads stop fetching bodies once the page is full. Backlink queries run after rerank selection.
- A move and a redirect in the same refresh can reuse the original vector. SQLite statistics maintenance remains [opt-in](https://github.com/bsbofmusic/keen/blob/v0.6.5/docs/ARCHITECTURE.md#retrieval-pipeline).
- Release checks verify five platform packages, including Apple Silicon, and both installers before publication.

## [v0.6.4](https://github.com/bsbofmusic/keen/releases/tag/v0.6.4) (2026-12-24)

**Upgrading from v0.6.2 or v0.6.3.** Keep the same embedding profile and chunking strategy to reuse existing indexes and vectors. This release supersedes v0.6.3.

- Linux filenames keep literal `\` characters. For affected collections, run `keen index --collection <name>` once after upgrading. A targeted `--path` refresh leaves stale `/` entries behind. `index_paths` reuses the `ignore` matcher within each batch.
- With `latest_release_only = true`, indexed older files still on disk stay searchable until unreadable files in the newest release are fixed or removed.
- `init --force` refuses an existing index before staging a config. Choose a new `--name` or switch `--index-dir` with a separate `--config`. If sharing the config, keep using the paths now included in `next`.
- CLI and MCP reject explicitly empty collection selections before searching or calling models. Quoted phrases cannot span separate tags.

## [v0.6.3](https://github.com/bsbofmusic/keen/releases/tag/v0.6.3) (2026-12-24)

**Upgrade from v0.6.2.** Keep the same embedding profile and chunking strategy. Search immediately using your existing indexes and vectors. Restart any long-running MCP process to load the new binary. The Docker build defaults to `v0.6.3`. External dependencies and configuration keys are unchanged.

### Indexing and recovery

- `prune` checks database ownership before listing or deleting an orphan group. Unrecognized SQLite files, detached sidecars and unrelated cache files stay in place. Continue to keep backups outside the index directory.
- A failed read preserves the last searchable copy and excludes its text from new embedding requests and the send limit. Healthy notes can still be embedded. Repair the failed path and index again.
- A partial or interrupted chunking change requires a complete pass before the new format can be trusted. Run a full collection index after switching strategies, including when switching back.
- Manual batches check names, roots and dimensions before writing. An explicitly blank selection cannot expand to all defaults. Background refresh continues past a bad collection. Stored widths must fit the known native dimension and sqlite-vec's 8,192-dimension ceiling.
- `embed = false` collections can refresh without embedding credentials or a false vector backlog. Moved passages retain reusable vectors in the original encoding. `--no-embed` still defers work for one run on a hybrid collection.
- Targeted indexing uses `ignore`'s incremental matcher. SQLite extension registration and column checks use the existing `rusqlite` APIs.

### Search and diagnostics

- CLI and MCP diagnostics surface incompatible embedding profiles and failed documents. A lexical hit cannot hide a mismatched profile in `doctor --smoke-query`. A query needs only one compatible vector collection to use semantic retrieval. Without one, it skips query embedding.
- An explicit `sources.path` or `sources.resource` keeps a comma inside the filename. Plain comma-separated source lists still work. Unchanged historical links are retained. [Refresh the declaring note](https://github.com/bsbofmusic/keen/blob/v0.6.3/docs/ARCHITECTURE.md#repair-a-missing-backlink) if it was affected.
- Rust callers constructing `CollectionStats` literals should supply `failed_documents` and `profile_mismatch` or use `..Default::default()`.

The [audit summary](https://github.com/bsbofmusic/keen/blob/v0.6.3/README.md#what-the-audit-found) includes the original synthetic retrieval results and seven remaining limits.

## [v0.6.2](https://github.com/bsbofmusic/keen/releases/tag/v0.6.2) (2026-12-24)

**Upgrading from v0.6.1.** Keep your embedding profile and your current `window` or `markdown` strategy. The index format, `profile_hash`, `text_hash` and `chunk_id` are unchanged. You can search the existing index and reuse its vectors immediately.

### Search and diagnostics

| Situation | v0.6.1 | v0.6.2 |
| --- | --- | --- |
| You set `enabled = false` under `[reranker]` | With `full_blood = true`, a configured URL and model could still trigger a paid request. | Automatic reranking stays off. `keen status` and `keen doctor` respect that choice. Omit `enabled` to allow automatic reranking with `full_blood = true`. Use `--rerank on` or MCP `rerank: true` for one hybrid search. |
| You ask why a note was missing | `keen miss` could repeat model calls and blame the result limit for a failed verification. | Trace one search with the configured defaults. `rerank_window` means the model never scored the file. `vector_verification` means it scored too low in a batch that passed. Exclusions can require another local lookup with the same query vector. |
| Two files share the same two paragraphs | Rejecting the second paragraph in one file could also hide the copy in the other. | Only passages that pass filtering reserve a text hash, an adjacent position or a file slot. With one slot per file, both different paragraphs can appear. `--files` still keeps distinct files. |

In an uncached `keen miss` test, two vector-only candidates scored 0.90 and 0.25 on rerank. v0.6.1 made three embedding and three reranking requests and reported that one result filled ten slots. v0.6.2 made one of each. The first score cleared the batch minimum of 0.55. The second fell below the individual minimum of 0.35. These counts describe this test only.

`keen search --explain` shows the current request’s rerank settings in `routing.switches`. In a `keen miss` report, `rerank_skipped:soft_budget_exhausted` means there was too little time left to start an optional rerank request.

**Why keep verification on?** In the [bilingual test](https://github.com/bsbofmusic/keen/blob/v0.6.2/docs/SEMANTIC-CHECK.md), a hypothetical cosine cutoff of 0.62 kept just one correct BGE answer. E5 returned hits for all 96 questions without answers. By default, a keyword miss needs reranker verification even at high similarity. To allow unverified matches, set `off_topic_lexical_grounding = false` under `[search]`. This can admit irrelevant hits. With `off_topic_signal` active, a best cosine below `[provider.off_topic].low` (default 0.35) still stops a vector-only search.

### Indexing, CLI and MCP

| Operation | v0.6.1 | v0.6.2 |
| --- | --- | --- |
| Build a fresh index | A second pass reread notes for backlinks and could lose `sources` from notes containing only YAML frontmatter. | Full and single-file builds use links collected on the first pass. A note can contribute a backlink even when it has no searchable body. |
| Refresh in the background | A second walk could collect ignored paths for a report that nobody saw. | Apply the same ignore rules, keep warnings and log the outcome. Skip the extra walk and the unused JSON report. A manual full `keen index` still lists ignored Markdown files. |
| Fill missing vectors | Stray vector rows in an older index could make the backlog look smaller than it was. | With a positive embedding limit, keen rechecks each collection’s missing vectors before sending its first batch. The limit applies per collection and defaults to `0` (unlimited). |
| Repeat hybrid `keen init` | A trailing slash on the same provider URL could look like a change. | Reuse the config when only trailing slashes differ. A different endpoint, model, dimension or key file still fails the check. |
| Read indexed text | CLI and MCP repeated validation for the same lookup. | `keen get` and `keen_get` validate the request once. The limit of 50 distinct IDs, line and byte budgets and resume cursors are unchanged. |

Indexing no longer maintains a redundant list of paths awaiting vectors. File access checks, failure handling and protection against incomplete scans still apply.

`keen index --path` preserves spaces in filenames, so `--force` targets the intended note. If indexing stops after a document update or deletion, the next pass resolves pending backlinks even when no files have changed.

The CLI and MCP share the search engine’s UTF-8 limits of 2,048 bytes per query and 512 bytes per hint. Both accept up to eight hints, counting repeats. Oversized input still gives a CLI error with exit 1 or an MCP tool error with `isError: true`.

**Repair only a missing link from a frontmatter-only note.** If `a.md` contains only YAML with `sources: b` and the v0.6.1 index lost its link to `b.md`, rebuild the source `a.md` once. `links_rev` stays at `2`, so an unchanged note will otherwise be skipped. Replace `notes` and `a.md` with the collection and relative source path.

```bash
keen index --collection notes --path a.md --force --no-embed
```

This sends no embedding request. Avoid applying it to ordinary notes with body text. `--force` clears the selected file’s vectors and `--no-embed` leaves them pending.

The Docker build defaults to `v0.6.2`. No external dependency versions changed.

**Rust library users.** `Reranker.enabled` remains a `bool`. If you construct `Reranker { ... }` with every field, add `inherit_full_blood: false` or use `..Default::default()`. Keen tracks omitted `enabled` values internally. TOML configurations need no new key and reject `inherit_full_blood`.

## [v0.6.1](https://github.com/bsbofmusic/keen/releases/tag/v0.6.1) (2026-12-23)

**Upgrading from v0.6.0.** Keep your embedding profile and current chunking strategy (`window` or `markdown`). The next `keen index` skips unchanged notes and reuses their vectors. No re-embedding is required. `FORMAT_REV`, `profile_hash`, `text_hash` and `chunk_id` are unchanged.

### Search, ranking, and filtering

A reranker can only score passages that reach it. v0.6.1 gives paraphrases and smaller collections a chance to reach that step, then keeps duplicates from crowding out other results. `keen status` still lists 34 mechanisms and 18 switches.

| Search feature | v0.6.0 | v0.6.1 |
| --- | --- | --- |
| Paraphrases and translations | A keyword miss could hide a good semantic match. | By default, weak vector matches still stop early. A configured reranker can check up to 16 stronger matches in one extra call. `keen miss` explains why a search came up empty. |
| Several collections | One large collection could fill every rerank slot. | Give each collection’s top hit a slot as space allows, then fill by relevance. |
| Rerank weights | The model always had 60% of the score. | QMD-style weighting protects strong keyword matches near the top. Scores below 0.20 carry more weight and lose all bonuses. Recency applies after reranking. `--explain` shows `rerank_weight` for scored hits. |
| Final results | Unscored hits could outrank scored hits. | After a successful rerank, return only scored hits, even if that leaves fewer than requested. |
| `margin_bypass` | A wide lead could skip an explicit rerank request. | The leader must match the query terms directly to skip reranking on a wide lead. `--rerank on` overrides this shortcut. |
| What the model sees | Passage text alone. | Send title, section and passage from SQLite. Fold long inline base64 images and send identical inputs once. `[reranker].instruct` defaults to a retrieval instruction for `qwen3` models only. Set `instruct = ""` to omit it. |
| Duplicate passages | MMR penalized a second hit from the same file. | With diversity active, `text_hash` removes copies across files. MMR compares character trigrams by Jaccard similarity after adjacency and per-file limits. `--files` keeps distinct files. |
| Document filters | The same metadata could be checked for every chunk. | Check it once per document using `docs` and `idx_chunks_path`. Heading, body and pushed-down exclusion filters still run per chunk. |
| Symbols and exclusions | Search could lose symbols or exclude a note because of a generated label. | Check `C++` and `a/b/c` against the original fields. The exact shortcut recognizes `/mcp/keen`. All three search paths check exclusions such as `-path`, `-status` and `-source` against the same five original fields. |
| Long and mixed CJK queries | Terms near the end could be lost. Mixed scripts could miss without spaces. | Sample up to 32 distinct character pairs from both ends. Retry `Keen语义搜索` as `Keen 语义搜索`. |

**Filtered KNN benchmark.** One metadata filter selected 9,122 of 157,933 chunks. Across four alternating runs with the same query vector, median time for this step fell from 1,618 to 201 ms (about 8×). All 80 row IDs and distances matched in order each time.

- `full_blood = true` respects explicit `false` values for `query_cache_enabled` and `off_topic_lexical_grounding`, just as it does for `auto_sync`.
- Quoted lookups stream one ranked FTS query per pass, avoiding repeated sorts for pagination. Collections with empty `links` skip per-hit in-degree lookups.

### Chunking, reading, and diagnostics

- New and refreshed chunks report the last content line in `line_end` without changing `chunk.text` or `text_hash`. Unchanged documents keep their stored line ranges. `dedup_adjacent` uses chunk `seq` so a long single line can yield several nonadjacent hits.
- If one source line exceeds `get --max-bytes`, the hint gives the required budget and suggests `keen get --ids <chunk_id>`. Reducing `--max-lines` cannot split a line.
- `keen doctor` scans up to 1 MiB across the active and rotated diagnostic logs for 24-hour counts, including slow searches. `counts_24h_truncated` still flags partial coverage. Every append uses non-blocking `try_lock` to keep both logs within 2 MiB combined under concurrent writes.

### Dependencies, CI, and codebase slimming

- Upgrade to `rmcp 3.17.0`, `tokio 1.55.0`, `serde-saphyr 3.1.0`, `dirs 7.0.0`, `windows-sys 0.101.0`, `chrono 0.4.46` and `libc 0.2.192`. Keep `sqlite-vec` pinned to `=0.1.9`. MCP stdio tests now check that `arguments: null` returns JSON-RPC `-32602`. For tools with no parameters, omit `arguments` or pass `{}`.
- The license changed to [MIT + NO CLAUDE (MITNC-1.0)](LICENSE). For workspace `license-file = "LICENSE"`, `cargo-dist 0.34.0` uses `auto-includes = false` and explicit root includes for all five targets. Release workflows use `actions/checkout@v7`. The Docker build defaults to `v0.6.1`.
- `dependabot-auto-merge.yml` uses `pull_request` to avoid public-repository restrictions on `pull_request_target`, declares write permissions for contents and pull requests, and reads `dependabot/fetch-metadata@v3` before requesting auto-merge for minor and patch updates.
- Remove the direct `walkdir` dev-dependency and about 410 lines of migration comparison tests. New databases omit the unused `idx_links_src` index. Reuse `doc_hash_of`, CommonMark parsing and resolved switches, and avoid repeated database opens and response sizing in `get`.

## [v0.6.0](https://github.com/bsbofmusic/keen/releases/tag/v0.6.0) (2026-12-14)

**Upgrading from v0.5.1.** Keep your current embedding profile and default `window` strategy to reuse existing indexes and vectors. The upgrade leaves `profile_hash` unchanged. The next `keen index` runs a one-time local refresh for backlinks and affected full-text token rows. Neither step re-chunks files or re-embeds vectors.

### Search and reading

- `search --files` and MCP `view="files"` return one entry per collection and path, with a chunk ID, line range and score. The limit applies to distinct files. The default view still returns `hits` with snippets.
- `get --max-bytes` and MCP `max_bytes` keep whole chunks or lines within a UTF-8 budget. A truncated result includes `next_id` or `next_line`. The budget includes the CLI newline and excludes the MCP transport envelope.
- Optional collection `description` and `dir_descriptions` appear in `contexts`. The longest matching directory prefix wins. These notes do not affect indexing or ranking.
- With no explicit mode, strict exact lookups such as `E0425` or a quoted phrase can skip query embedding, vector search, the query cache and reranking. Use `--mode hybrid` to bypass the shortcut. Background refresh keeps its configured settings.
- Identical chunk IDs in different collections retain independent scores. Neighbours follow chunk order even when line ranges overlap. Snippets stay aligned when lowercasing expands a character.
- Tokenization handles more CJK characters and splits identifiers such as `HTTPServer`. Safe bare exclusions run before vector top-k selection. Diversity ranking stops once it has enough results.

### Indexing

- Indexing checks SQLite application ownership before enabling WAL or creating tables. A missing `chunk_strategy` in a legacy database means `window`.
- Markdown parsing collects headings and wikilinks together and ignores links in inline and fenced code. The backlink refresh prefers source files and falls back to stored chunks in sequence order.
- Window chunking bounds offset storage. A change to line numbers alone no longer rewrites full-text entries. Line-range reads scan the source once.
- Frontmatter parsing agrees on YAML closing fences. Version selection respects SemVer prereleases, and scan diagnostics explain nested ignore rules.

### Providers and diagnostics

- Searching only collections with `embed = false` skips query embedding and its cache. The cache has a minimum capacity of 16 and an index on `last_used`.
- Identical passage text is reranked once per request. Optional reranking checks the remaining time before loading text. Provider retries are limited to transport errors, HTTP 408, 429 and 5xx responses.
- Invalid numeric settings now identify the field at fault. Diagnostics flag partial 24-hour counts with `counts_24h_truncated` and report `tail_bytes_scanned`. `keen miss` analyzes the full candidate pool in one pass.

### Build and distribution

- Both crates inherit the Rust 1.90 minimum. The HTTP client keeps `rustls` and `webpki-roots` and drops the unused platform verifier.
- The Docker build defaults to v0.6.0. The release workflow uses `cargo-dist` 0.34.0 and checks the path, line range and snippet of a Chinese query on every target.

## [v0.5.1](https://github.com/bsbofmusic/keen/releases/tag/v0.5.1) (2026-12-14)

- **Keep hit identity through fusion.** Wide searches now keep each candidate’s collection, path and line range through pruning. This prevents missing sources and accidental merges at the tail of the candidate list. Only returned hits need snippets and requested context. Across 42 probes on six index snapshots, no hit lacked a source. No reindex is needed. The scoring formula is unchanged, though affected results can differ.
- **Upgrade to `rusqlite 0.44`** (`libsqlite3-sys 0.41`, SQLite `3.55.0`). In a dependency-only control static musl build the binary goes from 17,098,896 to 17,156,368 B (+57,472 B, +0.34%). Index format and configuration are unchanged.

## [v0.5.0](https://github.com/bsbofmusic/keen/releases/tag/v0.5.0) (2026-12-10)

- Apply metadata filters inside sqlite-vec before selecting vector neighbors. Existing v0.4.5 indexes work without a rebuild.
- Add native Windows paths and detached background refresh. Run the complete test suite on Linux, macOS, and Windows.
- Publish five native builds with cargo-dist installers and SHA‑256 files. `keen init` now builds the keyword index and can be rerun for the same collection.

## [v0.4.5](https://github.com/bsbofmusic/keen/releases/tag/v0.4.5) (2026-12-10)

- **Keep text around large inline images searchable.** Window chunking no longer drops text before a long line. Both chunking modes replace long inline base64 image payloads with `[omitted]` in the index and preserve source line numbers. Existing indexes are still compatible. To apply the fix to a note that was already indexed, run `keen index --collection <name> --path <relative-path> --force` for that note.
- **Match quoted text as written.** Both retrieval arms check quoted phrases and quoted exclusions against the stored text. For example, `"C++"` no longer matches a note containing only `C`. A punctuation-only phrase needs an indexed word elsewhere in the query.
- **Handle incomplete or invalid provider replies.** Keen rejects duplicate embedding positions, unusable vectors after dimension truncation, and incomplete or non-finite rerank scores. Search uses the available retrieval results. Malformed cached embeddings are replaced on the next successful request. `keen doctor --smoke-query` uses the effective retrieval settings, probes providers without the cache, and reports `degraded` when a provider fails but hits remain.
- **Keep refreshes accurate.** Same-size edits within one second are detected, incomplete directory walks preserve the existing index, and root-level `releases/` follows the configured latest-version policy. The first refresh of an older index checks note hashes to fill the new timestamp field. Unchanged notes keep their chunks and embeddings.
- **Tighten tool and filter behavior.** All five MCP tools reject unknown arguments. A custom multivalued frontmatter field matches `!=` only if it has a value and none equal the operand. `keen miss` names the exclusion that dropped the candidate, `keen get` bounds source reads, and filter errors identify the invalid operator. Setting only the rerank margin retains the default bypass, and `keen init` reserves `all` in any case.

## [v0.4.4](https://github.com/bsbofmusic/keen/releases/tag/v0.4.4) (2026-12-09)

Public-repo hygiene, modular search pipeline decomposition, and stderr-free `keen-core`.

- **Clean public-repo examples.** Removed the legacy hidden-directory entry from `SKIP_DIRS` and replaced the remaining early private folder/codename examples in comments, tests, `docs/ARCHITECTURE.md`, and `skills/keen/SKILL.md` with generic examples (and `KEEN_BENCH_DIRS` for the ignored parser parity benchmark).
- **Decomposed `Engine::search_inner`.** Split the 768-line search orchestrator into focused private pipeline stages (`prepare_search`, `recall_candidates`, `fuse_and_score`, `maybe_rerank`, `hydrate_and_prune`, `finalize_response`) with zero scoring, filter, JSON, or public API changes.
- **Zero direct `eprintln!` in `keen-core`.** Removed direct stderr prints from `scan::scan` and `writer::run_full_index`; scan warnings now travel cleanly in `IndexReport::scan_warnings`, surfaced by `keen index` under `reports[].scan_warnings` (when non-empty) and recorded to `keen.log` for background refreshes without polluting stderr or MCP stdio.

## [v0.4.3](https://github.com/bsbofmusic/keen/releases/tag/v0.4.3) (2026-12-09)

Deterministic CI release, out-of-the-box edge hardening, and mutex hygiene.

- **Deterministic parallel & timing tests.** Fixed a cross-test race in `serial_vs_parallel_equivalence_and_worker_budget` (which polled the process-global `ACTIVE_SEARCH_WORKERS` counter while sibling tests were searching), synchronized `rerank_bounded_times_out_promptly_on_slow_server` via a channel instead of a tight wall-clock sleep, and replaced sleep overlap in `multi_collection_background_refresh_does_not_duplicate_when_first_is_slow` with a deterministic barrier.
- **`keen init` edge hardening.** Auto-derived collection names hitting the reserved keyword `all` now fall back to `notes`, explicit `--name all` fails loudly, and temp-file creation uses `O_CREAT | O_EXCL` (`create_new(true)`) to block pre-planted temp symlink TOCTOU.
- **Out-of-the-box Docker & path/env parity.** `Dockerfile`'s baked `/etc/keen/config.toml` now enables `[search] full_blood = true`; `keen mcp` filters blank `--config`/`--index-dir` flags the same way as the CLI; `expand_home` handles bare `"~"` and ignores blank `HOME=""`.
- **Poison-safe slot locks.** All 6 `slots[idx].lock()` calls in `search.rs` recover cleanly via `unwrap_or_else(|e| e.into_inner())`.

## [v0.4.2](https://github.com/bsbofmusic/keen/releases/tag/v0.4.2) (2026-12-09)

Out-of-the-box initialization and host-agnostic polish.

- **`keen init` subcommand.** `keen init --path <dir>` validates the directory, generates a validated full-blood `config.toml` atomically (offline BM25F by default, or `openai-compatible` hybrid when `--base-url`, `--model`, and `--dims` are provided), refuses to overwrite existing files without `--force`, and rejects symlink targets.
- **Host-agnostic repo.** Removed host-specific paths from ignored local benchmark tests (`KEEN_CONFIG` / `KEEN_VAULT`) and `skills/keen/SKILL.md`.

## [v0.4.1](https://github.com/bsbofmusic/keen/releases/tag/v0.4.1) (2026-12-09)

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

## [v0.4.0](https://github.com/bsbofmusic/keen/releases/tag/v0.4.0) (2026-12-09)

The in-process, time-budgeted `auto_sync` is gone. A search now costs a handful
of syscalls and never indexes anything itself.

- **O(1) foreground gate.** Per target collection the gate stats the collection
  database and the vault root, then takes a non-blocking advisory lock on
  `<collection>.sqlite.sync`. No directory walk, no SQLite open, no provider
  construction, so the cost does not grow with the vault.
- **One detached child.** Every collection that needs work is handed to a single
  `keen index --background --collections a,b,c`, started with `stdin`/`stdout`/
  `stderr` on `/dev/null` and `setsid()` in a `pre_exec` hook, so the MCP
  JSON-RPC stream and the caller's terminal are never touched and the child
  survives the parent. A `--mode lexical` search passes `--no-embed` to that
  child, so a lexical refresh costs zero vectors and zero provider requests.
  The parent keeps the child in a tracked table and reaps it with `try_wait()`
  on every later gate call, so a long-lived `keen mcp` never accumulates
  zombies.
- **Stamp protocol.** The sidecar holds one line: `<unix_ms>` (clean),
  `backoff:<unix_ms>:<reason>` (`error`, `embed_limit`, `embed_deferred`,
  `spawn_failed`), `running:<start_ms>:<est_secs>` or
  `spawning:<start_ms>:<pid>`. A lock the gate can take proves nobody is
  refreshing, so a `running:` stamp left by a crashed or OOM-killed process is
  never trusted and the next search refreshes at once; every time difference
  self-heals a future timestamp. A background run never waits for a real
  refresh (it skips the collection silently), and only retries through the
  millisecond-long hand-off window where a parent is still publishing
  `spawning:`.
- **Notes contract.** `SearchResponse.notes` carries
  `index_refresh:<collection>:requested`, `:running`, `:running:eta~<n>s` or
  `:skipped:<not_built|vault_missing|backoff|lock_error|spawn_failed|unsupported_platform>`, plus one
  consolidated `index_refresh_reminder: …` whenever a refresh is running or was
  just triggered. A gate that is switched off (`auto_sync = false`) or killed
  (`KEEN_NO_BG_SPAWN=1`) stays completely silent: no notes, no child.
- **Removed.** `auto_sync_budget_ms`, `scan_report_budgeted`, `open_rw_budgeted`,
  `index_collection_budgeted`, `write_document_budgeted`, `embed_documents_bounded`
  and `prune`'s blind delete of a collection a refresh still owns (pruning now
  skips any orphan whose sync lock is held).

## [v0.3.3](https://github.com/bsbofmusic/keen/releases/tag/v0.3.3) (2026-12-09)

Zero-cost SQLite/HTTP search and status speedups, bounded zero-dependency
parallel search across collections, and a full refresh of all 20 direct
workspace crates to their latest stable releases.

- **P0 zero-cost search & status optimizations.** `lexical.rs` and
  `proximity.rs` now use an FTS5 deferred `JOIN` subquery when unfiltered (rank
  inside FTS5 first, join `chunks` only for top-`limit` hits). Each search
  reuses one open read-only `Connection` per collection across phases and
  hydration, uses `prepare_cached`, targets hydration by collection (`hydrate_text`
  / `hydrate_by_ids`), and skips `load_chunk_date` unless `--explain` or
  recency decay requires it. `collection_stats` reads O(1) cached `stat_docs` /
  `stat_chunks` / `stat_vectors` keys in `meta` with atomic invalidation on
  writes (and live `COUNT(*)` fallback if missing/partial). `provider.rs`
  shares a process-wide `ureq::Agent` keep-alive pool (`SHARED_AGENT`) with
  per-request timeouts. Single-candidate reranking (`scored.len() <= 1`) is
  skipped when `min_score <= 0.0` (`rerank_skip_reason = "single_candidate"`).
  `QueryCache` sets `PRAGMA user_version = 1` and throttles LRU `UPDATE` writes
  below half capacity, `schema::open_ro` sets `PRAGMA query_only=ON`, and
  `Routing` now surfaces `embed_ms` and `hydrate_ms`.
- **P1 zero-dependency bounded parallel search.** `[search].parallel = true`
  (default) runs `std::thread::scope` with a global `ACTIVE_SEARCH_WORKERS`
  budget capped at `min(ncpu, 4)` and file-size-descending work-stealing across
  collections: Phase 1 overlaps remote `embed_query` (on cache miss) with
  local BM25F retrieval, Phase 2 parallelizes vector KNN and backlinks, and
  results merge deterministically in `names` order.
- **Latest-stable public-crate refresh.** All 20 direct workspace dependencies
  are on latest crates.io stable (`rmcp 3.12.1`, `serde 1.0.230`,
  `serde_json 1.0.157`, `ureq 3.6.0`, `sha2 0.11.3`, `toml 1.2.3+spec-1.1.0`,
  `serde-saphyr 3.0.0`, `walkdir 3.1.0`), keeping `sqlite-vec =0.1.9` pinned
  and MSRV at `1.90`.

## [v0.3.2](https://github.com/bsbofmusic/keen/releases/tag/v0.3.2) (2026-12-09)

Hard end-to-end budget guards for pre-query `auto_sync` under bulk `mtime`
storms, soft lag reminders in CLI/MCP search responses, and a zero-dependency
bounded diagnostic log surfaced in `keen doctor`.

- **Full-stage `auto_sync` wall-clock deadline & `mtime`-storm tolerance.**
  `auto_sync_budget_ms` now guards every phase — parallel directory walk
  (`scan_report_budgeted`), SQLite metadata scan, `stat`/diff, prioritized
  writes (new/size-changed small docs before same-size `mtime`-only refreshes
  in batched `UPDATE`s), per-document cost guards (byte/chunk/vector-delete
  caps deferring oversized files to manual `keen index`), deletion, scoped
  embedding, and link rebuilds. Budgeted opens set `wal_autocheckpoint = 0`,
  `journal_size_limit = 32 MiB`, and conditional `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`
  so large WALs never stall pre-query search; manual `keen index` runs
  `PRAGMA wal_checkpoint(TRUNCATE)`. Query-path reranking is also bounded
  against `query_timeout_secs` and gateway headroom.
- **State consistency & livelock prevention.** `.sync` is stamped clean only
  when a pass finishes with no remaining work; interrupted or `--mode lexical`
  embeddings persist exact missing paths in `meta.auto_sync_pending_embed` so
  the next hybrid search catches up only those paths without full-table scans.
  Zero-progress truncations write a `backoff:<ts>:<phase>` marker (bypassed by
  hybrid queries for `embed_deferred` and cleared by clean `keen index`) and
  future-dated `.sync` timestamps self-heal instead of freezing sync.
- **Soft lag reminders & bounded `keen.log` diagnostics.** Truncated, locked,
  or errored `auto_sync` runs immediately return results from the current index
  with an actionable `auto_sync_reminder: …` note and append structured JSONL
  events to `<index_dir>/keen.log` (`0600`, single backup `keen.log.1`, hard
  2 MiB ceiling, zero stdout/stderr pollution), summarized in `keen doctor`.

## [v0.3.1](https://github.com/bsbofmusic/keen/releases/tag/v0.3.1) (2026-12-02)

Zero-daemon pre-query incremental catch-up (`auto_sync`), targeted single-file
indexing (`--path [--force]`), structural anti-runaway embedding guards, and
single-source CLI/MCP diagnostics (34 mechanisms reported by `keen status`).

- **Throttled pre-query `auto_sync` (zero daemon, zero child process).**
  `[search].auto_sync` defaults to `true` (`auto_sync_cooldown_secs = 60`,
  `auto_sync_budget_ms = 3000`). On each search over already-built collections,
  keen checks a per-collection `<collection>.sqlite.sync` cooldown stamp, takes
  a non-blocking advisory lock (`File::try_lock`, coordinated with manual
  `keen index`), runs a read-only `(mtime, size)` + revision pre-check (never
  triggering surprise embeddings on idle `--no-embed` backlogs), and catches up
  vault deltas in-process within the shared wall-clock budget. Budget overflow
  commits finished work, leaves cooldown unstamped, and emits
  `auto_sync:partial:<c>`; errors and embed skips surface explicitly as
  `auto_sync_error:<c>` / `auto_sync_embed_skipped:<c>`; vault files stay
  strictly read-only and MCP `stdio` stays completely clean.
- **Targeted `keen index --path <REL/PATH> [--force]`.** Repeatable `--path`
  requires a single explicit `--collection <name>` (rejects missing, multiple,
  or `all`), validates relative/no-traversal/symlink-confined paths and the
  collection's full `ScanOptions` (`.md`, `SKIP_DIRS`, prefixes, `exclude_globs`,
  `.gitignore`/`.ignore`/`.keenignore`, `latest_release_only`) before opening
  SQLite, and scopes embedding strictly to the targeted file(s). `--force`
  (requires `--path`) clears and re-embeds strictly the named file's own rows
  without harming sibling documents (even those sharing identical `vhash` text)
  and never falls back to another document's stale vector across batches.
- **Default `embed_limit = 0` + structural anti-runaway guards.**
  `[index].embed_limit` now defaults to `0` (unlimited) while `--embed-limit N`
  and `--embed-all` remain available. Two structural guards protect paid
  providers at all times: per-run `vhash` idempotency (identical text is never
  sent to the provider twice in one run, with in-run rowid tracking) and a
  3-consecutive-failure circuit breaker that persists already-paid sibling
  batches before aborting with `embed_skipped`.
- **Single-source `status`/`doctor` + top-level `version` + code convergence.**
  `keen status`, `keen doctor`, `keen_status`, and `keen_doctor` now share one
  implementation in `keen-cli/src/helpers.rs` and include top-level `"version"`.
  `keen-core/src/search.rs` was converged with zero behavior change
  (deduplicated chunk-date lookup, unified lexical/hint hit recording, eliminated
  redundant vector-arm path query and dead snapshots).

## [v0.3.0](https://github.com/bsbofmusic/keen/releases/tag/v0.3.0) (2026-12-01)

Master switch, per-mechanism controls, pure lexical mode, and three retrieval
mechanisms (33 mechanisms reported by `keen status`).

- **`full_blood` master switch + independent per-mechanism switches.**
  `[search].full_blood` defaults to `true`, forcing every wired mechanism on
  (while never conjuring an unconfigured provider or reranker); setting
  `full_blood = false` (or `--full-blood off` / MCP `full_blood: false` per
  call) hands control back to each individual boolean (`0`/`1`/`true`/`false`)
  under `[search]`, `[reranker]`, and `[synonyms]`. Every run's resolved switch
  table is visible in `keen status`, `keen_status`, and `--explain`.
- **Per-call retrieval mode (`--mode hybrid|lexical`, MCP `mode`).**
  `mode = "lexical"` runs pure BM25F with zero embedding or rerank calls while
  keeping all local mechanics (proximity, backlinks, operators, pruning,
  AutoCut). Combining `mode = "lexical"` with `rerank = true` is an explicit
  error.
- **Backlink graph weighting (`backlink_boost`).** `keen index` extracts
  `[[wikilinks]]` and frontmatter `sources:` into per-collection `link_targets`
  and `links` tables (backfilled once from stored `chunks` with zero re-embedding
  and retried via `links_rev = "dirty"` if interrupted). Search looks up
  in-degrees per candidate path via `idx_links_dst` and applies a bounded,
  log-damped tiebreaker (`MAX_BOOST = 0.05`).
- **Query operators (`query_operators`).** `"exact phrase"` and `-exclusion`
  (including `-"excluded phrase"`, Unicode whitespace delimiters, and a uniform
  `MAX_EXCLUSIONS = 16` bound) apply identically across BM25F (all tiers +
  `lex` hints + NEAR proximity) and the vector arm (including frontmatter `tags`
  and FTS5 token-boundary matching). Pure quoted phrases preserve
  `Intent::Exact` (`alpha = 0.0`); an exclusion-only query falls back to literal
  text with a note instead of returning arbitrary rows; an unterminated quote is
  a clear error.
- **Bidirectional synonym groups (`[synonyms]`).** Configured groups expand
  matching queries through the single damped `lex`-hint channel with zero
  built-in corpus jargon.
- **Low-maintenance dependency tracking.** Added weekly `.github/dependabot.yml`
  (grouped Cargo minor/patch + GitHub Actions) and `.github/workflows/ci.yml`
  so dependency PRs run the full workspace test suite automatically.

## [v0.2.2](https://github.com/bsbofmusic/keen/releases/tag/v0.2.2) (2026-12-01)

Two verdict fixes: `doctor` and `index` no longer say `ok: true` when part of
the answer is missing.

- **A vector backlog is no longer a clean bill of health.** A collection
  configured to embed but holding chunks with no stored vector still answers
  from BM25F, so `doctor` passed it as healthy while its vector recall was
  silently short: those chunks can never come back from the vector arm. The row
  now reads `vectors_pending=<n> (vector recall degraded)` with
  `"degraded": true`, and the report separates two verdicts that used to be one
  boolean: `failed` (a collection that cannot be read, a misconfigured provider
  -- exit 1) and `degraded` (readable, but incomplete recall). The top-level
  `status` is `ok` / `degraded` / `failing`, so `degraded` is never mistakable
  for `ok` while `doctor && …` keeps meaning "nothing is broken": a deliberate
  backlog left by the spend guard is a decision, and a gate that stays red
  forever is a gate everyone learns to ignore. A collection that cannot embed by
  design — `provider.kind = "none"`, or a collection with `embed = false` — is
  never called degraded, so offline deployments and `--no-embed` refreshes stay
  green. `keen doctor` and `keen_doctor` compute this from the same helper and
  report the same numbers.
- **A partial index run is not a success.** `keen index` printed `"ok": true`
  next to `errors > 0`, so an automation checking `jq .ok` never looked at
  `failed_documents`. The top level is now `ok: false, partial: true` with a
  non-zero exit and the error count, while every per-collection report is still
  printed in full and the healthy documents stay indexed.

## [v0.2.1](https://github.com/bsbofmusic/keen/releases/tag/v0.2.1) (2026-12-01)

Post-release audit fixes; no behaviour change on a healthy collection.

- **The format revision converges again.** It was recorded only when a pass had
  zero errors, so a single document that can never be indexed (non-UTF-8 bytes,
  unreadable, over the 64 MiB cap) kept `format_rev` stale forever and made every
  later `keen index` re-read, re-chunk and rewrite the FTS row of the whole
  collection — exactly the v0.2.0 migration path. The revision is now recorded
  when the pass completes; failed documents are listed in `failed_documents`,
  remembered in `meta.failed_docs`, and retried (their `(mtime, size)` and
  `doc_hash` shortcuts are not trusted) until they index.
- **Notes hidden by an ignore file are reported.** Honourning `.gitignore` /
  `.ignore` / `.keenignore` inside a collection root is new in v0.2.0, so a stale
  rule could silently remove a subtree; `ignored_by_ignore_files` now lists what
  it excluded (only when the root actually carries such a file).
- `keen_status` over MCP returns the same `capabilities` and `orphans` blocks as
  `keen status`; the CLI and the tool are one report.
- `index` output gained `failed_documents` and `ignored_by_ignore_files`; a
  self-comparing assertion in the chunker tests was removed; README states the
  real MSRV (1.90, raised by the v0.2.0 components).

## [v0.2.0](https://github.com/bsbofmusic/keen/releases/tag/v0.2.0) (2026-12-01)

Five upstream components replaced, the incremental writer rebuilt, and the
indexing bottleneck measured and fixed.

- **Header-only refresh is ~180× faster.** `keen index` on a 209k-chunk
  reference collection was capped at ~300 chunks/minute (an 11-hour pass). The
  reuse lookup used `rowid IN (SELECT rowid FROM vec)`, which made SQLite
  materialise every vector rowid of the collection *per chunk* (131.8 ms/chunk
  measured on a 197k-vector copy, against 0.037 ms for a point lookup), and the
  writer deleted and re-inserted every chunk of a changed document. It now diffs
  by `chunk_id`: a surviving id keeps its chunk row, `vec` row and `vectors` row,
  and only line numbers, heading, metadata and the FTS row are refreshed — and
  only when one of those inputs changed. Measured on a copy of the real
  collection: 618 chunks in 120 s before, 114,023 after; a full 209k-chunk pass
  now takes ~3.5 minutes. A frontmatter-only edit touches no vector at all.
- **Fixed a vector-copy bug present since v0.1.1.** Copying a stored vector for a
  chunk whose text also exists in another document used
  `INSERT INTO vec SELECT vec_int8(embedding) FROM vec`; SQLite materialises a
  SELECT that reads the table it inserts into, the int8 subtype is lost, and
  sqlite-vec rejected every such insert — so any note repeating a paragraph of
  another note was not indexed, apart from an error count.
- **`clap` 4.6.10** replaces the hand-rolled argument parser: one help text per
  verb, usage errors exit 2 with the same JSON error object, runtime errors exit
  1. Every v0.1.2 flag and range is preserved.
- **`ignore` 0.4.35** replaces `walkdir`: `.gitignore`, `.ignore` and
  `.keenignore` inside a collection root are honoured (a *parent* directory's
  ignore file is not, so a parent `/archive/` rule cannot hide the `archive`
  collection), plus `respect_ignore` and `exclude_globs` per collection, with a
  deterministic sorted walk. The old scanner stays as a dev-dependency and a
  parity test asserts identical file lists on the real vault.
- **`serde-saphyr` 2.2.0** replaces the hand-rolled YAML header parser: YAML 1.2,
  `#![forbid(unsafe_code)]`. Nested OKF 0.2 fields are flattened to dotted keys
  (`generated.by`, `sources.resource`) so they stay filterable, and a note whose
  header is not valid YAML is still indexed (body intact, empty frontmatter) and
  counted in `frontmatter_warnings` instead of vanishing.
- **`pulldown-cmark` 0.13.6** decides what a heading is: `# comment` lines inside
  code fences, `#tag` lines, indented `#` and HTML blocks no longer become chunk
  headings or the document title, while setext headings and headings nested in
  lists and block quotes now do. Chunk boundaries and text are byte-identical to
  v0.1.2 for documents without such lines (proven against the old chunker kept in
  the test module: 40,045 chunks), so this needs a re-chunk (`format_rev = "3"`)
  but no re-embedding. `text-splitter` 0.33.6 adds the opt-in
  `chunking = "markdown"` strategy with the cost numbers above.
- **`rmcp` 3.12.0** replaces the hand-written MCP JSON-RPC loop: generated JSON
  Schema per tool plus a transport-level test suite that spawns the real binary
  and speaks stdio. Every v0.1.2 guard (ranges, unknown collection, `not_found`,
  `collection is required`, one content block + `structuredContent`,
  `isError: true`) is preserved and tested.
- **Hot-swappable parts.** Every statement over the `vec` table lives behind
  `vector.rs` (swapping sqlite-vec for another ANN backend touches that file and
  one DDL line); optional capabilities degrade individually and report themselves
  in `status` (`capabilities`) and in search `notes`; `keen prune` cleans up index
  files of removed collections; hits carry their collection, so `index.md` in two
  collections no longer shares one per-file quota.
- **New safety rails.** `--no-embed` / `--embed-limit` / `--embed-all` spend
  guard, `frontmatter_warnings` and `pending_chunks` in the index report, and a
  64 MiB per-document cap.

## [v0.1.2](https://github.com/bsbofmusic/keen/releases/tag/v0.1.2) (2026-12-01)

Precision-audit release; every item below has a regression test.

- **Portable release binary.** `keen-linux-x86_64` is now a static musl build
  from GitHub Actions; the v0.1.1 asset requested a `/nix/store` ELF interpreter
  and did not start on ordinary distributions.
- **Metadata filters work.** The filter's placeholders started at `?1`, which
  the FTS statement already used for `MATCH`, so every filtered search returned
  nothing (`path startswith …`) or failed (`bad JSON path`). Filters are now bound
  after each statement's own parameters, apply to the vector arm as well, can
  read any frontmatter key `keen_metadata` reports (`type`, `created`,
  `started_at`, …) and `title`, accept multi-byte field names, and an
  unterminated quote is an error instead of a process abort.
- **Explicit failures.** Unknown collections are errors on every verb and MCP
  tool; non-numeric or out-of-range flags and MCP arguments are rejected; `get`
  on a non-indexed path is `not_found`; `keen_metadata {}` says `collection is
  required`; `doctor` exits 1 when a check fails and no longer reports a
  disabled reranker, offline mode or a key-less local server as failures; a
  collection whose vector backlog is not empty is `degraded`, not green
  (v0.2.2), and a partial `index` is `ok: false` (v0.2.2).
- **No silent index damage.** A file moved away and back is re-indexed (the
  soft-deleted row used to match the "unchanged" shortcut forever); vector and
  FTS deletes propagate errors instead of `.ok()`; `format_rev` is recorded only
  when every document was rewritten; files over 64 MiB are skipped and named.
- **Honest vector arm.** A profile mismatch skips that collection's vector arm
  instead of comparing two vector spaces; an unreadable key is reported as
  `vector_unavailable`; `collection_not_embedded` means no stored vectors, not a
  failed query embedding; query embedding is one attempt bounded by
  `query_timeout_secs` (default 10 s) with a 5 s connect bound, so a dead
  endpoint degrades to BM25F in seconds instead of minutes.
- **Same-source `keen miss`.** It replays the real `Engine::search` (candidate
  pool, real answer, autocut-off variant) instead of a second scoring
  implementation, so its verdict always agrees with `search`.
- **Smaller fixes.** `lex` / `--lex` hints are real BM25F sub-queries; AutoCut
  finds the cliff on sorted scores instead of the MMR order; the NEAR proximity
  list is ranked by relevance; `quantization = "f32"` works; `get` windows return
  exact source lines; `status` shows `vectors_pending` and unreadable
  collections; business dates read `started_at` / `created` and no longer treat
  `2026-W45/` or a digit run as a year; chunking is linear in document size; the
  query cache key includes the endpoint; `[search]` defaults are honoured; a
  third party's name was removed from test fixtures.

## [v0.1.1](https://github.com/bsbofmusic/keen/releases/tag/v0.1.1) (2026-12-01)

Behaviour already in the tree, now documented: business-date recency
(`recency_date`, `recency_date_source`, `recency_boost`), strict collection flags
with hard errors for unknown flags, an honest `alpha` with `alpha_zero:*` notes,
evidence-gated `off_topic` on every response, rarest-first CJK bigram fallback,
candidate-window widening, the single-`content` MCP result shape with
`isError: true`, the instruction-aware query-cache key, and the `rusqlite` 0.43 /
`ureq` 3.5 / `sqlite-vec` 0.1.9 dependency set. `keen status` reports **29**
mechanisms, up from 27.

Two vector-write defects surfaced while pinning the reuse path and are fixed in
the same release. The intra-document reuse branch swallowed its own write error
(`.ok()`), so a chunk could be reported as `reused` while its `vec` row silently
never appeared; and a stored `int8` blob re-inserted as a bare blob is read as
float32, which sqlite-vec rejects ("expected to be of type int8, but a float32
vector was provided"). Both reuse paths now write through `vec_int8(...)` and
propagate the error instead of hiding it.
`writer::tests::changing_one_chunk_keeps_every_other_vector` pins the invariant:
editing one chunk of a multi-chunk note yields `chunks_reused == total - 1`,
drops exactly one stored vector, and leaves zero vectors whose chunk no longer
exists.

## [v0.1.0](https://github.com/bsbofmusic/keen/releases/tag/v0.1.0) (2026-11-30)

Initial release: read-only hybrid retrieval over a Markdown vault, 27 mechanisms.
