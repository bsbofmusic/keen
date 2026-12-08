---
name: keen
description: "Route semantic and hybrid recall over the local Markdown vault to the `keen` binary (BM25F + optional vector + optional rerank): when to use it, when to send the request to rg / iwe / sessions instead, and how to switch it between cloud, local and offline."
---

# keen

`keen` is a read-only hybrid retriever over a local Markdown vault (on this
host `~/memory-vault`). Use it as the
recall router, not as a fact source: it returns ranked passages with path,
heading, line range and score, and never quotes verbatim for you from memory.

## When to use

Reach for `keen` when the user remembers the *meaning* but not the *wording*:

- "I remember discussing X but not what it was called"
- "find the note about why we dropped that approach"
- Chinese queries whose exact phrasing is unknown (`现金流`, `沉没成本`, 2-char
  terms are fine here — that is the whole point of the tokenizer)
- a question that spans several notes and needs the best passages, not a file
  listing

Use `keen_search` (MCP) or `keen search --query …` (CLI). Useful arguments:

- Query operators (on by default via `query_operators`): `"exact phrase"` requires
  verbatim wording across both BM25F and the vector arm (pure quoted phrases
  keep `alpha = 0.0`), and `-term` / `-"excluded phrase"` drops chunks matching
  that term in path, title, heading, body, or frontmatter tags (≤ 16 exclusions).
- `mode`: `"hybrid"` (default) or `"lexical"` (pure BM25F: zero embedding and
  zero rerank calls, fast offline fallback; cannot be combined with `rerank: true`).
- `full_blood`: override `[search].full_blood` (default `true`) for one call
  (`--full-blood on|off` on CLI); when `true`, forces every wired mechanism on
  without inventing an unconfigured provider.
- `lex: ["cash flow", "资金周转"]` (≤ 8): your own synonyms, translations or
  spellings; each runs as an extra BM25F sub-query and joins the fusion (configured
  `[synonyms].groups` also expand through this same damped channel).
- `filter`: `path startswith 'concepts/'`, `status == 'stable'`,
  `type == 'concept'`, `started_at startswith '2026-11'`, `tag == 'rust'`,
  `has:created`. Any frontmatter key `keen_metadata` lists is filterable; the
  filter narrows both the BM25F and the vector arm.
- `keen_get {path, from_line, max_lines}` returns exact source lines of an
  indexed note (≤ 2000); `stale: true` means the file changed since indexing.

Invalid input fails loudly: an unknown collection, an argument of the wrong
type or out of range (`limit` 1–50, `context_chunks` 0–3, `min_score` 0–1, ids
≤ 50), a malformed filter or a path that is not indexed returns `isError: true`
with `{"ok": false, "error": …}` (CLI: runtime errors exit 1, usage errors exit
2). `keen prune` lists index files no configured collection owns (`--apply`
deletes them); it never touches the vault, and it is the cleanup for a collection
you removed from the config. Fix a failed call; do not retry it unchanged.

## When NOT to use

| intent | route | why not keen |
|---|---|---|
| exact string, path, code identifier, symbol | `rg`, or `iwe_find --lexical QUERY` (route `/mcp/memory`) | you already know the bytes; grep is exact and instant |
| graph / structure / "who links here" / backlinks / orphans | `/mcp/memory` → `iwe_retrieve`, `iwe_find`, `iwe_tree` | keen uses in-degree only as a bounded +0.05 ranking tiebreaker, not for graph traversal |
| verbatim past conversation or tool output | `/mcp/sessions` → `search_content` (also `search_sessions`, `get_messages`) | keen indexes vault notes, not the session archive |
| which frontmatter fields exist / value distribution | `keen_metadata` (`collection:` required, optional `key`) | discovery, not retrieval |
| you need an exact quotation | `/mcp/sessions` `search_content` or `keen_get` on a known chunk | a snippet is a window, not a citation |

`raw/transcripts` is deliberately excluded from the index; that material belongs
to `/mcp/sessions`, and indexing it twice only creates two competing answers.
The exclusion lives in `raw`'s `exclude_prefixes`, not in a `.gitignore`: keen
honours ignore files *inside* a collection root (`.gitignore`, `.ignore`,
`.keenignore`), never a parent's, so the vault's own `/会话/` rule cannot hide the
`sessions` collection.

## Switches: what is on

Two layers. Model/corpus-dependent knobs are **off by default** because their
right value depends on the model and the corpus. Zero-model mechanics are **on**
because they are pure engineering.

| layer | knob | default | turn it on when |
|---|---|---|---|
| model | `provider.kind/base_url/model/native_dims` | none | you have an embedding endpoint |
| model | `provider.query_instruction.*` | off | the model card documents a query prefix |
| model | `collection.mrl_dimensions` | native | the model is MRL-trained and you want smaller vectors |
| model | `collection.quantization` | `int8` | switch to `f32` only if recall matters more than size (needs a rebuild) |
| model | `provider.query_timeout_secs` | `10` | the longest a query waits for its embedding before answering from BM25F |
| model | `collection.recency_half_life_days` | off | the corpus is notes, not books |
| model | `reranker.enabled` | off | ~0.4–1.4 s is affordable and ordering matters |
| model | `reranker.endpoint_path` | `/rerank` | the vendor spells it differently (DashScope: `/reranks`) |
| mechanics | `full_blood` master switch + per-mechanism switches (`backlink_boost`, `query_operators`, `[synonyms]`, proximity, autocut, MMR/quota/dedup, BM25F, CJK tokens) | on (`full_blood = true`) | leave alone; `keen status` shows the resolved `switches[]` table; set `full_blood = false` to tune sub-switches individually |

## Three states

Only the `[provider]` / `[reranker]` block changes; collections, chunking and
fusion are identical in all three.

```toml
# CLOUD — any OpenAI-compatible embed endpoint + Cohere-style rerank
[provider]
kind = "openai-compatible"
base_url = "https://<your-openai-compatible-provider>/v1"
model = "<your-embedding-model>"
native_dims = <model output dims>
api_key_file = "~/.config/keen/secrets/<provider>.key"   # 0600, never inline
[reranker]
enabled = true
base_url = "https://<your-rerank-provider>/v1"
model = "<your-rerank-model>"
endpoint_path = "/rerank"           # singular is common; check the vendor
```

Vendor quirks worth knowing, none of them baked in:

| vendor | embed base | rerank base | rerank path |
|---|---|---|---|
| OpenAI | `https://api.openai.com/v1` | (none) | — |
| Alibaba DashScope | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `https://dashscope.aliyuncs.com/compatible-api/v1` | **`/reranks`** (plural) |
| SiliconFlow | `https://api.siliconflow.cn/v1` | same | `/rerank` |
| Cohere | — | `https://api.cohere.com/v1` | `/rerank` |

`LOCAL` — same keys, different values (ollama; llama-server / vLLM / TEI are the
same JSON at their own `/v1`):

```toml
[provider]
kind = "openai-compatible"
base_url = "http://127.0.0.1:11434/v1"
model = "bge-m3"                    # whatever embed model the server serves
native_dims = 1024                  # no api_key_file, no C++ runtime linked
```

Leave `[reranker]` disabled unless your local server actually exposes the
Cohere-style `/rerank` JSON — then keep the same `[reranker]` block with that
`base_url` and the model name the server reports.

`OFFLINE` — one line: `[provider] kind = "none"` (or no readable key). Vectors
disappear (no provider is a valid configuration, not an error), `alpha` is forced
to `0.0` = pure BM25F, and `collection_not_embedded` may appear for a collection
built offline. `keen index` needs no dimensions in this mode; use `--no-embed` to
refresh text and metadata without ever calling a provider. Nothing fails, and
`keen status` reports `vectors: off` under `capabilities`.

Any other vendor (SiliconFlow, OpenAI, a gateway) is the same three keys with a
different `base_url` / `model` / `native_dims`; nothing in keen is vendor-bound.
Changing model, dims or quantization changes `profile_hash`: index refuses, and
search skips that collection's vector arm (BM25F still answers) rather than mix
vector spaces. Delete that collection's sqlite (or all of `~/.local/state/keen`)
and re-index.

## Indexing, cost and chunking

`keen index --collection X` is incremental: an unchanged file is skipped by
(mtime, size), a file whose header changed but whose paragraphs did not keeps
every stored vector, and only new text is embedded. Already-built collections
also catch up automatically before searches via throttled in-process
`auto_sync` (`[search].auto_sync = true`, `auto_sync_cooldown_secs = 60`,
`auto_sync_budget_ms = 3000`, non-blocking lock, zero daemon, zero vault writes;
idle `--no-embed` backlogs never trigger surprise embedding). To refresh or
rebuild a single file immediately, run `keen index --collection X --path
<rel/path.md>` (add `--force` to clear and re-embed strictly that file's own
chunks/vectors/edges without touching sibling documents; requires one explicit
`--collection` and enforces the collection's scan rules).

`--no-embed` does the structural pass only. `[index].embed_limit` /
`--embed-limit N` defaults to `0` (unlimited), protected structurally by
same-run `vhash` idempotency (identical text is never sent twice in one run) and
a 3-consecutive-failure circuit breaker. Setting a positive `--embed-limit N`
still skips the pass with `embed_skipped` (exit 0) when more than N chunks are
waiting, and `--embed-all` lifts any configured cap — check `pending_chunks` in
the report and finish it later, because a search over a collection with a big
backlog silently loses vector recall — `keen doctor` reports that same backlog
as `degraded`, so a green doctor means the vector arm is complete as well.

Two report fields answer "why is a note missing": `failed_documents` names each
document that could not be indexed and why (a document that can never be indexed
does not block the format revision, and is retried every run), and
`ignored_by_ignore_files` lists markdown files a `.gitignore`/`.ignore`/
`.keenignore` inside the collection root excluded.

`collection.chunking` is `"window"` (default, unchanged output) or `"markdown"`
(structure-aware cuts on headings, lists, tables, fences). Switching re-chunks
and therefore re-embeds that collection: on this corpus `markdown` reuses only
7–17 % of stored hashes (whole corpus ≈ 94 M characters ≈ 66 M tokens). Do not
switch a large collection without an explicit decision and an A/B on an index
copy.

## Acceptance and troubleshooting

```bash
keen doctor --smoke-query "已知短语"     # end-to-end: key, provider, collections, live query;
                                        # status ok|degraded|failing, exit 1 only when failing
keen status                              # effective switches + docs/chunks/vectors/vectors_pending per collection
keen search --query "…" --explain        # score_breakdown + routing per query
keen miss   --query "…" --path <rel>     # why did this specific note not come back?
```

Read `notes[]` before trusting a thin or empty result:

| note | meaning | action |
|---|---|---|
| `no_candidates` | both arms returned nothing | rephrase; if the term is an exact string, use `rg` instead |
| `lexical_or_fallback:<coll>` | AND found no rows, so OR was used | results are looser; expect weaker precision |
| `vector_unavailable[:<coll>]` | the provider could not be built (key file), the query embedding failed or timed out (≤ `query_timeout_secs`), or that collection's vector arm failed | check the key/endpoint; BM25-only answers still valid |
| `profile_mismatch:<coll>` | index was built with another provider/model/dims/quant; that collection's vector arm was skipped | delete `<coll>.sqlite`, then `keen index --collection <coll>` |
| `collection_not_built:<coll>` | no SQLite file yet | `keen index --collection <coll>` |
| `collection_not_embedded:<coll>` | built, but `embed = true` and no vector is stored | re-index with a provider, or accept BM25 |
| `lex_hint_unavailable:<coll>` | one `lex` sub-query failed in that collection | the main query still answered; check the hint text |
| `vector_sparse:<n> hits` | vector arm returned almost nothing | usually means the index was built without embeddings |
| `vectors_pending > 0` in `keen status` | that many chunks hold no stored vector yet (fresh text, or an interrupted embed pass); every chunk owns its own vector row, so this is never deduplication | `keen index --collection <coll>` closes the gap; unchanged chunks never re-embed |
| `vectors_pending=<n> (vector recall degraded)` in `keen doctor` | same gap, seen from the health check: the collection still answers from BM25F, but those chunks can never come back from the vector arm. Sets `"degraded": true` and the report's `status: "degraded"` (`ok` stays true and the exit code stays 0 — a deliberate backlog is not a breakage, but `degraded` is never `ok`). Collections that cannot embed by design (offline, `embed = false`) are never flagged | `keen index --collection <coll>`; if a spend guard skipped the pass, raise `--embed-limit` |
| `index` prints `"ok": false, "partial": true` | at least one document could not be read (non-UTF-8, unreadable, over 64 MiB); the healthy ones are still indexed | read `reports[].failed_documents`; `jq .ok` is now safe to branch on |
| `autocut:<n>` | the score curve fell off a cliff and `n` tail hits were dropped | expected; lower `limit` or raise `autocut_ratio` only if recall suffers |
| `rerank_disabled_by_request` | the caller forced `rerank: false` | informational, not an error |
| `query_cache_unavailable: …` | the cache database could not be opened; every query is embedded afresh | check the file under `<index_dir>/query_cache.db` |
| `lex_hint_unavailable:<coll>` | one `lex` sub-query failed in that collection | the main query still answered |
| `query_cache_hit` | the query embedding came from the LRU cache | informational; a stale cache entry is impossible (key includes endpoint, model, dims and instruction) |
| `auto_sync:<coll>:+N/~N/-N/eN` / `auto_sync:partial:<coll>` / `auto_sync:locked:<coll>` | pre-query `auto_sync` caught up deltas, stopped cleanly at `auto_sync_budget_ms` (next search resumes), or skipped because another writer held the lock | informational; never blocks or fails the search |
| `auto_sync_reminder: …` | pre-query `auto_sync` deferred work (budget cutoff, oversized doc, lock, or error); results were returned immediately from the current index and the event was logged to `<index_dir>/keen.log` | follow the suggested `keen index --collection(s) …` command (or inspect `keen doctor` `diagnostics`) to clear the lag |
| `auto_sync_error:<coll>: …` / `auto_sync_embed_skipped:<coll>: …` | pre-query `auto_sync` hit a document/provider error or embed cap/breaker | inspect the named path or run `keen index --collection <coll>` |

`--explain` also gives `routing.alpha`: `0.0` means pure BM25 (no provider, or an
exact-intent query), higher values mean more vector weight; each hit's
`score_breakdown` has `keyword_rank` / `vector_rank` for the arm(s) that found it.
`keen miss` replays the real search, so its `found` always matches `keen search`. Rerank skip shows up
as `rerank_skipped` / `rerank_skip_reason` when the margin bypass fired.

Reuse is content-addressed and type-exact. Editing a note rewrites only the
chunks whose text changed: unchanged chunks keep their stored `int8` vector
(`chunks_reused == total - 1` for a one-chunk edit) and only the new text is
embedded. Since v0.1.1 a failed vector write is an index error instead of a
silent `reused`, so "reported as reused but the vector arm never returns it" is
a bug to report, not a setting to tune.

## Hard rules

- **Read-only.** No keen tool writes anything; there is no write path to add.
- **Never writes to the vault.** It reads Markdown and writes only its own index.
- **The index is derived.** `rm -rf ~/.local/state/keen && keen index` is always a
  safe recovery; deleting it loses nothing but time.
- **Do not ask keen for verbatim quotes.** It returns snippets and line ranges;
  for exact words use `/mcp/sessions` `search_content` or `keen_get` on a chunk id
  you already have.
