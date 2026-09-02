# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

codekb is a local semantic knowledge base for large C++ and Rust repositories. It extracts
compiler-resolved facts (Clang LibTooling for C++, a pinned rust-analyzer worker for Rust),
normalizes them into a language-neutral schema in SQLite, derives relations with Ascent
(embedded Datalog), and serves bounded, evidence-carrying queries to coding agents over MCP
and a CLI.

**`plan/codekb.md` is the authoritative design document.** Read the relevant section before
implementing anything; if a task conflicts with the plan, surface the conflict instead of
guessing. The plan defines the semantic contracts, the crate layout, the fact schema, and the
phase/milestone order.

## Current state

Fully implemented and validated at real scale. The workspace holds all `crates/codekb-*`
members plus the CMake C++ driver (`crates/codekb-clang-driver`, built via
`tools/build-clang-driver.sh`); fixture projects live under `fixtures/` (workspace-excluded,
deliberately broken code); formal models under `specs/` (see "Formal models" below);
fuzzing under `fuzz/` (workspace-excluded, `fuzz/README.md`).

The numbered list at the end of `plan/codekb.md` is the campaign log — read the latest
items (40s-50s) for what just happened and the open follow-ups recorded inside them;
item 0 is the consolidated index of what is still open. Landmark state as of 2026-09-02
(items 43-53): the Linux kernel defconfig (3,089 TUs) indexes fully in ~33min/6.5GB via
per-header block dedup (163M synthesized sessions -> 555k identities, 0 violations), and
a single-file INCREMENTAL update is ~3min end to end — registration 3.9s (item 52's
interned segment lists cut ~2M rows/update to ~3k), normalization 71.5s and validation
85.0s (item 53), decide ~2s (item 50), with a no-change update short-circuiting in ~5s.
C ops-struct function-pointer calls resolve to May candidate sets (callers of
`ext4_file_read_iter` through `f_op->read_iter` work); Autoware C++ ground-truth labels
hold at 1.000/1.000/1.000.

Recurring defect class worth knowing before touching the store: several of those wins
were the SAME mistake in different places — data expanded once per REGISTRATION when
only a per-PHYSICAL-SHARD value (or just a count) was needed. It has appeared as
inflated fact totals (DEFECT-B), whole-table `GROUP BY`s nobody consumed (item 51), a
4.8M-row table with no production reader (item 53), and bulk loads used only for
`.len()` (item 53). Registration multiplicity is ~22x on the kernel, so the pattern is
never a rounding error there. Its mirror image is just as costly: a per-registration
READ must be index-backed against the FULL-INDEX row count, not the incremental one
(item 52's O(n^2) regression, caught only by a kernel run).

External dogfooding targets on this machine (not in the repo):
- Linux kernel tree: `~/program/c/linux` (defconfig, clang-18, `compile_commands.json`,
  live `.codekb` index — do not casually wipe; it is the scale-acceptance artifact).
  Run updates there with `--jobs 8` and
  `CODEKB_CLANG_DRIVER=$PWD/crates/codekb-clang-driver/build/codekb-clang-driver`.
- Autoware container `docker-autoware_workspace-1`: repo `/autoware_workspace`, this repo
  mounted at `/codekb`, driver at
  `/autoware_workspace/.codekb-target/clang-driver-build/codekb-clang-driver`,
  `CARGO_TARGET_DIR=/autoware_workspace/.codekb-target/cargo`, cargo at
  `/home/ytakano/.cargo/bin` (not on PATH); ground-truth labels
  `eval/labels/autoware-core.toml` must stay 1.000^3 after any extractor change.

## Commands

```
cargo build
cargo test
cargo test <test_name>                      # single test
cargo clippy --all-targets -- -D warnings   # must be clean
cargo fmt
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps   # doc gate: no broken intra-doc links
```

Before declaring any Rust change done: build, test, and clippy must all pass, and the code
must be rustfmt-formatted.

## Formal models (specs/)

Two machine-checked models guard the invariant-dense areas; both have caught (or would
have caught) real shipped bugs. **They are a completion gate for changes to what they
model**: if you change the modeled behavior, update the model to match and re-run its
check; if a model check fails against the current implementation, treat it as a potential
real defect first (verify against the code) — never weaken an invariant to make it pass.

- `specs/spin/registration_offsets.pml` (SPIN) — the registration-offset writer rule
  (`next_registration_offsets` in codekb-store/src/reuse.rs, incl. the batch running-sum),
  the virtual-id resolvers (`SymbolNormResolver`, `CallSiteResolver`, `PlacementIndex`),
  interval disjointness, and delete/subset safety. Exhaustive in seconds; run per
  `specs/spin/README.md`. The `-DRESOLVER_NO_TIEBREAK` / `-DWRITER_NO_TIEBREAK` variants
  MUST keep failing (they encode historical bugs 3a3e0cd / pre-86f2fcc).
- `specs/tla/SnapshotLifecycle.tla` (TLA+/TLC) — snapshot lifecycle states/transitions,
  crash recovery, GC shard refcounting, atomic activation, and the (id, created_at)
  reader fingerprint. Run per `specs/tla/README.md` (needs tools/tla2tools.jar, download
  documented there). The Bugs cfg MUST keep failing (item 41's id-only fingerprint).

Modeling lesson recorded in the READMEs: keep SPIN scratch state `hidden`/zeroed and
bounds bug-shape-derived, or the state space explodes (an unreduced attempt hit 1.4e8
states; TLC never finished the offsets model at all).

## Benchmarks

Benchmarks are a completion gate alongside build/test/clippy for any change touching a
performance-relevant path: codekb-store, codekb-normalize, codekb-validate, codekb-graph,
codekb-logic, codekb-query, the extract crates, codekb-clang-driver, or codekb-ra-worker.

```
cargo run -p codekb-bench --release -- micro --save-baseline   # BEFORE starting such work
cargo run -p codekb-bench --release -- micro --check           # AFTER; exit 1 = regression
```

- A regression beyond the tolerance (default 30%) must be fixed — or explicitly justified
  in the commit message — before committing. Never commit a knowingly regressed change
  silently.
- Improvements: include the numbers in the commit message (e.g. "store_ingest -54%").
- Changes affecting extractors or the end-to-end pipeline additionally run
  `cargo run -p codekb-bench --release -- full` (needs the built clang driver).
- Baselines live in `target/bench-baseline.json`: machine-local, never committed. After an
  intentional performance change, re-run `--save-baseline` so the next comparison starts
  from the new reality.

## Rust code rules

All Rust code follows the `rust-hardening` skill (`.claude/skills/rust-hardening/SKILL.md`) —
invoke it when writing or reviewing Rust. The non-negotiable gates:

- Zero warnings and zero clippy findings (`-D warnings`).
- No panicking constructs in non-test code: no `unwrap`/`expect`/`panic!`/`todo!`, no `a[i]`
  indexing or slicing — use `.get()` and propagate `Result`.
- No bare integer arithmetic (`+ - * / %`); use `checked_*` and propagate failure.
- No `as` casts; use `From`/`TryFrom`.
- No swallowed failures: no `.ok()` to drop errors, no default substitution, no `_ = fallible()`.
- Test code (`#[cfg(test)]`, `tests/`, `benches/`, `examples/`) is exempt from the panic bans.
- Suppression only via narrow `#[expect(..., reason = "...")]`, never blanket `#[allow]`.

FFI work (the Clang driver boundary) additionally follows `.claude/skills/rust-c-ffi-safety`.
Coverage work follows `.claude/skills/rust-coverage-meaningful-tests`.

## Architecture (from plan/codekb.md)

Data flows one way through a pipeline; later stages must never reach around earlier ones:

1. **Build discovery** (`codekb-build-cxx`, `codekb-build-rust`) — compilation databases and
   Cargo metadata become explicit *build contexts*. Every fact belongs to exactly one build
   context (translation unit + flags for C++, crate instance + features/cfg for Rust).
2. **Extraction** — out-of-process extractors (`codekb-clang-driver` C++/CMake,
   `codekb-ra-worker` pinned rust-analyzer) speak a versioned IPC protocol to the Rust core.
   Extractor-specific representations never cross into query code. SCIP import is a
   lower-authority navigation bootstrap.
3. **Normalization and validation** (`codekb-normalize`, `codekb-validate`) — snapshot-local
   dense IDs, stable cross-snapshot symbol keys, authority-based precedence, quality gates.
4. **Storage** (`codekb-store`) — SQLite is authoritative. Snapshots are atomic: a failed
   update never touches the active snapshot.
5. **Inference and graphs** (`codekb-logic` with Ascent, `codekb-graph`) — derived relations
   and bounded path search with witness reconstruction.
6. **Query surface** (`codekb-query` → CLI / `codekb-mcp` / `codekb-context` /
   `codekb-viz`) — CLI and MCP share one query service; MCP tools are read-only.

Semantic contracts that every layer must preserve (plan section 3):

- **Resolution is explicit**: `Resolution::{Exact, CandidateSet(CandidateCompleteness),
  Unresolved(ResolutionFailure)}` — invalid state combinations are unrepresentable by design.
- **Modality is separate from resolution**: edges are `Must` or `May`; a path containing any
  `May` edge is a `May` path; derived results are never stronger than their inputs.
- **Unknowns stay visible**: queries report their unresolved frontier; absence of a relation
  must be distinguishable from incomplete analysis.
- **Evidence is mandatory**: every fact carries source span, build context, extractor
  identity/version, and authority. Fields holding an `EvidenceId` are named `evidence`.
- **Determinism**: fixed inputs produce identical normalized facts.

Implementation proceeds in the phase order of plan section 8 (build-context correctness first,
then symbol/call resolution, then inference, then agent-facing features). Don't build later
phases on shortcuts that violate earlier-phase contracts.

## Sub-agents

Two project agents are defined under `.claude/agents/` and are launched with the Agent tool
(`subagent_type: "implementer"` / `"Explore"`). Independent tasks should be launched in
parallel in a single message.

### implementer

For **well-specified implementation work only**: writing Rust from an approved design or plan
section, mechanical refactors, tests that follow existing patterns, Cargo/module boilerplate.
It runs on Sonnet with the `rust-hardening` skill preloaded, and it verifies with
`cargo build`, `cargo test`, and `cargo clippy --all-targets -- -D warnings` before finishing.

Do **not** send it design decisions, architecture changes, or ambiguous requirements — it is
instructed to stop and report rather than guess. The intended workflow is:

1. Resolve the design in the main conversation against `plan/codekb.md` (use the `Plan` agent
   for larger implementation strategies).
2. Compute the blast radius with codekb, not from memory: when changing an existing symbol,
   run `./target/release/codekb query callers <symbol> --include-candidates` and
   `codekb query impact --changed <symbol>`, and build the prompt's file/impact list from
   that output (see "Dogfooding codekb" below). A hand-written file list is unverifiable;
   the query result is.
3. Hand the implementer a self-contained task: which crate/files, the exact plan section it
   implements, and acceptance criteria. It cannot see the conversation, so the prompt must
   carry all context.
4. Review its report; it reports build/test/clippy results honestly, including failures.

### Explore

Fast read-only repository search on Haiku (Read/Grep/Glob plus read-only Bash such as
`git grep` and `cargo metadata` — it never modifies anything). It checks `plan/codekb.md`
first for architecture, schema, phase, and milestone questions. Use it for fan-out questions
where only the conclusion matters ("where is X handled", "which crates reference Y"), to keep
file dumps out of the main context. For a single lookup where the location is already known,
search directly instead.

## Dogfooding codekb

This repository indexes itself; the `codekb` skill (`.claude/skills/codekb/SKILL.md`) is the
full guide. The short version:

- Setup once per session: `cargo build --release -p codekb-cli -p codekb-ra-worker`, then
  `CODEKB_RA_WORKER=$PWD/target/release/codekb-ra-worker ./target/release/codekb update`
  (incremental — seconds since batch extraction).
- Prefer `codekb query callers/impact/paths/effects` over grep for any semantic question
  (who calls X, what breaks if Y changes, can Z panic). Use its output — not memory — to
  write sub-agent task prompts, and re-run `update` after edits so the snapshot stays fresh.
- **Friction is a work item**: a wrong answer, missing capability, or awkward output found
  while using codekb is codekb feedback — fix defects immediately with a regression test,
  record gaps in `plan/codekb.md`'s remaining-work list. Never silently fall back to grep.
