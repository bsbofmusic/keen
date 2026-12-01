# TODO

Live progress ledger. "DONE" means the behaviour is exercised by a test or a
recorded real run, not that the file exists. Snapshot: v0.1.2, 29 mechanisms
reported by `keen status`.

## Shipped

| area | status | evidence |
|---|---|---|
| Foundation (`model`/`config`/`parse`/`scan`/`chunk`/`tokenize`/`snippet`) | DONE | 20 unit tests; CJK boundary and emoji regression tests |
| CJK BM25F (per-char tokens, phrase, AND→OR→bigram) | DONE | 30/565/16/63 hits on real corpus; 3-tier tests |
| Vector layer (sqlite-vec int8, cosine metric, MRL slice) | DONE | roundtrip tests; `distance_metric=cosine` guard test |
| Fusion (RRF + convex combination, intent alpha) | DONE | 12 tests incl. `alpha=0.0` = pure BM25 |
| Pruning (floor / adjacent / quota / MMR / autocut) | DONE | 12 tests, hand-computed cliff expectations |
| Recency decay (per-collection half-life switch) | DONE | on/off ordering test; the date it decays from is pinned by the business-date row below |
| HTTP provider (OpenAI-compatible + rerank, `endpoint_path`) | DONE | plural `/reranks` path, a second OpenAI-compatible provider, a local server, and offline |
| Query-embedding LRU cache (instruction-aware key) | DONE | 6 tests incl. dimension-poisoning, LRU order, `instruction_state_is_part_of_the_key` |
| Miss analysis (`keen miss`) | DONE | real trace on `concepts/现金流.md` |
| Identifier splitting | DONE | `margin_bypass` → `margin`+`bypass`+whole |
| Proximity boost (FTS5 NEAR) | DONE | 3 tests |
| Off-topic band + lexical grounding + vector-only suppression | DONE | `autocut::no_lexical_evidence_forces_low`; `search::off_topic_is_reported_even_when_the_result_set_is_empty`; live nonsense query → `off_topic: low`, 0 hits, notes `vector_only_no_lexical_support` / `suppressed:low_confidence_vector_only` |
| Honest `alpha` (0.0 when no searched collection supplied vectors) | DONE | `search::a_collection_with_no_vectors_reports_alpha_zero` asserts `routing.alpha == 0.0` and an `alpha_zero*` note |
| Business-date recency (`crates/keen-core/src/dates.rs`) | DONE | `dates::tests` (7) pins the priority order, incl. `frontmatter_date_beats_a_fresh_mtime`; `search::business_date_recency` pins the restamped-old-file case; resolved date + source reported per hit |
| Rarest-first tier-3 CJK bigram fallback | DONE | `lexical::long_cjk_fallback_tests::rare_bigrams_are_tried_before_common_ones`, `selective_widening_still_finds_the_document`; measured 2.5 s → 0.15–0.6 s BM25 on `sessions` for `小钢炮架构设计原则` |
| Candidate-window widening (80 → up to 800, kept only on more files) | DONE | `lexical::diversity_tests::a_window_dominated_by_one_file_is_widened`; `子平母法 格局` on `libraries` went from 2 files to more |
| Strict CLI flags (`--collection`/`--collections` aliases, unknown = exit 1) | DONE | `arg_tests::unknown_flags_are_a_hard_error`, `singular_and_plural_collection_are_the_same_flag`, `repeated_and_comma_separated_values_accumulate`; manual `--collection-name` run exits 1 and lists accepted flags |
| MCP single `content` item, `isError`, collection alias, get window | DONE | `mcp::result_shape_tests` (5): one block, block == `structuredContent`, hits kept, array/comma-string collections; live gateway not re-probed in this pass |
| Vector reuse integrity on a one-chunk edit | DONE | `writer::tests::changing_one_chunk_keeps_every_other_vector`: `chunks_reused == total - 1`, exactly one stored vector dropped, zero orphan vectors; reuse writes go through `vec_int8` |
| CLI (7 verbs) | DONE | `--help`, all verbs exercised |
| MCP server (5 read-only tools) | DONE | live `/mcp/keen` tools/list + tools/call |
| Release binary + install | DONE | 6.9 MB stripped → `~/.local/bin/keen` |
| Full 6-collection index | DONE | initial build: 21,181 docs / 469,628 chunks; live counts under "Measured on this host" |
| Central `keen` Skill | DONE | `skill-proposal-gate --apply` |
| v0.1.2 precision audit: filters (offset binding, both arms, `extra` keys, `title`, no panic) | DONE | `filter::tests::filters_narrow_real_queries`, `placeholders_shift_past_the_callers_own_parameters`, `an_unterminated_quote_is_an_error_not_a_panic`; `search::vector_arm::the_filter_applies_to_the_vector_arm_too` |
| v0.1.2: explicit failures (unknown collection, strict flags/args, not_found, doctor exit) | DONE | `search::tests::unknown_collection_is_an_error`; CLI `arg_tests`, MCP validation tests; live gateway re-probe in the release receipt |
| v0.1.2: index integrity (restored file, propagated deletes, `format_rev` gate, size cap) | DONE | `writer::mock_embedding_tests::editing_one_chunk_re_embeds_exactly_that_chunk` (local `/v1/embeddings` stub: one edit → one input sent, `vec` count unchanged, zero orphans; move away → removed once; move back → re-indexed) |
| v0.1.2: vector arm honesty (profile gate, key error note, bounded query embed) | DONE | `search::vector_arm::a_profile_mismatch_disables_the_vector_arm_only`, `an_unreadable_key_is_named_…`, `a_dead_endpoint_degrades_quickly_…` |
| v0.1.2: portable release binary | DONE | `.github/workflows/release.yml`: static musl, no `INTERP`, zero `/nix/store` strings, `--version` on ubuntu/debian/rocky/alpine, offline e2e in ubuntu |
| `memory-vault-operations` route pointer | DONE | one sentence, no duplicated body |

## Measured on this host

Recorded at the v0.1.0 full build. Counts move while a re-index runs — `keen
status` and `keen doctor` can disagree with each other mid-run — so these are a
snapshot, and the live source is `keen status`.

- wiki: 410 docs / 2,752 chunks / 2,752 vectors (1024d int8)
- brain: 177 docs / 4,264 chunks / 4,264 vectors
- libraries: 1,100 docs / 60,125 chunks (BM25F only at that build; embedded since)
- wechat: 13,918 docs / 209,148 chunks (BM25F only at that build; embedded since)
- sessions: 4,008 docs / 144,028 chunks (BM25F only at that build; embedded since)
- raw: 1,568 docs / 49,311 chunks (BM25F only at that build; embedded since)
- Search latency: 0.6–3.6 s wall (remote embed + rerank); 10–170 ms pure local

## Deferred / anti-patterns (deliberately not built)

| item | why not |
|---|---|
| HNSW / external vector DB | 200k×int8 KNN measures ~218 ms; HNSW buys ~36 ms for a C++ dependency |
| Local ML runtime (llama.cpp / ONNX / candle) | Forbidden by design; remote HTTP or pure BM25F only |
| Semantic chunking | Non-deterministic: same input would produce a different index tomorrow, breaking "delete and rebuild" |
| LLM per-chunk summaries / RAPTOR | Becomes a second semantic source of truth and costs one call per chunk |
| Built-in HyDE / multi-pass LLM query rewriting | Rewriting belongs to the calling agent; the engine executes deterministic lex/vec |
| Batch embedding of `libraries`/`wechat`/`sessions`/`raw` | All six collections report vectors today, so the original BM25F-only gap is closed; a provider Batch API pass is still the cheap way to backfill a future collection |
| Chinese single-character IDF | A single Han character is a token here, so its IDF is near zero and it contributes noise; the phrase requirement is what carries precision. Adding IDF weighting per character was measured as negative-value and dropped |
| Frequency damping on BM25 | Tested and reverted: it lowered recall on the short-query case this corpus actually sees |
| `raw/transcripts` in the index | Duplicates `sessions/`; verbatim quotes belong to AgentsView `/mcp/sessions` |

## Upstream dependencies

Direct crates only; versions are the ones locked in `Cargo.lock`. The tracking
column is the intent, not a promise.

| module | version | responsibility | upstream tracking |
|---|---|---|---|
| `rusqlite` | 0.43.0 (was 0.31.0) | SQLite access; `bundled` feature, no system libsqlite3 | track upstream minors. 0.43 changed the `libsqlite3-sys` `sqlite3_auto_extension` callback: `pzErrMsg` is now `*mut *mut c_char`, adjusted in `schema.rs`. Bindgen correction, not an ABI change |
| `ureq` | 3.5.2 (was 2.12.1) | HTTP for embeddings and rerank | track 3.x. Migration added opt-in environment proxy and system roots; 2.x API is gone (see the README for the four call-site changes) |
| `sqlite-vec` | `=0.1.9` (pinned) | vector index as a SQLite extension | follow upstream `0.1.10+` and IVF-DiskANN; no alpha builds; no hand-rolled ANN index |
| `serde` | 1.0.229 | derive + config model | current; no migration outstanding |
| `serde_json` | 1.0.154 | CLI/MCP JSON | current; no migration outstanding |
| `regex` | 1.13.2 | tokenizer, identifier split, date patterns | current; no migration outstanding |
| `toml` | 0.8.23 | config parsing | current; no migration outstanding |
| `chrono` | 0.4.45 | timestamps, recency arithmetic | current; no migration outstanding |
| `sha2` | 0.10.9 | content addressing and cache keys | current; no migration outstanding |
| `hex` | 0.4.3 | digest encoding | current; no migration outstanding |
| `anyhow` | 1.0.105 | error context | current; no migration outstanding |
| `walkdir` | 2.5.1 | vault enumeration | current; no migration outstanding |

No `clap`: the CLI parses its own `--flags`, which is what makes "unknown flag =
exit 1 with the accepted list" cheap to enforce.

## Known gaps

- **Heading detection ignores code fences.** A `# comment` line inside a fenced
  block (or a `#tag` line) is treated as a heading for breadcrumbs and titles.
  Fixing it changes stored chunk rows, so it needs a `FORMAT_REV` bump and a full
  re-chunk of every collection (vectors are reused, but shifted boundaries in
  code-heavy notes re-embed). Deferred to a release that schedules that rebuild.
- **Profile hash does not include the endpoint.** The query cache does (v0.1.2);
  adding it to `profile_hash` would invalidate every existing index and force a
  full re-embed, so it waits for the next deliberate rebuild.
- **No integration test target.** `tests/` is empty; the 163 tests are unit
  tests (`cargo test --workspace`: 150 core, 16 CLI). MCP coverage asserts the
  result *shape*, not the stdio transport; the live `/mcp/keen` route was
  re-probed by hand after the v0.1.1 install (one `content` block, `hits` intact
  in both `text` and `structuredContent`), and that probe is still manual.
- **Vector/chunk counts can diverge per collection.** Every chunk owns one `vec`
  row (identical text is embedded once and *copied*), so a gap is never
  deduplication: it is chunks still waiting for an embedding. `keen status`
  reports it as `vectors_pending`. On 2026-12-01 `libraries` (1,726) and `wechat`
  (12,121) had pending chunks, all at the newest chunk ids, i.e. re-chunked text
  whose embed pass did not finish; `keen index --collection <name>` closes it.
- `libraries` still reports a handful of skipped files on a cold build
  (duplicate `chunk_id` from byte-identical release copies); a second pass
  indexes them. Zero errors on steady state.

## Open follow-ups

- Fence-aware headings with a scheduled `FORMAT_REV` rebuild (see Known gaps).
- Add one end-to-end test that runs the built binary against a temp index
  (`index` → `search` → `get`) so the CLI contract is exercised, not just parsed.
- `sqlite-vec` upgrade check when `0.1.10+` / IVF-DiskANN lands; keep the pin
  until then.
