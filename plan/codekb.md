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

Completed:

* Repository baseline: plan, CLAUDE.md, project agents, hardening skills.
* Cargo workspace scaffolding per section 6: all 20 Rust member crates exist as stubs, workspace-level hardening lints are enforced, release builds keep overflow checks, and build, test, clippy `-D warnings`, and rustfmt all pass.
* Phase 0 (partial): docs/semantic-model.md written — normative definitions of build-context identity, default context selection, Resolution/completeness/modality, symbol kinds, stable keys, every core relation's direction and contract, dispatch-kind resolution contracts, query completeness metadata, evidence and authority precedence, MVP supported/unsupported constructs, and fixture obligations.

* Phase 0 complete: docs/semantic-model.md is normative; the codekb-fixtures harness parses expected/facts.toml (schema v1); the full fixture matrix exists under fixtures/ — all 19 C++ features plus supplementary dynamic_loading, parse_failure, missing_build_context, and partial_candidates fixtures, and all 17 Rust features plus dynamic_loading, type_inference_failure, and macro_expansion_unavailable. Harness tests enforce matrix completeness, vocabulary validity, resolution/completeness consistency, coverage of every source-derivable ResolutionFailure variant, and coverage of all five CandidateCompleteness variants. Compilable fixtures compile (clang++ 18 / cargo check); deliberately broken ones fail as intended.

* Phase 1 (partial): codekb-schema implements the section 7 fact types (IDs, Resolution with payloads, facts, evidence, relations, shard keys) with snake_case serde matching the fixture vocabulary; codekb-core implements RepoRoot discovery, lexical path containment, versioned .codekb/config.toml with build-script execution off by default, and init_repository.
* Phase 1 (partial): codekb-store implements the SQLite foundation — user_version-tracked migrations (newer schemas rejected), the full snapshot state machine with the legal-transition table enforced (Ready→Active and Active→GarbageCollectable reserved for the transactional activate_snapshot), atomic activation that demotes the previous active snapshot in the same transaction, per-snapshot dense build-context/file interning with identity-hash dedup and conflict errors, extractor-run metadata, immutability of non-building snapshots, and garbage collection with cascading deletes. Fact tables intentionally deferred to extractor ingestion.

* Phase 1 (partial): build discovery implemented. codekb-build-cxx parses compile_commands.json (arguments and command forms, conservative shell splitting), normalizes flags before hashing (GCC-only deny-list recorded in removed_flags, dependency-generation and diagnostic flags stripped, -Wp, unwrapped, -std last-wins, include/define order preserved), and produces CxxBuildContext with a SHA-256 identity hash over the section 3.1 identity fields plus payload JSON. codekb-build-rust probes the toolchain via an injectable CommandRunner (rustc -vV), discovers default contexts per the semantic model (workspace member lib targets plus root-package bins, package-local default-feature resolution), and produces RustBuildContext with dependency-graph fingerprint and identity hash; run_build_scripts participates in identity.

* Phase 1 complete: the codekb binary wires init / update / status end to end. update runs the snapshot transaction (create → intern discovered C++ and Rust contexts → record main-file hashes → lifecycle to Ready → atomic activation → garbage collection); any failure demotes the new snapshot to Failed and leaves the previous active snapshot untouched (unit-tested acceptance criterion). Rust discovery is auto-skipped with an explicit report when the workspace has no Cargo.toml (enabled-by-default is not user intent); a relative compilation-database `directory` is anchored at the database's own location; error Displays no longer embed their source (the CLI prints the cause chain). status --semantic reports an honest discovered/indexed=0 placeholder until extraction lands.

* Phase 2 complete: the extractor wire protocol lives in codekb-schema::protocol (length-prefixed MessagePack frames with a 64 MiB cap, header with protocol/schema version validation and capability negotiation, streaming fact batches, diagnostics, terminating summary; ExtractorSession/ExtractorWriter enforce sequencing on both sides so malformed output cannot corrupt a snapshot). codekb-store migration 2 adds transactional fact ingestion (evidence/symbols/relations/call_sites/call_targets with rollback on duplicate IDs) and read-back APIs. codekb-scip imports SCIP indexes (scip 0.9 bindings): symbols with stable keys derived from SCIP symbol strings, definition spans, file-level defines/references edges (documented bootstrap granularity), implements relationships, per-(index, language) build contexts, all recorded as SemanticIndexer authority; wired into codekb update via [scip] indexes config. codekb doctor reports every dependency check without short-circuiting. Authority-precedence enforcement (CompilerResolved supersedes SemanticIndexer) is defined in the semantic model and lands with Phase 5 normalization.

* Phase 3 (partial): the codekb-clang-driver skeleton builds under CMake against system Clang 18 (linking clang-cpp/LLVM shared libs), speaks the wire protocol over stdout via a hand-rolled zero-dependency MessagePack encoder (map-keyed structs, string/single-key-map tagged enums — contract documented in protocol.rs "Wire encoding for foreign emitters" and conformance-tested from raw bytes on the Rust side), loads the compile command for --file (with absolute-path matching because Clang's FileMatchTrie drops relative-directory entries), runs SyntaxOnlyAction, forwards diagnostics, and reports parse failure as data in Done rather than as a process error. codekb-extract-cxx spawns the driver with a timeout watchdog and concurrent stderr draining, returning header/batches/diagnostics/summary; integration tests build the real driver (shared std::sync::Once) and exercise member_calls (clean) and parse_failure (failed shard). tools/build-clang-driver.sh builds it.

* Phase 3 (partial): the clang driver emits compiler-resolved core facts — symbols with USR-derived MD5 fingerprints and definition spans (C++ struct and class both normalize to kind "class" per the fixture vocabulary), contains/inherits/references relations, includes edges via PPCallbacks with file-symbol interning (deferred FileID resolution avoids duplicate file entries), and exact direct/constructor/operator calls with must targets; system headers are skipped except as callee stubs; virtual and function-pointer call sites are counted and reported as diagnostics until the dispatch task lands. Integration tests assert the member_calls and overload_resolution fixture expectations structurally.

* Phase 3 (partial): dispatch semantics land in the driver — overrides edges, virtual calls devirtualized via qualified-call detection and Clang's getDevirtualizedMethod or emitted as candidate sets from a whole-TU reverse-override index with completeness complete_within_build_context (cross-TU widening to repository_local and failed-TU degradation to partial are merge-time jobs, per partial_candidates), declared_target and interned receiver types (type table in the batch), function-pointer calls unresolved with a local-init resolution heuristic and dlsym → unsupported_dynamic_loading provenance, member-pointer candidate sets over same-signature methods, template symbols with specializes/instantiates edges (member-level included), macro-generated call sites carrying spelling+expansion evidence spans, and constructs/destroys including best-effort end-of-scope destruction. All 24 C++ fixtures extract without crashes; structural tests cover the six semantically hardest.

* Phase 3 complete / Phase 6 started: codekb update runs the clang driver per C++ context when available (120s timeout per TU), ingests batches transactionally, and records extractor runs; a failed shard (parse errors) is recorded as Failed without failing the update, while driver/protocol errors fail it. status --semantic now derives discovered/indexed/failed from recorded extractor runs. The golden harness (codekb-fixtures::check + codekb-extract-cxx golden tests) validates driver output against every C++ fixture's expected/facts.toml verbatim — signature-suffixed paths reconstruct from display_name — with three documented driver-level exceptions (parse_failure asserts the failed summary, missing_build_context's uncovered file is coordinator-scope, partial_candidates' partial completeness is a merge-time classification checked as complete_within_build_context at driver level). All 23 fixtures pass.

* Phase 4 (partial): codekb-ra-worker skeleton on ra_ap_* 0.0.345 (all rust-analyzer crates pinned to one version) loads the Cargo workspace, matches the requested package/target to its hir::Crate by root file, walks modules and impls (two-pass so Type::method paths are order-independent), and emits symbol/contains facts with defining-module semantic paths, visibility mapping, spans, and evidence over the native ExtractorWriter. codekb-extract-rust mirrors the C++ lifecycle crate. Integration test extracts fixtures/rust/modules and passes the checker on symbols and relations.

* Phase 4 (partial): the worker emits full resolution facts — inherent and trait-static method calls resolve exact with declared trait targets and receiver types, trait-object calls emit candidate sets whose completeness follows trait visibility (repository_local for pub traits in lib targets, complete_within_repository otherwise), path/UFCS/closure/function-pointer calls classify per the dispatch table with dlsym provenance degrading to unsupported_dynamic_loading, extern "C" calls carry crosses_ffi_boundary, macro-expanded calls use call-site spans with macro_generated dispatch, plus reexports, implements/overrides (anonymous {impl#N} symbols where fixtures demand), satisfies_bound at observed instantiations, awaits, and unresolved records for unavailable proc-macro expansion and type-inference failures. All 20 Rust fixtures pass the checker verbatim (integration tests, one per fixture); associated functions in traits/impls are uniformly kind "method".

* Phase 4 complete: codekb update runs the ra-worker per Rust crate context (300s timeout, --run-build-scripts per config), ingests batches, and records extractor runs; failed shards stay non-fatal. Fixing this surfaced a latent multi-session ingest bug: every extractor session assigns zero-based fact IDs, so a second TU or crate in the same snapshot collided on primary keys — codekb-store now provides FactOffsets/offset_batch (rewriting every cross-reference: spans' file IDs, evidence, callers, declared targets, receiver types, call targets, relation endpoints) and the CLI shifts every batch through one running offset set shared across both languages. Store gained all_symbols/all_relations/all_call_sites/all_call_targets/all_evidence readers; an end-to-end golden test updates a trait_objects copy (lib+bin, the collision case) and re-validates the expected facts from store read-back. Per-fixture extractor conformance lives in codekb-ra-worker's 20 integration tests.

* Phase 5 (core) complete: codekb-normalize builds the snapshot-wide identity overlay during update's Normalizing stage — symbols group by full stable key across build contexts, the canonical representative is chosen deterministically by authority (CompilerResolved > SemanticIndexer > Derived > Observed > SyntaxFallback), definition presence, then lowest ID, with a corroborated-by-lower-authority marker; dense norm IDs are assigned in sorted key order; fact_files reconcile against the discovery files table by exact path. Per-context facts are never rewritten (semantic-model 3.1: cross-context merging stays explicit at query time); physical dropping of superseded lower-authority duplicate relations is deferred until the query layer demonstrates the need. Store migration 5 adds norm_symbols/norm_symbol_map/norm_files with a Normalizing-state write guard and read-back APIs; update prints normalization stats and fails on normalization errors.

* Phase 6 (core) complete: codekb-validate checks nine referential and semantic invariants over a snapshot (evidence existence, relation/call endpoint existence, exact = one must target, candidate sets are may with targets, unresolved carries no targets, span files declared — fact_files ∪ discovery files since SCIP resolves against the latter by design — fact contexts interned, norm map complete and bidirectional) and computes the Phase 6 metric subset (resolution counts, unresolved rate, span coverage, context coverage, norm coverage, per-language symbols). The update pipeline's Validating stage now enforces it: any violation demotes the snapshot, so an invalid snapshot can never activate. codekb validate exposes the same report with exit 1 on violations. A full-rebuild determinism test builds two identical repos through the real driver and asserts byte-equal fact and norm read-back — no nondeterminism found. Remaining Phase 6 items (differential tests, labeled real-repository samples, precision/recall thresholds) are codekb-bench scope, deferred until after the query layer.

* Phase 7 complete: codekb-graph loads the call graph over norm identities (edges carry modality, candidate completeness, call site, evidence, and build context; unresolved sites sit in a caller-keyed side table). find_paths runs an iterative simple-path DFS with depth/path caps and a deadline, folds path modality from edge modalities, filters by contexts / candidate inclusion / minimum completeness (ordered Unknown < Partial < RepositoryLocal < CompleteWithinRepository < CompleteWithinBuildContext), and returns the deduplicated unresolved frontier over every visited node. reachable_within (bidirectional BFS), callers_of/callees_of, iterative Tarjan SCC (10k-node chain stack-safety tested), and topological_order (cycles returned as SCC payloads) round out the engine. 33 tests plus a store-backed end-to-end query. Bidirectional path search is deferred to Phase 15 profiling per the plan's optimization ordering.

* Phase 8 complete: codekb-logic runs the Ascent rule pack (ascent 0.8, serial — parallel features off per the scaling policy) over norm-id inputs deduplicated across contexts: transitive_inheritance and transitive_trait_implementation with inheritance lifting, transitive_contains, seeded reaches_from forward reachability (no all-pairs computation), and the plan's change-impact program with definitely/possibly separation plus override-mediated possible edges; the API subtracts definite pairs from possibly and intersects with public API and test sets. witness_chain reconstructs a deterministic predecessor chain per derived pair whose folded modality provably matches the pair's classification (Phase 9 input). Every program is cross-checked against plain-Rust reference implementations on 20 seeded random graphs plus cycle/empty/monotonicity/determinism tests and a store-backed end-to-end impact test. Ascent-generated code carries a module-scoped lint relaxation per the generated-code tier.

* Phase 9 + Phase 10 (service layer) complete: codekb-query exposes the typed query service — search_symbols, get_symbol (with per-context sessions), find_references, find_callers/find_callees (with dispatch, modality, completeness, spans), find_implementations/find_overrides, find_paths (deadline from limits), change_impact — every response wrapped in the shared envelope (snapshot id, coverage from extractor runs, unresolved frontier resolved to file:line + reason, truncated flag, diagnostics) with the plan's default limits (100 results / 10 paths / depth 12 / 5s). explain_impact is the Phase 9 engine: witness chains render as derivation steps carrying source file:line, dispatch reason for may transitions, candidate completeness, and build context; underivable pairs return an explicit NotDerivable error and step counts are bounded. Graph and logic inputs load lazily; all lists are sorted and deterministic. 25 tests including a serialized-response shape snapshot.

* Phase 10 (CLI surface) complete: the codekb query family (search-symbols, symbol, references, callers/callees with --include-candidates, implementations, overrides, paths with completeness/depth/path bounds, impact, explain) runs on the shared QueryService against the active snapshot. Human output always prints the coverage line, truncation notices, and the unresolved frontier — incompleteness is never silent; --json emits the full response envelope. Symbol arguments accept a norm id or an unambiguous name (ambiguity errors list the candidates). Raw SQL and Ascent stay unexposed.

* Phase 10 complete: codekb-mcp (rmcp 3.1, stdio transport, newline-delimited JSON-RPC) serves the 14 read-only tools of the MVP list except get_context_bundle (Phase 12): knowledge_base_status, semantic_coverage, repository_overview, list_build_contexts, search_symbols, get_symbol, find_references, find_callers/find_callees, find_implementations/find_overrides, find_paths, change_impact, explain_relation. Tools are plain testable functions behind thin SDK glue; each call re-opens the query service against the current active snapshot; caller-supplied limits clamp down to the plan defaults and the timeout is fixed; the server binds one RepoRoot and accepts no filesystem paths. codekb serve --mcp wires it (bare serve errors). The name-or-id resolver moved into codekb-query so CLI and MCP share it; the store gained a build_context_payload accessor. Integration test speaks real JSON-RPC to the spawned binary.

* Phase 12 complete: codekb-context plans token-bounded bundles — candidates gathered from the target's definition, exact callers/callees, dispatch candidates, declared interfaces, implementations, and related symbols, scored by a documented integer table with purpose adjustments (Modify/Refactor boost callers, Debug boosts callees, Test boosts implementations), greedy budget fill with duplicate-span dedup, whole-line snippets capped at 120 lines with ceil(bytes/4) token estimates and repo-root path safety, every snippet carrying its role and inclusion reason, over-budget and unreadable candidates reported as omitted, and neighborhood unresolved sites surfaced. Exposed as codekb query context and the get_context_bundle MCP tool (budget clamped to 50k, response wrapped in the standard envelope with truncated = any budget omission). The MVP agent-tool surface (plan section 9) is now fully served.

* Phase 11 complete: `codekb update` reconstructs and reuses unchanged shards instead of re-extracting them. codekb-store gained `Store::shard_batch` (reconstructs one build context's `FactBatch` from an already-ingested snapshot — symbols/relations/call_sites/evidence filtered by `build_context`, call_targets by membership in that shard's call sites, files/types narrowed to whatever the shard's own facts reference, a type's `symbol` link dropped when it points outside the shard) and `retag_context` (rewrites a batch's build-context tag for reuse under a new snapshot), plus `Store::file_hash` (a snapshot's recorded content hash for one path). The CLI's ingest loop now hashes and records every extractor-session file (`FactBatch::files`), not just each shard's main file, so invalidation has something to compare against; an unreadable or out-of-repo path is skipped and counted rather than failing the update, which makes it permanently un-verifiable and so always-reextracted (documented). A new `commands/update/incremental` module decides, per discovered build context, whether the previous active snapshot's matching-identity-hash shard can be reused (its last run succeeded and every file it referenced still hashes the same) or must be extracted fresh, recording a reason either way; a reused shard is copied via `shard_batch` → `retag_context` → `FactOffsets::shift` → `ingest_batch`, its files re-recorded from the already-verified-unchanged hashes (no redundant re-hash), and a `"shard-reuse"` `Succeeded` extractor run recorded so coverage counts it as indexed. `codekb update` defaults to incremental whenever a previous active snapshot exists; `--full` forces fresh extraction of everything, which the update summary's `shards_reused`/`shards_extracted`/capped invalidation printout make visible either way. `codekb status --semantic` gained a stale-contexts line (bounded: skipped with a note past 10,000 recorded files) built on the same `shard_batch`/`file_hash` machinery. Tests cover exact shard-batch partitioning and `retag_context` in `codekb-store`, and, against the real Clang driver, a full incremental lifecycle (extract two shards, reuse both unchanged, reuse one and extract the touched one, then `--full` re-extracts both) with a full-vs-incremental equivalence check (stable-key symbol sets, `(subject key, kind, object key)` relation projections, and `(caller key, dispatch, resolution)` call-site counts), a deleted-shard test (the removed context's symbols are absent from the new snapshot), and a stale-status test.

* Phase 15 (partial): randomized no-panic robustness suites cover the wire protocol, SCIP index parsing, config TOML, and compilation-database JSON (seeded LCG mutations/truncations, no fuzz-infra dependency); spawned extractors get RLIMIT_AS/RLIMIT_CPU via async-signal-safe pre_exec hooks (4 GiB/600s driver, 8 GiB/600s worker defaults, Unix-only, sandboxing beyond rlimits documented as future work); codekb-bench merges all 23 C++ fixtures into one repository and reports update/query timings against the plan's p95 targets (all PASS: search 8ms, callers 9ms, paths 10ms, impact 13ms vs 200ms/500ms/2s/3s targets) plus golden accuracy (23/23), with a JSON report. The merged-repo bench immediately caught a real driver bug — duplicate references edges within one TU rejected by the relations primary key at ingestion — fixed by deduplicating relation emission in FactBuilder.

* Phase 13 (base facts) complete for the emitted subset: RelationKind gained the Phase 13 effect vocabulary; the C++ driver emits throws (thrown type or documented self-edge fallback), allocates (new expressions), and accesses_global_state (mutable namespace-scope globals), and the Rust worker emits contains_unsafe_operation (self-edge), spawns (std::thread::spawn with closure targets), panics (panic-family macros and Option/Result unwrap/expect), and accesses_global_state (statics); reads/writes/borrows/moves/blocks/locks/performs_io/calls_external_symbol are schema-reserved and documented as unemitted. docs/semantic-model.md section 5.7 records direction, contract, extraction method, and limits for each emitted kind. The Rust worker also gained relation dedup mirroring the driver's.

* Phase 13 complete (within the emitted subset): codekb-logic derives effect reachability per EffectKind by reversing the call relation through the seeded reachability program — direct sources ⊆ definitely (must-only chains), possibly kept disjoint by presentation subtraction, overrides deliberately excluded from propagation; unsafe_reachable and public_api_effect are projections, test_reaches_symbol documented as skipped until test facts exist. effect_witness reconstructs a must-preferred chain from a symbol to an effect source with tier-matching modality. Surfaced as codekb query effects / explain-effect and the find_effects / explain_effect MCP tools, with reference cross-checks on seeded random graphs and store-backed tier tests.

* Phase 14 complete (MVP scope): codekb-viz serves a localhost-only (127.0.0.1) JSON API over the query service (status, search, symbol, layered call neighborhood with per-edge evidence IDs and build contexts, impact, effects, explain, snapshot diff) plus a self-contained embedded frontend (vanilla JS + inline SVG, no external assets): solid must / dashed may edges per the plan's visual-semantics table, warning markers on nodes with unresolved sites, an evidence panel per edge, a persistent coverage banner that shows PARTIAL COVERAGE whenever indexed < requested or a frontier exists, and impact/diff tabs. The diff endpoint compares snapshots by stable keys across six of the plan's ten categories (added/removed symbols, changed definitions, changed exact call targets, new unresolved sites, resolved former unknowns); override/trait/public-API/FFI diff categories are documented future work. Wired as codekb serve --viz [--port], mutually exclusive with --mcp.

Next up (in order):

1. Phase 15 remainder: differential tests, profiling-driven optimizations, packaging/release notes.

Everything below this section describes the design and the remaining work; phase sections are annotated when partially complete.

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
