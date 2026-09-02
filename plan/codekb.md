Revised Implementation Roadmap for a Semantic Code Knowledge Base for Coding Agents

1. Objective

Implement a general-purpose local knowledge-base tool for large C++ and Rust repositories.

The provisional tool name is codekb.

codekb init
codekb doctor
codekb update
codekb status --semantic
codekb query ...
codekb validate
codekb serve --mcp
codekb serve --viz

The tool will allow coding agents to query compiler-derived semantic facts without repeatedly reconstructing repository structure from source text.

The primary capabilities are:

* Repository and build-target discovery
* Compiler-resolved symbols, definitions, declarations, and references
* Direct calls and dynamic-dispatch candidate sets
* C++ inheritance, templates, specializations, and overrides
* Rust modules, re-exports, traits, implementations, and method resolution
* Build-configuration-aware semantic graphs
* Explicit unresolved and partially resolved information
* Logical inference over semantic facts with Ascent
* Change-impact analysis
* Evidence-carrying path and relation queries
* Token-bounded context generation
* MCP integration for coding agents
* Semantic graph visualization

Project-specific naming conventions and architectural policies are outside the standard rule set.

⸻

1a. Current Status

All fifteen phases have shipped their core scope; the MVP of section 9 (facts, inference, agent tools) is fully implemented and tested (~470 tests, clippy/fmt clean, zero warnings). What exists:

* Foundations (Phases 0-2): docs/semantic-model.md is normative; the 43-fixture matrix (fixtures/) has expected-facts files enforced by harness tests; SQLite store with atomic snapshot lifecycle, fact tables, and user_version migrations (currently 5); build discovery for compile_commands.json (flag normalization before hashing) and cargo metadata (default contexts, toolchain fingerprints); the length-prefixed MessagePack extractor protocol with sequencing enforcement; SCIP import as SemanticIndexer authority; codekb init/update/status/doctor/validate.
* Extraction (Phases 3-4): codekb-clang-driver (C++/CMake, Clang 18, zero-dependency MessagePack encoder) emits symbols with USR-derived fingerprints, relations, exact calls, virtual candidate sets with completeness, devirtualization, templates, macro provenance, function-pointer/dlsym unresolved records, and effect facts; codekb-ra-worker (ra_ap_* 0.0.345 pinned) emits the Rust equivalents including trait-object candidate sets by trait visibility, reexports, satisfies_bound, awaits, FFI edges, proc-macro degradation, and effect facts. Both stream over the wire protocol under rlimits and timeouts; golden harnesses pass all fixtures verbatim (documented driver-level exceptions for coordinator-scope expectations).
* Semantics (Phases 5-9): normalization builds the stable-key identity overlay with authority precedence (never rewriting per-context facts); validation enforces nine invariants at update time so an invalid snapshot can never activate, with full-rebuild determinism proven byte-equal; the graph engine does bounded simple-path search with modality folding, completeness filtering, unresolved frontiers, SCC, and reachability; the Ascent rule pack derives hierarchy/dependency closures, seeded change impact with definitely/possibly separation, and transitive effect reachability, all cross-checked against reference implementations; witness chains back every derived pair.
* Surfaces (Phases 10, 12, 14): the codekb query family, the MCP server (16 read-only tools incl. get_context_bundle and effects), and the localhost visualization server with embedded frontend all share one query service returning the coverage/frontier/truncated envelope; the context bundle planner produces token-bounded, reason-carrying snippet bundles.
* Operations (Phases 11, 15): incremental updates reuse unchanged shards (identity hash + touched-file hashes) with full-vs-incremental equivalence tests and stale-context reporting; robustness suites fuzz the parsers with seeded mutations; extractors run under RLIMIT_AS/RLIMIT_CPU; codekb-bench reports timing (all p95 targets pass with an order of magnitude to spare on the fixture corpus) and golden accuracy (23/23), and caught a real duplicate-relation driver bug.

Remaining work (explicitly deferred, in rough priority order):

0. CONSOLIDATED OPEN FOLLOW-UPS from the kernel campaign (details live inside items
   43-45's and 48-53's records; this entry is the index a fresh session should scan
   first): registration volume is CLOSED by item 52 (kernel single-file update
   registration 39.7s -> 3.94s, ~2M rows -> 3,019 segments) and normalize/validate are
   HALVED by item 53 (251.5s -> 156.5s); the biggest remaining lever, now measured
   rather than guessed, is the PER-SHARD READ FAN-OUT both crates share -- validate
   Pass 1 issues 6 queries per distinct shard (89,464 of them) and decodes ~52.9M rows
   into Rust (`read evidence` 20.2s, `read symbols` 11.8s, `read relations` ~8s), while
   normalize's own `shard symbol reads` is 19.4s; the referential-integrity rules that
   consume them are all expressible as indexed SQL anti-joins, which would avoid
   decoding the rows at all; next after that: normalize `widen candidate sets` 21.9s
   (per-shard scans plus the transitive-overrider DFS) and validate
   `rule norm_map_complete` 11.9s;
   smaller: `prev snapshot index (shard files)` read ~2.4s and `all_shard_file_paths`
   called once per reuse RUN in reuse_shards_batch (could reuse the decide index's
   in-memory lists); a micro-bench gate re-run on an IDLE machine (item 52's runs all
   competed with an unrelated Coq build -- see its bench caveat);
   graph CallEdge per-registration expansion memory (8.1GB daemon on the kernel --
   measured survivable, compressed physical-edge graph is the recorded fix if needed);
   candidate paging/caps for hot symbols (Autoware fp widening averages ~231
   candidates/site; get_symbol on hot header symbols returns thousands of sessions);
   failed-context retry backoff policy (deferred until a repo shows persistent REAL
   non-assembly failures); DEFECT-D liveness monitoring (unattributed one-off spin;
   CODEKB_BACKTRACE_ON_SIGUSR1 instrumented, reopen on recurrence).

1. RESOLVED 2026-08-10 for Rust, 2026-08-13 for C++ labeled samples (C++ differential still deferred, below): `codekb-bench eval` implements both halves of the Phase 6 measurement program. Differential: `codekb-ra-worker --oracle` answers callers requests straight from the same pinned rust-analyzer's incoming_calls, and `eval --repo` compares codekb's find_callers against it over a deterministic sample (item-range containment matching — codekb anchors definitions at the doc-comment edge and attributes closure calls to the closure, so line-equality matching mismeasured by construction). Labeled: `eval --labels` checks hand-verified ground truth (`eval/labels/codekb-self.toml`, 6 cases / 41 must edges / dyn May cases, each grep+read verified; scope = indexed build contexts, integration-test targets excluded by design) and `--check` gates on the thresholds now bound in docs/semantic-model.md §11 (label precision ≥0.98 / recall ≥0.95 / coverage ≥0.90; differential ≥0.98/≥0.95). Measured 2026-08-10: self-repo differential exact_precision 1.000 / exact_recall 0.985 (the one miss is an out-of-scope integration-test caller), labeled 1.000/1.000/1.000; awkernel differential 0.922/0.855 with every mismatch triaged to configuration-scope divergence (the default-config oracle cannot see BSP-context callers, and packages-closure exclusions are intentional), none to resolution defects. The measurement program immediately paid for itself: hand-labeling found two extraction recall defects fixed the same day (smart-pointer dyn receivers dropped entirely; cross-crate trait impls missing implements/overrides — commit 77b4627), and building the oracle found the definition-span-vs-name-token anchoring pitfall. Deferred: C++ differential (no real C++ repository indexed here; the C++ fixture golden suite carries that language's assertions meanwhile) and per-build-context oracle loads (would lift the differential ceiling on feature-switched repos). C++ labeled half, measured 2026-08-13 on the Autoware src/core index (item 24's 2,592-context snapshot, run in the campaign container): `eval/labels/autoware-core.toml`, 7 cases / 27 must edges / 2 May edges, each grep+read verified against the workspace source -- direct anonymous-namespace calls, a gtest macro-generated caller, pluginlib dyn dispatch (concrete-impl must + base-pointer May via cross-context widening), BOTH `DefaultPlanner::initialize` C++ overloads split via the labels `definition` disambiguator added the same day (including a zero-caller overload pinning overload separation -- any reported caller is a false positive), a 15-caller cross-package utility (`getVehicleInfo`, matched 1:1 against grep, universe callers out of scope), and a base-class method reached through two derived classes whose naive grep overcounts via the same-named but independently implemented `PlannerData::isVehicleStopped` decoy. Result: label_exact_precision 1.000 / recall 1.000 / candidate_coverage 1.000, all three section-11 gates PASS. The overload work also fixed a resolution-surface defect found labeling: ambiguous matches rendered identically apart from the norm id; they now carry definition sites (commit 1a5e09d).
2. Cross-language ABI symbol association (linking extern "C" stubs across the C++/Rust boundary by symbol name) and language-specific extension tables (Phase 5 items).
3. The reserved effect kinds (reads/writes/borrows/moves/blocks/locks/performs_io/calls_external_symbol) and test relations (declares_test / references_test_target → test_reaches_symbol).
4. Snapshot-diff categories not yet computed: override, trait-implementation, public-API-impact, and FFI-association changes (Phase 14).
5. Profiling-driven optimizations in plan order (adjacency materialization, covering-index review, bidirectional path search, parallel extraction/Ascent, memory-mapped snapshots) — deliberately not built ahead of profiling need (Phase 15). PARTIALLY RESOLVED 2026-08-10: profiling (the update summary's phase timings, item 20) motivated the update-path work recorded in items 20-21 — no-change short-circuit, file-hash memoization, and the shared-shard storage model. The listed query-side levers (adjacency materialization, covering indexes, bidirectional search, parallelism, mmap) remain unbuilt, still awaiting a profile that names them.
6. Packaging/release: distributing codekb with the clang driver and ra-worker binaries; namespace/seccomp extractor sandboxing beyond rlimits; codekb query impact --diff (git-diff-driven impact using cross-snapshot identity).
7. C++20 modules support; richer C++ signature fingerprints (currently USR-based). Header-fact volume RESOLVED 2026-08-14 at the STORAGE layer (commit 93737e1), not at extraction: item 34's cross-package correctness win cost 5.1x the facts (DB 3,466MB), and 4.56M session symbols collapsing to 109,746 identities meant the payload was duplicated ~41.6x. Row-count dedup was ruled OUT as a contract violation, not merely as risky: docs/semantic-model.md §1 principle 2 ("every base fact belongs to exactly one build context") and §4.3 ("context-dependent facts stay separate because facts, not keys, carry the context") make a norm symbol's session vector the answer to "which build contexts contain this symbol" (`QueryService::get_symbol` -> `SymbolDetails::sessions`), so an owner-TU or per-header-shard design would make the model lie. All 4.56M rows stay; only the duplicated payload is shared. Migration 10 adds content-addressed `stable_keys` (~110k rows) and `strings` tables, following migration 7's destructive precedent (`DELETE FROM snapshots` + recreate, one re-index as the accepted cost) rather than rewriting 4.56M rows. `SymbolFact` is reassembled identically, so the change is contained entirely to codekb-store -- no schema-crate, query, or extractor change, and no golden expectation changed. Three wins beyond the interning itself, all from measurement rather than assumption: (a) `WITHOUT ROWID` on the recreated fact tables removes the `sqlite_autoindex_*` duplicates of their composite primary keys (77+115+91MB), free because nothing uses rowid on a fact table; (b) `idx_symbols_stable_semantic_path` (249MB) had NO reader anywhere in the workspace and is not recreated, and the two `idx_norm_symbols_*` indices are dropped for the same reason (`Store::norm_symbols` only runs `WHERE snapshot_id ORDER BY id`); (c) a pre-existing bug where a post-migration `VACUUM` failure was mapped to `StoreError::Migration` and failed `Store::open` -- `VACUUM` needs 1.5-3.5GB of temp space at this scale and can legitimately fail with `SQLITE_FULL`, which would have left codekb unopenable in a small-`/tmp` container even though the migration committed; now best-effort, with `VACUUM_AFTER_MIGRATIONS` a slice. MEASURED on Autoware src/core: DB **3,466MB -> 1,241MB (-64%)**, real pages 2,819 -> 1,239MB with an empty freelist (the 678MB of free pages snapshot GC never returned are now reclaimed too). Per object: symbols 864 -> 247MB, evidence 425 -> 267MB, `idx_symbols_qualified_name` 249 -> 66MB. That is 34% BELOW the pre-item-34 1,867MB while keeping every fact item 34 added. Every logical number is unchanged (facts 8,650,469; session symbols 4,561,573; identities 109,746; exact 841,702 / candidate 4,569 / unresolved 182,221; 0 violations) and `query references` on `VehicleInfo` returns the same 48 subjects. Wall 21m35s -> 21m59s, extraction 1159.1s -> 1182.9s, both noise. `store_ingest` regresses 41.8% in the micro benchmark and is JUSTIFIED rather than fixed: that corpus gives all 20,000 symbols a unique semantic path and fingerprint, the worst possible case for interning (zero sharing, so one symbol row becomes up to four with every key and name a cache miss). The Autoware extraction time above is the counter-measurement on real 41.6x-duplicated data. A batched multi-row write path was tried and made it WORSE (48.1%) because in-process SQLite prefers `prepare_cached` reuse over dynamically built SQL; that negative result is recorded in `intern_strings_batch`'s doc comment. Measurement finding recorded because a future reader will otherwise re-derive the wrong shortcut: **100 of the 109,746 stable keys carry more than one distinct `qualified_name`/`display_name`/`kind`/`language`** among their session symbols, so those columns are NOT functionally determined by the stable key and cannot be folded into it. `NormSymbol::kind`'s doc comment claimed extractors set both identically today; corrected. Deliberately left for separate items, with reasons: `relations.kind` interning (it is in the PRIMARY KEY and in `all_relations`' `ORDER BY`, which the determinism tests compare UNSORTED, so interning would swap alphabetical order for history-dependent id order); shard-scoping the normalization overlay (`norm_symbol_map` is ~209MB with its indices and is rewritten in full every update, the same insight migration 7 applied to fact rows but not to the overlay); and the query-time memory problem, which this item's interning exposed -- pursued and RESOLVED as item 35, though NOT via the `Arc<str>` route recorded here: measurement showed the session-symbol strings are never read at all, so the fix was to stop loading them rather than to share them. Extraction TIME is untouched and out of scope: the 1,183s is Clang re-parsing the same headers ~42 times, addressable only by PCH (item 30, measured a net loss) or C++20 modules.
8. RESOLVED 2026-08-09: merge-time candidate-set widening ships as a derived normalization overlay (migration 6: widened_call_targets + effective_completeness; base facts never rewritten). Candidates union across contexts via the transitive overrides closure in norm space; any failed extractor run degrades every candidate set's effective completeness to partial (coarse policy, finer attribution future work). The graph exposes widened targets as provenance-marked may edges, queries render via=cross-context, and the validator enforces effective-never-stronger. The partial_candidates fixture's partial expectation is finally honored verbatim at merge level, and self-indexing immediately widened doctor's dyn CommandRunner with the cross-crate SystemRunner.
9. RESOLVED 2026-08-09: empty candidate sets are visible — the call graph collects zero-target candidate-set sites in a side table, traversal queries return them in a new empty_candidates envelope field (kept distinct from the unresolved frontier per semantic-model 3.1), the CLI prints them, and viz merges them.
10. RESOLVED 2026-08-08: [[rust.contexts]] entries (name, features, no-default-features, target — including custom target-spec .json paths, absolutized with CARGO_UNSTABLE_JSON_TARGET_SPEC wired for the load) produce one indexed context per configuration with matching worker flags; verified on awkernel with BSP-faithful x86 / raspi5 / aarch64_virt contexts (105 contexts, kernel-package facts cleanly separated per BSP, degraded-cfg guardrail added).
11. RESOLVED 2026-08-09 (within what the pinned rust-analyzer permits): [[rust.contexts]] gained `packages` (a cargo -p build selection). Discovery restricts each spec's contexts to the cargo-tree resolver-v2 closure — on awkernel, packages=["awkernel"] shrinks the x86 spec from 35 to 12 contexts and awkernel_aarch64 no longer exists in it (it correctly remains in the raspi5 closure, which implies aarch64). Correcting unified feature cfgs INSIDE rust-analyzer's crate graph is structurally impossible on ra_ap 0.0.345: cargo_to_crate_graph applies CfgOverrides before unconditionally re-inserting cargo's unified active_features, and cargo metadata has no package selection — so a shared dependency crate (awkernel_lib under x86) still carries the blended atoms, recorded honestly in active_cfgs and flagged by a guardrail warning diagnostic. Revisit when a newer rust-analyzer applies overrides after feature insertion (or accepts per-crate feature sets); an ignored regression test pins the intended isolation as the target.
13. RESOLVED 2026-08-09 (core): incremental bookkeeping no longer round-trips facts through Rust. Store::copy_shard copies reused shards inside SQLite (per-family temp mapping tables, dense renumbering via ROW_NUMBER — which also fixed an id-growth overflow the first shifting version exposed and a bounded-ids regression test now pins), and Store::shard_file_paths gives decide_shard and the status stale check a shard's file list in one query instead of an O(shards x whole-snapshot) decode. Measured: synthetic 100k-fact shard copy 523ms; codekb self no-change update 2.5s -> 1.8s, status --semantic 0.1s; awkernel no-change 51.4s -> 41.8s after the copy fix alone (decide_shard still dominated), and awkernel no-change measured at 23.5s after both fixes (51.4s -> 23.5s, 2.2x; 60/60 shards reused). The residual is the deliberately O(N) per-snapshot work — normalization, the validator (which decodes all 191k facts through the Rust readers), and previous-snapshot GC; if a future profile shows the validator dominating, moving its referential checks into SQL is the next lever.
14. RESOLVED 2026-08-09: Rust contexts index cfg(test) by default (rust-analyzer's own set_test flag, local packages only, composing with --select), functions with test-suffixed attribute paths gain declares_test relations, impact's affected_tests is live, and test_reaches_symbol exists in codekb-logic. Cost measured on the self-repo: facts +52.7%, update --full +11%. Inverse blind spot (#[cfg(not(test))]-only code) documented.
15. RESOLVED 2026-08-09: the Rust worker emits constructs for struct literals and references for type positions (signatures, ascriptions, turbofish, dyn bounds) targeting ADTs/traits/type aliases with cross-crate stub unification; sysroot types skipped as a volume bound; find_references answers uses = references ∪ constructs (also surfacing C++ constructor usage). Self-index gained +444 symbols / +2950 relations; the Response flagship case returns its cross-crate constructors and signature users. C++ TypeLoc-level type references remain future work.
16. RESOLVED 2026-08-09: concurrent codekb update processes no longer race — an advisory flock on .codekb/update.lock (fd-lock, RAII guard in codekb-core) is held across the whole update; a later arrival prints "another update holds .codekb/update.lock; waiting..." and blocks; the OS releases the lock on process death, so no stale-lock handling is needed; orphan-snapshot recovery stays for crash cleanup. Verified with an in-process double-acquire test and a CLI integration test that holds the lock while a real `codekb update` waits.
17. RESOLVED 2026-08-09 (Phase B'): the resident daemon over UDS is live. codekb-mcp gained serve_uds (accept loop on .codekb/codekb.sock, 0600, bind-side stale-socket hygiene, pid file, idle exit default 30min), DaemonState (warm cached QueryService keyed by snapshot id, one-row freshness check per call, atomic swap), an update-job queue (run_update returns a job id immediately; update_job_status polls; the job thread takes the same .codekb/update.lock flock as direct writers), a shutdown tool, and an rmcp client (DaemonClient — rmcp's own client feature chosen over a hand-rolled JSON-RPC client: ()'s blanket ClientHandler impl plus transport-async-rw made it strictly smaller). codekb query/update are thin clients: reads prefer the daemon and fall back to direct for any daemon-path failure, but a tool-level error (unknown symbol, ...) is relayed verbatim, never a fallback trigger; update becomes a daemon job when reachable ([daemon] progress lines) and only a connection-level failure falls back. The version handshake extends the plan's CARGO_PKG_VERSION+schema.N with +build.<exe mtime> so a rebuild without a version bump still mismatches; mismatch → SIGTERM via pid file → wait until the socket stops ACCEPTING (not until the file is gone — a SIGKILLed or pre-fix daemon leaves the file; the next bind unlinks it) → respawn, verified live end-to-end. The daemon handles SIGTERM/SIGINT gracefully (unlinks socket + pid file). Measured on the self repo (29k facts): warm daemon query 0.00–0.03s vs 0.09–0.12s direct cold-open per invocation, --json byte-identical on both paths (pinned by integration test). Incident 2026-08-09: the first implementation attempt OOM-killed the login session twice — auto-spawn execs current_exe(), which inside the bin's unit-test harness is the harness itself; libtest reinterpreted "daemon run" as test filters and re-ran auto-spawning tests, an exponential fork bomb (1420 simultaneous harness processes + 162 ra-workers in the kernel OOM dump). Guards now in place: daemon_disabled() is structurally true under cfg!(test); spawned daemon children inherit CODEKB_NO_DAEMON=1 as a recursion hard-stop; a spawned child that never binds its socket is killed and reaped, not leaked. Tests run isolated (CODEKB_NO_DAEMON in every non-daemon integration test; CODEKB_SOCKET per-test for the daemon suite, which also pins SIGTERM cleanup and stale-socket recovery — the latter's precondition polls, because a sibling test's fork can briefly keep a dropped listener fd alive until exec). An in-memory authoritative DB was considered and rejected: it would forfeit atomic snapshots and crash safety while reads are not SQLite-bound; memory belongs to the derived model. Future: stdio MCP as a proxy to the daemon — RESOLVED, see item 23; streamable-HTTP transport; setsid/double-fork daemonization if SIGHUP exposure proves to matter.
18. RESOLVED 2026-08-09 (Phase C): write-path and warm-restart finishing — PRAGMA synchronous=NORMAL under WAL (consistency preserved; rebuildable-index durability tradeoff documented; journal_mode=MEMORY rejected as corruption-capable), per-snapshot on-disk CallGraph cache (rmp-serde, keyed by snapshot + code version, GC'd with snapshots) for warm daemon restarts, and an opt-in file watcher turning debounced source changes into incremental update jobs. C-1 (pragmas + graph cache) implemented 2026-08-09: Store::open sets synchronous=NORMAL + busy_timeout=5000 (store_ingest unchanged at ~267k facts/sec — the pragma is contention insurance, not a measured win on this hardware); codekb_graph::load_call_graph_cached serves .codekb/cache/graph-<snapshot>.rmp (format+schema+snapshot-validated header, atomic temp+rename write-back, any cache problem degrades to a rebuild), wired into QueryService via with_graph_cache_dir (daemon warm model + CLI direct path; bench deliberately keeps measuring the uncached build), and update's snapshot GC deletes the matching cache files. See item 19 for the logic-path gap this exposed. C-2 (watcher) implemented 2026-08-09: `codekb daemon run --watch` (or a repository's `[daemon] watch = true` config, `codekb-core::DaemonSection`; either turns it on, `commands::daemon::run` computes `watch || config.daemon.watch`) starts a `notify::RecommendedWatcher` on the repository root inside `codekb_mcp::daemon::serve_uds`, spawning a task that owns it for the daemon's lifetime. A synchronous `notify` callback drops any event whose every path falls under `.codekb/`, `target/`, `.git/`, or `fixtures/` (mandatory — `codekb update` itself writes into `.codekb/`, so without this filter the watcher would trigger, observe its own output, and trigger again forever) and forwards the rest through an unbounded channel; the task debounces (`DaemonOptions::watch_debounce`, 2s default, configurable so tests don't wait out the real default — exposed as `--watch-debounce-ms`) and coalesces with its own previously submitted job (waits for `Queued`/`Running` to reach a terminal state before submitting the next one via `submit_update_job(false)`) so a burst of edits produces at most one extra incremental update behind the one already running. `spawn_detached`'s auto-spawn path deliberately never passes `--watch`, so only the config-file opt-in reaches an auto-spawned daemon. Verified with a CLI integration test (`crates/codekb-cli/tests/daemon.rs::watch_triggers_incremental_update`, 5x flake-checked) that pins both the positive trigger (a new repo-root file advances the active snapshot id, observed by polling a `--json` query, plus the watcher's stderr line) and the negative ignore-filter case (a file under `.codekb/` does not). Dogfooding note: while developing that test, redirecting the daemon's own stderr capture file *inside* the watched repo directory reproduced exactly the self-trigger feedback loop the ignore filter exists to prevent — moving the capture file outside the watched tree fixed it; not a product defect; the production filter behaved correctly throughout. Dogfooding defect (found and fixed 2026-08-09, live on the self repo): the path ignore list alone was NOT sufficient — notify's inotify backend also delivers read-class events (file reads, directory scans), and `codekb update` itself reads every source file for content hashing, so one `touch` produced an unbounded job 0,1,2,... chain (~2s apart; each update's own reads triggered the next) that the fixture-based integration test could never reproduce (its update reads nothing outside `.codekb/`). Fixed by additionally filtering on event kind (`is_write_kind`: Create/Modify/Remove only; Access/Any/Other dropped), pinned by a unit regression test and re-verified live: one touch now yields exactly one job.
19. RESOLVED 2026-08-10 (found dogfooding C-1): the Ascent/logic query path now shares the (possibly disk-cached) call graph instead of rebuilding it uncached — codekb_logic::inputs::load_inputs takes an explicit `graph: &CallGraph` parameter (it no longer loads one itself), and QueryService::logic_inputs passes QueryService::graph()'s instance, so one process builds the graph at most once and logic queries inherit the per-snapshot disk cache. Blast radius confirmed with `query callers/impact` before the change: only QueryService::logic_inputs and codekb-logic's three store_backed tests (updated to load a graph explicitly); codekb-bench constructs LogicInputs from synthetic edges and was untouched. Measured on the self repo: direct-path `query impact` 0.13s → 0.10s with a warm cache, and impact/effects queries now populate the cache themselves (previously they never touched it). LogicError::Graph remains in the public error enum but is no longer produced by load_inputs.
20. RESOLVED 2026-08-10 (O-1/O-2, item 13's residual): a no-change `codekb update` now short-circuits entirely instead of copying every reused shard's facts. Extraction runs as an explicit decide-then-materialize pass per language (`decide_cxx`/`decide_rust` intern and decide every context; `materialize_cxx`/`materialize_rust` act on those decisions only if needed) so both languages' decisions are known before anything is copied or extracted. When every decision is `Reuse`, the previous snapshot's `(language, identity_hash)` context multiset exactly matches the new one's, no SCIP indexes are configured, and `--full` was not requested, the freshly created (still-`Extracting`, fact-free) snapshot is demoted and garbage-collected immediately and the previously active snapshot simply remains active (`UpdateSummary::unchanged`); normalization, validation, and activation never run. `--full` is an explicit bypass so it always produces a real snapshot even over a context-free repository. Known limitation: SCIP indexes are imported unconditionally every update and are never diffed, so a configured SCIP index disables the short-circuit unconditionally — diffing SCIP imports the way shards are diffed remains future work. O-2 adds a per-update `FileHashCache` (keyed by repo-relative path) threaded through every `decide_shard` call for both languages, so a file referenced by more than one shard's tracked-file list is hashed from disk at most once per update. Dogfooding defect found and fixed while adding O-1's Rust test coverage: `codekb-ra-worker`'s emitted file paths are relative to the Rust *workspace* root, not the repository root (`emit::Emitter::intern_file`'s own doc comment says "repository-relative" but means workspace-relative); `codekb update`'s Rust ingestion never rebased them, so `decide_shard`'s file-hash comparison always saw a nonexistent path and reported every Rust shard "unreadable" — forcing every Rust update to re-extract everything — whenever `rust.workspace_root` was a subdirectory of the repository (masked on this very self-repo, and by every golden Rust fixture, because they all set `workspace_root = "."`). Fixed by rebasing every Rust batch's file paths onto the repo root during ingestion (`rebase_rust_file_paths`, in `materialize_rust`'s path) before they are stored, which also fixes `codekb_normalize`'s file-table reconciliation for the same repositories (previously always 0 matched). Measured on the self repo (`rust.workspace_root = "."`, so this repo could not exhibit the file-path defect, but exercises O-1/O-2 directly): a second, no-change `codekb update` dropped from ~13.9s to ~0.5s (a ~28x reduction); `codekb-bench micro`'s `shard_reuse` metric is flat (-0.6%, no regression).
21. RESOLVED 2026-08-10 (O-3, the user-directed refcount stage of item 5): snapshots share immutable shards instead of copying them (migration 7). One shard = one extractor session; fact tables are keyed (shard_id, shard-local dense id); snapshot_shards registers a shard into a snapshot with per-family offsets, and Store readers synthesize the snapshot-scoped virtual ids (local + offset) in the exact order the retired FactOffsets used to assign them — every golden --json suite passed byte-identical and unmodified, which was the correctness bar. Reuse = one registration row (shard_reuse bench 515ms -> 2.2ms); GC drops a shard with its last referencing snapshot; write-time invariants (per-family density 0..count, intra-shard reference ranges, fact_types.symbol_id bounds) replace copy-time fixups, with ingest_batch_unchecked as the escape hatch for validator fixtures and the SCIP import quirk (below). Bulk readers deliberately avoid a snapshot_shards JOIN (SQLite forces a TEMP B-TREE sort on it, +73% on graph_load) in favor of one shard-scoped query per registration. Measured on awkernel (205k facts, 35 shards): no-change update 15.3s -> 0.59s (26x, combining items 20-21 — the per-shard FILE_MEMBERSHIP union scan died with copy_shard), 1-file partial update registers 32 untouched shards in 0.05s (residual cost is the unavoidable rust-analyzer re-extraction of invalidated shards), database file 148MB -> 72MB (-52%). Migration 7 is destructive (rebuildable index; one-time full re-extract, 66s awkernel / 20s self); the daemon version handshake absorbs the schema bump. Known deferred defect, preserved bug-for-bug for byte-identity: SCIP batches declare no files while their spans carry discovery-time file ids that get shifted by the fact-file offset — the importer should declare batch.files; fix separately. Fixed in item 22.
22. RESOLVED 2026-08-11: the SCIP importer file-id defect deferred at item 21 is fixed. `codekb_scip::import` now assigns each resolved document a batch-local, 0-based dense `FileId` (in `resolve_documents`' result order) and declares them in `batch.files` (`FileFact { id, relative_path: document.relative_path }`), matching the convention every other extractor already follows; every span and file-scoped edge the importer emits references one of those local ids. `FileResolver`/`SnapshotFileResolver` keep their discovery-side role (recording the file into the snapshot's `files` table, hashing it, and classifying it resolved-or-not) but their returned `FileId` no longer flows into a span. `codekb-cli`'s `extract_scip` now ingests through the checked `Store::ingest_session` path (previously `ingest_batch_unchecked`, the escape hatch item 21 introduced specifically to tolerate this defect), so a malformed SCIP batch is now rejected at ingest time like every other extractor's output instead of silently accepted. `Store::ingest_batch_unchecked`'s only remaining callers are `codekb-validate`'s test fixtures. `codekb-validate` rule 7 (`span_files_declared`) is tightened from `fact_files ∪ files` back to `fact_files` alone, closing the union that existed solely to tolerate SCIP's old behavior; a regression test pins a span referencing a discovery-only file id as a violation. Added: `codekb-scip` unit tests pinning `batch.files`' density/range/unresolved-document exclusion, a `codekb-normalize` reconciliation test for a SCIP-shaped declared file table, and a store-backed `codekb-scip` end-to-end test (in-memory index -> import -> checked `ingest_session` -> normalize -> validate with zero violations). Verified inert on the self repo (no `scip.indexes` configured, so the changed code path never runs): `codekb update` still short-circuits ("remains active").
23. RESOLVED 2026-08-11: stdio MCP is now a proxy to the resident daemon instead of always answering from a private, updater-less `DaemonState` (item 17's deferred future work). `codekb serve --mcp` (`commands::serve::run_mcp`) tries `commands::daemon::run_stdio_proxy` first: it connects via the same `ensure_daemon_client` auto-spawn/version-handshake/mismatch-restart machinery `codekb query`/`codekb update` use (so every fork-bomb/version guard from item 17 still applies), closes that throwaway handshake connection, opens a second raw `tokio::net::UnixStream` to the same socket, and relays bytes bidirectionally between it and stdin/stdout with two `tokio::io::copy` halves plus `tokio::select!` — no JSON-RPC parsing needed, because the pinned rmcp 3.1's stdio transport and its UDS transport (`transport-async-rw`) use byte-identical newline-delimited framing. On stdin EOF the daemon-facing write half is shut down and any queued daemon output is drained to stdout before exiting `Ok`; on the daemon closing its end (including mid-session daemon death) the proxy exits `Ok` too — documented as indistinguishable from a normal server exit to the MCP client, since there is no MCP-level "transport died" signal a byte pump could inject without becoming more than a byte pump. `codekb_mcp::serve_stdio` remains as the fallback for when the daemon connection cannot be established at all (disabled via `CODEKB_NO_DAEMON=1` — every test sets this — or `cfg!(test)`, unreachable, spawn failed, handshake failed); once the daemon connection for the proxy has been established, a later failure is reported as-is rather than silently retried through the fallback, since the MCP client's `initialize` handshake has already gone through the daemon by then. Effect: an MCP client (stdio) now shares the daemon's warm `QueryService` cache with the CLI, and `run_update`/`update_job_status` work over stdio (the job runs on the daemon's own worker thread) instead of answering `jobs_unavailable`, which remains the direct-fallback-only behavior. Verified with a new `crates/codekb-cli/tests/mcp_stdio_proxy.rs` (isolated `CODEKB_SOCKET`, no `CODEKB_NO_DAEMON`): `initialize`'s reported `serverInfo.version` matches an independent `codekb daemon status` read of the same live daemon (proof the daemon, not the in-process fallback, answered), `knowledge_base_status` answers, a real `run_update`/`update_job_status` poll loop reaches `succeeded` with a rendered summary, and stdin close terminates the proxy child promptly; `crates/codekb-cli/tests/mcp_stdio.rs` is unmodified and continues to pin the `CODEKB_NO_DAEMON=1` direct-fallback path, including `jobs_unavailable`. Dogfooding note: the test's first draft asserted the initialize response's version against `codekb_mcp::version::expected_server_version()` called directly inside the test harness process — a false failure, since the version string's `+build.<exe mtime>` component is tied to one specific executable file and the compiled test-harness binary is a different file from `CARGO_BIN_EXE_codekb` with an unrelated mtime; fixed by reading the live daemon's version independently through `codekb daemon status` (which runs the actual `codekb` binary) instead.
24. IN PROGRESS 2026-08-12 (user-directed): Autoware as the first real-scale C++ target (colcon workspace, indexed inside its Ubuntu 22.04 container with an apt.llvm.org clang-18 toolchain; ~/program/c/autoware_workspace, 132 packages / 774 TUs in src/core). Landed so far: multiple compile_commands files + glob patterns for cxx.compile_commands (colcon emits one per package; commit 0320f07), and a merge-time degradation ordering fix the very first update caught (Unknown bases were being PROMOTED to Partial; commit ac3f7ca). First milestone (autoware_utils subset, 12 packages / 82 TUs): 1,614,012 C++ facts, 1.53M session symbols collapsing to 64,611 identities (95.8% cross-TU duplication), 50,711 referenced files unmatched to the repo (external /opt/ros and /usr headers), extraction 237s serial (~2.9s/TU), validation clean. Two consequences under way: (a) 20/82 shards failed because the driver consumes compile_commands RAW, so the project's -Werror turns a clang-only system-header deprecation into a TU failure -- fix: the driver appends -Wno-error (indexing must not die on build warning policy); (b) the duplication numbers make item 7's header-fact dedup the dominant lever BEFORE scaling to all 774 TUs -- design mirrors the Rust worker's sysroot bound: full facts only for entities located under a new --repo-root, external-header entities emitted on demand as declaration-only stable-keyed stubs, external-located relations/call sites dropped as a documented volume bound. Full-core indexing and the item 7 measurement-based prioritization follow once (a)+(b) land. Container-side workspace changes (Dockerfile LLVM 18, compose codekb mount + mem_limit 48g) are deliberately uncommitted, pending the user's review of that repository. FULL-CORE RESULT 2026-08-12: src/core indexes completely clean -- 2,592 build contexts (generated sources and test targets included), 1,603,635 facts, 904k session symbols -> 89,234 identities, 0 failed shards, 0 violations, 18min end to end at jobs=8 (extraction 1068s wall, ~4.2x effective parallelism). The campaign's fix chain: multiple compile_commands+glob (0320f07), Unknown-vs-Partial degradation ordering (ac3f7ca), -Wno-error neutralization + --repo-root external-fact bound (bfacc02), on-demand external stubs -- 49x fact-volume cut at identical call-graph substance (0f73655), parallel TU extraction with byte-identical ordering (a885654), external-main-file TU skip + shard-less-context reuse downgrade (75ed83f), enum-constexpr-conversion downgrade for Boost.Geometry (595ca62), plus container-side libomp-18-dev (the 270 'omp.h not found' failures were environmental). Real queries verified against the index (template specializations resolve; callers carry file:line evidence; full coverage reported). INCREMENTAL RESOLVED 2026-08-13: the low-reuse triage found THREE invalidate-forever classes, none visible in fixtures -- (1) absolute system-header paths rejected by the repo-relative hasher (fix: hash_input_file accepts external inputs, record/compare like any other; 22415c1), (2) file-table paths recorded compile-directory-relative so colcon's build/<pkg>/ execution broke every generated-header path (fix: relativize against --repo-root; c006845 -- the C++ twin of the Rust workspace-root rebase defect), (3) empty scratch-buffer filenames unhashable forever (fix: empty string classified pseudo, driver normalizes to <unknown>; 62d213e). Consecutive-run reuse progression 6 -> 295 -> 1,499 -> 2,590/2,592, and a single-file edit now updates in 1m50s end to end (was 18min full re-extraction); 1-2 contexts still flap per run (blocks the no-change short-circuit; minor, triage later) and the decide-phase file hashing (~80k files) now dominates the incremental wall time -- both candidates for a later pass. item 7's remaining lever (repo-internal header dedup, fingerprints) now has its measurement baseline. O-B MEASUREMENT 2026-08-13: item 7's proposed repo-internal header-fact boundary adjustment was measured, not just estimated, before deciding whether to build it -- repo-header fact duplication on this same full-core snapshot came in at 27.2x (498,670 duplicate rows over 18,317 unique headers), but the generated-header class the boundary adjustment would target accounts for only ~7% of that volume; the adjustment was therefore NOT justified by these numbers (most of the duplication is ordinary repo header fan-out, not the generated-file case the design targeted), so per-header dedup stays deferred with this baseline recorded for whoever revisits it. The bottleneck this measurement round actually found and fixed instead was the OTHER "candidate for a later pass" from the paragraph above: decide-phase file hashing. Fixed by a parallel pre-hash pass (`decide_cxx`/`decide_rust` each collect every currently-reusable shard's tracked files via a lookup shared with `decide_shard` itself, then hash the unique, deduplicated set across `--jobs` threads before the sequential decide loop runs) rather than the header-dedup route the duplication numbers above ruled out.
    (a)+(b) landed 2026-08-12 (not yet committed; pending review). (a): `codekb-clang-driver` appends `clang::tooling::getInsertArgumentAdjuster("-Wno-error", ArgumentInsertPosition::END)` to `tool` in `main.cpp::run`, so a database-recorded `-Werror`/`-Werror=<group>` can never fail extraction; new fixture `fixtures/cxx/werror_neutralized` (`-Wunused-variable -Werror` plus an actually-unused local) pins it. (b): the driver gained `--repo-root <path>` (optional; absent = unchanged behavior). `FactBuilder::is_external` generalizes the driver's existing system-header check (`SourceManager::isInSystemHeader`) to also cover "outside `--repo-root`" when one is configured, and every call site that used to test `isInSystemHeader` alone (`ensure_symbol`, `caller_symbol_for`, `VisitCXXRecordDecl`, `emit_overrides_edges`, `OverrideIndexBuilder::VisitCXXMethodDecl`) now goes through it -- an external decl gets a declaration-only stub (full stable key, no definition/relations of its own) when referenced, and a relation/call site whose own location is external is dropped entirely (never traversed as a caller). File/`includes` facts are deliberately untouched (out of scope for this change; a documented narrowing, see docs/semantic-model.md 9.1). `codekb-extract-cxx::run_driver` gained a `repo_root: Option<&Path>` parameter (`None` at every existing test call site; `codekb-cli`'s `extract_cxx_shard` always passes `Some(repo.path())` in production); the golden harness (`codekb-extract-cxx/tests/golden.rs`, mirrored in `codekb-bench::accuracy`) now passes `--repo-root` for every fixture (its own directory, matching production -- verified to change nothing for the existing 23), except the new `fixtures/cxx/external_header_filter`, scoped to its `repo/` subdirectory specifically so its sibling `-Iexternal` header is exercised as external (`driver_integration.rs` additionally asserts the negative half -- no relation located in the external header -- that the TOML checker cannot express). Verified: C++ golden suite 25/25 (was 23/23); `cargo test` clean across the touched crates and the full workspace (build/clippy -D warnings/fmt all clean); `codekb-bench micro --check` 0/14 regressed; `codekb-bench full` accuracy 25/25, timing update 0.96s (25 merged fixtures), all query p95 targets PASS.
    Follow-up fix 2026-08-12 (found by the user's real-scale Autoware re-measurement, not yet committed): (b)'s first cut didn't reduce volume -- `def_file_id NULL` correctly marked std/Eigen/rclcpp symbols external, but `VisitNamedDecl` still called `ensure_symbol` for *every* `NamedDecl` the traversal visited, including ones the repo never references (the same eager-stub bug already latent in the pre-existing system-header path, just never exposed at volume until `--repo-root` widened what counts as "external"): 1.53M session symbols, ~1.5M external stubs, but only ~51,621 distinct stub paths (~29x re-emission per TU) against ~5k relations/call targets that actually referenced one. Fixed by making stub creation strictly on-demand: `VisitNamedDecl` now skips `ensure_symbol` entirely for an external decl (no symbol, no evidence -- `ensure_symbol` is reached for such a decl only from a reference site: call-target resolution, `declared_target`, an override/inherits/specializes endpoint reached from an in-repo subject, or a receiver/type reference); `emit_overrides_edges` no longer skips stubbing an external overridden method (an override endpoint from an in-repo subject is exactly such a reference site, so it now behaves like every other one instead of being dropped); `OverrideIndexBuilder`'s reverse-override pre-pass drops its `is_external` filter entirely (it never emits a fact itself -- it's pure internal bookkeeping `collect_virtual_candidates` walks -- so excluding an external method from it could silently break a transitive override chain passing through external code). `fixtures/cxx/external_header_filter` gained a second, unreferenced external declaration (`ext::unused`) and `driver_integration.rs`'s test now additionally asserts it is absent from the extracted facts entirely, not just stub-shaped -- proving on-demand-only emission, not merely stub-vs-full shaping. `docs/semantic-model.md` 9.1 sharpened to say external entities are recorded only when referenced from indexed code. Verified: C++ golden suite still 25/25; `cargo test` clean across the touched crates, `codekb-cli`, and `codekb-fixtures`; clippy/fmt clean; `codekb-bench micro --check` 0/14 regressed; `codekb-bench full` accuracy 25/25, timing update 0.96s (unchanged -- this fixture corpus has no header large enough to show the volume win; the real payoff is Autoware-scale). Full-core Autoware indexing and the item 7 measurement-based prioritization follow once the user re-runs the container-side measurement.

25. RESOLVED 2026-08-13 (reuse-path bookkeeping, prompted by item 24's report that a single-file Autoware incremental update -- 2 TUs re-extracted, ~2,590 reused -- still spent 95.9s in the "cxx extraction" phase despite item 24's decide-phase hashing fix, input hashing separately timed at 14s). Hypothesis to verify first: `Store::record_file`'s one-transaction-per-call overhead, called once per file per reused shard (~2,590 shards x ~30 files, ~80k calls), dominates. VERIFIED FALSE by a synthetic in-process probe (temporary, not committed; isolated from the Autoware container entirely) reproducing `incremental::reuse_shard`'s exact bookkeeping at Autoware's own shard count (2,590 shards x 5 files each): `record_file`'s per-call transactions cost only ~5% of the reuse path's wall time (1.3s of a 24.5s total). The actual dominant cost (~77%, 19.2s) was `reuse_shard` calling `Store::fact_files(snapshot)` once per reused shard to recover this shard's own file list -- `fact_files` re-lists *every* shard `snapshot` has registered so far and filters client-side, so an update reusing N shards paid for that rescan roughly N^2/2 times over. Fix: `reuse_shard` (`crates/codekb-cli/src/commands/update/incremental.rs`) now calls the existing, already-indexed `Store::shard_file_paths(snapshot, new_context)` (already used elsewhere by `find_reusable_shard`/`compute_stale_contexts`) instead of `fact_files` plus a `[file_id_start, file_id_end)` range filter; this alone cut the probe's total from 24.5s to 5.1s (~5x). `record_file`'s per-call overhead was real, just secondary: a new `Store::record_files` (`crates/codekb-store/src/contexts.rs`) batches a shard's files into one transaction under one lock acquisition -- all-or-nothing, a `FileHashMismatch` anywhere in the batch rolls back every entry in it, matching `record_file`'s own per-entry semantics exactly (dedup-by-path, same-hash re-record is a no-op, different-hash is an error) -- wired into both `reuse_shard` and the extract-path `record_shard_files` (`crates/codekb-cli/src/commands/update.rs`); this cut the probe's remaining `record_file` cost from 0.95s to negligible. Combined probe result at Autoware's shard count: ~24.5s -> ~0.3s for the reuse path's file bookkeeping. `record_extractor_run` (once per shard, ~0.2s/2,590 calls in the probe) was left unbatched: unlike `record_file`, it is already called once per shard rather than once per file, so there is no batch to collapse within `reuse_shard` itself -- batching it further would mean deferring every shard's run record across the whole materialize loop's Reuse *and* Extract branches, not attempted given its already-small share of the fixed total. A new "cxx shard reuse (registration)" phase-timing bucket (mirroring the pre-existing "rust shard reuse (registration)") makes this bookkeeping's cost visible on its own instead of folded into "cxx extraction". `record_file` itself is kept for its remaining single-file callers (`record_main_file`, the SCIP importer). New store-backed tests: batched recording matches sequential `record_file` calls id-for-id, a duplicate path within one batch resolves to one id, a same-hash re-record is a no-op, a hash-mismatch entry rolls back the whole batch (verified via `file_hash` on every entry, including ones before the conflict), an empty batch touches nothing, and a frozen snapshot is rejected. Full workspace test suite green (`codekb-store` 48, `codekb-cli` 82 lib + 25 integration, rest of the workspace unchanged), clippy/fmt clean, `codekb-bench micro --check` 0/14 regressed (`store_ingest`/`shard_reuse` -- which times `Store::reuse_session` alone, not this CLI-level bookkeeping -- both flat), `codekb-bench full` 25/25 accuracy. Verified via `codekb query callers`/`impact` against this repo's own snapshot (post-fix) that no caller of `record_file` was missed and that `reuse_shard` no longer appears among `fact_files`' callers. Not yet re-measured on the Autoware container itself (out of scope for this pass, container access declined); the synthetic probe's shard/file counts were chosen to match the container's own previously-reported scale. CONTAINER-VERIFIED 2026-08-13: single-edit incremental update on Autoware full core is now 1m06s end to end (was 2m02s before this fix, 18min before the whole incremental campaign): input hashing 14.5s (jobs=8), shard-reuse registration 3.4s (was 95.9s inside the extraction bucket), residual extraction+decide 39.8s, normalization 10.5s, validation 12.9s, GC 3.0s.

26. RESOLVED 2026-08-13: `codekb query callers`/`impact --changed` rejected the exact symbol-path style this file's own "Dogfooding codekb" guidance documents as valid (`codekb_store::Store::ingest_batch`-shaped paths) -- `codekb query callers codekb_store::Store::record_file --include-candidates` and `codekb query impact --changed codekb_store::Store::ingest_batch` both failed with `no symbol matches`, even though the symbol is indexed and answered normally under its *defining* module path (`codekb_store::store::Store::record_file`) rather than the crate-root `pub use Store` re-export path the guidance's own example uses. Found while dogfooding item 25's reuse-path fix. Chosen design (query-side only; alias facts are NOT indexed -- that remains a bigger deferred design, see below): `QueryService::resolve_symbol` (`crates/codekb-query/src/resolve.rs`) gained a segment-subsequence resolution rung between the existing exact-qualified-name match and the substring-search fallback. A helper, `segment_subsequence_match(arg_segments, symbol_segments)`, holds two `::`-split segment lists a match when the argument's segments appear, in order, as a subsequence of the symbol's segments, anchored at both ends (`arg`'s first segment == symbol's first segment, typically the crate; `arg`'s last segment == symbol's last segment, the leaf item); any of the symbol's *interior* segments may be skipped, and more than one gap is allowed. The full ladder is now: numeric id -> exact qualified-name match -> unique segment-subsequence match (run against every norm symbol in the snapshot, not just `search_symbols`'s substring results, since a re-export path is typically not a substring of the module-qualified name at all) -> unique substring-search match; a step matching more than one symbol resolves as `ResolveError::Ambiguous` immediately rather than falling through. `codekb_store::Store::ingest_batch` now resolves to `codekb_store::store::Store::ingest_batch` by skipping the interior `store` segment. Deferred: indexing `pub use` alias facts themselves (so e.g. `search_symbols`/completion could surface the re-export spelling directly) is out of scope -- this fix is resolution-time only, over the qualified names already stored. Tests: `crates/codekb-query/src/resolve.rs` unit-tests `segment_subsequence_match` directly (elided middle module, multiple non-adjacent elisions, order-sensitivity, tail/crate mismatch, single-segment inputs never panic); `crates/codekb-query/src/tests/resolve.rs` adds store-backed ladder tests (re-export path resolves, multiple elisions resolve, exact match still wins over a subsequence-only competitor, two same-suffix symbols under one crate are `Ambiguous` listing both, a different tail/crate is `NotFound`) against a purpose-built minimal fixture (the shared `build_fixture` has no elided-module symbols and growing it risked perturbing every other test's exact symbol count). `.claude/skills/codekb/SKILL.md` and `skills/codekb/SKILL.md`'s "symbol arguments" lines now document the ladder and the re-export example explicitly. Verified: `cargo test -p codekb-query` (55 passed) and the full workspace suite green; clippy/fmt clean; dogfooded end to end on this repo's own snapshot -- `./target/release/codekb query callers codekb_store::Store::ingest_batch --include-candidates` now resolves instead of failing with `no symbol matches`.

28. RESOLVED 2026-08-13: trait-object candidate-set resolution excluded neither same-crate nor cross-context `#[cfg(test)]`-only `impl`s from a production call site's candidates, producing false `possibly_has_effect`/`May` results (`codekb-build-rust`'s `#[cfg(test)] mod tests`-scoped `PanicRunner` was offered as a `May` target of `codekb-cli`'s production `commands::doctor::probe_version(runner: &dyn CommandRunner, ...)`, even though it can never be constructed from a non-test binary). Fix sketch (a) from this item's OPEN entry, refined: item 14's constraint that every Rust build context indexes with `cfg(test)` enabled means the marking has to be per-*item*, not per-context. `codekb-ra-worker`: `emit.rs` gained `cfg_requires_test`/`impl_is_test_gated` (walks an `impl`'s own `cfg` attribute, then `hir::Module::parent` up to the crate root, via `ra_ap_hir::HasAttrs`/`ra_ap_cfg::CfgExpr`) -- deliberately stricter than `ra_ap_ide`'s own IDE-facing `has_cfg_test` heuristic (which treats `any(test, ...)` the same as `all(test, ...)`, fine for a gutter icon but unsound here: it would wrongly exclude a real candidate reachable through `cfg(any(test, feature = "x"))` without `test`). `emit_impl` now marks every associated item of a test-gated impl with a new `RelationKind::TestGated` (subject = crate symbol, mirroring `Defines`; documented in `codekb_schema::enums` and `docs/semantic-model.md` section 5.5, including the accepted caller-sensitivity limitation: a dyn call *inside* test code loses test-double candidates too). Two exclusion layers per the OPEN entry's sketch: (a) same-crate -- `body.rs`'s `emit_trait_object_call` skips a test-gated impl when building a same-crate dyn-dispatch candidate set; (b) cross-context -- `codekb-normalize`'s `widen_candidate_sets` collects `TestGated` relations alongside `Overrides` in the same pass and excludes an overrides-closure target only when *every* session symbol normalizing to it is test-gated (a name unifying a real impl in one crate with a test-double impl in another survives) via a new `is_fully_test_gated` helper. New fixture `fixtures/rust/test_gated_impls` (registered in `codekb-fixtures/tests/matrix.rs`, `test_gated` added to `RELATION_KINDS`) exercises both detection branches (impl-level `#[cfg(test)]` and an ancestor module two levels up) plus a production impl; `crates/codekb-ra-worker/tests/test_gated_impls.rs` asserts the call site's candidate set is *exactly* `[RealRunner::run]` (proven to reproduce the bug when reverted -- targets were `[real, direct_test, nested_panic]`), both test doubles are still indexed with their own `test_gated` facts, and `test_gated`/`declares_test` never blur onto the same kind of item. `codekb-normalize` gained two widening tests: a target test-gated in its only originating session is excluded; a target test-gated in only one of two unified sessions still widens in (mirroring `widening_adds_a_cross_context_override_the_call_sites_own_targets_missed`), both proven to catch a reverted fix too. Acceptance (self-repo, release binaries, `codekb update --full` -- a plain incremental `update` is not enough here: shard reuse is keyed on tracked source-file hashes, not on the extractor binary's own version/behavior, so a logic-only extractor change silently reuses stale pre-fix facts for every crate whose *source* did not change, exactly `codekb-build-rust`'s case): `codekb query effects panics --json` possibly-panics count 20 -> 0 (the 17 non-test functions this item's OPEN entry named, plus 3 incidental test-code entries through the same false edge); `codekb query explain-effect --effect panics --symbol codekb::commands::doctor::probe_version` now reports "no derivation exists" (was reachable via `PanicRunner::run`); `codekb query callers codekb_build_rust::toolchain::SystemRunner::run --include-candidates` still lists both legitimate `May` callers (`probe_version` via cross-context widening, `probe_toolchain` via the base same-crate candidate set) -- the real widening survives. Gates: `cargo build --workspace --all-targets`, `cargo test -p codekb-ra-worker` and `cargo test --workspace` (both green, including every pre-existing suite unmodified), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, and the rustdoc gate all clean. `codekb-bench micro --check`: 0 of 14 metrics regressed beyond tolerance (`normalize` +2.9% from the added `TestGated`-relation collection pass, well inside tolerance; `graph_scc` -11.4%, `query_open`/`query_impact` -4.2%, noise). `codekb-bench full`: timing PASS on every operation, accuracy 25/25 fixtures (including the new one). Dogfooding finding recorded in passing, not fixed here (out of scope for this item, unrelated file): `fixtures`-adjacent `crates/codekb-ra-worker/tests/features_and_active_cfgs.rs`'s `scratch_project_with_target_json` names its scratch directory from `std::process::id()` alone, shared by two separate `#[test]` fns in that file -- since `cargo test` runs a binary's tests as parallel threads in one process (one PID), the two tests can race on the identical path; reproduced once under heavy concurrent-process load (two simultaneous `cargo test -p codekb-ra-worker` invocations), not reproduced in isolation. Fixed immediately after this item's commit: both of that file's scratch helpers (`scratch_project`, `scratch_project_with_target_json`) now take a per-test `tag` suffixed into the path, and an audit of every other `process::id()` scratch path in the workspace (36+ test files) found no other helper whose fixed path is shared by two `#[test]` fns in one binary -- all already tag per test or per iteration.

27. RESOLVED 2026-08-13: register empty shards so a facts-less-but-`Succeeded` translation unit stops flapping. A C++ TU that parses successfully but yields *zero* facts in every family (a literally empty source file -- Autoware's `autoware_system_design_examples/src/empty.cpp`, distinct from item 24's already-handled external-main-file case) records a `Succeeded` extractor run but registers no `shards` row at all (`Store::ingest_session` groups a batch's facts by build context -- `facts.rs`'s `group_by_build_context` -- and an empty batch groups to nothing). `find_reusable_shard`'s defensive "previous run registered no shard" downgrade (added for the external-main-file class, item 24) then forced `Extract` for that one context on *every* subsequent `codekb update` forever -- a permanent one-context flap that also disabled the whole update's no-change short-circuit (an `Extract` decision anywhere defeats it). Fix: a new `Store::register_empty_shard(snapshot, build_context, language, identity_hash, extractor_version, protocol_version)` (`crates/codekb-store/src/reuse.rs`) inserts a bare `shards` row with every per-family count `0` (via a new shared `insert_shard_row`/`ShardCounts` helper in `crates/codekb-store/src/facts.rs`, factored out of `write_shard` so the `shards` table's own `INSERT` is written in exactly one place) plus its `snapshot_shards` registration under the snapshot's current running offsets (the existing `register_shard` -- zero widths leave every later registration's offsets unaffected). `crates/codekb-cli/src/commands/update.rs`'s `ingest_cxx_extraction` calls it when a `Succeeded` extraction still leaves `Store::has_registered_shard` false after its batch loop (the cleanest detection: no batch produced a shard, rather than inferring emptiness from a stats count). `ingest_rust_extraction` needs no equivalent: `codekb-ra-worker`'s `emit::extract` unconditionally emits the crate-root module as a `Crate`-kind symbol (with evidence) before walking anything else and fails the whole extraction if that push itself fails, so a `Succeeded` Rust crate-instance extraction always carries at least one fact -- documented in that function's doc comment rather than wired, since the situation cannot occur. `decide_shard` itself needed no change: `has_registered_shard` becomes `true`, `shard_file_paths` returns an empty list, its file-comparison loop is vacuous, and it decides `Reuse`. Tests: `codekb-store` (`crates/codekb-store/src/reuse.rs`) -- an empty shard registers and makes its context `has_registered_shard`-true with an empty file list and zero fact contribution; `reuse_session` of an empty shard registers zero-width offsets and copies nothing; an empty shard interleaved between two normal shards (`[normal, empty, normal]`) does not perturb either normal shard's own dense virtual symbol ids or content. `codekb-cli` (`crates/codekb-cli/src/commands/update.rs`) -- an update-level test with a real driver and a literally empty `.cpp`: the first update extracts it (`Succeeded`, zero facts), the second reuses it and, being the repository's only context, the whole update short-circuits as unchanged (`shards_extracted: 0`) instead of re-extracting. Verified: `cargo test -p codekb-store -p codekb-cli` and the full workspace suite green; clippy/fmt clean; `codekb-bench micro --check` unaffected (no hot-path arithmetic changed, only one new all-zero-argument `INSERT` path).
31. RESOLVED 2026-08-14 (commit d000d7c): incremental-update bookkeeping no longer re-reads the world. Autoware no-change updates spent 14.4s re-hashing ~92k tracked file rows and ~16s in per-context decide-loop DB lookups (30.4s total, after item 27's flap fix already restored the full short-circuit). Two changes: (a) migration 8 adds a snapshot-independent `file_stat_cache` (path -> size/mtime_ns/inode/hash, batched upsert); `prehash_input_files` stats first and reuses the cached hash on a (size, mtime_ns, inode) match -- the cargo/ninja freshness contract, `CODEKB_NO_STAT_CACHE=1` as the bypass, unreadable metadata falls through to the old path; (b) `Store::all_shard_file_paths` loads every reusable shard's file list in one query into a `PrevSnapshotIndex`, replacing 2,592 per-context round trips. Facts unchanged by construction; determinism/golden suites unchanged; store tests pin the batched lookup's equality with the per-context answer. Container-measured: no-change update 30.4s -> 1.4s (21x; unique hashable paths correctly dedupe to 6,500 -- hits=6500/misses=0 warm), single-edit update 1m06s -> 31.7s (2x). The single-edit profile is now normalization 10.6s + validation 13.1s + reuse registration 3.1s -- extraction itself is 4.8s -- so the next incremental lever, if one is wanted, is the already-recorded LogicInputs/normalization incrementality (item 19's deferred extension), not extraction. A foreground test run during this work also caught and fixed a test-only self-deadlock (env-guard mutex re-acquired on the same thread; replaced with a reentrant guard).
29. RESOLVED 2026-08-14: coverage metadata now names the test-target blind spot. The defect (dogfooding, from the PCH stage-1 implementer): `codekb query callers codekb_extract_cxx::run_driver --include-candidates` reported 2 callers while grep found 10 more real call sites inside `crates/*/tests/*.rs` -- correct per the documented build-context selection policy (`codekb-build-rust` excludes `test`/`bench`/`example` Cargo target kinds, docs/semantic-model.md section 2.3), but the response's coverage block (`indexed_contexts=24, failed_contexts=0`) gives no signal that an entire class of build targets is out of scope, so the caller count reads as authoritative during exactly the "compute the blast radius before changing a public API" workflow CLAUDE.md prescribes. Violates the spirit of "unknowns stay visible". Candidate fix: the coverage block (CLI + MCP) should name the excluded target classes (e.g. `excluded_target_kinds: test, bench, example` with a count of skipped targets from cargo metadata), so an agent reading 2 callers knows integration-test callers are structurally invisible. IMPLEMENTED as sketched: `codekb-build-rust`'s `discover_contexts` now returns `DiscoveredContexts { contexts, excluded_targets }`, counting per kind (`test`/`bench`/`example`/`custom-build`/`other`) straight from `cargo_metadata` -- computed once, independent of how many `[[rust.contexts]]` specs are evaluated, and deliberately NOT counting `packages`-selection exclusions (user-chosen scope is not a blind spot). Migration 9 adds snapshot-scoped `excluded_target_kinds(snapshot_id, kind, count)` (ON DELETE CASCADE, like `build_contexts`); `decide_rust` records it at update time. `codekb_query::Coverage` carries `excluded_target_kinds` (serde-skipped when empty, so old JSON consumers are unaffected; `Coverage` lost `Copy` for the `Vec`). All three coverage surfaces report it: the CLI appends ` excluded: test=37` to the coverage line, `--json`/MCP `semantic_coverage` carry the array, and `codekb-viz`'s independent `compute_coverage` was populated for parity. docs/semantic-model.md sections 2.3 and 7 document it, distinguishing this Cargo-target blind spot from item 14's `#[cfg(test)]`-within-a-target indexing. Tests: build-rust scratch-workspace counting (incl. stability across multiple specs), store round trip + GC cascade + frozen-snapshot rejection, a query-level coverage test on its own store, an MCP tool test, and `crates/codekb-cli/tests/excluded_target_kinds.rs` end to end (init -> update -> `query callers --json` and text). No checked-in golden changed: no fixture has excluded targets, so every pinned coverage line is byte-identical. Verified on the self repo: the coverage line now reads `requested=24 indexed=24 failed=0 excluded: test=37`.
32. RESOLVED 2026-08-14: blast-radius queries now traverse use edges. The defect (dogfooding, from the item 29 implementer): While computing the blast radius of adding a field to `codekb_query::Coverage`, `query callers codekb_query::response::Coverage` returned `[]` and `query impact --changed` reported only the type itself as affected -- yet `codekb-viz/src/routes.rs`'s struct-literal construction of `Coverage { .. }` genuinely breaks (and did fail to compile) when a field is added. Call-graph-only reachability structurally cannot answer "who constructs this struct / names this field", so the one workflow CLAUDE.md prescribes for changing a type (compute the blast radius with codekb, not from memory) silently under-reports for exactly the most common breaking change in Rust: adding a field to a struct that callers build with a literal. The extractors already emit `references` relations, so the likely fix is query-side rather than extraction-side: `query impact` should include reference-kind edges (construction, field access, type-position mentions) for non-callable subjects, or a dedicated `query constructors`/`query references --kind construction` should exist and be named in CLAUDE.md's dogfooding recipe. Needs a design pass over what the C++ side emits for aggregate initialization before implementing. FIXED as the query-side option: `LogicInputs` gained `uses: Vec<(u32, u32)>` (the union of `references` and `constructs`, mirroring `find_references`'s own contract so the two surfaces cannot disagree about what "uses" means), and the impact Ascent program gained `exact_reverse_dependency(user, used) <-- uses(user, used)` -- a `Must` edge, because a `references`/`constructs` fact is compiler-resolved and exact, so a change to the used symbol definitely requires re-examining the user, exactly like an exact call; existing transitivity then carries impact onward through the using function's own callers with no new rules. Two things had to move with it. (a) `codekb-logic`'s `witness_chain` is a SEPARATE hand-rolled BFS from the Ascent program and knew nothing about `uses`, so `explain` returned an empty chain for use-mediated pairs until it learned the same edge (caught by a test, not by review). (b) `codekb-query`'s `render_derivation_step` returned `QueryError::Internal` for any `Must` step with no call-edge witness -- adding use edges without teaching `explain` about them would have turned a correct impact answer into a hard error, so it gained a use-mediated case backed by a new `Store::relations_between` lookup that carries the relation's own evidence span (`constructs` preferred over `references` when a pair has both). A scale defect in that lookup was found by dogfooding the fix on Autoware rather than by review: the first implementation probed every `(user session symbol, target session symbol)` pair, which is fine at the self repo's 20-sessions-per-norm-symbol but becomes millions of store round trips on a snapshot where a header-declared symbol appears in 2,592 build contexts. Since a relation is always shard-local, the lookup now indexes the target's sessions by build context and probes only the matching one -- linear, not quadratic. Measured: self repo `impact --changed codekb_query::error::QueryError` 1 -> 243 affected symbols in 0.16s end to end; `impact --changed codekb_query::response::Coverage` now names both `compute_coverage` functions, and `explain` renders the `codekb-viz` one as `reason=constructs source=crates/codekb-viz/src/routes.rs:111`. Autoware (C++, 2,592 contexts): `impact --changed 31008` (a header-declared static member) 1 -> 4, and `explain` on a two-step chain renders `reason=references source=.../vehicle_state_checker.cpp:76` followed by an ordinary call step, in 8.7s -- no wall-clock regression against the pre-fix 10.6s for the same class of query (both are dominated by loading a 1.6M-fact snapshot). Benchmark note, justified rather than fixed: `codekb-bench micro`'s `query_impact` regressed 5.5ms -> 19.8ms (+259%). This is the synthetic corpus's shape, not an inefficiency -- `codekb-bench/src/synthetic.rs` builds `References` as a single global ring `i -> (i+1) % N` over all 20,000 symbols, so once impact traverses use edges at all, the closure from ANY seed is the entire ring. The benchmark now measures a full-closure worst case rather than a typical one; a future pass wanting a realistic impact benchmark should reshape that ring into hubs (deliberately NOT done here, since changing the corpus in the same commit would make "did impact itself get slower?" unanswerable). Baseline re-saved after the change.
33. RESOLVED 2026-08-14 (commit 422522a; found dogfooding item 32's fix at Autoware scale): the C++ extractor emitted no TYPE-position references, so item 32's impact fix is largely Rust-only for types. `codekb-clang-driver`'s `handle_reference` (extractor.cpp) fires only for `clang::ValueDecl` references -- variables, fields, enum constants -- which is why `impact --changed <a header-declared static member>` correctly grew from 1 to 4 on Autoware, while `query references autoware::vehicle_info_utils::VehicleInfo` (a class used as a field/parameter type across 14 packages) returns NOTHING and its `impact` is still just itself. The Rust worker already emits type-position references (a function's own parameter/return types, let-statement ascriptions, turbofish arguments, `dyn Trait` bound paths -- docs/semantic-model.md 5.1), so the two languages disagree about what `references` covers, and the C++ half of "what breaks if I change this type" is still under-reported. Fix: a `RecursiveASTVisitor` `TypeLoc` traversal in the driver emitting `references` from the enclosing function to the named `RecordDecl`/`TypedefNameDecl`/`EnumDecl`, mirroring the Rust worker's rule set, with the usual external-symbol bound (no facts for entities outside `--repo-root`). Volume needs measuring first on Autoware: type-position references are far more numerous than value references, so this interacts with item 7's fact-volume work and could be the change that makes per-header dedup pay for itself. IMPLEMENTED: five leaf `Visit*TypeLoc` hooks (`Record`/`Enum`/`Typedef`/`Using`/`TemplateSpecialization`) rather than one `VisitTypeLoc`, which would double-fire because Clang 18 wraps essentially every written type name in `ElaboratedType` and `RecursiveASTVisitor` visits the sugar node and the inner node both; the `UsingTypeLoc` hook is mandatory, not defensive, because `DEF_TRAVERSE_TYPELOC(UsingType, {})` has an empty body, so a name introduced by `using ns::Foo;` produces no inner `RecordTypeLoc` at all. Subjects come from a new `TypeRefContext` stack pushed beside the existing function stack: enclosing function (parameter, return and body types -- including for a pure declaration with no definition in the TU, the header case that motivated this), else the enclosing record for field types, the alias for a typedef target, or the variable for a namespace-scope global. Attributing a field's type to the RECORD rather than the field is load-bearing: `contains` is not an impact edge, so a field subject would dead-end instead of reaching the class and its users. Base specifiers are suppressed with an explicit empty frame in `TraverseCXXBaseSpecifier` -- they are INCLUDED by default once a record frame exists (the opposite of the initial assumption), and `inherits` is the more specific relation. Template patterns map through `getDescribedClassTemplate`/`getDescribedFunctionTemplate`, without which `classify_kind`'s `isTemplated` bail drops every mention inside any template; a template specialization resolves to the primary template, never a per-argument-list specialization symbol (which would emit a symbol plus an `instantiates` edge per distinct argument list). Two volume controls, both from item 24's external-stub blowup: externals are rejected before `ensure_symbol` can stub them, and a new `FactBuilder::relation_recorded` is probed before any evidence is allocated, because duplicate drops are the NORMAL case on this path (multiple hooks per written mention) while `add_evidence` does not dedup; `is_external` is memoized per `FileID` with a carve-out for macro locations, whose system-ness is judged at the expansion loc. MEASURED on Autoware src/core (2,592 contexts, same binary and flags as the pre-change control run): facts 1,603,635 -> 1,692,141 (**+5.5%**), `update --full` wall 17m41s -> 17m54s (+1.2%, within noise), cxx extraction 1024.7s -> 1038.3s (+1.3%), DB 1,867MB unchanged at MB granularity, session symbols +0.04%, identities 89,234 -> 89,310, 0 failed shards, 0 validation violations. Far under the +30% gate this item set, so item 7's per-header dedup is NOT pulled forward by this change. Acceptance: `query references autoware::vehicle_info_utils::VehicleInfo` went from 0 to 11 subjects including a CLASS subject (`VehicleInfoUtils`, proving field attribution), and `impact --changed` on it from 1 to 45 definitely + 9 possibly + 20 affected-public-api. Verified independently on a local scratch probe that both an unqualified (`inner::Payload`) and a fully qualified (`outer::inner::Payload`) field type attribute to the containing record. BOUNDED BY item 34 (below): on Autoware the reach is intra-package only, because colcon passes dependency include directories with `-isystem`, so a downstream package sees a repo-internal header as a system header. `VehicleInfo` has 11 sessions -- 4 with a definition (its own package) and 7 declaration-only stubs (downstream) -- which is exactly why no cross-package type reference appears.
34. RESOLVED 2026-08-14 (commit 9f43787; found verifying item 33's acceptance on Autoware): `FactBuilder::is_external` treats `isInSystemHeader` as decisive BEFORE it consults `--repo-root`, so in a colcon/ROS workspace every cross-package repository header is misclassified as external. colcon compiles each package with its dependencies' include directories passed as `-isystem` (verified in the captured compile commands: `-isystem /autoware_workspace/install/autoware_vehicle_info_utils/include/autoware_vehicle_info_utils`), and those install trees are UNDER the repository root, so `--repo-root` says in-repo while `isInSystemHeader` says system -- and the system check wins (facts.cpp:302, the `isInSystemHeader` early return precedes the repo-root containment test). Consequence, measured on `autoware::vehicle_info_utils::VehicleInfo`: 4 of its 11 sessions carry a definition (its own package's TUs, which include the header from `src/` normally) and 7 are declaration-only stubs (every downstream package), so no downstream package emits ANY full fact about it. This is not specific to item 33's type references -- it bounds every relation kind, definition span, visibility, and container edge for cross-package symbols in a colcon workspace, and it is why item 33's otherwise-correct implementation only reaches intra-package uses there. Candidate fix: when `--repo-root` is set, repository containment should WIN over the system-header heuristic (a file under the declared repository root is never external), keeping `isInSystemHeader` as the sole test only when no repo root was given -- which is exactly the pre-`--repo-root` behavior. Needs measuring before defaulting: it would promote a large number of today's stubs to full symbols with definitions and container edges, so run the same before/after protocol item 33 used (facts, wall, DB, plus `query references`/`impact` reach on `VehicleInfo`) and expect this to be the change that finally makes item 7's per-header dedup pay for itself. IMPLEMENTED as sketched: when `--repo-root` is given, containment decides on its own and `isInSystemHeader` is not consulted at all; the heuristic remains the sole test only when the flag is absent, so the pre-flag path is byte-identical. Paths are additionally canonicalized through `llvm::sys::fs::real_path` (memoized per `FileID`, the repo root resolved once, lexical fallback on failure) in both the containment test and `intern_file`, because this workspace is built with `colcon build --symlink-install`: an installed header is a SYMLINK to its `src/` original, and without resolution the same physical file would be recorded under two different repo-relative paths depending on which package's TU opened it. A symlink into the repository resolves to an in-repo path; one pointing outside stays external. New tests pin both directions (an `-isystem`'d symlink under `--repo-root` gets full facts, the canonical target path, and a type-position reference; the same scaffold without `--repo-root` stays external). Fixture fallout worth naming: `fixtures/cxx/pch_shared_headers` asserted `has_definition = false` for its own `external/` headers with a note claiming `-isystem` headers are declaration-only "regardless of --repo-root" -- that fixture was added earlier in this same campaign (item 30 Stage 1) and had baked THIS defect into its expectations, which my own review of it missed. `external/` is a subdirectory of the fixture's own repo root, so those symbols are genuinely in-repo and now correctly carry definitions. No recorded path changed anywhere (relativization never consulted `isInSystemHeader`, and no existing fixture contains a symlink). MEASURED on Autoware src/core, same protocol as item 33: facts 1,692,141 -> **8,650,469 (+411%, 5.1x)**; session symbols 904,623 -> 4,561,573 (5.0x) while identities grew only 89,310 -> 109,746 (**+22.9%**), i.e. cross-TU duplication went from 10.1x to **41.6x**; `update --full` wall 17m54s -> 21m35s (+20.5%), extraction 1038s -> 1159s (+11.6%), normalization 10.8s -> 57.7s, validation 13.2s -> 65.3s, DB 1,867MB -> **3,466MB (+86%)**; 0 failed shards, 0 validation violations. The completeness win is equally large: exact call resolutions 299,336 -> **841,702 (+181%)** (unresolved also rises, 21k -> 182k, because cross-package call sites are now visible AT ALL rather than absent). Acceptance: `query references autoware::vehicle_info_utils::VehicleInfo` 11 -> **48** subjects, now including `autoware::behavior_velocity_planner::PlannerData` -- the exact field-typed case whose absence exposed this defect -- plus `ground_filter`, `mission_planner`, and `motion_velocity_planner` subjects across package boundaries. CONSEQUENCE FOR item 7: the 41.6x figure supersedes the O-B measurement recorded under item 24 (27.2x, where the generated-header class the then-proposed boundary adjustment targeted was only ~7% of the volume and the adjustment was therefore rejected). Per-header fact dedup at extraction is now the single largest lever in the system by a wide margin -- 4.56M session symbols collapsing to 110k identities means the same declarations are re-extracted roughly 42 times -- and it is what would make this item's correctness win affordable in DB size. The +411%/+86% cost is recorded here rather than gated behind a flag: `--repo-root` containment winning is the CORRECT semantics (a caller's explicit statement about the repository outranks a heuristic any build system can flip), so the answer to the volume is dedup, not re-suppressing facts.
35. RESOLVED 2026-08-14 (commit 3ab01c6): query-time memory. A single query against the Autoware index peaked at a MEASURED **3,252MB RSS** -- and `query callers`, `query symbol` and `query search-symbols` all peaked at the SAME 3,252MB, proving the cost is `QueryService::open`'s eager loading rather than any query's own work (`search-symbols` needs no session symbol at all yet paid in full). The resident daemon holds this per snapshot, so it bounds how many snapshots a daemon can keep warm. item 7's record proposed `Arc<str>` in `codekb_schema::SymbolFact` for this; **that was the wrong fix and is dropped.** An exhaustive audit of `symbols_by_id`'s six readers (`service.rs:270` `symbol_ref`, `get_symbol.rs:26`, `explain.rs:378`/`:387`, `codekb-bench/src/eval.rs:495`, `codekb-context/src/definitions.rs:64`) found they touch only THREE fields -- `build_context`, `visibility`, `definition`. `display_name`, `qualified_name` and the stable key's strings are never read from a session symbol: every name-bearing surface takes names from `norm_symbols` (~110k entries), and the public `SessionSymbol` type itself carries only those same three fields. So the strings were loaded 4.56M times and surfaced zero times. `Arc<str>` would have shared the heap while keeping four fat pointers plus the rest of the struct (~850MB) AND would have changed the schema crate, the IPC wire format, every extractor and serde; projecting to the three read fields costs ~32 bytes per symbol (~146MB) with ZERO codekb-schema change -- strictly better on both axes. Implemented as `Store::session_placements`, an additive reader needing NO joins (`visibility` and `def_*` are plain columns, `build_context` comes from `snapshot_shards`), which also undoes the cost item 7 added to `all_symbols` where `stable_keys` and `strings` are now joined twice; `all_symbols` stays for `codekb-validate`/`-viz`/`-logic`/`-normalize`, which genuinely need full facts. Both O(4.56M) maps became dense `Vec`s indexed by virtual `SymbolId` (4 bytes per entry for the norm map instead of ~24). Snapshot-wide virtual ids are dense because shard offsets are running sums and `register_empty_shard`'s zero-count shards do not advance them -- verified on the real database as `SUM(symbol_count) == MAX(offset + count) == 4,561,573` with zero discontinuities -- but density is VERIFIED at load rather than assumed: a gap, duplicate or out-of-range id fails `open()` with a clear error instead of silently reading the wrong symbol, with nine pure unit tests covering those cases without a database. MEASURED on Autoware src/core: peak RSS **3,252MB -> 665MB (-80%)**, identical across all three query shapes, well past the 1.5GB target. `query_open` micro-benchmark **-24.9%**. Correctness held: `query references` on `VehicleInfo` returns the same 48 subjects, `impact --changed` the same 100 definitely / 12 possibly / 100 affected-public-api, and the per-context contract is intact -- `VehicleInfo` still reports all **67** sessions (up from 11 before item 34, since downstream packages now emit full facts). Every determinism and golden expectation passed UNCHANGED, which was the primary gate: dropping fields nobody reads must not alter a byte of query output. Remaining O(4.56M) structures, to be measured before acting rather than assumed worth fixing: `norm_to_sessions` (4.56M ids across ~110k `Vec`s, ~40MB -- a CSR layout of offsets plus a flat array would remove the per-`Vec` allocations), `call_sites_by_id` (1,028,492 entries), and the relation indices (`references_by_object` and friends hold 3,060,404 relations in `BTreeSet`s). Also still open: update-time memory, where `codekb-normalize` buffers all 4.56M full `SymbolFact`s AND clones each one's `StableSymbolKey` (two `String`s per symbol) to group them -- item 7's interned `stable_keys` now makes it possible to group by an integer `stable_key_id` and fetch each group's real key once (110k times instead of 4.56M).
36. PARTIALLY RESOLVED 2026-08-15 (commit b43e2d7): update-time memory and validation cost. A single-edit Autoware update peaked at a MEASURED **3,274MB RSS**, and a time-series RSS trace attributed it to phases rather than guessing: normalization plateaued at ~1,961MB while VALIDATION reached 3,300MB -- the opposite of the initial assumption, which had normalization as the target because it buffers 4.56M full `SymbolFact`s and clones each one's `StableSymbolKey`. A field-level audit of all eleven validation rules (the same technique that resolved item 35) found most of what validation loads is unread: `Evidence`'s `origin`, `extractor_version` and `semantic_authority` are read by NO rule -- and since item 7's interning those three TEXT columns require a CROSS JOIN to `strings`, paid 6,784,783 times -- while a `SymbolFact`'s `stable_key`, names, `visibility` and `kind` are likewise unread, rules using only `id`/`build_context`/`definition`/`evidence`. Validation now reads two projections (`Store::validation_symbols`, `Store::validation_evidence`) that join nothing. They are deliberately SEPARATE from item 35's `SessionPlacement` rather than one union type: the query path pays its struct on every query including in the resident daemon and would carry `evidence` for a field it never reads. The larger find was not memory but round trips: rule 9 (`check_norm_map_complete`) ran `store.norm_id_of(snapshot, symbol.id)` INSIDE `for symbol in symbols` -- one locked, prepared query per session symbol, **4,561,573 of them**, plus one per norm symbol -- when `all_norm_symbol_map` already returns the whole mapping in one query. Loading it once and resolving in memory is the same defect class as this campaign's decide-loop batching (item 25's `all_shard_file_paths`, 95.9s -> 3.4s). Symbol ids are dense so the map is a dense `Vec`, with density VERIFIED not assumed (a gap, duplicate or out-of-range id is a clear `ValidateError`, covered by pure-function tests needing no database). MEASURED on Autoware: **validation 57.8s -> 12.76s (-78%)**, update peak RSS 3,274MB -> 2,728MB (-17%), micro-benchmark `validate` -72.4%, with 0 violations and identical `exact=841702 candidate=4569 unresolved=182221`. Every existing validation expectation passed unchanged -- the primary gate, since the projections drop only fields no rule reads. STILL OPEN, with the post-fix trace naming the targets precisely (t=24s 2,073MB ingest ramp; t=28-68s **1,958MB normalization plateau**; t=72-80s 2,579MB validation, now brief; t=84s+ ~1,954MB residual after everything completes, which is allocator retention rather than live data): (a) normalization still buffers 4.56M full `SymbolFact`s and clones a `StableSymbolKey` per symbol -- item 7's interned `stable_keys` now makes it possible to group by an integer `stable_key_id`, keeping ~16 bytes per symbol (~73MB) plus each group's canonical row (110k) instead of ~1.6GB; (b) validation still loads `all_relations` (3.06M), `all_call_sites` (1.03M) and `all_call_targets` in full, which is what remains of its 2,579MB; (c) the 2,073MB ingest ramp is now the binding constraint and has NOT been attributed to a specific structure -- it needs its own trace before anyone designs against it. Per-shard streaming validation was deliberately NOT attempted here: it is a much larger refactor and the projections plus the round-trip fix had to be measured first.
37. RESOLVED 2026-08-15 (commits 1ff2c9f + 513831a): incremental normalization, resolved by REMOVING THE NEED FOR THE INCREMENT rather than building delta machinery. A single-edit update re-normalized everything: 4,561,573 full `SymbolFact`s read (~1.6GB, the 1,961MB phase plateau), one `StableSymbolKey` clone per symbol, and the 4,561,573-row `norm_symbol_map` rewritten every time (64MB table + 62MB index + WAL ~= 130MB written per update, 58.4s). The design pivot: item 7's `symbols.stable_key_id` IS the cross-snapshot group identity (`stable_keys` is UNIQUE on the 6-tuple), `group_sort_key` uses only stable-key fields so norm-id assignment needs ZERO session symbols, and canonical/corroborated/representative_count are all streaming-aggregable -- `corroborated == (max_rank > min_rank)` exactly, and the argmin key ends in the unique virtual id so aggregation is encounter-order independent (both proven before implementing). Every `norm_symbol_map` consumer is logical, so migration 11 DROPS the table and `norm_id_of`/`session_symbols_of`/`all_norm_symbol_map` derive identical answers with unchanged signatures (design-review-measured on the live Autoware copy first: bulk derivation 0.52s vs 0.35s for the old table scan; point lookup a pure index-probe chain; the compact normalization scan 2.65s). `norm_symbols` stores `stable_key_id` and reconstructs the key via one join, byte-identical because the same encoder functions write both tables; `NormSymbol` deliberately does NOT carry `stable_key_id` (intern ids are history-dependent and determinism compares across independently built stores). `session_symbols_of` has zero production callers and deliberately gets NO reverse index (~66MB, half of item 7's savings). `symbols_with_authority` deleted. A whole defect class vanished structurally: 'symbol mapped to the wrong norm id' is unrepresentable in a derived map, and the validation test constructing it was replaced with a canonical-round-trip violation. MEASURED on Autoware src/core: normalization **58.4s -> 10.3-10.4s (-82%)** (full and single-edit alike), single-edit update peak RSS **3,274MB -> 1,212MB (-63%** from the pre-item-36 baseline; item 36 got it to 2,728, this to 1,212), per-update write I/O drops by the whole 4.56M-row map rewrite, DB **1,241MB -> 976MB** (freelist 0), with every logical number and query output identical (4,561,573 -> 109,746; 54,956 cross-context; exact=841,702; `references VehicleInfo` still 48). Determinism and every golden suite passed UNTOUCHED. Micro benches: `store_ingest` -3.0%; `normalize` +7.8% on the synthetic corpus -- the pathological zero-reuse case (20,000 globally-unique keys vs Autoware's 41.6x reuse); an initial +37.6% was traced to chunked batch reads using `prepare` instead of `prepare_cached` and fixed. Migration follow-up caught by measuring the migration itself, not just the code (513831a): migration 11 originally left the orphaned shards for the next update's GC, which runs AFTER the re-index has grown the file -- the freed 8.65M fact rows landed on the freelist (1,959MB file, 874MB free) instead of being reclaimed by the migration's own VACUUM. `DELETE FROM shards` inside the migration fixes it for everyone else; the already-migrated container database got a one-time manual VACUUM. True per-shard delta caching was evaluated and DEFERRED with numbers: the derived full recompute lands at ~10s, far under the 10s-30s bar the design review set for reconsidering; revisit only if a repository ~10x Autoware's row count appears.
38. RESOLVED 2026-08-16 (commit 7fb8a2d): two more instances of patterns this campaign already fixed twice, found by phase-timing the post-item-37 update (34.3s single-edit: registration 5.22s, validation 13.59s). (a) The shard-reuse loop paid one transaction plus ~8 queries per reused shard (2,591x) plus one `file_hash` point query per tracked file (~78k) -- the third occurrence of the per-item-round-trip class (items 25, 36). `Store::reuse_sessions_batch` resolves every previous shard and its counts in one join, reproduces `register_shard`'s running-offset assignment in Rust in the same pair order (pinned by a batch-vs-sequential equality test -- offset order is observable through virtual ids), and registers in one transaction; `Store::file_hashes` preloads the previous snapshot's hashes once; extractor-run records batch the same way. `materialize_cxx` batches maximal CONTIGUOUS Reuse runs because its Extract branch registers a shard inline mid-loop and interleaving is observable; `materialize_rust` batches all Reuse decisions since its Extract branch defers registration. (b) Validation built id `HashSet`s (6.78M evidence, 4.56M symbols) to answer existence, but every id family is dense 0..count by construction, so existence is now one range comparison against the family total from the AUTHORITATIVE source (`fact_counts` over `snapshot_shards`), guarded by a loaded-length-vs-total check so a truncated read cannot silently pass. Rule 8's per-fact loop collapsed to a per-shard check: since migration 7 `shard_batch` binds the build context as a per-shard constant, so a per-fact violation is unrepresentable once the per-shard check passes (the ingest-time FK test already documented it as unconstructable). An audit confirmed every corruption fixture uses out-of-range ids, so no violation message changed. MEASURED on Autoware single-edit: **34.3s -> 27.8s** (registration 5.22 -> 2.45s, extraction bucket 8.57 -> 5.85s, validation 13.59 -> 10.41s), with determinism, parallel-vs-serial byte equality, and every golden suite unchanged. Campaign cumulative for the single-edit update: 18min (pre-incremental) -> 1m06s (item 25) -> 34.3s (items 35-37) -> **27.8s**. Remaining floor, recorded for whoever continues: validation's 10.4s is now the full-table loads themselves (3.06M relations, 1.03M call sites, 6.78M evidence-projection rows) plus rule loops -- the next step there is ingest-time per-shard validation caching, deliberately NOT done in this pass because it changes WHEN violations surface (a design item, not a mechanical one); normalization's 10.6s is at its derived floor (2.65s scan + 4.56M-row aggregation); registration's remaining 2.45s is dominated by re-recording ~92k snapshot-scoped file rows per update.
39. RESOLVED 2026-08-16 (commit b9f7fff, user-directed): codekb-viz pivoted from a web query UI to a LIVE MONITOR of coding-agent queries. User decisions: memory-only retention (daemon ring buffer, 4096 events, dies with the daemon), live feed + investigation-chain views, and full replacement of the old query UI (search/impact/diff/neighborhood routes, their modules and the frontend deleted; the tiny_http shell, embedded-HTML pattern and dark theme survive). The daemon records every query tool call through one shared wrapper (tool, params, duration, outcome, result count, truncated, unresolved/empty-candidate counts, snapshot id, symbol argument, up to 100 result symbols); recording is guaranteed never to fail a query (absorbed into a documented counter -- the one sanctioned swallow, by design not scattered .ok()s); the monitor tools do not record themselves; connection ids are synthesized in the accept loop because rmcp exposes no MCP session identity, and they group one agent's investigation. Transport is streaming end to end: monitor_poll cursor long-poll (Notify-woken) daemon->viz, SSE viz->browser (capped 8 clients, keepalives, EventSource auto-reconnect resuming from the last cursor), with a synthetic daemon-restarted event after reconnects. The chain view links event B to the earlier event A whose result symbols contained B's symbol argument -- the callers->impact->explain trail an agent walks becomes a visible graph, and friction (errors, empty results, truncation, unresolved-heavy responses) is color-coded, turning the dashboard into a dogfooding instrument for exactly the wrong-answer/missing-capability loop CLAUDE.md's dogfooding rule prescribes. Verified live twice (backlog growth assertion; a real SSE capture during a codekb query). Update/lifecycle tools are deliberately unrecorded.
40. RESOLVED 2026-08-16 (commit 1ef3504; dogfooding, from item 39's blast-radius check): calls inside recursively-expanding macros were missing from the call graph. `query callers codekb_mcp::server::CodekbServer::new --include-candidates` reports the `serve_stdio` caller but NOT `daemon.rs`'s call inside `accept_loop`'s `select!` arm (grep-confirmed, and pre-existing -- reproduced on snapshots predating item 39's changes). Likely the ra-worker's body walker not attributing call sites inside that macro expansion back to the enclosing function; item 14's macro-provenance handling covers attribute macros, and `select!` is a function-like macro with heavy token manipulation. Needs a minimal repro fixture (a `tokio::select!`-shaped macro-with-arms, possibly without the tokio dependency if a local macro_rules! reproduces the expansion shape) before fixing; check whether other arm-taking macros (`futures::select!`, `matches!`-style) share the gap. This is a RECALL defect in the core call graph, so it outranks feature work by the campaign's own rules. FIXED: `handle_macro_call` expanded one level and scanned only for `CallExpr` with a plain path callee; `tokio::select!` is a recursive macro_rules whose first expansion still carries the user's arms inside a nested internal invocation. The expansion scan is now a recursive helper -- CallExpr as before, `MethodCallExpr` newly resolved via `resolve_method_call` (exact target only; trait-dispatch candidates inside expansions documented as future work), and nested `MacroCall` nodes expanded and recursed up to a documented `MAX_MACRO_EXPANSION_DEPTH = 16` backstop. New fixture `fixtures/rust/nested_macro_calls` reproduces the select! shape with a local two-step macro_rules (no tokio dependency; note macro_rules tries arms in written order, so the internal `@` arm must precede the catch-all), plus a method call through a macro and a deliberately infinitely-recursive macro pinning that the cap terminates cleanly. Both recovery tests proven to fail pre-fix (zero call sites). Self-repo acceptance after `update --full`: callers of `CodekbServer::new` now include `codekb_mcp::daemon::accept_loop` `dispatch=macro_generated`, plus two more select!-arm calls in the same loop. `declarative_macros` stays byte-identical.
41. RESOLVED 2026-08-16 (commit f351994; found verifying item 40's acceptance -- the query initially returned NOTHING even though the fixed facts were in the store): the on-disk call-graph cache was keyed by the numeric snapshot id alone, and snapshot ids are plain INTEGER PRIMARY KEYs that SQLite reissues once the highest row is garbage-collected -- so an `update --full` whose GC freed the previous snapshot's id handed that id to the new snapshot, and `graph-<id>.rmp` silently served the PREVIOUS snapshot's graph. Any id reuse after GC could serve a stale call graph with zero indication, independent of item 40. Fix: the cache header now carries the snapshot's millisecond-precision `created_at` as a fingerprint (format version bumped, all v1 files invalidated once); even a cache hit now performs one point metadata read -- the old "a hit never touches the store" property was exactly the defect. Regression test reproduces the full GC-then-reissue cycle (asserting the id really is reused, and that the two snapshots' graphs differ so staleness is detectable) and was proven to fail pre-fix.
42. RESOLVED 2026-08-16 (commit 31728aa, user-directed as groundwork for item 2's FFI association): first-class C language support. C TUs already extracted through the clang driver (Autoware's ~700 rosidl .c TUs, zero failures) but were labeled cxx. Design: **facts carry the precise language, stable keys keep the unification family** -- `Language::C` on `SymbolFact` (detected from clang `LangOptions`, not extension) while `StableSymbolKey.language` stays the c-family tag for both dialects, because a header shared by .c and .cpp TUs declares ONE symbol and splitting the key would break callers-of into two answers in mixed repos (§4.3's facts-not-keys principle; a driver test pins byte-identical stable keys with differing language fields across the two TU kinds). The audit found and fixed two real driver defects, both the same C++-only assumption: `classify_kind` matched only `CXXRecordDecl` (which does not exist in C mode) so **every C struct/union was silently dropped -- no symbol at all**; and `is_container_kind` gated the same way, dropping `Contains` edges from C structs to their fields. Both fixed via the `RecordDecl` base class. Item 33's type-position references then worked on C records unchanged. C's one dynamic-dispatch mechanism was measured, not built: an ops-struct call `o->read(x)` is `Unresolved(UnknownFunctionPointerTarget)` because `resolve_pointer_callee` only inspects a `DeclRefExpr` to a local with a visible initializer and `o->read` is a `MemberExpr`; the `c_function_pointers` fixture pins that as the honest current answer. FOLLOW-UP recorded here: ops-struct function-pointer resolution (collecting assignments of concrete functions to a struct field as a candidate set) would be the C analog of the C++ member-pointer candidate machinery -- worth its own measured pass if a real C target repository lands. New fixtures `c_basics` (functions, struct/enum/typedef, TU-local static, cross-TU extern unification, the mixed .c/.cpp header case) and `c_function_pointers`; `ExpectedSymbol` gained an optional per-symbol `language` assertion; docs/semantic-model.md gained a C coverage section. This makes item 2 (FFI ABI association) a thin layer: Rust `extern "C"` symbols linking by name onto now-solid C-family identities.
43. DONE 2026-08-17 (user-directed; all 7 stages landed, kernel acceptance achieved; three follow-up defects queued -- see the end of this record): the Linux kernel as the first pure-C real-scale target (fresh shallow clone, defconfig, clang-18 LLVM=-18 build, `gen_compile_commands.py` -> 3,089 TUs -- almost exactly Autoware's 2,592). Two findings within the first hour, one fixed and one architectural. FIXED (commit 5b27d82): every one of the 3,089 TUs failed at once with 'expected exactly one compiler job' -- the kernel's `gen_compile_commands.py` writes an absolute `file` field but ends the command string with the RELATIVE source path, so the driver's string-equality strip of the trailing source argument never matched, `FixedCompilationDatabase` appended its own absolute copy, and clang saw two inputs. Colcon emits both spellings identically, which is why 2,592 Autoware TUs never exposed it. Strip now compares resolved absolute paths; fixture `relative_command_source` pins the kernel's exact shape. ARCHITECTURAL LIMIT HIT (open, this item's real work): after the fix, the full index ran 37 minutes and the orchestrator process reached **54GB RSS** (on the 62GB machine, matching its recorded OOM history) and died with only 13MB ingested. Root cause is the `--repo-root` boundary meeting a monolithic in-repo header tree: every kernel TU includes enormous swaths of `include/`, ALL in-repo, so eager per-TU emission produces ~10^5 symbols per TU (vs ~10^3 on Autoware, whose heavy headers were EXTERNAL /opt/ros and got on-demand stubs). 8 concurrent driver batches buffered in the orchestrator exceed memory before ingest can drain, and even if it survived, ~3,089 x ~10^5 session symbols (~10^8, versus Autoware's 4.6M) is beyond the normalize/query design point. This is precisely the repository item 34's record predicted would 'finally make item 7's per-header dedup pay for itself'. Candidate paths, to be decided with the user: (a) a config-gated `cxx.header_facts = full | on-demand` policy applying the external-stub treatment to IN-REPO headers (on-demand emission when referenced, but unlike external stubs KEEPING definition spans since the files are readable) -- the same 49x-class volume cut that made Autoware viable, cheap to build, loses per-context enumeration of unreferenced header decls; (b) item 7's full per-header extraction dedup (header-content-keyed shared fact shards) -- the complete answer, a substantial design; (c) orchestrator backpressure (bounding in-flight batch memory) -- necessary hygiene regardless, but insufficient alone at 10^8 session symbols. Interim: kernel indexing is blocked on (a) or (b); the machine constraint (62GB, OOM history) forbids re-running the naive full index. USER DECIDED (b), the full per-header dedup. Design validated against live DBs and chosen over import-table relocatable shards: header-anchored facts become content-addressed BLOCK shards shared across contexts via registration multiplicity, with cross-group endpoints as same-stable-key declaration stubs (item 24's mechanism) so relations stay strictly intra-shard and zero relation readers change; the global stable_keys table is the universal import table; block hash = sha256 of raw group frame bytes (TU-independent by construction); blocks are interned insert-if-absent and die by the existing N-to-M GC -- no invalidation logic exists or is needed. Honest losses recorded in the plan file: synthesized session counts unchanged (~10^8 on kernel -- Stage 6 converts every O(session) materialization to physical-scan x multiplicity), stub+block duplicate sessions inflate representative_count, snapshot_shards becomes the next per-update write hotspot (~100-300MB on kernel, accepted, compression recorded as future work). STAGES LANDED: Stage 0 (60fd8b0) -- extraction memory bounded to one window via a pull-based CxxExtractionPipeline; byte-identical gate held, all parallel/serial equality tests unchanged. Stage 1 (f2e3f66) -- one context owns N ordered shards (migration 12); the implementer correctly widened the PRIMARY KEY itself, not just the audited UNIQUE clause, because the old (snapshot, shard) PK forbade the very sharing the design exists for; identity gate held (zero changes outside codekb-store, facts.rs/store.rs untouched). Stage 2 (43d970e) -- driver partitions facts into per-anchor-file groups with group-local dense ids and cross-group stubs, as a pure post-processing pass leaving extractor.cpp untouched; protocol v2 gains FactsGroup; norm-level before/after was byte-identical on five of six surfaces with the sixth differing by exactly one stub-attributable session; no golden re-blessed. Stage 3 (61c588d) -- content-hash interning with streaming drop landed, WITH A CORRECTED DESIGN PREMISE found empirically: the plan asserted block hashes could be sha256 of raw frame bytes ('TU-independent by construction'), but every fact carries a per-TU build_context field, so raw-byte hashing yielded 0% reuse; the hash is computed over a canonical re-encoding with build_context zeroed (the per-TU context lives in the REGISTRATION, not the shared bytes). Sharing proven at update level: 3 TUs x 2 shared headers = 5 physical shards not 9, same-window duplicates resolve to one block, changed headers intern new hashes with old blocks dying by GC, parallel stays byte-equal to serial. Stage 4 (e8fe3ee) -- incremental block-list reuse verified-and-pinned: six new update-level tests confirmed the Stage 1/3 machinery already handled every incremental case with NO production change needed (no-change short-circuit under multi-shard contexts, header edit flips only including TUs to Extract while the unchanged header's block hash-hits, source-only edits rewrite only that TU's main shard, mixed Reuse/Extract windows equal a fresh full reindex, incremental lifecycle logically equal to --full with only physical shard ids differing), PLUS one real defect found dogfooding on Autoware and invisible to fixtures lacking relations in shared headers: grouped_shard_counts joined snapshot_shards directly, so a block registered under N contexts had its relations/call-target counts fanned out N times and reuse_sessions_batch compounded the inflation on every reusing pair -- display/statistics only (UpdateSummary::cxx_facts reported 44.1M vs true 8.2M on a single-edit update, 5.4x; no fact data duplicated or lost, offset arithmetic reads stored per-shard scalars), fixed by DISTINCT-scoping the join with a regression test proven failing on the old query. AUTOWARE REGRESSION RE-RUN (the design's first real-scale validation): full reindex 24m33s (in the pre-dedup band), DB 3,466MB -> 803MB (-76.8%), physical symbol rows -25.5% (4.56M -> 3.40M) -- sharing is real but bounded by the ~577 compile-flag classes (item 30's colcon per-package -D differences), since canonical hashing rightly zeroes only build_context and different flags legitimately produce different facts; blocks interned 7,757 / reused 21,733 (2.8x); 0 violations; references/callers query shapes correct; eval labels 1.000/1.000/1.000 (the strongest correctness gate). HONEST TIMING REGRESSION, consciously accepted: no-change update 1.4s -> 2.5-2.8s, single-edit 27.8s -> 33.1s -- Reuse now registers ~12.4 ordered shards per context instead of 1; expected to improve or be optimized under Stage 6's physical-scan conversion, and is FOLLOW-UP WORK if it persists after Stage 6. Stage 5 (b0709fc) -- audit found validation and GC ALREADY N:M-correct (every rule loads per registration, the intended per-context semantics; rule 8 was already per-shard; GC survives on any snapshot_shards reference), so the stage reduced to empirical pinning with zero production changes: a violation in a shared shard reports once per registration (2x, distinct virtual ids; 1x solo), rule 8 never fires from sharing alone, a clean shared shard passes verify_family_total against virtual (multiplicity-doubled) fact_counts, and GC reclaims a shard shared 2-contexts-in-A + 1-context-in-B only after BOTH snapshots are gone (A collected first). REMAINING: Stage 6 scale adaptation (the 10^8 wall; design fixed: norm-keyed aggregations scan distinct shards once since all registrations of a row share one stable key; session-visible surfaces become physical rows + registration-offset binary search + expansion at emit time; counts become physical x multiplicity; blast radius verified with codekb query callers -- consumers are normalize/logic/graph/query/validate PLUS codekb-bench eval and codekb-context DefinitionIndex on session_placements; sub-stages 6a store distinct-shard API, 6b normalize, 6c logic+graph, 6d query surface, 6e validate, 6f counting-allocator scale proof + dead-reader removal + Autoware re-run; goldens byte-identical throughout, no re-bless; also revisit the Stage 4 incremental timing regression and the -25.5%-vs-hoped symbol drop). 6a LANDED (96aa091): distinct_shard_groups + nine shard-local physical readers, build_context stamped by parameter so row types are reused verbatim, old bulk readers reimplemented on top (one SQL statement per family), ten equivalence tests. 6b LANDED (3e29c92): normalization aggregates fold each physical row once with observe_n(multiplicity) -- argmin equals the min-offset registration since rank/no_def are identical across registrations -- and the dense O(virtual) symbol_to_norm Vec became store-provided SymbolNormResolver (per-shard norm vectors + registration binary search); widening decides per physical call site and expands rows/counters per registration at emit; all counts bit-identical, goldens unchanged. 6c LANDED (0b39e2a): load_inputs single-scans distinct shards into norm-keyed sets (registration-invariant); load_call_graph scans physically but still EXPANDS one CallEdge per registration because edges genuinely carry per-registration virtual call_site/evidence/build_context -- SQL cost is now O(physical) but graph MEMORY remains O(synthesized edges); HONEST OPEN RISK: on the kernel, call sites inside widely-shared headers could make the expanded edge list alone fatal (~10^8 records) -- to be MEASURED at Stage 7 (graph builds lazily at query time, not during update), and if fatal the fix is a compressed physical-edge graph with expansion at witness/report time (new sub-stage, recorded here so it is a decision, not a surprise). 6d LANDED (7464acf): QueryService's dense virtual-indexed structures became PlacementIndex (physical placements per distinct shard + registration table binary search; the physical reader's placeholder build_context is structurally unreachable -- rows convert immediately to a PhysicalPlacement type with NO context field, and the real context is stamped from the resolved registration at lookup) + SymbolNormResolver + a physical norm->(shard,local) map expanded lazily per queried norm (sorted ascending virtual id = the old vector order); the four relation indexes are norm-keyed sets, single-scanned; scan_call_sites decides per physical call site and expands per registration; codekb-context DefinitionIndex and codekb-bench collect_candidates batch-fetch canonical symbols only; four oracle equivalence tests; query_open +7.4% locally (win only shows on block-heavy snapshots). 6e LANDED (e27a498): validation loads each distinct shard's rows once; metrics = physical x multiplicity (pass 1); rules re-run per registration over CACHED rows in symbol_offset order (pass 2), structurally isomorphic to the old iteration so violation order and Stage 5's per-registration reporting contract hold by construction -- the sort-key alternative was REJECTED because rule 2's order would depend on SQLite's lexicographic ORDER BY over RelationKind's serde strings (fragile); rule 10 gained the one needed cross-shard structure (CallSiteResolver, O(registrations), no store round trip); FLAGGED TRADEOFF: rule-evaluation CPU stays O(physical x multiplicity) though store reads and memory are O(physical + registrations) -- measure at Stage 7, optimize rules to decide-physically only if kernel-scale validation time demands it. 6f LANDED (8136903): counting-allocator scale test (one shard x 2,000 registrations = 10^7 synthesized sessions from 5,000 physical rows) proves the bounds deterministically -- normalize peaks at 4.75 MiB (O(synthesized) counterfactual: 40 MB for the old dense vec alone), validate at 5.82 MiB (was 480 MB), QueryService::open+get_symbol at 75.5 MiB (old dense placements alone: 360 MB; the call-site indexes are the one documented per-registration exception, doc comment corrected from its overclaim); the nine legacy O(synthesized) readers carry explicit memory warnings and have zero production callers (verified by grep AND codekb query callers); graph stays the recorded open risk. AUTOWARE RE-RUN from acb5cf6: full 24m08s / peak RSS 1,311MB / DB 803MB / blocks 7,757 interned + 21,733 reused (EXACT match with Stage 4) / 0 violations / labels 1.000^3 / query shapes identical; single-edit 28.7s -- the Stage 4 timing regression (33.1s) is essentially recovered to the 27.8s pre-dedup baseline; no-change 2.64s (still above the 1.4s pre-dedup baseline, accepted: it buys the -76.8% DB and the kernel path); single-edit peak RSS 920MB vs the 1,212MB pre-dedup record. REMAINING: Stage 7 kernel acceptance (defconfig full index, jobs<=8, must complete <62GB; record blocks interned, physical vs synthesized counts, DB, peak RSS, update timings; graph-query spot checks will MEASURE the CallEdge expansion risk; mini ground-truth label spot checks). STAGE 7 FIRST ATTEMPT FINDING, FIXED (ad691e6): the first kernel run held memory perfectly (455MB orchestrator, 1.4GB process-tree peak -- the 54GB wall is GONE) but ingest throttled to ~4 TUs/minute (12+ hour projection) because register_shard computed EVERY registration's offsets with a MAX(offset+count) full scan+join over all snapshot_shards rows -- O(R^2) total, ~520 block registrations per kernel TU rescanning up to ~1.6M rows; Autoware's 32k registrations never exposed it (fourth recurrence of the per-item-store-work-in-a-loop defect class: items 25, 36, 38). Fixed with (a) next_registration_offsets: one index-backed lexicographically-greatest-row read, equivalent to the MAX formula by the lockstep-offset chain argument, count-column tie-break for zero-count shards pinned by a dedicated test; (b) register_existing_blocks: a run of known block hashes registers in ONE transaction with the high-water read done once and advanced in Rust, atomic on unknown-hash, order-preserving. Rerun rate ~13-28 TUs/minute (6x+, stable not quadratic) MEASURED UNDER HEAVY CPU CONTENTION from unrelated user jobs; the remaining per-TU cost is orchestrator CPU (single core pegged) with extraction fully drained -- prime suspect is the canonical re-encode + sha256 of every incoming group frame (known or not), recorded as the NEXT ingest optimization target (profiling blocked on this machine: perf_event_paranoid=4, ptrace_scope=1). SECOND ATTEMPT FINDING, FIXED (86f2fcc): the rerun degraded again past ~800 TUs (16 -> 3.3 TUs/min) -- EXPLAIN QUERY PLAN showed the fixed query's ORDER BY offsets...counts... LIMIT 1 form builds a TEMP B-TREE over ALL registrations per call (measured 0.4s at 430k rows; kernel TUs still intern ~20 new blocks each past TU 800, so ~40 high-water reads/TU = ~16s/TU of re-sorting); replaced with two index-backed steps (MAX(symbol_offset) off the migration-12 index, then the tiny tie set at that offset resolved in Rust as the lexicographic (offsets...,counts...) max -- the last registration always sits in that set since symbol_offset is non-decreasing); measured ~70us on the same live DB, ~5,700x. STAGE 7 ACCEPTED (third run): kernel defconfig FULL INDEX COMPLETED in 39m25s wall at 8.87GB peak RSS with jobs 8, measured while unrelated user jobs saturated 7 of 15 cores -- against the pre-dedup baseline of dying at 54GB RSS after 37 minutes with 13MB ingested. Numbers: 162,922,909 synthesized session symbols (the projected 10^8 wall) -> 555,598 norm identities, normalization 94s and validation 109s AT THAT SCALE (stage 6's physical-scan x multiplicity design proven; the 6e CPU tradeoff is a non-issue in practice), 0 violations; physical rows symbols 26.2M / relations 22.2M / call_sites 4.5M / evidence 40.8M vs 2,014,115 registrations of 89,577 physical shards; blocks 86,488 interned / 1,924,538 reused (22x sharing); DB 6.65GB; extraction rate ~85 TUs/min sustained; 71/3,089 TUs failed honestly (clang-18 parse errors on GCC-specific constructs, reported in coverage on the first snapshot). CallEdge-expansion risk MEASURED, survivable: 22.1M synthesized call sites expand into a daemon QueryService of 8.1GB RSS; first query (graph build) 95s cold, warm queries instant; compressed physical-edge graph remains future work, not a blocker. Correctness spot-checked by hand against kernel sources: callers of mutex_lock (call site drivers/acpi/device_pm.c:855, definition kernel/locking/mutex.c:314) and msleep (call site block/blk-mq.c:586, definition kernel/time/sleep_timeout.c:313) all exact. HONEST INCREMENTAL NUMBERS AND THREE FOLLOW-UP DEFECTS FOUND DOGFOODING THE ACCEPTANCE: no-change update 11m58s and single-edit 12m15s at ~8.4GB RSS (dominated by re-registering ~2M snapshot_shards rows for 3,018 reused contexts plus re-running normalize+validate at 10^8 scale; the seconds-class short-circuit never fires because failed contexts exist) -- (DEFECT-A, unknowns-stay-visible violation: after any reuse cycle the 71 failed contexts VANISH from accounting -- snapshots 2/3 hold zero failed extractor_runs rows and coverage reports failed_contexts:0 while indexed_contexts is 3,018 of 3,089; the failed contexts are silently unindexed with no visible trace); (DEFECT-B, display: single-edit update reports 'C++ facts ingested: 296,801,418' against a true ~53M -- a kernel-multiplicity counting inflation on the reuse path, same family as Stage 4's grouped_shard_counts fix); (DEFECT-C, performance semantics: the no-change snapshot-level short-circuit requires zero failed contexts, so a tree with ANY persistently-failing TU pays the full ~12min re-registration + normalize + validate cycle every update -- needs a failed-context retry policy with backoff plus short-circuit that tolerates known-failed contexts, likely combined with snapshot_shards registration compression already recorded). DEFECT RESOLUTIONS (same day): DEFECT-B FIXED (c8d947b) -- the per-pair ReuseStats were individually correct but summing them across pairs counted a shared BLOCK shard once per reusing context (~22x on the kernel); UpdateSummary::cxx_facts/rust_facts now come from Store::language_fact_total, one DISTINCT-physical-shard sum against the finished snapshot per language, so reuse and extract paths report the same quantity (regression test proven failing pre-fix); verified on the kernel: incremental updates now print 52,827,203 (~= the full run's 52.9M). DEFECT-A ROOT CAUSE REVISED, CLOSED (762083a): the 71 perpetually-failing contexts were ASSEMBLY (.S) entries the kernel's gen_compile_commands.py emits; discovery now excludes assembler sources (.S/.s/.sx/.asm) via the existing excluded_target_kinds mechanism (coverage honestly reports kind "assembly"), and a new visibility invariant (ensure_cxx_extraction_visibility) synthesizes a diagnostic Failed run for ANY Extract-decided context that would otherwise end an update with no recorded run, with a WARNING counter. The reported vanishing-run mechanism itself did NOT reproduce in isolation at any scale (unit repro up to 60 .c + 71 .S contexts always recorded retry failures correctly), and one kernel runless context was a plain .c -- the kernel observations were very plausibly contaminated by DEFECT-D below, which ran concurrently with every incremental measurement. DEFECT-C RESOLVED IN PRACTICE on the kernel by the assembly exclusion: after one migration update re-registers the reduced context set, a no-change kernel update prints 'Snapshot 7 remains active (no changes detected)' in 37.5s (was 12min; the residual cost is stat-checking ~4.26M tracked file entries -- a future optimization lever, not a correctness issue); the general failed-context retry-backoff policy is deferred until a repository shows persistent REAL (non-assembly) failures. DEFECT-D (investigated 2026-08-18, RE-SCOPED to monitored-unattributed-one-off): a `codekb update --jobs 8` process against the kernel repo was once found busy-spinning at 100% single-threaded user CPU 4+ hours after its results were delivered (state R, ~15,000s utime, update-lock fd held, empty /proc syscall = user-space loop); attribution was impossible (perf_event_paranoid=4, ptrace_scope=1) and it was killed. INVESTIGATION: (1) full exit-path code audit found NO spin shapes -- the extraction pipeline blocks on join/recv_timeout(120s) with EOF-safe frame reads, post-summary paths are linear, the update lock is a one-shot blocking flock, the daemon-delegated poll loop sleeps 300ms, and no try_recv/spin_loop/sleepless polling exists in production code; (2) a six-scenario perturbation matrix on a 50-TU repro repo (baseline; drivers SIGKILLed mid-extraction; update orphaned by killing its parent shell + /usr/bin/time; two concurrent updates; daemon killed mid-run; drivers-killed+orphaned combined) reproduced NOTHING -- every process exited promptly with zero leftovers (the daemon-DELEGATION kill variant fell back to direct mode in the harness and was not exercised locally, but the audit shows its poll loop propagates RPC errors, and the original kernel run 1's delegated client+daemon pair was killed live without residue); the incident was contemporaneous with external pkills of sibling runs' drivers and a killed parent script, so a harness-orphaning interaction remains the leading (unproven) explanation. HARDENING LANDED (f4568a3): opt-in CODEKB_BACKTRACE_ON_SIGUSR1 handler in every codekb process (raw sigaction + Backtrace::force_capture to stderr, documented diagnostic-only async-signal-safety violation) so a future occurrence is attributable in seconds despite the blocked perf/ptrace; liveness regression tests pin that an instantly-failing fake driver fails the update promptly and a forever-sleeping fake driver is KILLED at DriverConfig.timeout with no surviving child (kill-on-timeout audited already-correct); the kernel-run harness script now setsids its whole process group. Noted, unchanged by design: a driver-level crash/timeout fails the WHOLE update (snapshot demoted) per run_cxx_driver_window's documented contract. FUZZING (6540a56, user-directed): the corrupt-frame-decode-loop hypothesis was attacked directly with cargo-fuzz -- frame_stream (ExtractorSession::next_event_with_payload over raw byte streams) and message_decode (ExtractorMessage payloads + canonical_group_content_hash round-trip), seeded from writer-API-generated valid frames, run with -timeout=5 (catches long-loop inputs, the DEFECT-D class) and rss caps: ~68.75M executions, ZERO crashes/timeouts/OOMs -- MAX_FRAME_LEN's pre-allocation cap plus rmp_serde's bounded decoding hold, substantially weakening the corrupt-frame hypothesis. The fuzz/ crate is workspace-excluded (normal gates untouched) and documented in fuzz/README.md for future sessions. Monitoring continues; reopen on recurrence with a SIGUSR1 stack. ALSO RECORDED: the 'C++ semantic extraction skipped: codekb-clang-driver not found (extraction is optional until the driver is packaged)' soft-skip has outgrown its early-phase rationale -- with Extract-decided contexts present it silently degrades an update to reuse-only and bypasses even the new visibility invariant (which is gated on driver presence); it should hard-fail or record per-context Failed runs. RESOLVED for C++ (0a24379): ensure_cxx_extraction_visibility now runs unconditionally with a driver_available flag -- driver-missing contexts get "codekb-clang-driver not found; extraction required but unavailable" Failed runs, a cxx_extraction_unavailable_contexts counter, and a WARNING summary line; the old "optional until packaged" quiet path survives only when nothing needed extraction. RESOLVED for Rust too (cc9f07b): ensure_rust_extraction_visibility mirrors the C++ invariant exactly (both the worker-missing and internal-defect halves, new rust_extraction_unavailable_contexts / rust_missing_extraction_jobs counters, WARNING lines); the old quiet-contract test was rewritten to the new contract with a second-update variant and an idempotent internal-defect unit test. Both languages now structurally cannot end an update with a planned-but-runless context.

44. DONE 2026-08-18: C ops-struct function-pointer candidate resolution (item 42's recorded follow-up, activated by the kernel landing) -- calls through struct function-pointer fields (o->read(x)) now answer callers/paths queries with derived May candidates. THREE STAGES: FP-1 (46a69e8) driver+schema -- new RelationKind::BindsFunctionPointer (TEXT-encoded, no protocol bump; subject = fp field symbol, object = bound function) emitted from initializer lists (designated AND positional, recursing nested records/arrays -- the kernel's static ops-table pattern; clang trap found empirically: designated InitListExprs reach the visitor in SYNTACTIC form only, redirected via getSemanticForm()) and explicit assignments; unresolved MemberExpr fp calls carry declared_target = the field symbol (rule 6 intact: zero call_targets rows); relation_kind_name's silent "contains" fallback replaced with report_fatal_error. FP-2 (28d2beb) merge-time widening -- the overrides-graph relation scan also builds field-norm -> bound-function-norms; each Unresolved(UnknownFunctionPointerTarget) site with a declared field target gets widened_call_targets rows (new EdgeProvenance::FunctionPointerBinding) + effective_completeness = CandidateCompleteness::Unknown (the schema's "no completeness statement can be made" -- exactly the open-world semantics; base stays Unresolved); validation rule 10 gained the documented carve-out (Unknown only, that failure reason only); widened fp sites leave the unresolved frontier while binding-less fields stay (absence vs incompleteness preserved); graph/query traverse the May edges like cross-context ones. FP-3 kernel + Autoware measurement: kernel snapshot 9 -- 82,959 call sites widened with 374,190 May targets (32.6% of the 254,812 unresolved sites; ~4.5 candidates/site), 0 violations, 33m33s / 8.9GB; hand-verified against kernel sources: callers of ext4_file_read_iter now include __kernel_read (fs/read_write.c:532 = file->f_op->read_iter(...)), aio_read, copy_splice_read, io_uring's io_iter_do_read (io_uring/rw.c:840), loop's lo_rw_aio -- all real, all may/function_pointer_binding. Autoware: labels 1.000^3 PASS, 0 violations, base counts byte-identical to pre-FP, blocks 7,757/21,733 exact; widening 1,525 sites / 352,583 targets (avg ~231 candidates/site: heavily-bound callback fields produce large honest fan-outs -- candidate paging/caps remain recorded future work). THREE DEFECTS FOUND AND FIXED ALONG THE WAY, each caught by dogfooding the measurement: (a) ddcc6a4 -- FP-1 shipped without bumping kExtractorVersion, so an already-indexed repo said "no changes detected" and reused pre-FP facts (BUMP THIS rule now documented on the constant with this incident); (b) bdb84f0 -- deeper: the decide loop COPIED extractor_version forward but never COMPARED it to the installed extractor, so an upgraded driver could never refresh any index; both extractors gained --print-extractor-version, update probes once, find_reusable_shard invalidates on mismatch ("extractor version changed (prev -> current)"), compute_unchanged_snapshot refuses to short-circuit on mismatch, per-language scoping, missing-binary probe = no comparison; (c) 3a3e0cd -- the kernel FP reindex FAILED ATOMICALLY (snapshot 8, 8,771 rule-10 violations, previous snapshot untouched -- the validation layer catching a scale-only bug exactly as designed): every virtual-id resolver (CallSiteResolver, SymbolNormResolver, PlacementIndex) flattened registrations GROUP-major and sorted by one family's offset alone, so a later group's zero-count registration could shadow the covering entry within an offset tie (kernel shape: a 10-call-site block registered 1,010 times shadowed at offset 6168); fixed uniformly by adding the family count to the sort key (the at-most-one covering entry sorts last in its tie), locate_symbol/symbols_by_id audited safe with the reasoning pinned in tests, three regression fixtures reproduce the exact tie shape with pre-fix failures including the kernel's exact violation message.
45. DONE 2026-08-20 (user-directed): formal models of the two invariant-dense areas, committed under specs/ (5545f2e). TLA+ (specs/tla/, TLC via tools/tla2tools.jar -- documented, not committed): SnapshotLifecycle covers the 8-state lifecycle with crash-at-any-point, orphan recovery, stale promotion, GC cascade + shard refcounting, atomic activation, snapshot-id REUSE, and the (id, created_at) reader fingerprint; safety I1-I5 exhaustive (6.6M states / 2.6M distinct), liveness L1 (662k states), and a naive id-only-fingerprint variant that TLC correctly REFUTES -- the formal reproduction of item 41's stale-graph-cache bug. SPIN (specs/spin/): the registration-offsets writer/resolver duality DID NOT FIT TLC (>1 day unfinished; an intermediate reduced-but-unhidden model stored 1.4e8 states into an 8GB MEMLIM cap), and was ported to Promela per user direction with the state reductions documented in the README (single sequential process = no interleavings, d_step-internal computation, hidden scratch + per-step-zeroed locals -- residual scratch values were splitting otherwise-identical states -- canonical shard names, bug-shape-derived bounds MAXR=4/counts 0..2/deletes<=2): exhaustive in seconds, 361,896 states, errors: 0 for O1 (lexicographic high-water == per-family MAX(offset+count), including under deletions -- the subset-safety doc claim now machine-checked), O2 (interval disjointness), O3 (resolver total correctness). Teeth proven: -DRESOLVER_NO_TIEBREAK reproduces 3a3e0cd's group-major offset-tie shadowing (O3 counterexample, 12,668 states) and -DWRITER_NO_TIEBREAK reproduces the pre-86f2fcc arbitrary-tie-pick hazard (O1 counterexample, 65 states); a first encoding of the writer variant (last-tied-row) produced NO counterexample and was itself instructive -- last-in-table-order IS the chronologically-last row and therefore correct, so the dangerous arbitrary pick had to be encoded as first-tied. MEMLIM=8192 caps pan so state-space mistakes abort instead of OOMing the host. Process note: the TLA+ authoring agent stalled >24h on the intractable offsets check; the lifecycle results were re-verified directly and the offsets model was rebuilt in SPIN from scratch in-session.
46. RESOLVED 2026-08-20 (dogfooding, user-reported from a live `codekb serve --viz` session): the viz dashboard's three defects were all real and all fixed with regression tests. (1) The live feed was flooded by a `knowledge_base_status` row every 15s: the dashboard's own `/api/status` poll called the *recorded* `knowledge_base_status` tool, violating the dashboard-must-not-observe-itself rule that `monitor_poll`/`monitor_status` already encode -- fixed by adding the unrecorded `monitor_knowledge_base_status` variant (same payload) and pointing `DaemonLink` at it; agents' own `knowledge_base_status` calls stay in the feed. (2)+(3) The banner stuck at "connecting..." after reload and the feed never updating without a reload shared one root cause: SSE via `tiny_http::Request::respond` NEVER WORKED -- tiny_http flushes a streaming response exactly once, after the body reader reaches EOF (i.e. when the stream ends), behind a 1KiB connection BufWriter, so neither the response head nor any event reached the browser until ~1KiB (~18min of 14-byte keepalives) accumulated; reloads only *appeared* to refresh because `/api/backlog` is a plain Content-Length response. Fixed by bypassing `respond` entirely: `Request::into_writer()`, a hand-written close-delimited `text/event-stream` head, and a write+flush-per-chunk loop (also shrinks dead-tab slot reclamation from ~18min to one keepalive interval, protecting MAX_SSE_CLIENTS). Frontend now also tears down and re-creates its EventSource on error so reconnects carry the current cursor instead of EventSource's stale built-in retry URL (duplicate-replay hygiene). Regression tests: `codekb-viz` crate test drives a raw-TCP `GET /api/stream` against a bound server and asserts head+event arrive within a deadline (fails against the old buffered path); the codekb-mcp daemon monitor test now also asserts `monitor_knowledge_base_status` answers the kb payload without recording itself. Lesson recorded: any streaming response through tiny_http must use the raw writer -- `respond()` is buffer-until-EOF by design.
53. RESOLVED 2026-09-02 (user-directed, item 0's "normalization ~117s / validation ~158-173s are the natural next targets"): a kernel single-file update's normalize+validate cost 251.5s -> 156.5s (-38%): normalization 145.4s -> 71.5s (-51%), validation 106.1s -> 85.0s (-20%). Every reported number is from the same measurement surface this item added.
   STAGE 1, INSTRUMENTATION (permanent, item 48's discipline): neither crate had any internal timing -- one opaque `"normalization"` / `"validation"` phase bucket each. Added `NormalizeTimings` (8 stages) and `ValidateTimings` (21: the whole-snapshot bulk loads, Pass 1's six per-shard readers, Pass 1's scan, the registration flatten, all 11 rules, and both resolver builds), reported as their own phase-timing lines by `codekb update`. Design note learned the hard way: the timings must NOT live inside `NormalizeStats` -- that struct's own equality IS this crate's determinism contract (`normalization_is_deterministic_across_identically_built_snapshots`), and wall time is the one thing legitimately different between two identical runs, so `normalize_snapshot` returns `(NormalizeStats, NormalizeTimings)`.
   STAGE 2, MEASUREMENT REFUTED THE PRE-IDENTIFIED CANDIDATE. The plan's strong a-priori suspect was validation's Pass 2 re-applying shard-local rules once per REGISTRATION (22.5x multiplicity on the kernel: 2,011,502 registrations over 89,464 distinct shards). Measured: ALL SEVEN of those rules together are 5.5s of validation's 106s -- ~5%. The real costs were reads and writes: normalize `write norm tables` 50.6s, `widen candidate sets` 37.5s, `shard symbol reads` 20.9s, `reconcile files` 10.7s; validate Pass 1's six per-shard reads 50.3s, `bulk reads` 28.5s, `rule norm_map_complete` 14.2s.
   STAGE 3, THREE FIXES, ALL THE SAME DEFECT CLASS -- rows expanded per REGISTRATION and materialized when only a COUNT is used (the DEFECT-B / item 51 shape):
   (a) `norm_files` DROPPED (migration 15). It held one reconciled `(fact_file_id -> file_id)` row per VIRTUAL fact-file id: 4,784,595 rows on the kernel against 1,205,610 physical `fact_files` rows, rewritten row by row every update. `Store::norm_files`' only callers were this workspace's own tests; the table appears nowhere in plan/codekb.md or docs/semantic-model.md. The reconciliation stays (its matched/unmatched counts ARE reported); only the table is gone -- exactly migration 11's move for `norm_symbol_map` (item 37). Measured: `write norm tables` 50.6s -> 9.6s (-81%). UNLIKE migrations 7/10/11/12/14 this one is NON-DESTRUCTIVE: dropping an unreferenced table cannot invalidate a snapshot, so existing kernel/Autoware indexes keep working with no re-extract (pinned by a test asserting the snapshot SURVIVES the 14->15 upgrade).
   (b) validation stopped bulk-loading `fact_files`/`fact_types`. It built 4,784,595 `FileFact`s (each with an owned path) purely to take `.len()` for a cross-check against `Store::fact_counts`; the old comment's assumption that "their size is bounded by the number of distinct files/types" was simply wrong at kernel scale, since both readers expand per registration. New `Store::fact_file_row_count`/`fact_type_row_count` answer with one indexed `COUNT(*)`, so the SAME stored-count-vs-actual-rows invariant is still checked. Measured: `bulk reads` 28.5s -> 10.6s (-63%).
   (c) `reconcile_files` counts over PHYSICAL rows x multiplicity (new `Store::all_shard_fact_files`, 1,205,610 rows) instead of the registration-expanded 4,784,595. Measured: 10.7s -> 3.9s (-64%); the reported counters are byte-identical (4,258,289 matched / 526,306 unmatched).
   EQUIVALENCE, on real data, across all three measurement runs: 162,736,462 session symbols -> 554,717 identities, 362,790 cross-context, files matched 4,258,289/526,306, validation 0 violations with exact=21,865,835 / unresolved=254,812, "Shards reused: 3017 extracted: 1". Gates: workspace tests (ra-worker excluded), clippy -D warnings, fmt, doc all clean; store tests 118/118 including the new migration-15 upgrade test.
   REMAINING, now measured rather than guessed (recorded in item 0): normalize `widen candidate sets` 21.9s and `shard symbol reads` 19.4s; validate's per-shard reads (`read evidence` 20.2s, `read symbols` 11.8s, `read relations` ~8s -- 89,464 shards x 6 queries, ~52.9M rows decoded into Rust) and `rule norm_map_complete` 11.9s. The per-shard read fan-out is the biggest remaining lever in both crates; the referential-integrity rules it feeds are all expressible as indexed SQL anti-joins, which would avoid decoding the rows at all.
52. RESOLVED 2026-08-21 (user-approved design; item 0's registration-volume follow-up, second pass): registration compression. Item 51 left the kernel single-file update's registration bucket at ~39.7s whose ~30s floor was the ROW VOLUME itself (~1.86M `snapshot_shards` rows re-registered per update, b-tree + FK bound). Two designs were worked up in parallel (per-context BLOB vs interned segment lists) and the user chose INTERNED SEGMENTS -- everything stays SQL, no new "a context's registrations must be contiguous" constraint, transaction granularity unchanged. MEASURED on the kernel: single-file update registration bucket 39.7s -> **3.94s (-90%)** in the steady state (the whole "cxx extraction" bucket 39.99s -> 12.32s), no-change update 4.97s wall, snapshot_shards rows ~2M -> **3,019 segment rows** (plus 3,019 interned lists whose 2,011,502 entry rows are written once and shared across snapshots: 60MB of entries + 35MB of index, total DB 6.53GB vs the pre-52 6.65GB). EQUIVALENCE on real data is exact: the full re-extract reproduces 52,941,252 C++ facts, 86,446 blocks interned / 1,922,038 reused, 162,736,462 session symbols -> 554,717 identities, and validation 0 violations with byte-identical exact=21,865,835 / unresolved=254,812; item 44's `f_op->read_iter` May-candidate query still returns its 16 candidates.
   Schema (migration 14, destructive per migrations 7/10/11/12 + item 37's VACUUM-inside-the-migration lesson): `registration_lists` content-addressed by the sha256 of the ORDERED shard-id sequence (sound because `shards.id` is AUTOINCREMENT and shard rows are immutable, so equal id sequences imply equal count sequences; counts deliberately NOT hashed), `registration_list_entries` (position, shard, five per-family PREFIX sums computed once at intern time), `snapshot_registrations` (one SEGMENT per (snapshot, context, seq) with five BASE offsets, five END offsets, and a list reference), plus a compatibility `snapshot_shards` VIEW deriving the old row shape for tests. SEGMENTS rather than one finalized row per context are what makes this fit the store's real shape: a context's registrations arrive across MULTIPLE self-committing transactions (main group, then each block run), so there is no "finalize" moment; each store call appends one segment, and the reuse path writes ONE consolidated segment per context at seq=0 (a multi-segment context self-consolidates the first time it is reused -- measured as a ONE-TIME 31.76s spike on the first single-file update after a full index, then 3.94s forever after).
   REGRESSION FOUND AND FIXED MID-IMPLEMENTATION, worth recording as the item's main lesson: the first cut replaced `next_registration_offsets` with a per-family `MAX(base + total)` aggregate over the snapshot's segments, on the assumption that segment counts stay ~3k (the reuse steady state). THEY DO NOT during a FULL index: every newly-interned block shard is its own segment, so the count reaches ~92k+ (165,311 measured mid-run), and scanning them once per registration is quadratic -- the user noticed a kernel re-index still running at 2h33m and it was killed. This is the SAME O(R^2) trap item 43 Stage 7 already fixed for the pre-52 schema, re-introduced by deleting its index-backed two-step read. The fix restores that shape at segment granularity: each segment stores its END vector (`base + list total`) as plain columns with an index on `(snapshot_id, end_symbol_offset)`, and the high water is `MAX(end_symbol_offset)` off that index plus the tiny tie set resolved lexicographically in Rust. Generalizable rule: any per-registration read must be index-backed against the FULL-INDEX row count, never the incremental one.
   Readers rewritten over the compressed tables (`snapshot_shard_entries` -> segments JOIN entries ORDER BY (base, seq, position); `locate_symbol`/`locate_call_site` -> `locate_in_family`'s two-step segment-range then entry-prefix probe, whose "last entry by (prefix, position) at or below" rule IS the resolvers' (offset,count) rule; `fact_counts`/`distinct_shard_count`/`language_fact_total`/`count_shard_scoped`/`registered_shard_build_contexts`/`resolve_shard_opt`/`all_shard_file_paths`); production SQL never reads the view. GC is now two-level and ORDER-SENSITIVE (lists unreferenced by segments first, then shards unreferenced by the already-filtered entries).
   FORMAL MODELS both updated and re-run as the completion gate. SPIN: reworked to segments -- writer = lexicographic max of the stored END vectors, ground truth = MAX(offset+count) over DERIVED rows (a NON-trivial equality: it holds only because a list's stored total equals the sum of its entries' counts), O2/O3 over derived rows; base 411,284 states errors 0, `-DRESOLVER_NO_TIEBREAK` fails O3 after 2,032 states (new reachable shape: register a shard, then a later-interned zero-count shard, then a segment re-sharing the first list at the same offset), `-DWRITER_NO_TIEBREAK` fails O1 after 110 states. TLA+: new `listEntries` variable, `RegisterSegment`/`ReuseSegment` actions, two-level `CollectGarbageStep`, I3 split into list-refcount + shard-refcount; safety 7.45M states / 2.63M distinct No error, liveness 812,963 states No error, Bugs cfg still correctly REFUTES the naive id-only fingerprint. Two modeling lessons now in specs/spin/README.md: SPIN re-evaluates a `for` range's bound every iteration (sharing scratch with the resolver inline produced a spurious O3 counterexample), and `spin -a`'s exit status MUST be checked -- a syntax error in a variant branch leaves the previous pan.c in place, so a stale binary silently re-runs the BASE model and reports errors: 0 for a variant that never compiled.
   Tests: derived-chain equivalence over a mixed script (fresh ingest / new block / known run / empty shard / single- and multi-segment reuse) asserting the derived rows ARE the pre-52 dense running chain in registration order with the writer's own high water at its end; interned-list sharing (3 contexts x identical run = 1 list + 6 segments); duplicate-shard-in-list rejection (the replacement for the old PK's within-context guarantee -- a cross-segment duplicate is now a Corruption at intern time rather than a database constraint); two-level GC row-level liveness; migration-14 schema/discard test. Gates: workspace tests 1005/0, clippy/fmt/doc clean, self-repo full re-extract + queries + no-change reuse short-circuit clean. BENCH CAVEAT (honest, re-run when the machine is idle): every micro run during this work competed with 4 unrelated Coq/Rocq compile workers (load ~4.9). Every store-touching metric stayed within tolerance across five runs (store_ingest +6..11%, normalize +10..14%, validate +19..21%, graph_load +15..29%, query_open +8..17%, shard_reuse -8..+3%) but all are elevated by the contention, and the regressed set swung between 1 and 6 metrics while including store-FREE in-memory ones (`logic_impact`/`logic_effects`/`graph_scc`/`query_search` at up to +375%) that this change cannot mechanically affect. `graph_load` is the metric a real cost would land in (snapshot_shard_entries is now a JOIN) and is the one to watch on an idle re-run.
51. RESOLVED 2026-08-20 (item 0's registration-volume follow-up, first pass): the kernel single-file update's "cxx shard reuse (registration)" bucket 54.15s -> 39.5-39.8s (-27%, two agreeing runs). The plan's original hypothesis (per-row INSERT VDBE overhead) was HALF wrong and the measure-first discipline caught it: multi-row VALUES chunking alone (512 rows/statement, `bulk_insert_registrations`, offsets still computed by the exact sequential writer rule so the SPIN model needed no change -- base check re-run: 361,896 states errors 0, both -D*_NO_TIEBREAK variants still fail) measured NEUTRAL, because a temporary in-store instrumentation run split the bucket into: two whole-table GROUP BYs over relations/call_targets 19.6s, bulk insert ~29.7s (b-tree + FK maintenance on ~2M rows -- the true floor), preloads ~5.2s, row compute 0.3s. The GROUP BYs existed solely to build per-pair `ReuseStats` that NOTHING had consumed since DEFECT-B moved fact totals to post-hoc snapshot queries -- so the ReuseStats/CopyStats API was deleted outright (`reuse_session`/`reuse_sessions_batch` now return `()`; the stats-asserting tests were converted to row-level assertions against the destination snapshot, which is what actually matters). Also: `reuse_shards_batch`'s file-row recording now dedupes by path before `record_files` (the reused contexts' tracked lists repeat ~7k unique headers ~2M times), which also fixed item 48's `files_recorded` accounting note (kernel now reports 9,503 -- real unique rows -- instead of a ~2M attempt count). Kernel acceptance: single-file update "Shards reused: 3017 extracted: 1", validation 0 violations with byte-identical exact/unresolved totals (21,865,835 / 254,812 -- row-level equivalence on real data), the no-change short-circuit intact, and item 44's `f_op->read_iter` May-candidate callers query (16 candidates) resolving over the batch-inserted registrations. Micro bench: shard_reuse 10.7ms -> 82us (-99.2%, the GROUP BYs dominated even at synthetic scale); 0/15 regressed. Residual ~30s is the row volume itself; the compression design stays item 0's recorded follow-up.
50. RESOLVED 2026-08-20 (found immediately after item 49 restored kernel reuse, by reading item 48's own instrumentation: the no-change update's "cxx extraction" bucket still held 33.6s that no sub-bucket explained): `decide_shard` paid one `Store::file_hash` SQLite point query PER TRACKED-FILE VISIT -- the kernel decide loop visits ~2M tracked-file entries (3,018 contexts x ~660 each), so a no-change update spent ~33s on point lookups against a `files` table holding only 7,160 rows. The same N-point-queries-vs-one-preload shape item 25 fixed on the reuse path (`fact_files` per shard) had survived on the decide path. Fix: `PrevSnapshotIndex` now preloads the whole `files` table (`Store::file_hashes`, a 4th timed whole-snapshot read, 0.00s at kernel scale) and `decide_shard` does an in-memory map lookup; with its last store call gone, `decide_shard` became infallible (`-> ShardDecision`, no `Result`) and dropped its `store` parameter -- the compiler now proves the decide loop cannot touch the database. New phase-timing lines make the previously-invisible costs visible: `prev snapshot index (contexts/runs/shard files/file hashes)` (the load ran entirely outside every bucket) and `no-change check`. MEASURED on the kernel: no-change update "cxx extraction" (decide) 33.6s -> 2.09s (-94%), whole no-change update ~34s -> 5.5s wall; single-file update end-to-end verified for the first time at kernel scale (edit fs/ext4/balloc.c -> "Shards reused: 3017 extracted: 1", the invalidation reason naming exactly that file). The same instrumentation immediately measured the NEXT bottleneck precisely -- "cxx shard reuse (registration)" 54.15s per single-file update (~1.86M snapshot_shards rows re-registered for 3,017 reused contexts) -- recorded as item 0's now-quantified top follow-up rather than attacked blind.
49. RESOLVED 2026-08-20 (item 48's discovered defect, fixed the same day): the block-reuse file-row gap. Root cause exactly as item 48 hypothesized: `ingest_cxx_extraction` recorded input-file `(path, hash)` rows only for RETAINED batches (main groups + freshly interned blocks), so a snapshot built with reused header blocks -- reader-streaming-dropped (`batch: None`) or ingest-time-recognized same-window duplicates -- held no file rows for block-tracked headers, and the next update's `decide_shard` hit `file_hash == None` on the first tracked header of every shard and mass-invalidated the whole index. Fix, two halves: (a) `FactsGroupReceived` gains `dropped_files` -- `pump_session` keeps just the dropped batch's `files` list (paths only, tiny) when streaming-dropping a known block; (b) the ingest loop's known-block branch now records every reused block's input files via the new `record_input_files` (the old `record_shard_files` core, refactored over a bare file list) with a per-update `recorded_paths` memo in the new `CxxIngestState` -- without the memo, the kernel's ~2M group receipts naming the same ~7k headers would re-hash each from disk thousands of times; a path enters the memo only after `Store::record_files` committed it, preserving the all-or-nothing hash-mismatch rollback. No store schema or API change; the rust-path `record_shard_files` wrapper is behaviorally identical. Regression tests: driver-level (a known block is dropped WITH its file list, a retained group carries none -- tests/grouping.rs) and update-level end to end (1 TU x 2 shared headers x 3 updates: the middle snapshot built with reused blocks must hold the headers' file rows, and the following no-change update must short-circuit instead of re-extracting -- pre-fix it re-extracted with "no recorded hash for file src/header_0.hpp"). Kernel acceptance: one final full re-extract under the fixed binary (deciding against the pre-fix snapshot; 1,293s extraction, snapshot 12 file table 7,160 rows vs the defective 3,980, arch/x86/include/asm/alternative.h row present), then a no-change update: "Snapshot 12 remains active (no changes detected)", Shards reused 3,018 / extracted 0, cxx extraction bucket 33.6s -- item 43's recorded no-change performance restored. Gates: workspace tests 999/0 (ra-worker excluded), clippy/fmt/doc clean, bench micro --check 0/15, bench full 31/31 (fact output unchanged by construction -- dropped_files is transport metadata, never encoded into facts or hashes).
48. MEASURED 2026-08-20, HYPOTHESIS REFUTED (item 0's "ingest canonical-re-encode+sha256 CPU" follow-up, user-directed): item 43 Stage 7's recorded prime suspect -- "the canonical re-encode + sha256 of every incoming group frame" as the single-core orchestrator bottleneck -- is wrong by more than an order of magnitude, established without perf (blocked on this machine) via permanent in-process instrumentation: `ReaderTimings` (codekb-extract-cxx, AtomicU64 saturating ns counters shared Arc-wide like KnownBlocks, threaded through `run_driver_with_timings` -- `run_driver` keeps its signature as a discard wrapper) splits reader-thread decode / canonicalize+re-encode / sha256, and `CxxIngestTimings` (update.rs) splits the sequential coordinator loop by store call site (main-group ingest / new-block ingest / batched known-block registration / shard files / extractor runs); all reported as phase-timing lines ("threads-summed" labels on the parallel reader buckets), plus a `block_hash` micro bench metric (canonical_group_content_hash over the store_ingest corpus, ~24ms/20k-symbol batch baseline) as the regression gate for any future change to that path. Kernel measurement (3,018 TUs, jobs=8, idle machine, two full runs agreeing): extraction wall 1,293-1,330s (136-140 TU/min -- the recorded ~85 was measured under load), reader decode 4,126-4,164s threads-summed over 2,014,520 frames (2.05ms/frame -- NOTE this bucket includes blocking pipe reads, i.e. clang driver think time, so it bounds but does not isolate decode CPU), canonical re-encode 146s (73us/group), sha256 24.6s (12us/group), coordinator ingest total ~255s sequential (main 142-148s, known-reg 89-90s, files 10.5s, runs 6.8s) = 19% of one core. The suspect step is ~171s of an ~10,600 core-second phase (~1.6%); the coordinator is NOT pegged (81% headroom); optimizing the canonical hash is NOT justified and was not built (O-B methodology). The experiment's real yield was a live defect: BOTH runs mass-invalidated all 3,018 shards ("no recorded hash for file arch/x86/..."; reason string fixed this session -- it used to say "unreadable file", which sent diagnosis toward permissions), traced at the DB level to the block-reuse file-row gap now indexed as item 0's top entry -- the active kernel snapshot holds only 3,980 `files` rows because 2,008,484 known-block groups were streaming-dropped without re-recording their headers' file rows, so decide_shard finds no hash for the first block-tracked header of every shard. Also empirically confirmed on real data: block content hashes are fact-anchored, not text-anchored (an appended comment in ext4.h re-extracted its includers but re-interned ZERO blocks -- all 2M registrations deduped against existing block shards), and "Files recorded: 341089" in the update summary counts record calls, not unique rows, a misleading figure worth tightening whenever the file-row gap fix lands.
47. RESOLVED 2026-08-20 (dogfooding, the item-0a friction found demoing queries after item 46; that remaining-work entry is hereby closed and removed): unqualified symbol arguments errored as ambiguous for intuitively unambiguous queries, in two shapes. (a) A closure's qualified name always contains its parent's (`handle_sse` vs `handle_sse::{closure#0}`), so ANY function with a closure was unreachable by its leaf name; (b) the substring fallback also matched mere name-prefix siblings (`broadcast_event` vs `tests::broadcast_event_only_reaches_...`). Fixed in the one shared resolver (`QueryService::resolve_symbol`, codekb-query/src/resolve.rs, CLI+MCP both) with two new ladder rungs that BY CONSTRUCTION only fire on inputs that previously errored -- their candidate sets are subsets of the final step's, which needed >1 match -- so no previously-successful resolution can change its answer: step 4 leaf-boundary suffix match (`arg` equals the qualified name or a `::`-aligned suffix of it; the closure's leaf is `{closure#0}` and the prefix-sibling's leaf differs, so both drop out; on multiple survivors the Ambiguous list is now this sharper leaf-filtered set), placed deliberately AFTER the segment-subsequence step because a hypothetical `x::a::c` boundary-matches `a::c` and would otherwise steal step 3's unique `a::b::c` resolution; and step 5's sole-ancestor collapse (when every remaining substring match is a `::`-descendant of a single candidate -- a function plus its own closures matched by a partial pattern like `handle_ss` -- resolve to that ancestor; C++ overloads sharing a qualified name are not each other's descendants and stay ambiguous). `search_symbols`'s documented substring contract untouched. Tests: pure unit tests for both predicates (incl. the overload-pair non-collapse) and store-backed ladder tests for the two observed shapes, the ancestor collapse, and a genuine leaf collision asserting both the error and the leaf-filtered candidate list. Verified live: `codekb query callers handle_sse` and `broadcast_event` now resolve; bench micro --check flat.
44. RESOLVED 2026-08-17 (dogfooding, from Stage 2's gate run, confirmed PRE-EXISTING by re-running on a clean HEAD): `eval --labels eval/labels/codekb-self.toml --check` fails at precision 0.783 / recall 0.947 because the labels file is stale relative to the tree -- this campaign's own work added test callers (e.g. `codekb_bench::eval::tests::overload_service`, `codekb_normalize::tests::*`) that now appear as unexpected callers in hand-labeled cases. The labels are claims about the CODE and the code legitimately changed; the dataset needs re-verification (grep + read each new caller, extend the must/may lists), not a tool fix. Also worth a process note: the labeled eval is not part of the per-commit gates, which is why drift accumulated silently -- consider adding it to the bench full gate or a periodic check once refreshed. REFRESHED same day: every discrepancy hand-verified by grep plus reading each enclosing function -- two cases changed (one new GC-test caller of load_call_graph_cached; normalize_snapshot lost the two viz fixtures deleted by item 39's UI replacement and gained nine callers this campaign's own tests added), four cases confirmed still exact, out-of-scope integration-test hits correctly excluded per the header's scope rule. Final: 1.000/1.000/1.000, all gates PASS. NO codekb defect: every reported caller exists in source and every dropped one is genuinely deleted. The process note stands: the labeled eval is not in the per-commit gates, so drift accumulates silently -- rerun it after campaigns that add test callers.
30. IN PROGRESS 2026-08-13 (user-approved plan): PCH-accelerated C++ extraction. Container-measured basis: flag-compatibility classes are package-x-target grained (2,741 TUs / 577 classes; per-package -D fragments them); a 9-TU heavy class measured 72.2s -> 38.1s (47% cut, PCH build 13s amortized once, 194MB). Stage 1 LANDED (this commit): driver `--emit-pch` (GeneratePCHAction via ClangTool on a prefix header with the representative TU's flags -- same embedded LLVM 18, never a system clang, since the PCH format is version-locked; ClangTool's default adjusters strip `-o` and force `-fsyntax-only`, which silently redirected the PCH to stdout -- cleared via `clearArgumentsAdjusters()` before installing `-x c++-header`/`-o`), driver `--pch` consumption (`-include-pch` adjuster) with the sound fallback contract (PCH attempt runs speculatively with buffered diagnostics; ANY failure discards it wholesale and re-runs without PCH -- byte-equality with the no-PCH path even for always-broken TUs, gated by `crates/codekb-extract-cxx/tests/pch.rs`: byte-identical extraction, corrupt-PCH transparent fallback, emit-failure leaves no output), `codekb-extract-cxx::run_emit_pch` + `run_driver`'s `pch` parameter, and fixture `fixtures/cxx/pch_shared_headers` (3 TUs, shared -isystem headers). Stage 2 PENDING: update.rs flag-class grouping (argv minus -o/-c/source, SHA-256; cwd excluded -- all -I absolute per measurement), external-angle-only prefix synthesis (PreprocessorRecorder skips non-C_User includes, so an external-only prefix provably cannot change the includes relation or file table), >=3 C++-TU-per-class threshold (rosidl C classes are cheap and PCH load costs ~4s flat; incremental runs fall under the threshold automatically), run-scoped PCH lifecycle (scratch dir, per-class refcount deletes after last member, no persistent cache -- 194MB x 126 classes would be ~24GB), `cxx.pch = auto|off` config, a `cxx pch` phase-timing bucket. Stage 3 MEASURED 2026-08-13, RESULT NEGATIVE -- default flipped to `off` (same-code, same-binary control experiment on the Autoware container, jobs=8): `cxx.pch=off` full index 17m41s wall (cxx extraction 1024.7s), `cxx.pch=auto` 21m38s wall (cxx extraction 1256.9s + `cxx pch (build)` 415.4s overlapped; 108 PCHs built, 2 build failures with the fallback working as designed -- one prefix aggregated X11 headers whose `None` macro collides with C++ enumerators). PCH made the full index 22% SLOWER: the ~4s flat PCH deserialization cost (visible in the stage-0 probe where a 3.0s TU became 4.0s) exceeds the parse saving on the average eligible TU, and only the heavy tail (the probe's 9-TU class: 72.2s -> 38.1s standalone) wins. Worse, the correctness contract failed at scale: facts differed between the modes (off 1,603,635 vs auto 1,777,502, +11%; session symbols 904,223 vs 963,868; unresolved 21,337 vs 31,023) -- a SHARED prefix header changes each member TU's effective include order and macro environment, which real-world non-hermetic headers observably depend on (the X11 `None` failure is the loud instance of the same mechanism that silently perturbs others). The hermetic-fixture byte-equality gates all pass -- the divergence is a property of include-order-sensitive header sets, not an implementation bug -- and this is exactly why clangd uses per-file preambles, which cannot be shared across TUs. Disk high-water of the run-scoped PCH dir: 5.5GB (class adjacency in discovery order is weaker than assumed). Decision: `PchMode` default flipped to `Off` (codekb-core config doc records the numbers); `auto` stays available, documented as measure-first and potentially fact-changing on non-hermetic headers. The Autoware container config pins `pch = "off"` explicitly. Possible future direction if C++ full-index time matters again: per-class prefix restricted to each class's COMMON include PREFIX in original order (preserves per-TU preprocessor semantics by construction) plus a heaviness gate (only classes whose members average >5s), both left unbuilt -- the current numbers do not justify them.

⸻

2. Primary Design Goal

Compiler-derived semantic facts are the foundation of the product.

The implementation order must follow this priority:

Priority	Capability
1	Build-context correctness
2	Compiler-backed symbol identity and resolution
3	Compiler-backed direct-call resolution
4	Inheritance, trait, override, and dispatch semantics
5	Explicit representation of unresolved information
6	Semantic-quality measurement
7	Ascent-based logical inference
8	Evidence and explanation
9	Agent-facing queries
10	Incremental semantic updates
11	Context and token optimization
12	Visualization

Every later capability must consume the semantic model produced by the earlier stages.

⸻

3. Semantic Contracts

The following contracts are mandatory across the entire implementation.

3.1 Build-context isolation

Every compiler-derived fact belongs to a specific build context.

C++ contexts include:

* Translation unit
* Compiler executable and version
* Working directory
* Target triple
* Language standard
* Include search paths
* Preprocessor definitions
* Sysroot
* Module settings
* Compile-command hash

Rust contexts include:

* Crate instance
* Cargo package and target
* Toolchain
* Target triple
* Enabled features
* Active cfg values
* Dependency graph
* Proc-macro configuration
* Build-script output fingerprint

Facts from different contexts are merged only through explicit cross-context queries.

3.2 Explicit resolution state

Every semantic reference or call site has one of these states:

pub enum Resolution {
    Exact,
    CandidateSet(CandidateCompleteness),
    Unresolved(ResolutionFailure),
}

Exact means that the semantic extractor resolved a single target in the selected build context.

CandidateSet means that several targets are semantically possible. It always carries its completeness classification.

Unresolved means that the extractor could not produce a supported target set. It always carries its failure reason.

The payloads are part of the enum so that invalid combinations — an Exact result with a completeness classification, or an Unresolved result without a reason — are unrepresentable.

3.3 Candidate-set completeness

A candidate set carries a completeness classification:

pub enum CandidateCompleteness {
    CompleteWithinBuildContext,
    CompleteWithinRepository,
    RepositoryLocal,
    Partial,
    Unknown,
}

This prevents a repository-local set of implementations from being presented as a complete whole-program dispatch set.

3.4 Edge modality

Semantic possibility and resolution quality are separate dimensions.

pub enum EdgeModality {
    Must,
    May,
}

Examples:

Relation	Resolution	Modality
Resolved non-virtual direct call	Exact	Must
Statically devirtualized C++ call	Exact	Must
C++ virtual override candidate	CandidateSet	May
Rust trait-object implementation candidate	CandidateSet	May
Unknown function-pointer target	Unresolved	No target edge

3.5 Unknown information remains visible

Unsupported or unresolved semantics produce records with explicit reasons.

pub enum ResolutionFailure {
    MissingBuildContext,
    ParseFailure,
    TypeInferenceFailure,
    UnresolvedMacroExpansion,
    UnknownFunctionPointerTarget,
    UnsupportedDynamicLoading,
    IncompleteDependencySource,
    ExtractorFailure,
    Other(String),
}

A query that encounters an unresolved frontier must report it.

For example:

{
  "confirmed_path": null,
  "possible_path": null,
  "unresolved_frontier": [
    {
      "file": "src/plugin.cpp",
      "line": 87,
      "reason": "unknown_function_pointer_target"
    }
  ]
}

3.6 Evidence is mandatory

Every base fact stores:

* Source span
* Build context
* Extractor identity
* Extractor version
* Semantic authority
* Resolution state
* Macro-expansion provenance where available

Every derived result can be traced to base facts or compact predecessor relations.

3.7 Derived results preserve uncertainty

A derived result cannot be stronger than its inputs.

A path containing any May edge is a May path. A result crossing an unresolved frontier reports incomplete coverage.

3.8 Deterministic snapshots

A fixed repository state, build context, extractor version, and configuration must produce deterministic normalized facts.

⸻

4. Technology Baseline

SCIP remains useful as a language-independent interchange format for definitions, references, and implementations. Its schema has Rust bindings, and current indexers include scip-clang and rust-analyzer. It should serve as a navigation bootstrap and compatibility input, while the internal schema remains richer than SCIP. 

C++ semantic extraction should use a dedicated Clang LibTooling adapter. Clang tooling consumes compilation databases, and its AST interfaces expose resolved call declarations, member-call methods, inheritance information, and overridden methods. 

Rust semantic extraction should use a pinned rust-analyzer worker. Rust-analyzer constructs a resolved semantic model in which references are bound to declarations and expressions have types. Its HIR is associated with a specific crate instance and active cfg configuration, and the Semantics API connects source syntax with semantic entities. 

Ascent provides embedded Datalog-style relations and fixed-point inference in Rust. Its available facilities include lattice relations and parallel program variants; these can be evaluated after profiling the serial implementation. 

The MCP server can use the official Rust SDK, which provides Tokio-based server support and typed tool schemas. 

⸻

5. Overall Architecture

flowchart TD
    Developer[Developer]
    Agent[Coding agent]
    CLI[codekb CLI]
    MCP[codekb MCP server]
    Viz[Visualization service]
    Coordinator[Update coordinator]
    Query[Semantic query service]
    CxxWrapper[C++ extractor coordinator]
    ClangDriver[Clang semantic driver]
    RustWrapper[Rust extractor coordinator]
    RaWorker[rust-analyzer semantic worker]
    ScipImporter[SCIP importer]
    Normalizer[Semantic fact normalizer]
    Validator[Semantic validator]
    Store[(SQLite snapshot store)]
    Logic[Ascent inference engine]
    Graph[Rust graph and witness engine]
    Context[Context bundle planner]
    Developer --> CLI
    Agent --> MCP
    Developer --> Viz
    CLI --> Coordinator
    CLI --> Query
    MCP --> Query
    Viz --> Query
    Coordinator --> CxxWrapper
    Coordinator --> RustWrapper
    Coordinator --> ScipImporter
    CxxWrapper --> ClangDriver
    RustWrapper --> RaWorker
    ClangDriver --> Normalizer
    RaWorker --> Normalizer
    ScipImporter --> Normalizer
    Normalizer --> Validator
    Validator --> Store
    Store --> Logic
    Store --> Graph
    Logic --> Query
    Graph --> Query
    Query --> Context
    Context --> MCP
    Query --> CLI
    Query --> Viz

Component boundaries

* The core knowledge base, orchestration, storage, inference, graph algorithms, queries, MCP server, and visualization service are implemented in Rust.
* The C++ semantic adapter is an isolated Clang LibTooling executable with a versioned IPC protocol.
* The Rust semantic adapter is a Rust executable built against a pinned rust-analyzer revision.
* Extractor-specific representations never cross directly into query code.
* SQLite is the authoritative store.
* Ascent receives normalized, validated semantic facts.
* Rust graph algorithms reconstruct paths and evidence.

⸻

6. Repository Structure

Component	Language	Responsibility
codekb-cli	Rust	Command-line interface
codekb-core	Rust	Configuration, repository model, errors
codekb-schema	Rust	Versioned semantic fact schema
codekb-store	Rust	SQLite, snapshots, migrations, FTS
codekb-build-cxx	Rust	Compilation database and C++ context discovery
codekb-build-rust	Rust	Cargo metadata and crate-context discovery
codekb-scip	Rust	SCIP import and compatibility validation
codekb-extract-cxx	Rust	Clang-driver lifecycle and fact ingestion
codekb-clang-driver	C++	Clang AST semantic extraction
codekb-extract-rust	Rust	rust-analyzer worker lifecycle
codekb-ra-worker	Rust	rust-analyzer HIR and semantic extraction
codekb-normalize	Rust	Common symbol identity and fact normalization
codekb-validate	Rust	Semantic consistency and quality validation
codekb-logic	Rust and Ascent	Derived relations
codekb-graph	Rust	Bounded graph search and witness recovery
codekb-query	Rust	Typed semantic queries
codekb-context	Rust	Token-bounded context planning
codekb-mcp	Rust	MCP tools and resources
codekb-viz	Rust	Visualization API and embedded frontend
codekb-fixtures	Mixed	Semantic fixtures and golden outputs
codekb-bench	Rust	Accuracy and performance evaluation

The workspace (implemented) uses resolver "3" for edition 2024, shares version and edition through [workspace.package], and enforces the rust-hardening lint set through [workspace.lints] with overflow checks enabled in release builds. Every member sets lints.workspace = true.

[workspace]
resolver = "3"
exclude = ["fixtures"]
members = [
    "crates/codekb-cli",
    "crates/codekb-core",
    "crates/codekb-schema",
    "crates/codekb-store",
    "crates/codekb-build-cxx",
    "crates/codekb-build-rust",
    "crates/codekb-scip",
    "crates/codekb-extract-cxx",
    "crates/codekb-extract-rust",
    "crates/codekb-ra-worker",
    "crates/codekb-normalize",
    "crates/codekb-validate",
    "crates/codekb-logic",
    "crates/codekb-graph",
    "crates/codekb-query",
    "crates/codekb-context",
    "crates/codekb-mcp",
    "crates/codekb-viz",
    "crates/codekb-fixtures",
    "crates/codekb-bench",
]

codekb-clang-driver is built separately through CMake and packaged with the Rust binaries.

Extraction-target fixture projects live under fixtures/ as standalone C++ and Cargo projects and are excluded from the workspace: they contain deliberate cfg variations, feature combinations, and compile errors that must not participate in cargo build or cargo test of the tool itself. The codekb-fixtures crate is only the Rust harness that locates fixture projects by path and loads their expected semantic-fact files.

⸻

7. Core Semantic Schema

7.1 Snapshot-local IDs

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotId(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BuildContextId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallSiteId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvidenceId(pub u64);

Dense IDs are valid only inside a snapshot.

Bare dense IDs never cross the CLI or MCP boundary. External interfaces identify symbols with a (snapshot id, symbol id) pair or a stable symbol key, so an ID captured against one snapshot cannot be silently reused against another.

7.2 Cross-snapshot symbol identity

pub struct StableSymbolKey {
    pub schema_version: u32,
    pub language: Language,
    pub package_or_crate: String,
    pub semantic_path: String,
    pub kind: SymbolKind,
    pub signature_fingerprint: u128,
}

Cross-snapshot matching should return a quality classification:

pub enum SymbolMatchQuality {
    ExactStableKey,
    SemanticFingerprint,
    SourceAnchor,
    Heuristic,
    Unmatched,
}

7.3 Symbols

pub struct SymbolFact {
    pub id: SymbolId,
    pub stable_key: StableSymbolKey,
    pub language: Language,
    pub kind: SymbolKind,
    pub display_name: String,
    pub qualified_name: String,
    pub definition: Option<SourceSpan>,
    pub build_context: BuildContextId,
    pub visibility: Visibility,
    pub evidence: EvidenceId,
}

Fields referencing an EvidenceId are named evidence in every fact; origin is reserved for FactOrigin inside Evidence.

7.4 Call sites

Candidate targets are normalized into separate records.

pub struct CallSiteFact {
    pub id: CallSiteId,
    pub caller: SymbolId,
    pub span: SourceSpan,
    pub dispatch: DispatchKind,
    pub declared_target: Option<SymbolId>,
    pub receiver_type: Option<TypeId>,
    pub resolution: Resolution,
    pub build_context: BuildContextId,
    pub evidence: EvidenceId,
}

declared_target holds the statically resolved declaration for dynamic dispatch, such as the virtual method named at a C++ call site or the trait method named at a Rust trait-object call site. receiver_type holds the static receiver type where one exists. Candidate completeness and unresolved reasons live inside Resolution.
pub struct CallTargetFact {
    pub call_site: CallSiteId,
    pub target: SymbolId,
    pub modality: EdgeModality,
    pub evidence: EvidenceId,
}

7.5 Dispatch kinds

pub enum DispatchKind {
    Direct,
    CxxVirtual,
    CxxMemberPointer,
    FunctionPointer,
    RustInherentMethod,
    RustTraitStatic,
    RustTraitObject,
    Closure,
    Constructor,
    Destructor,
    Operator,
    MacroGenerated,
    ForeignFunction,
    Unknown,
}

7.6 Evidence

pub struct Evidence {
    pub id: EvidenceId,
    pub source_span: Option<SourceSpan>,
    pub expansion_span: Option<SourceSpan>,
    pub origin: FactOrigin,
    pub extractor_version: String,
    pub build_context: BuildContextId,
    pub semantic_authority: SemanticAuthority,
}
pub enum FactOrigin {
    Clang,
    RustAnalyzer,
    Scip,
    CargoMetadata,
    CompilationDatabase,
    DerivedRule,
    RuntimeTrace,
}
pub enum SemanticAuthority {
    CompilerResolved,
    SemanticIndexer,
    Derived,
    Observed,
    SyntaxFallback,
}

7.7 Core relations

The initial schema includes:

relations:
  structural:
    - contains
    - declares
    - defines
    - references
    - imports
    - includes
    - reexports
    - depends_on
  types:
    - has_type
    - inherits
    - implements
    - overrides
    - specializes
    - instantiates
    - satisfies_bound
  execution:
    - call_site
    - call_target
    - constructs
    - destroys
    - awaits
    - spawns
  boundaries:
    - exports_symbol
    - imports_symbol
    - crosses_ffi_boundary
  testing:
    - declares_test
    - references_test_target

⸻

8. Implementation Phases

Phase 0: Semantic Specification and Quality Model

Goal

Define semantic meaning before implementing extraction.

Implement

* Write docs/semantic-model.md.
* Define every symbol and edge kind.
* Define relation direction.
* Define build-context identity.
* Define the default build-context selection policy: which configurations are indexed when the user does not choose, and how additional contexts are opted into.
* Define exact, candidate-set, and unresolved semantics.
* Define candidate completeness.
* Define evidence requirements.
* Define cross-snapshot identity behavior.
* Define query completeness metadata.
* Define supported and unsupported language constructs.
* Create the initial C++ and Rust fixture matrix.

C++ fixtures

features:
  - namespaces
  - overload_resolution
  - argument_dependent_lookup
  - member_calls
  - inheritance
  - virtual_override
  - multiple_inheritance
  - function_templates
  - class_templates
  - explicit_specialization
  - implicit_instantiation
  - macros
  - conditional_compilation
  - function_pointers
  - member_pointers
  - constructors
  - destructors
  - operators
  - generated_headers

Rust fixtures

features:
  - modules
  - reexports
  - inherent_impls
  - trait_impls
  - blanket_impls
  - generic_bounds
  - associated_items
  - static_trait_dispatch
  - trait_objects
  - closures
  - function_pointers
  - declarative_macros
  - procedural_macros
  - async_functions
  - cfg_and_features
  - extern_abi
  - unsafe_blocks

Acceptance criteria

* Every relation has a documented semantic contract.
* Every unresolved category has a documented reason.
* Every fixture has an expected semantic-fact file.
* Queries can distinguish absence of a relation from incomplete analysis.

⸻

Phase 1: Snapshot, Build Context, and Storage Foundation

Goal

Establish the infrastructure required to preserve semantic meaning.

Implement

* codekb init: repository configuration bootstrap
* codekb update: the orchestration entry point that drives the snapshot lifecycle
* Repository discovery
* SQLite migrations
* Snapshot lifecycle
* C++ compilation-database ingestion
* Cargo workspace and crate-context discovery
* Toolchain fingerprinting
* Build-context deduplication
* File hashing
* Extractor-run metadata
* Atomic snapshot activation
* Snapshot garbage collection

Snapshot states

pub enum SnapshotState {
    Creating,
    Extracting,
    Normalizing,
    Validating,
    Ready,
    Active,
    Failed,
    GarbageCollectable,
}

Update transaction

stateDiagram-v2
    [*] --> Creating
    Creating --> Extracting
    Extracting --> Normalizing
    Normalizing --> Validating
    Validating --> Ready
    Ready --> Active
    Creating --> Failed
    Extracting --> Failed
    Normalizing --> Failed
    Validating --> Failed
    Active --> GarbageCollectable
    Ready --> GarbageCollectable
    Failed --> GarbageCollectable

A Ready snapshot that is superseded before activation and a Failed snapshot both become GarbageCollectable; only Active snapshots wait for their successor.

Acceptance criteria

* A failed update leaves the active snapshot unchanged.
* Every fact is associated with one build context.
* Build-context changes invalidate the correct semantic shards.
* Extractor and schema versions are stored.
* An incomplete snapshot is never queryable as active.

⸻

Phase 2: Versioned Extractor Protocol and SCIP Bootstrap

Goal

Create stable boundaries between compiler adapters and the core Rust application.

Implement

* Define a versioned Protobuf or MessagePack extractor protocol.
* Support streaming fact batches.
* Add extractor capability negotiation.
* Add schema-version validation.
* Add cancellation and timeout handling.
* Import SCIP symbols, definitions, references, and implementation relations.
* Normalize SCIP symbols into snapshot-local IDs.
* Record SCIP facts as SemanticIndexer authority.
* Add semantic-extractor precedence rules.
* Implement codekb doctor.

Extractor response header

pub struct ExtractorOutputHeader {
    pub protocol_version: u32,
    pub extractor_name: String,
    pub extractor_version: String,
    pub language: Language,
    pub build_context: BuildContextId,
    pub capabilities: Vec<ExtractorCapability>,
}

Acceptance criteria

* Malformed extractor output cannot corrupt a snapshot.
* Unknown protocol versions fail clearly.
* SCIP data can populate symbol-navigation queries.
* Semantic compiler facts can supersede lower-authority facts deterministically.
* codekb doctor reports every missing or incompatible dependency.

⸻

Phase 3: Compiler-Backed C++ Semantic Extractor

Goal

Produce compiler-resolved C++ facts per translation unit.

Implement in codekb-clang-driver

* Load the exact compile command.
* Normalize compilation-database flags: translate or drop GCC-only options, resolve the driver mode, and inject sysroot and builtin include paths so real-world compile_commands.json files produced by GCC builds parse under Clang.
* Build the Clang AST.
* Normalize canonical declarations.
* Emit compiler-provided symbol identity where available.
* Emit definitions, declarations, and references.
* Resolve direct function calls.
* Resolve member-call declarations.
* Emit receiver and expression types.
* Emit class inheritance.
* Emit overridden-method relations.
* Emit virtual-call metadata.
* Emit template and specialization relationships.
* Emit constructor, destructor, and operator calls.
* Emit macro spelling and expansion provenance.
* Emit include relationships.
* Emit function-pointer and member-pointer uncertainty.
* Deduplicate header-owned facts at the source: emit facts owned by a header once per unique (file content hash, context-relevant configuration) pair instead of once per including translation unit, so widely included headers do not multiply extraction output by the number of translation units.
* Preserve diagnostics from failed translation units.

C++ fact example

call_site:
  caller: app::Controller::run()
  source: src/controller.cpp:91:17
  dispatch: cxx_virtual
  resolution: candidate_set
  completeness: complete_within_build_context
  static_method: api::Matcher::align(Input const&)
  targets:
    - symbol: impl::NdtMatcher::align(Input const&)
      modality: may
    - symbol: impl::IcpMatcher::align(Input const&)
      modality: may
  build_context: linux-x86_64-debug
  origin: clang

Acceptance criteria

* Overloaded direct calls resolve to the selected declaration.
* Member calls include the resolved method declaration.
* Overrides are associated with canonical methods.
* Virtual calls expose candidate sets and completeness.
* Macro-generated calls retain expansion provenance.
* Failed translation units produce explicit diagnostics.
* No syntax-derived call is labeled compiler-resolved.

⸻

Phase 4: Compiler-Backed Rust Semantic Extractor

Goal

Produce crate-instance-aware Rust semantic facts.

Implement in codekb-ra-worker

* Load the Cargo project model.
* Construct crate instances with their active cfg values.
* Enumerate modules and items.
* Emit definitions and resolved references.
* Emit imports and re-exports.
* Resolve inherent-method calls.
* Resolve statically dispatched trait calls.
* Emit trait declarations and implementations.
* Emit associated-item relationships.
* Emit generic bounds.
* Emit receiver and expression types where required.
* Emit trait-object dispatch metadata.
* Emit macro-expansion provenance.
* Emit async and closure relationships.
* Emit external dependency stubs.
* Preserve proc-macro and inference failures.

Build-script and proc-macro execution policy

Full Rust extraction requires running build scripts and proc macros, which is arbitrary code execution. The worker runs them only with explicit user permission, granted per repository during codekb init or codekb update. Without permission, extraction still proceeds: facts that depend on macro expansion are recorded as Unresolved with UnresolvedMacroExpansion, and facts that depend on build-script output are recorded with MissingBuildContext, so degraded coverage is visible rather than silent.

Rust fact example

call_site:
  caller: application::run
  source: src/application.rs:74:9
  dispatch: rust_trait_static
  resolution: exact
  target: matcher::Matcher::align for ndt::NdtMatcher
  receiver_type: ndt::NdtMatcher
  modality: must
  crate_context: application[features=production]
  origin: rust_analyzer

Acceptance criteria

* Inherent method calls resolve to their implementation.
* Static trait dispatch resolves to the selected implementation.
* Trait-object dispatch returns candidate sets with explicit scope.
* Re-exports preserve both semantic target and source-facing path.
* The same source included in different crate contexts remains separate.
* Macro and proc-macro failures remain visible.

⸻

Phase 5: Semantic Normalization and Unified Graph

Goal

Create one language-neutral semantic model without discarding language-specific meaning.

Implement

* Snapshot-local symbol interning
* Stable-symbol-key generation
* C++ and Rust type normalization
* Canonical relation direction
* Duplicate fact elimination
* Cross-translation-unit header-fact convergence: residual duplicates of header-owned facts from different translation units in the same build context collapse to one fact with merged evidence
* Authority-based fact precedence
* Language-specific extension tables
* External-symbol stubs
* Cross-language ABI symbol association
* Semantic graph indexes
* Adjacency-list materialization for common relations

Language-neutral query layer

Common relations expose:

* Definitions
* References
* Calls
* Implementations
* Overrides
* Dependencies
* Containment
* FFI associations

Language-specific fields remain queryable through typed extensions.

Acceptance criteria

* C++ and Rust use the same core query API.
* Language-specific semantics remain available.
* Duplicate facts from multiple extractors converge deterministically.
* Facts from incompatible build contexts remain separate.
* Every normalized fact retains its source evidence.

⸻

Phase 6: Semantic Validation and Quality Gates

Goal

Measure semantic correctness before adding broad inference.

Implement

* Golden fixture tests
* Differential tests against compiler or language-server queries
* Manually labeled real-repository samples
* Exact-call precision measurement
* Exact-call recall measurement
* Reference-resolution precision
* Candidate-set coverage measurement
* Unresolved-call classification
* Build-context coverage measurement
* Cross-snapshot identity evaluation
* Full rebuild determinism tests

Initial quality metrics

metrics:
  symbol_resolution:
    - exact_precision
    - exact_recall
  call_resolution:
    - exact_precision
    - exact_recall
    - candidate_set_coverage
    - unresolved_rate
  hierarchy:
    - inheritance_precision
    - override_precision
    - trait_impl_precision
  context:
    - discovered_build_contexts
    - successfully_indexed_contexts
    - failed_contexts
  evidence:
    - facts_with_source_span
    - facts_with_build_context
    - derived_results_with_witness

Proposed release gates

* Every base fact has a build context.
* Every target-bearing edge has evidence.
* Every unresolved call has a reason.
* Full rebuilds are deterministic for fixed inputs.
* Incremental and full rebuilds produce equivalent semantic facts.
* Exact-call precision reaches the threshold established in Phase 0.
* Candidate sets pass all soundness-oriented fixtures.

⸻

Phase 7: Semantic Call Graph and Rust Graph Engine

Goal

Support bounded graph queries while preserving semantic distinctions.

Implement

* Forward and reverse call indexes
* Exact-only call graph
* Exact-plus-candidate graph
* Build-context-scoped path queries
* Bidirectional BFS
* Bounded multi-path search
* Tarjan SCC
* Topological ordering
* Path cancellation
* Path evidence reconstruction
* Unresolved-frontier collection
* Cross-language FFI path traversal

Query model

pub struct PathQuery {
    pub from: SymbolSelector,
    pub to: SymbolSelector,
    pub build_contexts: Vec<BuildContextId>,
    pub include_exact: bool,
    pub include_candidates: bool,
    pub require_candidate_completeness: Option<CandidateCompleteness>,
    pub allowed_relations: Vec<RelationKind>,
    pub max_depth: u32,
    pub max_paths: usize,
}

Path response

{
  "paths": [],
  "unresolved_frontier": [],
  "coverage": {
    "build_contexts_requested": 3,
    "build_contexts_indexed": 3,
    "candidate_sets_partial": 1
  },
  "truncated": false
}

Acceptance criteria

* Exact-only and possible-path queries produce distinct results.
* Path modality is computed from edge modalities.
* Unresolved frontiers are returned separately.
* Every path edge links to source evidence.
* Cycles and large graphs respect bounds and cancellation.

⸻

Phase 8: Ascent Inference Engine

Goal

Derive generic semantic relations from validated facts.

Initial Ascent relations

derived_relations:
  hierarchy:
    - transitive_inheritance
    - transitive_trait_implementation
    - effective_override_target
  dependencies:
    - transitive_module_dependency
    - transitive_target_dependency
    - public_api_dependency
  impact:
    - affected_by_changed_symbol
    - affected_public_api
    - affected_test
  execution:
    - possible_dispatch_target
    - reaches_foreign_boundary
  classification:
    - entrypoint_component
    - repository_component

Rules consume explicit modalities

ascent! {
    struct ImpactProgram;
    relation exact_reverse_dependency(SymbolId, SymbolId);
    relation possible_reverse_dependency(SymbolId, SymbolId);
    relation changed(SymbolId);
    relation definitely_affected(SymbolId, SymbolId);
    relation possibly_affected(SymbolId, SymbolId);
    definitely_affected(root, root) <--
        changed(root);
    definitely_affected(root, caller) <--
        definitely_affected(root, callee),
        exact_reverse_dependency(caller, callee);
    possibly_affected(root, caller) <--
        definitely_affected(root, callee),
        possible_reverse_dependency(caller, callee);
    possibly_affected(root, caller) <--
        possibly_affected(root, callee),
        exact_reverse_dependency(caller, callee);
    possibly_affected(root, caller) <--
        possibly_affected(root, callee),
        possible_reverse_dependency(caller, callee);
}

Scaling policy

* Compute transitive closure for module-, crate-, target-, and type-level graphs.
* Seed symbol-level analyses from query inputs or changed symbols.
* Partition inference by snapshot and build context.
* Avoid global all-pairs symbol reachability.
* Use parallel Ascent only after serial profiling.
* Introduce lattice relations only for analyses that require joins such as minimum distance or strongest available evidence.

Acceptance criteria

* Definite and possible derived relations remain separate.
* Results match Rust reference implementations on fixtures.
* Inference terminates on cyclic graphs.
* Query-scoped programs respect time and memory limits.
* Derived relations expose enough predecessor data for explanation.

⸻

Phase 9: Explanation and Provenance Engine

Goal

Allow agents and developers to inspect why a result exists.

Implement

* Base-fact evidence lookup
* Rule metadata
* Compact predecessor relations
* Witness-path reconstruction
* Build-context explanation
* Candidate-completeness explanation
* Unresolved-frontier explanation
* Snapshot provenance
* Machine-readable proof summaries
* Human-readable explanation formatting

Example response

{
  "relation": "possibly_affected",
  "root": "parser::parse_expression",
  "result": "compiler::compile",
  "modality": "may",
  "derivation": [
    {
      "relation": "exact_reverse_dependency",
      "from": "parser::parse_expression",
      "to": "parser::parse",
      "source": "src/parser.rs:118"
    },
    {
      "relation": "possible_reverse_dependency",
      "from": "parser::parse",
      "to": "compiler::compile",
      "source": "src/compiler.rs:72",
      "reason": "trait_object_dispatch",
      "candidate_completeness": "repository_local"
    }
  ]
}

Acceptance criteria

* Every derived result has a reproducible explanation or an explicit explanation limitation.
* Explanation output identifies every May transition.
* Build-context assumptions are included.
* Evidence remains valid for the referenced snapshot.
* Explanation size is bounded.

⸻

Phase 10: CLI and MCP Query Interface

Goal

Expose semantic queries to humans and coding agents.

CLI

codekb status --semantic
codekb query search-symbols 'Matcher::align'
codekb query symbol <symbol-id>
codekb query references <symbol-id>
codekb query callers <symbol-id> --resolution exact
codekb query callers <symbol-id> --include-candidates
codekb query implementations <symbol-id>
codekb query paths --from <symbol> --to <symbol>
codekb query impact --diff HEAD~1..HEAD
codekb query explain <relation-id>
codekb validate --semantic
codekb serve --mcp

Diff-based impact queries need the old program state. When a snapshot exists for the base revision, changed symbols are matched through cross-snapshot identity (section 7.2). When no base snapshot exists, the query falls back to mapping changed spans onto the active snapshot, and the response marks its match quality as SourceAnchor or Heuristic so degraded identity is explicit.

MCP tools

tools:
  - knowledge_base_status
  - semantic_coverage
  - repository_overview
  - list_build_contexts
  - search_symbols
  - get_symbol
  - find_references
  - find_callers
  - find_callees
  - find_implementations
  - find_overrides
  - find_paths
  - change_impact
  - explain_relation
  - get_context_bundle

Shared query controls

{
  "snapshot": "active",
  "build_contexts": ["default"],
  "resolution": ["exact", "candidate_set"],
  "minimum_candidate_completeness": "repository_local",
  "include_external": false,
  "include_tests": true,
  "limit": 100
}

Shared response metadata

{
  "snapshot_id": 42,
  "snapshot_hash": "example",
  "semantic_coverage": {
    "requested_contexts": 2,
    "indexed_contexts": 2,
    "failed_contexts": 0
  },
  "results": [],
  "unresolved_frontier": [],
  "truncated": false,
  "diagnostics": []
}

Acceptance criteria

* CLI and MCP use the same query service.
* Query defaults are conservative and documented.
* Raw SQL and raw Ascent programs are not exposed.
* Timeouts, truncation, and incomplete coverage are explicit.
* MCP tools are read-only.
* Repository-root boundaries are enforced.

⸻

Phase 11: Incremental Semantic Updates

Goal

Update semantic snapshots while preserving equivalence with a full rebuild.

C++ invalidation inputs

* Changed implementation file
* Changed header
* Changed generated header
* Changed compile command
* Changed macro definition
* Changed include path
* Changed compiler or sysroot
* Changed template definition
* Changed inheritance declaration

Rust invalidation inputs

* Changed source file
* Changed Cargo.toml
* Changed Cargo.lock
* Changed features
* Changed target
* Changed cfg
* Changed build-script output
* Changed proc-macro artifact
* Changed dependency crate
* Changed trait implementation

Shard keys

pub enum SemanticShardKey {
    CxxTranslationUnit {
        context: BuildContextId,
        main_file: FileId,
    },
    RustCrateInstance {
        context: BuildContextId,
        crate_key: String,
    },
}

Update procedure

1. Detect source and configuration changes.
2. Compute invalidated semantic shards.
3. Reuse unchanged shard facts.
4. Extract invalidated shards.
5. Normalize into a new snapshot.
6. Run semantic validation.
7. Run required Ascent programs.
8. Compare critical invariants.
9. Atomically activate the snapshot.

Acceptance criteria

* Deleted facts cannot survive in the new snapshot.
* Changed build contexts trigger the required reanalysis.
* Full and incremental snapshots are semantically equivalent.
* codekb status --semantic reports stale contexts.
* Failed shard extraction is visible in coverage metadata.
* Previous active snapshots remain available until activation succeeds.

⸻

Phase 12: Context Bundle Planner

Goal

Return the smallest semantically justified source context for an agent task.

Purposes

pub enum ContextPurpose {
    Understand,
    Modify,
    Debug,
    Review,
    Test,
    Refactor,
}

Candidate sources

* Target definition
* Signature and documentation
* Owning type or module
* Exact callers
* Exact callees
* Candidate dispatch targets
* Trait or base declarations
* Implementations and overrides
* Referenced types
* Relevant tests
* Build-context configuration
* Unresolved call sites near the target
* Explanation paths for impact relations

Ranking factors

ranking:
  - semantic_relevance
  - exact_relation_priority
  - graph_distance
  - build_context_match
  - public_api_relevance
  - test_relevance
  - change_relevance
  - evidence_quality
  - unresolved_frontier_priority
  - duplicate_penalty
  - token_cost

Output

{
  "target": "matcher::Matcher::align",
  "purpose": "modify",
  "build_context": "production",
  "primary": [],
  "supporting": [],
  "unresolved": [],
  "omitted": [],
  "estimated_tokens": 11840,
  "budget": 12000,
  "selection_reasons": []
}

Acceptance criteria

* The bundle does not exceed the configured budget.
* Exact semantic relations are ranked above speculative relations.
* Every snippet includes its inclusion reason.
* Relevant unresolved semantics are visible.
* Duplicate source fragments are removed.
* The output identifies omitted high-value candidates.

⸻

Phase 13: Advanced Semantic Facts

Goal

Extend repository reasoning beyond navigation and calls.

Add base facts

relations:
  data:
    - reads
    - writes
    - borrows
    - moves
    - constructs
    - destroys
  effects:
    - allocates
    - blocks
    - awaits
    - spawns
    - locks
    - throws
    - panics
    - performs_io
    - contains_unsafe_operation
  boundaries:
    - crosses_ffi_boundary
    - calls_external_symbol
    - accesses_global_state

Add derived relations

derived_relations:
  - transitively_allocates
  - transitively_blocks
  - transitively_panics
  - unsafe_reachable
  - cross_language_dependency
  - public_api_effect
  - test_reaches_symbol

Each effect fact includes its extraction method and semantic limits.

Acceptance criteria

* Effect queries distinguish direct and transitive effects.
* Possible and definite effects remain separate.
* Unsupported dataflow constructs remain explicit.
* Derived effects include witness paths.
* Project-specific policy decisions remain outside the core rule pack.

⸻

Phase 14: Visualization

Goal

Expose the semantic model to humans through query-driven views.

Initial views

* Repository and build-target map
* Build-context coverage dashboard
* Symbol detail
* Exact and possible call neighborhood
* Type hierarchy
* Trait and implementation graph
* Change-impact graph
* Context-bundle explanation
* Derivation viewer
* Snapshot semantic diff

Visual semantics

Semantic state	Suggested representation
Exact Must edge	Solid edge
Candidate May edge	Dashed edge
Observed runtime edge	Emphasized edge
Unresolved call site	Warning node
Partial candidate set	Warning badge
Failed build context	Error badge

Snapshot diff categories

* Added and removed symbols
* Changed definitions
* Changed exact call targets
* Changed candidate sets
* Changed override relationships
* Changed trait implementations
* New unresolved sites
* Resolved former unknowns
* Changed public API impact
* Changed FFI associations

Acceptance criteria

* Views are scoped by query and build context.
* Large repositories are displayed hierarchically.
* Every visible edge can open its evidence.
* Snapshot diffs preserve semantic categories.
* The UI never implies completeness when coverage is partial.

⸻

Phase 15: Scaling, Hardening, and Release

Performance optimization order

1. Dense snapshot-local IDs
2. Batched SQLite writes
3. Covering indexes for common queries
4. Memory-resident adjacency lists
5. Query scoping by context and target
6. Ascent rule profiling
7. Query-specific Ascent seed sets
8. Parallel extractor workers
9. Parallel Ascent evaluation
10. Memory-mapped graph snapshots
11. Worker-process isolation
12. Custom Ascent relation storage where profiling justifies it

Initial service targets

Operation	Proposed p95 target
Symbol search	Under 200 ms
Definition lookup	Under 300 ms
Direct caller lookup	Under 500 ms
Bounded path search	Under 2 seconds
Change-impact query	Under 3 seconds
Context-bundle generation	Under 4 seconds
Standard MCP query	Under 5 seconds

Default query limits

limits:
  result_count: 100
  path_count: 10
  path_depth: 12
  response_bytes: 2000000
  query_timeout_ms: 5000

Test categories

Test class	Coverage
Unit tests	Schema, normalization, storage, queries
Golden semantic tests	Compiler-resolved fixture output
Differential tests	Extractor output versus compiler-backed reference queries
Snapshot tests	Stable serialized query output
Migration tests	SQLite schema upgrades
Atomicity tests	Failed updates
Incremental-equivalence tests	Incremental versus full rebuild
Property tests	Relation invariants
Fuzz tests	Extractor protocol, SCIP, configuration
Synthetic graph tests	Scale and cycles
MCP tests	Tool schemas and responses
Security tests	Path and process boundaries
End-to-end tests	Update through context bundle

Security requirements

* Repository-root path validation
* Symlink-escape protection
* Explicit permission for build commands
* Sandboxed or isolated extractor processes
* Extractor CPU, memory, and time limits
* Read-only MCP tools
* Bounded response sizes
* No arbitrary SQL
* No arbitrary Ascent execution
* Recorded toolchain and extractor provenance
* No source-code network transmission by default

⸻

9. Semantic MVP

The first public implementation should support the following scope.

Supported project inputs

cpp:
  required:
    - compile_commands.json
    - compatible_clang_toolchain
rust:
  required:
    - cargo_workspace_or_rust_project_json
    - pinned_rust_analyzer_worker

Default build contexts

The MVP indexes one build context per language unless the user configures more:

* C++: the single configuration present in compile_commands.json; if the database mixes configurations, the user selects one.
* Rust: default features, host target triple, and the workspace's checked-in Cargo.lock.

Additional feature sets, target triples, and C++ configurations are explicit opt-ins, each producing its own build context.

Base semantic facts

facts:
  - symbol
  - definition
  - declaration
  - reference
  - containment
  - import
  - reexport
  - inheritance
  - override
  - trait
  - trait_implementation
  - exact_call
  - dynamic_dispatch_candidate
  - unresolved_call
  - build_context
  - source_evidence

Ascent inference

inference:
  - transitive_type_hierarchy
  - transitive_module_dependency
  - possible_dispatch_target
  - changed_symbol_impact
  - affected_public_api
  - affected_test

Agent tools

tools:
  - knowledge_base_status
  - semantic_coverage
  - repository_overview
  - list_build_contexts
  - search_symbols
  - get_symbol
  - find_references
  - find_callers
  - find_callees
  - find_implementations
  - find_paths
  - change_impact
  - explain_relation
  - get_context_bundle

MVP exclusions

* Whole-program points-to analysis
* Complete dynamic-loading analysis
* Complete dispatch resolution across unknown plugins
* Complete interprocedural dataflow
* Complete monomorphization across every possible feature combination
* Guaranteed proc-macro analysis when expansion is unavailable
* Project-specific architectural policies
* Arbitrary agent-generated Ascent programs
* Automated source-code edits

⸻

10. First Vertical Slice

The first vertical slice should prove semantic extraction end to end for one C++ fixture and one Rust fixture.

flowchart LR
    Build[Discover build contexts]
    Extract[Compiler semantic extraction]
    Normalize[Normalize semantic facts]
    Validate[Validate semantic precision]
    Store[Activate SQLite snapshot]
    Infer[Run scoped Ascent rules]
    Query[Execute semantic query]
    Explain[Return evidence and explanation]
    Agent[Serve through MCP]
    Build --> Extract
    Extract --> Normalize
    Normalize --> Validate
    Validate --> Store
    Store --> Infer
    Infer --> Query
    Query --> Explain
    Explain --> Agent

Acceptance criteria

1. C++ overload resolution produces an exact direct-call edge.
2. A C++ virtual call produces a typed candidate set.
3. A Rust inherent-method call produces an exact edge.
4. A Rust static trait call resolves to the selected implementation.
5. A Rust trait-object call reports repository-scoped candidates.
6. Every edge contains build context and source evidence.
7. An unsupported indirect call is stored as unresolved.
8. Ascent derives a change-impact result from the semantic facts.
9. The explanation engine reconstructs the derivation.
10. MCP returns the result with coverage and uncertainty metadata.
11. An update failure leaves the previous snapshot active.

⸻

11. Milestone Order

Phases 5 and 6 appear in both milestone 2 and milestone 3 by design: normalization and validation are built once and then extended and re-run for each language, first over C++ facts and then over Rust facts. The second pass is incremental work on the same components, not a rebuild.

milestone_1:
  goal: Semantic contracts and storage foundation
  phases:
    - phase_0
    - phase_1
    - phase_2
  deliverables:
    - semantic_model_rfc
    - build_context_schema
    - atomic_snapshot_store
    - versioned_extractor_protocol
    - scip_navigation_bootstrap
milestone_2:
  goal: Compiler-backed C++ semantics
  phases:
    - phase_3
    - phase_5
    - phase_6
  deliverables:
    - clang_semantic_driver
    - cpp_symbol_and_reference_index
    - cpp_direct_call_resolution
    - cpp_hierarchy_and_override_graph
    - cpp_semantic_accuracy_report
milestone_3:
  goal: Compiler-backed Rust semantics
  phases:
    - phase_4
    - phase_5
    - phase_6
  deliverables:
    - rust_analyzer_semantic_worker
    - rust_symbol_and_reference_index
    - rust_method_resolution
    - trait_and_impl_graph
    - rust_semantic_accuracy_report
milestone_4:
  goal: Unified semantic reasoning
  phases:
    - phase_7
    - phase_8
    - phase_9
  deliverables:
    - semantic_call_graph
    - bounded_path_engine
    - ascent_rule_pack
    - explanation_engine
milestone_5:
  goal: Coding agent integration
  phases:
    - phase_10
    - phase_12
  deliverables:
    - typed_cli_queries
    - mcp_server
    - semantic_coverage_api
    - context_bundle_planner
milestone_6:
  goal: Reliable repository-scale operation
  phases:
    - phase_11
    - phase_15
  deliverables:
    - incremental_semantic_updates
    - full_incremental_equivalence_tests
    - performance_limits
    - release_quality_suite
milestone_7:
  goal: Advanced reasoning and human inspection
  phases:
    - phase_13
    - phase_14
  deliverables:
    - effect_relations
    - cross_language_ffi_graph
    - semantic_visualization
    - snapshot_semantic_diff

⸻

12. Final Responsibility Allocation

Element	Technology	Responsibility
C++ semantic extraction	Clang LibTooling	Compiler-resolved C++ facts
Rust semantic extraction	Pinned rust-analyzer worker	Crate-aware resolved Rust facts
Navigation interchange	SCIP	Definitions, references, implementations, compatibility
Build discovery	Rust	Compilation and crate contexts
Normalization	Rust	Unified versioned semantic schema
Persistence	SQLite	Authoritative snapshots and evidence
Logical inference	Ascent	Generic derived semantic relations
Path and witness search	Rust	Bounded traversal and evidence reconstruction
Semantic validation	Rust test and benchmark harness	Precision, coverage, determinism
Agent interface	MCP Rust SDK	Typed, bounded, read-only tools
Context generation	Rust	Semantically ranked token-bounded snippets
Visualization	Rust API and web frontend	Query-driven semantic inspection

The central product boundary is:

Clang and rust-analyzer produce context-specific semantic facts; Rust validates and persists those facts; Ascent derives generic relations; the graph and explanation engines return bounded, evidence-carrying answers to coding agents.
