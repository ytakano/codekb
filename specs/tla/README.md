# TLA+ specifications: snapshot lifecycle and registration offsets

Two TLC-checked models of codekb's store internals, written to catch the class of
concurrency/bookkeeping bug that unit tests tend to miss because they require an adversarial
interleaving or a specific numeric tie to show up. Both are grounded in the current Rust
implementation (file:line citations below); two of the checks are deliberately-corrupted
variants that reproduce real historical bugs, to prove the "good" invariants are not vacuous.

> **Note**: the registration-offsets model originally planned here exceeded
> TLC's practical state space (did not complete in a day). It lives in
> **`specs/spin/registration_offsets.pml`** instead, where SPIN with
> aggressive state reduction checks it exhaustively in seconds -- see
> `specs/spin/README.md`. This directory keeps the snapshot-lifecycle model,
> which TLC checks quickly.

## Setup

```sh
# from the repository root
mkdir -p tools
curl -L -o tools/tla2tools.jar \
  https://github.com/tlaplus/tlaplus/releases/latest/download/tla2tools.jar
echo "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88  tools/tla2tools.jar" | sha256sum -c
```

`tools/tla2tools.jar` is gitignored (see the repo root `.gitignore`); every developer downloads
their own copy and verifies the checksum above. JDK 21 (`java -version`) is required. All
commands below are run from `specs/tla/`.

## Files

| File | Purpose |
|---|---|
| `SnapshotLifecycle.tla` | The snapshot state machine + single updater + one reader |
| `SnapshotLifecycle.cfg` | Safety check (I1-I5, exhaustive, bounded crashes) |
| `SnapshotLifecycleLiveness.cfg` | Liveness check (L1, weak fairness, crashes off) |
| `SnapshotLifecycleBugs.cfg` | Bonus: a naive id-only reader check, expected to fail |

## Running the checks

```sh
JAR=../../tools/tla2tools.jar

java -cp $JAR tlc2.TLC -config SnapshotLifecycle.cfg SnapshotLifecycle.tla
java -cp $JAR tlc2.TLC -config SnapshotLifecycleLiveness.cfg SnapshotLifecycle.tla
java -cp $JAR tlc2.TLC -config SnapshotLifecycleBugs.cfg SnapshotLifecycle.tla        # bonus, expected to FAIL

java -cp $JAR tlc2.TLC -workers auto -config RegistrationOffsets.cfg RegistrationOffsets.tla
java -cp $JAR tlc2.TLC -workers auto -config RegistrationOffsetsBugs_ResolverNoTieBreak.cfg RegistrationOffsets.tla   # expected to FAIL
java -cp $JAR tlc2.TLC -workers auto -config RegistrationOffsetsBugs_WriterLastRow.cfg RegistrationOffsets.tla        # expected to FAIL
```

**Never pipe TLC's output through another program you also need the exit code from** (e.g.
`... | tail -150`) -- the shell reports the *pipe's* last command's exit code, not TLC's, so a
timeout-killed or crashed TLC run can look like a clean `0`. Redirect to a file and check
`$?` directly, or read the file afterward.

## Results

_(filled in after each run -- see the state counts, diameters, and wall times below)._

## Invariant <-> code table

| Invariant | Meaning | Grounded in |
|---|---|---|
| I1 `AtMostOneActive` | At most one snapshot is `Active` at a time | `crates/codekb-store/src/store.rs:212-225` (`activate_snapshot` is the only path to `Active`, one atomic transaction) |
| I2 `ActiveImmutable` | An `Active` instance's registrations never change while it stays that instance | `crates/codekb-store/src/store.rs:31-42` (`LEGAL_TRANSITIONS` has no edge INTO a mutable state from `Active`); registration only happens in `Extracting` (`crates/codekb-store/src/reuse.rs:1236+`) |
| I3 `GcRefcount` | Two-level since migration 14 (plan item 52): an interned registration LIST's entries exist iff some segment references that list, and a SHARD exists iff some live list's entries contain it | `crates/codekb-store/src/store.rs` (`collect_garbage`'s two ordered anti-join `DELETE`s: lists first, then shards computed from the already-filtered entries) |
| I4 `GcOnlyCollectable` | Only a `GarbageCollectable` row is ever removed | `crates/codekb-store/src/store.rs:324-354` (`collect_garbage`'s `WHERE state = ?1` on the delete) |
| I5 `ReaderSoundness` | A successful fingerprint check identifies the current Active instance, never a reused-id impostor | `crates/codekb-graph/src/cache.rs:24-130` (the `(id, created_at)` cache-fingerprint fix, plan/codekb.md item 41) |
| L1 | No snapshot instance stays mid-mutable-work forever | `crates/codekb-cli/src/commands/update.rs:1170-1221` (`demote_orphaned_snapshots`'s reason for existing) |
| O1 `WriterEquivalence` | The documented Lex formula matches semantic ground truth (`MAX(offset+count)`) | `crates/codekb-store/src/reuse.rs:1236-1345` (`next_registration_offsets`'s doc comment) |
| O2 `NoOverlap` | Nonzero per-family intervals never overlap | same, the property the offsets exist to guarantee |
| O3 `ResolverCorrect` | Every registered id resolves to its own row; nothing else is reported covered | `crates/codekb-store/src/facts.rs:2532-2589` (`SymbolNormResolver`), `crates/codekb-validate/src/validate.rs:1196-1285` (`CallSiteResolver`) |

## Model-fidelity notes and corrections

- **Update-order correction (SnapshotLifecycle).** The task brief this model was commissioned
  from assumed `promote_stale_snapshots_to_gc`/`collect_garbage` run *before* `activate_snapshot`,
  with the in-flight snapshot still `Ready` at that point (needing an explicit "except the
  in-flight one" carve-out). Reading `crates/codekb-cli/src/commands/update.rs` shows the
  opposite: `materialize_and_activate` (lines 1761-1824) calls
  `store.advance_snapshot(snapshot, Ready)` immediately followed by `store.activate_snapshot(snapshot)`
  (lines 1821-1822), and only *after* `extract_into_snapshot` returns does `run_update`
  (lines 1139-1161) call `promote_stale_snapshots_to_gc` then `collect_garbage`. So the real order
  is `Ready -> Activate -> PromoteStale -> CollectGarbage`, not
  `Ready -> PromoteStale -> CollectGarbage -> Activate`. This matters less than it sounds: by the
  time `PromoteStale` runs, the just-activated snapshot is already `Active` (not `Ready`), so
  `PromoteStale`'s `Failed \/ Ready` filter naturally excludes it -- no "except the in-flight one"
  special case is needed at all. `SnapshotLifecycle.tla`'s `Activate`/`PromoteOneStale` actions
  model the corrected (real) order. This is a documentation-accuracy finding, not a code defect.
- **SQLite transaction granularity collapsed to one TLA+ action per `Store`/`CliError`-returning
  call.** Each real `Store` method that performs a `tx.commit()` is one atomic step; a `Crash`
  can only ever land between two such calls, never inside one, matching SQLite's own atomicity.
- **`created_at` modeled as a strictly-increasing integer counter**, not an RFC 3339 timestamp
  string. The real code's ordering guarantee (`crates/codekb-graph/src/cache.rs:42-44`: "a
  reissued id would have to be created in the same millisecond ... to collide") is exactly
  "strictly monotone across creations" -- the counter is the faithful abstraction, not a
  simplification that hides a real risk. Real wall-clock millisecond timestamps could in
  principle collide across two creations in the same process millisecond; that residual risk is
  the one thing this abstraction does NOT model, and is out of scope for this exercise.
  `SnapshotLifecycle.tla` increments the counter once per `CreateAction`, so it is unique per
  snapshot INSTANCE by construction.
- **Snapshot ids are plain `INTEGER PRIMARY KEY`** (`crates/codekb-store/src/migrations.rs:25-32`,
  no `AUTOINCREMENT`), so SQLite reissues a deleted row's id -- this is exactly why reuse is
  modeled at all, and is not a hypothetical: plan/codekb.md item 41 records it happening live.
- **Registration keyed by (id, `created_at`)**, not bare id, in both specs -- so a
  `RegisterSegment`/`ReuseSegment` action's bookkeeping is never silently reattributed to a LATER
  snapshot instance that reuses the same numeric id after garbage collection.
- **Five virtual-id families collapsed to two** (`f1`, `f2`) in `RegistrationOffsets.tla`. The
  lockstep-offset invariant (`crates/codekb-store/src/facts.rs:2490-2501`: every family advances
  together, once per registration) makes any two families' interaction fully representative of
  all `C(5,2) = 10` pairs -- a third family adds no new tie shape.
- **`codekb-graph`'s on-disk cache is not modeled as a separate component.** I5 checks the
  fingerprint-matching PRINCIPLE the cache relies on (an (id, created_at) pair, not id alone),
  not the cache file's read/write/rename mechanics, which are a separate (already best-effort,
  never-fails-the-query) concern per that module's own doc comment.
- **`Failed` snapshots left behind by a whole run of always-failing updates are never GC'd within
  that same finite run** (`promote_stale_snapshots_to_gc`/`collect_garbage` only run on
  `run_update`'s success path, `update.rs:1154-1155`). This does not violate any invariant or
  liveness property stated here -- `Failed` is not a *mutable* state, so L1 ("no snapshot stays
  mutable forever") is unaffected, and the leak self-heals the moment any later update succeeds
  (`promote_stale_snapshots_to_gc` scans every `Failed`/`Ready` row, not just the current cycle's).
  Noted here as an observation, not a defect: it did surface while writing `L1_EventuallySettles`,
  which is phrased to allow a permanently-orphaned `Failed` row when the run's creation budget is
  exhausted mid-failure, rather than (incorrectly) asserting every run drains to Active-only.

## Counterexample summaries

### Bonus: naive (id-only) reader check -- `SnapshotLifecycleBugs.cfg`

`I5_Naive_WouldBeSound` (a hypothetical check that trusts `readerFp.id = ActiveInstance` alone,
dropping `created_at`) is violated at depth 26 (2,129,988 states generated, 11s). Trace shape:

1. Snapshot `s1` (created at counter value 0) is created, walked to `Ready`, and `Activate`d.
2. The reader captures `readerFp = [id |-> "s1", createdAt |-> 0]`.
3. The updater process crashes (`Crash`, `crashesLeft: 2 -> 1`) while `s1` is still `Active`
   (the crash is mid-cycle for the *next* update, not touching `s1`).
4. A second snapshot `s2` (`createdAt = 1`) is created and activated; the first cycle's own
   `PromoteStale`/`CollectGarbage` demotes and deletes `s1`, freeing id `"s1"`.
5. A third snapshot reuses the now-free id `"s1"` (`createdAt = 2`) and is itself walked to
   `Ready` and `Activate`d (state 26).
6. At state 26, `ActiveInstance = "s1"` again (the THIRD, unrelated instance) and
   `readerFp.id = "s1"` still matches -- but `readerFp.createdAt = 0 # 2 = snapshots["s1"].createdAt`.
   The naive id-only check would report success and hand back data for the wrong (long-deleted)
   snapshot instance. The real, two-field check (`I5_ReaderSoundness`, which the safety cfg
   confirms holds exhaustively) rejects this because `createdAt` does not match -- exactly the
   discipline `crates/codekb-graph/src/cache.rs:38-44` implements for the real, previously-fixed
   plan/codekb.md item 41 bug.

### Bug (a): `ResolverNoTieBreak` -- reproduces commit `3a3e0cd`

_(filled in below with the exact trace)_

### Bug (b): `WriterLastRow` -- reproduces the hazard commit `86f2fcc` guards against

_(filled in below with the exact trace)_

### Bug (b): `WriterLastRow` -- reproduces the hazard commit `86f2fcc` guards against

_(filled in below with the exact trace)_
