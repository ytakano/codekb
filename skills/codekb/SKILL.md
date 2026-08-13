---
name: codekb
description: >-
  Query compiler-verified semantic facts about a C++/Rust repository instead of
  reconstructing them from text. Use whenever the task needs semantic structure:
  who calls a function (including virtual/trait dispatch candidates), what
  implements or overrides a symbol, whether a change to X can affect Y, call
  paths between two symbols, which code panics/allocates/uses unsafe, or a
  token-bounded context bundle for editing a symbol. Prefer it over grep for
  any "callers / implementations / impact / reachability" question in a
  repository that has a .codekb directory (or a compile_commands.json / Cargo
  workspace you can index with `codekb update`). Do NOT use it for plain text
  search, comments/docs, or languages other than C++ and Rust.
---

# codekb: semantic queries for C++/Rust repositories

codekb stores compiler-resolved facts (Clang / rust-analyzer) in a local
snapshot and answers bounded, evidence-carrying queries. Its defining property:
**it tells you what it does not know.** Your job is to relay that honestly.

## Setup check (once per session)

1. If an MCP server named codekb is connected, use its tools; otherwise use the
   CLI (`codekb ... --json`). Both expose the same queries.
2. `codekb status --semantic` (or the `knowledge_base_status` tool):
   - No active snapshot → run `codekb update` (needs `compile_commands.json`
     for C++ and/or a Cargo workspace; `codekb doctor` diagnoses what's missing).
   - "stale contexts: N" → the index lags the working tree; run `codekb update`
     (incremental — cheap) before trusting answers.
3. After you edit source files, the snapshot is stale until the next
   `codekb update`. Re-run it before re-querying anything you changed
   (incremental updates reuse unchanged shards and take seconds).
4. Read the `codekb update` summary before trusting the index: "failed
   shards", "degraded cfg shards" (the target configuration could not be
   evaluated — facts exist but lack feature/target_arch gating), or a large
   "missing files" count all mean answers over the affected crates are
   incomplete. Say so when reporting.

## The contract you must respect

Every response carries `semantic_coverage {requested, indexed, failed}`, an
`unresolved_frontier`, and a `truncated` flag.

- **Absence of a result is meaningful only when coverage is full
  (indexed == requested, failed == 0) AND the unresolved frontier is empty AND
  truncated is false.** Otherwise say "no callers found *in the indexed
  contexts*; N call sites could not be resolved", never "there are no callers".
- **must vs may**: `exact`/`must` edges are compiler-certain. `candidate_set`/
  `may` edges are possibilities (virtual dispatch, trait objects). A path
  containing any `may` edge is a *possible* path. Translate accordingly:
  "X definitely calls Y" only for must; "X may call Y (virtual dispatch,
  3 candidates)" for may.
- **Candidate completeness**: `repository_local` means external code could add
  targets the index cannot see (open hierarchy / pub trait); `partial` means a
  build context failed and targets may be missing — mention this when the
  distinction matters (e.g. exhaustive-impact claims).
- **Unresolved frontier entries** (function pointers, dlopen, unexpanded proc
  macros...) are the analysis boundary. When one sits near your query target,
  report it as a caveat.
- An **empty candidate set** (a dyn/virtual call with zero visible targets) is
  not `Unresolved`: with an open completeness class it means the implementors
  live outside the indexed scope — say "no implementors visible in this
  index", not "this call goes nowhere".

## Build configurations (feature/target-switched projects)

Facts are per build context: by default codekb indexes one configuration
(default features + host triple for Rust; the compile_commands.json entries
for C++). A project that switches architecture or platform via cargo features
or custom targets (kernels, embedded, BSP variants) needs those configurations
declared in `.codekb/config.toml` — otherwise the code behind the other
configurations is **absent, not analyzed**:

```toml
[[rust.contexts]]
name = "raspi5"
features = ["raspi5"]
no_default_features = true
target = "targets/aarch64-kernel.json"   # triple or custom target-spec JSON
packages = ["my-kernel"]                 # cargo -p selection; restricts which packages become contexts here (see caveat below)
```

Each entry becomes its own set of build contexts; a non-empty list replaces
the default. Shared symbols unify across configurations (stable keys), so
`get_symbol` shows every configuration's view. `packages` (empty by default)
restricts discovery to the `cargo build -p`-style selected-package closure, so
a workspace member outside that closure (e.g. an alternate-architecture
sibling) never contributes contexts here. Caveat: cargo feature unification
can still blend features into a *shared* dependency crate's own recorded
features when other workspace members request them — `codekb-ra-worker`'s
`--select` is meant to correct that inside rust-analyzer's crate graph too,
but this is currently a known limitation against the pinned rust-analyzer
release (see `codekb-ra-worker::resolve`'s module doc comment); the recorded
per-context `active_cfgs` (extractor-run diagnostics) is the ground truth for
what was actually applied, and a survived-unification case surfaces as a
`Warning` diagnostic there rather than silently.

`cxx.compile_commands` accepts a single path or a list, and each entry may be
a glob pattern — the natural shape for a colcon/ROS 2 workspace, which writes
one `compile_commands.json` per package under `build/<pkg>/`:

```toml
[cxx]
compile_commands = ["build/*/compile_commands.json"]
```

Every matched database's contexts are chained into the same snapshot. A
glob that matches zero files is only a warning (a workspace before its first
build legitimately has none yet); a literal path that does not exist is
still a hard error.

## Recipes

**Resolve a symbol first.** Every query takes a numeric norm id or an
unambiguous name. Start with `search_symbols` / `codekb query search-symbols
<pattern>`; on ambiguity the error lists candidates — pick by qualified name.
A crate-root `pub use` re-export path resolves too (e.g.
`codekb_store::Store::ingest_batch` for the module-qualified
`codekb_store::store::Store::ingest_batch`): resolution tries an exact
qualified-name match, then a segment-subsequence match, then substring
search (plan/codekb.md item 26).

**Before modifying a function** (the default safety recipe):
1. `find_callers <sym> --include-candidates` — direct blast radius, including
   dynamic-dispatch candidates.
2. `change_impact --changed <sym>` — transitive: `definitely` (must-chains) vs
   `possibly` (any may edge), plus affected public API and tests.
3. Justify any surprising pair with `explain_relation` (impact) — it returns
   the derivation chain with file:line evidence per step.

**To edit or understand a symbol**: `get_context_bundle {symbol, purpose,
budget?}` / `codekb query context <sym> --purpose modify` — a ranked,
token-bounded snippet set where every snippet states its inclusion reason and
omitted candidates are listed. Purposes: understand, modify, debug, review,
test, refactor (they reorder callers/callees/implementations).

**Delegating work to sub-agents**: build the delegation prompt's "files to
touch / call sites to update" list from `find_callers` + `change_impact`
output rather than from memory, and paste the query output into the prompt —
the sub-agent then inherits verifiable evidence, and the call site you forgot
shows up before the edit instead of after. Re-run `codekb update` once the
sub-agent's edits land.

**Reachability / layering questions**: `find_paths --from A --to B
[--include-candidates] [--min-completeness ...]` — bounded (depth 12, 10 paths,
5s by default); `truncated: true` means "more may exist", not "that's all".

**Effect questions** ("can this panic / allocate / touch globals / reach
unsafe?"): `find_effects {effect}` with effect ∈ throws, allocates, panics,
contains_unsafe_operation, spawns, accesses_global_state, awaits, crosses_ffi;
tiers: `direct` < `definitely` (must-chains) < `possibly`. Justify with
`explain_effect`. Detection limits are documented (e.g. index-out-of-bounds
panics are NOT detected) — don't present tiers as a completeness proof.

## Tool/CLI map

| Question | MCP tool | CLI |
|---|---|---|
| index health | knowledge_base_status, semantic_coverage | `status --semantic`, `doctor` |
| find a symbol | search_symbols, get_symbol | `query search-symbols`, `query symbol` |
| who calls / what is called | find_callers, find_callees | `query callers/callees [--include-candidates]` |
| who implements / overrides | find_implementations, find_overrides | `query implementations/overrides` |
| uses of a symbol | find_references | `query references` |
| path between symbols | find_paths | `query paths --from --to` |
| change blast radius | change_impact, explain_relation | `query impact --changed`, `query explain` |
| effects | find_effects, explain_effect | `query effects`, `query explain-effect` |
| editing context | get_context_bundle | `query context --purpose` |

All tools are read-only and bounded (limit ≤ 100 results, ≤ 10 paths, depth
≤ 12, 5s timeout — clamped, not overridable). Facts are per build context
(features/cfg/TU): code disabled under the indexed configuration is absent, not
analyzed.

## Daemon (transparent; usually nothing to do)

`codekb query`/`codekb update` are thin clients over a resident background
daemon that keeps the derived query model (indices, call graph) warm instead
of rebuilding it — O(1) per call instead of O(total facts) — every SQLite
read still goes through the same authoritative on-disk snapshot.

- **Auto-spawn**: the first query with no daemon reachable starts one
  automatically (`.codekb/codekb.sock`); nothing to configure. A version/
  schema handshake auto-restarts a daemon left over from an older `codekb`
  build.
- `codekb daemon status` / `codekb daemon stop` inspect or stop it by hand.
- `codekb update` runs as a daemon job (progress printed, still serialized
  against direct writers) when a daemon is reachable, otherwise directly.
- **MCP over stdio proxies to the daemon too**: `codekb serve --mcp` shares
  the same warm model and job worker as the CLI, so `run_update`/
  `update_job_status` work from an MCP client without a separately-running
  daemon process to manage.
- **Optional file watching**: `codekb daemon run --watch`, or `[daemon]
  watch = true` in `.codekb/config.toml` (the config form also applies to
  auto-spawned daemons), makes the daemon turn source changes into
  incremental update jobs automatically (2s debounce; `.codekb/`, `target/`,
  `.git/`, `fixtures/` ignored) — the snapshot then tracks the working tree
  without manual `codekb update` calls.
- `CODEKB_NO_DAEMON=1` forces the direct path (every non-interactive/CI
  invocation of `codekb` should set this for determinism).
- The daemon ignores SIGHUP (it outlives its spawning terminal by design) —
  only idle-exit, SIGTERM/SIGINT, or `codekb daemon stop` end it.

## When NOT to use codekb

- Text/comment/string search, TODO hunting → grep.
- Files not covered by any build context (scripts, docs, disabled cfg branches).
- Rust proc-macro-generated facts when the repo was indexed without
  build-script permission — those show up as `unresolved_macro_expansion`,
  which is codekb telling you to fall back to reading the source.
