# TODO

Live progress ledger. "DONE" means the behaviour is exercised by a test or a
recorded real run, not that the file exists. Snapshot: v0.4.4, 34 mechanisms
reported by `keen status`, plus `version`, `full_blood`, `switches`,
`capabilities`, and `orphans` blocks.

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
| downstream skill route pointer | DONE | one sentence, no duplicated body |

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
| `ureq` | 3.6.0 | HTTP for embeddings and rerank | track 3.x (`aws-lc-rs` default TLS backend; `Content-Length` reuse & shared keep-alive `Agent` pool; 2.x API is gone — see `docs/ARCHITECTURE.md` for call-site details) |
| `sqlite-vec` | `=0.1.9` (pinned) | vector index as a SQLite extension | follow upstream `0.1.10+` and IVF-DiskANN; no alpha builds; no hand-rolled ANN index |
| `serde` | 1.0.230 | derive + config model | current; no migration outstanding |
| `serde_json` | 1.0.157 | CLI/MCP JSON | current; no migration outstanding |
| `regex` | 1.13.2 | tokenizer, identifier split, date patterns | current; no migration outstanding |
| `toml` | 1.2.3+spec-1.1.0 | config parsing | current; no migration outstanding |
| `chrono` | 0.4.45 | timestamps, recency arithmetic | current; no migration outstanding |
| `sha2` | 0.11.3 | content addressing and cache keys | current; eliminates duplicate 0.10 in lockfile |
| `hex` | 0.4.3 | digest encoding | current; no migration outstanding |
| `anyhow` | 1.0.105 | error context | current; no migration outstanding |
| `walkdir` | 3.1.0 | vault enumeration (dev-only parity reference) | current; dev-dependency only (runtime uses `ignore`) |

No `clap`: the CLI parses its own `--flags`, which is what makes "unknown flag =
exit 1 with the accepted list" cheap to enforce.

## v0.2.0 (public-component upgrade)

| area | status | evidence |
|---|---|---|
| Incremental refresh performance | DONE | 618 chunks / 120 s before, 114,023 after on a copy of the real `wechat` collection (~184x); full 209k pass ~3.5 min; `the_reuse_lookup_never_materialises_the_vec_table` pins the query plan; `a_header_only_edit_touches_no_vector` |
| Vector-copy correctness | DONE | `identical_text_in_another_document_copies_its_vector` fails on the old `INSERT .. SELECT vec_int8(..)` statement and passes now; the real `wechat` pass went from 4-5 aborted documents to 0 |
| Spend guard | DONE | `a_backlog_above_the_limit_is_reported_not_sent`; `index --no-embed` / `--embed-limit` / `--embed-all`; `pending_chunks` / `embed_skipped` in the report |
| CLI on `clap` 4.6.10 | DONE | 39 unit + 21 black-box integration tests (`tests/cli_binary.rs`); usage errors exit 2, runtime errors exit 1 |
| Scanner on `ignore` 0.4.35 | DONE | `real_vault_scan_parity` (ignored, run by hand): identical file sets and order for all six collections (wiki 410, brain 177, libraries 954, wechat 13,918, sessions 4,032, raw 1,569); ignore semantics covered by temp-tree tests |
| Frontmatter on `serde-saphyr` 2.2.0 | DONE | 19,500-note frontmatter parity run against the old parser (differences classified, none a regression); invalid YAML -> body indexed + `frontmatter_warnings` |
| Headings on `pulldown-cmark` 0.13.6 | DONE | oracle against the old chunker: 40,045 chunks identical except `heading` on fenced/`#tag` documents; `format_rev` 3; document title is now the first real heading |
| MCP on `rmcp` 3.12.0 | DONE | `tests/mcp_stdio.rs` (18 tests) spawns the real binary: handshake, five tools, every guard, notification silence, EOF exit 0 |
| Hot-swap boundaries | DONE | `search::hot_swap` (5 tests): dead reranker / dead embedder / unusable cache / corrupt collection each degrade only themselves; `prune` removes only orphans |
| Post-release audit fixes | DONE | `a_document_that_can_never_be_indexed_does_not_freeze_the_revision` (revision converges, `failed_docs` retries, fixing the file clears it); `files_hidden_by_an_ignore_file_are_reported`; MCP `keen_status` now carries `capabilities`/`orphans` like the CLI; a self-comparing assertion removed |
| Verdict parity (`doctor` degraded, `index` partial) | DONE | `doctor_reports_a_vector_backlog_as_degraded_instead_of_green` (backlog → `degraded:1` + `vectors_pending=<n> (vector recall degraded)` + exit 0 with `status: "degraded"`; after embedding → green; offline → never degraded); `index_with_a_failing_document_is_not_reported_as_success` (`ok:false, partial:true, errors:1`, `failed_documents` named, healthy notes still searchable) |
| `chunking = "markdown"` | OPT-IN, NOT DEFAULT | cost measured: 7-17% chunk-hash reuse, whole corpus ~94M chars / ~66M tokens; no retrieval-quality evidence yet |

## v0.3.0 (switches, lexical mode, three new mechanisms, Dependabot)

| area | status | evidence |
|---|---|---|
| `full_blood` master switch + independent per-mechanism switches (`bool01`) | DONE | `switches::tests` (10 tests), `cli_binary::full_blood_flag_overrides_config_for_one_call`, `mcp_stdio::mcp_search_supports_mode_and_full_blood_and_rejects_conflicts`, `provider::probe_checks_wired_reranker_key_when_full_blood_activates_it` |
| Per-call `--mode hybrid\|lexical` (CLI + MCP) | DONE | `cli_binary::mode_lexical_skips_the_embedding_provider_completely` (zero embed calls, conflict with `rerank=on` exits 1, unknown mode exits 2); MCP parity tested |
| Backlink graph weighting (`backlink_boost`, `link_targets` + `links`) | DONE | `backlink::tests` (15 tests incl. root-path precedence, uppercase `.MD`, `LINKS_DIRTY` retry, `indegrees_for` indexed lookup); `search::v030_mechanisms` end-to-end boost + toggle |
| Query operators (`"exact phrase"`, `-exclusion`, `-"phrase"`) | DONE | `query::tests` (18 tests incl. Unicode whitespace, `-""` rejection, `MAX_EXCLUSIONS = 16`, FTS5 token-boundary `accepts_fields`); `search::vector_arm` quoted `Intent::Exact` (`alpha=0.0`) + tag/word-boundary vector post-filtering; `miss::malformed_query_operators_fail_even_when_target_is_absent` |
| Bidirectional synonym groups (`[synonyms]`) | DONE | `search::v030_mechanisms` expansion + off toggle; single damped `lex`-hint channel |
| Weekly Dependabot + PR CI | DONE | `.github/dependabot.yml` (grouped cargo minor/patch + github-actions, limit 5) + `.github/workflows/ci.yml` |

## v0.4.4 (public-repo hygiene, modular `search_inner`, stderr-free `keen-core`)

| area | status | evidence |
|---|---|---|
| Public-repo private traces removed | DONE | removed legacy entry from `SKIP_DIRS`; replaced remaining private folder/codename examples across `scan.rs`, `parse.rs` (`KEEN_BENCH_DIRS`), `snippet.rs`, `tokenize.rs`, `docs/ARCHITECTURE.md`, and `skills/keen/SKILL.md` |
| `Engine::search_inner` stage decomposition | DONE | split into `prepare_search`, `recall_candidates`, `fuse_and_score`, `maybe_rerank`, `hydrate_and_prune`, and `finalize_response` with zero scoring/filter/JSON/API changes |
| Zero direct `eprintln!` in `keen-core` | DONE | removed stderr prints in `scan::scan` and `writer::run_full_index`; structured `IndexReport::scan_warnings` surfaced via `reports[].scan_warnings` and background `diaglog` (`writer::tests::scan_warnings_are_returned_in_index_report`, `cli_binary::index_reports_scan_warnings_in_json_without_polluting_stderr`) |

## v0.4.3 (deterministic CI tests, `keen init` / MCP / `~` edge hardening, poison-safe locks)

| area | status | evidence |
|---|---|---|
| Cross-test `ACTIVE_SEARCH_WORKERS` race & timing flakes eliminated | DONE | `search::p0_p1_tests::serial_vs_parallel_equivalence_and_worker_budget` checks isolated counter + unwind Drop + concurrency-safe `<= cap` invariant; `provider::endpoint_path_tests::rerank_bounded_times_out_promptly_on_slow_server` uses channel synchronization; `cli_binary::multi_collection_background_refresh_does_not_duplicate_when_first_is_slow` uses `StubGate` condvar barrier |
| `keen init` reserved `all` & temp symlink TOCTOU closed | DONE | `sanitize_collection_name` falls back `all` -> `notes` on auto-derive and rejects `--name all`; `cmd_init` writes temp file with `OpenOptions::create_new(true)` (`main::offline_tests` + `cli_binary::init_handles_reserved_all_dir_spaces_blank_env_and_symlinks`) |
| Docker full-blood parity, MCP empty flags & `expand_home` | DONE | `Dockerfile` sets `[search] full_blood = true`; `mcp::resolve_paths` and `main::index_dir_of` filter empty paths (`mcp::tests` + `mcp_stdio`); `config::expand_home` handles bare `"~"` and ignores blank `HOME` (`config::tests`) |
| Poison-safe slot mutex recovery | DONE | all 6 `slots[idx].lock()` sites in `search.rs` use `.unwrap_or_else(|e| e.into_inner())` |

## v0.4.1 (gate deferred past retrieval, deprioritised child, longer cooldown)

| area | status | evidence |
|---|---|---|
| Refresh no longer competes with the query that fires it | DONE | `search_inner` calls `refresh_notes` only at the post-retrieval exits (`suppressed:low_confidence_vector_only`, `no_candidates`, and the hit-returning path); `took_ms` is frozen before the gate, so `vector_ms`/`took_ms` no longer include a background sweep |
| Background child deprioritised | DONE | `autosync::spawn_refresh` `pre_exec` runs `libc::setpriority(PRIO_PROCESS, 0, 10)` after `setsid()`; non-fatal so a refusing kernel cannot abort the spawn |
| Cooldown sized for a 2-vCPU host | DONE | reference `config.toml` sets `auto_sync_cooldown_secs = 1800` (sweep ≈13 s over ~20k files; 6-hour pipeline owns bulk catch-up) |
| Read-only handles closed before the hand-off | DONE | `search_inner` drops `open_conns` before `refresh_notes`, so the detached writer never checkpoints against the parent's readers |
| Early-failure ghost no longer races the parent | DONE | `autosync::mark_background_error` retries `try_lock` across the parent's `spawning:` re-stamp (a single attempt made `early_background_failure_sets_backoff_and_surfaces_in_doctor` flaky) |
| Query and hint size are bounded | DONE | `MAX_QUERY_BYTES = 2048` / `MAX_LEX_HINT_BYTES = 512`, enforced in `Engine::search_inner` and `helpers::validate_search` from one definition; a 9 KiB unspaced CJK query is refused instead of hanging FTS5 past 10 s |
| Selective-bigram tier is bounded | DONE | `lexical::cap_bigram_pairs` deduplicates and caps tier-3 bigrams at `MAX_SELECTIVE_BIGRAMS = 32` for probes, empty-result fallback OR, and post-tier `widen_if_narrow`, so a legal 2 KiB CJK query (~680 pairs) can no longer explode the tier |
| Unknown filter prefixes fail loudly | DONE | `filter.rs` accepts only `has:` (case-insensitive) for the `:` sugar; `not_has:status` / `tag:rust` used to return `rc=0` as an existence check and now name the correct syntax |
| Filter nesting is bounded | DONE | `MAX_FILTER_DEPTH = 64` in `filter::Parser`; 900-level nesting is refused instead of recursing |
| Read-only opens use an mmap | DONE | `schema::open_ro` adds `PRAGMA mmap_size = 268435456`, replacing per-page `pread()` in `sqlite-vec` scans over 600 MB+ collections |

## v0.4.0 (O(1) foreground gate + detached background index refresh)

| area | status | evidence |
|---|---|---|
| O(1) gate replaces in-process `auto_sync` | DONE | `autosync::tests` (stamp round-trip, cooldown self-heal, not_built / vault_missing, backoff + `embed_deferred` bypass, crash-remnant `running:`, held lock with ETA, live/dead `spawning:`, spawn-failure rollback); the query never opens a collection database or walks the vault |
| One detached `keen index --background` child | DONE | `cli_binary::search_answers_from_the_current_index_and_detaches_one_refresh`, `two_adjacent_searches_start_exactly_one_background_refresh`, `a_held_sync_lock_reports_a_running_refresh_with_an_eta_and_spawns_nothing`, `a_crashed_running_stamp_is_refreshed_at_once`, `an_unbuilt_collection_or_a_missing_vault_is_reported_not_refreshed`; `mcp_stdio::mcp_search_detaches_one_background_refresh_and_keeps_stdio_clean` (zero stdout/stderr pollution, zero zombies after the next gate call) |
| `--mode lexical` refresh costs nothing | DONE | `cli_binary::a_lexical_search_refreshes_in_the_background_without_calling_the_provider` (child gets `--no-embed`, stub sees zero requests); `cli_binary::a_hybrid_search_pays_the_deferred_backlog_in_the_background` (the one backoff a hybrid search may bypass, paid by the detached child, `vectors_pending` back to 0) |
| Stamp protocol + `prune` guard | DONE | `writer::background_refresh_tests` (clean stamp + `sync_last_secs`, busy collection skipped without a stamp, `backoff:error` / `embed_limit` / `embed_deferred`); `search` orphan pruning skips a collection whose sync lock is held |
| Silent when switched off | DONE | `autosync::tests::a_disabled_switch_is_silent_and_never_opens_the_lock`, `cli_binary::the_background_kill_switch_keeps_the_gate_silent_and_spawns_nothing`, `mcp_stdio::mcp_search_stays_silent_when_the_background_kill_switch_is_set` |
| `auto_sync_budget_ms` removed | DONE | `config::tests::the_removed_auto_sync_budget_key_is_rejected`, `cli_binary::the_removed_auto_sync_budget_key_is_refused` (exit 1) |

## v0.3.1 (auto_sync, targeted `--path [--force]`, structural embed guards, elegance convergence)

| area | status | evidence |
|---|---|---|
| Throttled pre-query `auto_sync` (`cooldown` + `try_lock` + `budget_ms`, zero daemon) | DONE | `autosync::tests` (6 tests incl. discovery+backlinks, cooldown skip, 0ms partial+resume, non-blocking lock, off switch, `auto_sync_error` note surfacing); coordinated with manual `keen index` lock |
| Targeted `keen index --path <REL/PATH> [--force]` | DONE | `writer::mock_embedding_tests::index_paths_rebuilds_only_target_and_preserves_shared_vectors_of_other_docs`, `index_paths_enforces_scan_rules_and_sets_format_rev_on_fresh_db`, `force_cross_round_duplicate_vhash_never_copies_sibling_old_vector`, `cli_binary::index_path_targets_one_file_and_force_rebuilds_only_that_file` |
| Default `embed_limit = 0` + per-run `vhash` idempotency + 3-failure circuit breaker | DONE | `writer::mock_embedding_tests::same_run_vhash_idempotency_never_sends_duplicate_text_twice`, `consecutive_provider_failures_trip_circuit_breaker` |
| Single-source `status`/`doctor` + top-level `version` + `search.rs` convergence | DONE | `helpers::tests::status_report_and_doctor_verdict_preserve_expected_shapes`; CLI + MCP parity verified; 450+ workspace tests green with 0 warnings |

## v0.3.2 (hard budget guards, mtime-storm tolerance, soft reminders, bounded diaglog)

| area | status | evidence |
|---|---|---|
| Full-stage `auto_sync` deadline + `mtime`-storm prioritization + WAL/rerank timeout bounds | DONE | `autosync::tests`, `writer::autosync_budget_tests`, `provider::tests::rerank_bounded_times_out_promptly_on_slow_server`; real VPS migration `mtime` storm verified well below 20 s gateway idle timeout |
| Pending-vector state consistency (`auto_sync_pending_embed`), backoff anti-livelock, clock-skew self-heal | DONE | `autosync::tests` (deferred embed resume, lexical→hybrid handoff, zero-progress backoff + manual index clear, future `.sync` skew); independent `hlds` adversarial re-audit PASS |
| Actionable `auto_sync_reminder` notes + bounded `<index_dir>/keen.log` (≤2 MiB, `0600`, symlink-safe) + `doctor` diagnostics | DONE | `diaglog::tests`, `cli_binary` & `mcp_stdio` integration tests (480/480 workspace tests green, 0 warnings, 0 bytes MCP stderr) |

## v0.3.3 (zero-cost speedups, bounded parallel search, latest-stable deps)

| area | status | evidence |
|---|---|---|
| P0 zero-cost search & status optimizations (FTS5 deferred `JOIN`, `open_ro` + `prepare_cached`, targeted hydration, `meta` `O(1)` stats cache, keep-alive `SHARED_AGENT`, single-candidate rerank skip, throttled `QueryCache` LRU writes, `embed_ms`/`hydrate_ms` routing) | DONE | `lexical::diversity_tests::deferred_join_matches_legacy_direct_join_with_ties_and_exclusions`, `proximity::tests::near_hits_deferred_join_matches_legacy_and_filtered`, `writer::autosync_budget_tests::collection_stats_uses_cached_meta_and_falls_back_cleanly`, `qcache::tests::open_sets_user_version_and_throttles_hits_below_half_capacity`, `schema::tests::open_ro_sets_query_only`, `search::p0_p1_tests::single_candidate_rerank_skip_honors_min_score`, `search::p0_p1_tests::routing_reports_embed_ms_and_hydrate_ms_within_total_ms`; live 6-DB `keen status` 10.69 s → 83.6 ms cold / 152 ms → 7.0 ms warm |
| P1 zero-dependency bounded parallel search (`std::thread::scope`, global `min(ncpu, 4)` budget, Phase 1 embed/BM25F overlap, Phase 2 parallel KNN/backlinks, deterministic `names` merge) | DONE | `search::p0_p1_tests::serial_vs_parallel_equivalence_and_worker_budget`, `search::p0_p1_tests::run_work_stealing_propagates_worker_panic`; real 6-DB hybrid -35% to -38%, Phase 1 embed/BM25F overlap hides 309 ms RTT, bit-for-bit deterministic parity verified; independent `hlds` audit + re-audit PASS |
| Full latest-stable dependency refresh (all 20 direct workspace crates, `sqlite-vec =0.1.9` pinned, `serde-saphyr 3.0.0` `allow_numeric_underscores = false` + `i128`/`u128` visitor) | DONE | `rmcp 3.12.1`, `serde 1.0.230`, `serde_json 1.0.157`, `ureq 3.6.0`, `sha2 0.11.3`, `toml 1.2.3+spec-1.1.0`, `serde-saphyr 3.0.0`, `walkdir 3.1.0`; `parse::tests::serde_saphyr_3_keeps_underscored_leading_zero_and_128_bit_integers` + `real_vault_frontmatter_parity` + `real_vault_scan_parity` green |

## Known gaps

- **`FORMAT_REV` 3 re-chunks every document on the next `keen index`.** It
  rewrites chunk headings and FTS rows and makes no embedding calls (chunk text
  and ids are unchanged), but it is a long first pass on the 457k-chunk corpus;
  run it collection by collection with `--no-embed`, then clear the vector
  backlog at leisure.
- **`chunking = "markdown"` is not proven better.** It is implemented and
  measured, costs 7-17% chunk-hash reuse (the rest re-embeds), and is off by
  default. A recall A/B on an index copy (`KEEN_INDEX_DIR=/tmp/...`) is the next
  step before any collection switches.
- **`text-splitter` pulls `icu_segmenter`** (~3 MB of the release binary) even
  when only `chunking = "window"` is used, because the dependency is not
  feature-gated per strategy in 0.33.6. Acceptable for now; revisit if the binary
  size matters more than the opt-in.
- **Profile hash does not include the endpoint.** The query cache does (v0.1.2);
  adding it to `profile_hash` would invalidate every existing index and force a
  full re-embed, so it waits for the next deliberate rebuild. MSRV is now 1.90
  (from `clap` 4.6 / `serde-saphyr` / `rmcp` / `text-splitter`).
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
