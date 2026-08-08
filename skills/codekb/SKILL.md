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
   `codekb update`. Re-run it before re-querying anything you changed.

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

## Recipes

**Resolve a symbol first.** Every query takes a numeric norm id or an
unambiguous name. Start with `search_symbols` / `codekb query search-symbols
<pattern>`; on ambiguity the error lists candidates — pick by qualified name.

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

## When NOT to use codekb

- Text/comment/string search, TODO hunting → grep.
- Files not covered by any build context (scripts, docs, disabled cfg branches).
- Rust proc-macro-generated facts when the repo was indexed without
  build-script permission — those show up as `unresolved_macro_expansion`,
  which is codekb telling you to fall back to reading the source.
