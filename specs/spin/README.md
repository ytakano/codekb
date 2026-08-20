# SPIN model: registration offsets (writer/resolver duality)

Models the per-header-dedup registration-offset rules (plan/codekb.md item 43)
in Promela and checks them exhaustively with SPIN. This replaced the TLA+
attempt at the same model (`specs/tla/`), whose state space did not complete
in TLC within a day; with the reductions below, SPIN finishes the exhaustive
check in seconds. The snapshot-lifecycle model remains in TLA+ (it completed
fine there).

## What is modeled

Two fact families (the tie structure needs no more), a bounded run of
registrations (fresh shards with nondeterministic counts, shared
re-registrations, up to two deletions):

- **Writer under test** — `next_registration_offsets`
  (crates/codekb-store/src/reuse.rs): next offsets come from the registration
  row that is lexicographically greatest by `(off1, off2, cnt1, cnt2)`.
- **Semantic definition** — per-family `MAX(offset + count)`, the original
  formula the optimized rule must equal.
- **Resolver under test** — `SymbolNormResolver`
  (crates/codekb-store/src/facts.rs) / `CallSiteResolver`
  (crates/codekb-validate/src/validate.rs): entries sorted by
  `(offset, count)`, lookup = last entry with `offset <= v`; encoded
  sort-free as "among rows with `off <= v`, maximize `(off, cnt)`".

Invariants, asserted inside `d_step` after every action:
- **O1** writer == semantic max (including after deletions -- the
  subset-safety claim in `next_registration_offsets`' doc comment).
- **O2** nonzero family-1 intervals of live rows are pairwise disjoint.
- **O3** every id inside a live row's interval resolves to exactly that
  row's `(shard, local)`; the id at the high water is not covered.

## State-space reductions (why this finishes where TLC did not)

1. Single sequential process -- the real writer is flock-serialized, so
   there are no interleavings to explore, only value choices.
2. All derived computation inside `d_step` (zero intermediate states).
3. `hidden` scratch variables and proctype locals zeroed at each `d_step`
   end -- residual values otherwise split otherwise-identical states
   (observed: the un-hidden model stored 1.4e8 states and hit an 8 GB
   memory cap; the reduced model stores 361,896).
4. Canonical shard naming (first-appearance indices) kills shard-identity
   symmetry.
5. Bounds chosen against the historical bug shapes, which need only three
   registrations: MAXR=4 registrations, counts in 0..2 (family 2 restricted
   to {0,2} -- its only role is the second lexicographic dimension),
   at most 2 deletions.

## Historical-bug variants (the model's teeth)

Both shipped, were caught live on the Linux kernel index, and are encoded
as `#ifdef` variants that MUST fail:

- `-DRESOLVER_NO_TIEBREAK` -- the 3a3e0cd bug: entries sorted by offset
  only over a GROUP-major flattening, so a later group's zero-count row
  shadows the covering row inside an offset tie. SPIN finds the O3
  violation after 12,668 states: reuse shard A, register a zero-count row
  from a later group at the same offset, and an id inside A's interval
  stops resolving.
- `-DWRITER_NO_TIEBREAK` -- the pre-86f2fcc hazard: high water from a row
  with maximal `off1` alone, no count tie-break (SQL returns an arbitrary
  tied row; the dangerous pick is any row but the chronologically last,
  encoded as the first tied slot). SPIN finds the O1 violation after 65
  states: the zero-count tied row understates the high water and the next
  registration would overlap.

## How to run

```sh
cd specs/spin
spin -a registration_offsets.pml            # current implementation: must pass
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c
./pan -m100000                               # expect: errors: 0, ~362k states

spin -a -DRESOLVER_NO_TIEBREAK registration_offsets.pml   # must FAIL (O3)
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c && ./pan -m100000

spin -a -DWRITER_NO_TIEBREAK registration_offsets.pml     # must FAIL (O1)
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c && ./pan -m100000

spin -t -p [-D<variant>] registration_offsets.pml          # replay a trail
```

`-DMEMLIM=8192` caps pan at 8 GB so a state-space mistake aborts instead of
OOMing the machine (62 GB host with an OOM history).

## Fidelity caveats

- Two families stand in for the five real ones; the tie/lexicographic
  structure is identical.
- Offsets are assigned by the model's own writer rule, mirroring the
  append-only `snapshot_shards` semantics; the SQL index mechanics
  (`MAX(symbol_offset)` + tie scan) are abstracted to the selection rule
  they implement.
- Counts are bounded 0..2 and registrations to 4; the invariants are
  structural (tie handling), not magnitude-dependent.
