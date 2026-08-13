---
name: codekb
description: >-
  Use codekb on THIS repository (dogfooding) whenever a development task needs
  semantic structure of the codekb codebase itself: who calls a function, what
  implements a trait, blast radius of changing a store/schema/query API, call
  paths between crates, which code panics/uses unsafe, or a context bundle for
  editing a symbol. Prefer it over grep for callers/implementations/impact/
  reachability questions across the codekb-* crates. Additionally: every
  friction encountered while using it (bug, missing feature, awkward output)
  is a codekb defect — fix codekb itself, don't silently work around it. Not
  for text search, comments, or fixtures/ (excluded from the workspace).
---

# codekb on codekb (dogfooding)

This repository is codekb's own source. Use the locally built binaries to
query it, and treat every rough edge you hit as input to codekb's development.

## Setup (local binaries, once per session)

Always use **release** builds: the rust-analyzer worker is an order of
magnitude slower in debug mode, and extraction dominates update time.

```bash
cargo build --release -p codekb-cli -p codekb-ra-worker
bash tools/build-clang-driver.sh                     # C++ driver (already Release; not needed for this repo)
export CODEKB_RA_WORKER=$PWD/target/release/codekb-ra-worker
```

Then, from the repository root:

```bash
./target/release/codekb status --semantic 2>/dev/null || ./target/release/codekb init
./target/release/codekb update      # incremental; re-run after you edit source
```

Notes for this repository:
- Rust-only: there is no compile_commands.json at the root; the C++ facts here
  come from fixtures, which are deliberately excluded. Expect Rust contexts
  only (one per workspace crate lib/bin target).
- The first `update` loads the workspace per crate through rust-analyzer and
  is slow (minutes); later updates reuse unchanged shards. Run it in the
  background and keep working.
- After editing code, the snapshot is stale (`status --semantic` reports it);
  `update` before re-querying what you changed.
- Concurrent `codekb update`s serialize on `.codekb/update.lock` — safe to
  run from parallel agents; later ones wait.

## The resident daemon (plan/codekb.md item 17, Phase B'-2)

`codekb query`/`codekb update` are thin clients: the first query with no
daemon reachable auto-spawns one (`.codekb/codekb.sock`), which then keeps a
warm derived query model (indices, call graph) in memory instead of
rebuilding it from scratch on every invocation. This is transparent — you do
not need to start it yourself — but two things matter when developing codekb
itself:

- **After rebuilding the `codekb`/`codekb-mcp` binaries, a running daemon is
  STALE.** The version handshake (binary version + schema version + build
  fingerprint) auto-restarts a mismatched daemon on the very next CLI call, so
  this is usually invisible — but if a query behaves unexpectedly right after
  a rebuild, run `./target/release/codekb daemon status` to check whether the
  version match line says "no", and `./target/release/codekb daemon stop` to
  force a clean respawn.
- **`codekb update` runs as a daemon job when a daemon is up** (still
  serialized through the same `.codekb/update.lock` flock as the direct
  path — no double-write hazard), polling and printing `[daemon] <phase>`
  progress lines instead of running inline.
- **`codekb serve --mcp` (stdio MCP) proxies to the daemon too** (plan item
  23): it auto-spawns/reconnects through the same machinery as
  `query`/`update` and then relays raw bytes between stdin/stdout and the
  daemon's socket, so an MCP client (this agent included) shares the
  daemon's warm model and its `run_update`/`update_job_status` tools work
  over stdio instead of answering `jobs_unavailable`. Set
  `CODEKB_NO_DAEMON=1` to force the old direct, updater-less
  `codekb_mcp::serve_stdio` behavior (every test does this for
  determinism).
- **Optional: let the daemon watch the tree** — `[daemon] watch = true` in
  `.codekb/config.toml` (or `codekb daemon run --watch` by hand) makes the
  daemon submit an incremental update job automatically after edits (2s
  debounce; `.codekb/`, `target/`, `.git/`, `fixtures/` ignored; bursts
  coalesce behind the running job). With it on, the "re-run `update` after
  you edit" steps above mostly take care of themselves — but check
  `status --semantic` before trusting an answer right after a large edit
  burst, since the watcher's update may still be running.
- **SIGHUP is ignored, on purpose**: closing the terminal that spawned the
  daemon (or its parent process exiting) sends SIGHUP, but the daemon logs
  one line and keeps running — it is meant to outlive its spawning terminal;
  only idle-exit, SIGTERM/SIGINT, or `codekb daemon stop` end it.
- **Benchmarking the direct (cold-open) path**: `codekb daemon stop` first, or
  set `CODEKB_NO_DAEMON=1`, so a warm daemon does not silently make a
  "direct-path" measurement misleading.
- **Tests and CI must set `CODEKB_NO_DAEMON=1`** (every integration test in
  this workspace already does — see `crates/codekb-cli/tests/*.rs`'s shared
  `codekb`/`codekb_direct` helpers) so a daemon left resident on the machine
  never makes a test suite run nondeterministic. `crates/codekb-cli/tests/
  daemon.rs` is the one suite that deliberately exercises the daemon itself,
  always through an isolated `$CODEKB_SOCKET` in a per-test temp directory.

## The contract you must respect

Every response carries `semantic_coverage`, an `unresolved_frontier`, and
`truncated`. Absence of a result is meaningful only when coverage is full AND
the frontier is empty AND truncated is false — otherwise report the gap, not
a false negative. `exact`/`must` is compiler-certain; `candidate_set`/`may`
(trait objects) is a possibility with a completeness class; translate them
honestly in anything you tell the user.

## Recipes for developing codekb

- **Before changing a public API** (schema types, Store methods, QueryService,
  protocol): `query callers <symbol> --include-candidates` then
  `query impact --changed <symbol>` — the definitely list is the set of
  crates/tests you must touch; verify surprises with `query explain`.
- **Editing a symbol**: `query context <symbol> --purpose modify` for a
  ranked snippet bundle instead of opening files one by one.
- **Layering checks** (the plan's one-way pipeline): `query paths --from
  <lower-layer symbol> --to <upper-layer symbol>` — a path from store/graph
  code into extractor code indicates a layering violation.
- **Hardening sweeps**: `query effects panics` / `query effects
  contains_unsafe_operation` — non-test hits are candidate rust-hardening
  violations worth checking.
- Diagnostics against a fast-moving tree: before treating "0 callers" as
  ground truth while edits are landing, refresh the snapshot (`update`) —
  a stale index answers confidently about code that no longer exists.
- Symbol arguments accept a norm id or an unambiguous name
  (`codekb_store::Store::ingest_batch` style paths); ambiguity errors list
  candidates. A crate-root `pub use` re-export path resolves too, even
  though it is fully module-qualified internally (`codekb_store::store::
  Store::ingest_batch`) — the resolver tries an exact qualified-name match,
  then a segment-subsequence match (the argument's `::`-segments as an
  in-order subsequence of the symbol's, anchored at both ends), then
  substring search (plan/codekb.md item 26).
- **Preparing a sub-agent delegation**: build the task prompt's "files to
  touch / call sites to update" list from `query callers` + `query impact`
  output, not from memory — the query result is verifiable and catches the
  call site you forgot. Paste the relevant query output into the prompt so
  the sub-agent inherits evidence, not assertions. After the sub-agent's
  edits land, re-run `update` (incremental, seconds) before the next
  semantic query.

## The dogfooding rule: friction is a work item

When using codekb on this repository you hit a bug, a missing capability, a
misleading output, or an awkward workflow — **do not silently fall back to
grep and move on**. That observation is exactly the product feedback this
exercise exists to produce. Instead:

1. Reproduce it minimally (the failing command + expected vs actual).
2. Classify it: defect (wrong/missing facts, crash, contract violation) or
   gap (capability the plan lists as deferred, or a new need).
3. For defects: fix codekb now, following CLAUDE.md — resolve the design
   against plan/codekb.md, implement (rust-hardening gates: build, test,
   clippy -D warnings, fmt), add a regression test that would have caught it,
   and commit before continuing the original task.
4. For gaps: add them to plan/codekb.md's "Remaining work" list with the
   concrete use case; implement now only if the original task is blocked on
   it, otherwise finish the task first.
5. Either way, note in your final report that dogfooding produced the finding.

Fall back to grep/Read for the original task only after the friction is
recorded (and fixed, if it was a defect) — never as a way to avoid it.

## When NOT to use codekb here

- Text/comment/TODO search → grep.
- fixtures/ content (excluded from the workspace by design; its C++/Rust
  projects are extraction targets, not part of codekb's own code).
- plan/codekb.md and docs/ questions → read them directly; they are the
  authority on design, codekb only indexes the code.
