# SPIN model: registration offsets (writer/resolver duality)

Models the registration-offset rules (plan/codekb.md item 43, reworked for
item 52's compressed registration model) in Promela and checks them
exhaustively with SPIN. This replaced the TLA+
attempt at the same model (`specs/tla/`), whose state space did not complete
in TLC within a day; with the reductions below, SPIN finishes the exhaustive
check in seconds. The snapshot-lifecycle model remains in TLA+ (it completed
fine there).

## What is modeled

Since migration 14 (item 52) registrations are stored as SEGMENTS -- one row
per `(context, seq)` carrying five BASE offsets plus a reference to an
interned LIST of shards -- while every reader still sees DERIVED per-shard
rows (`offset = segment base + entry prefix`). The model checks the two
halves against each other, with two fact families (the tie structure needs
no more) over a bounded run of segment registrations (fresh interned lists
with nondeterministic counts, segments SHARING an existing list, up to two
segment deletions):

- **Writer under test** — `next_registration_offsets`
  (crates/codekb-store/src/reuse.rs): the lexicographic maximum of the
  segments' stored END vectors (`base + interned list total`), reached in
  the real code by an index-backed `MAX(end_symbol_offset)` plus a tie scan.
  The end columns exist because the aggregate form (`MAX(base + total)` over
  a join) scans the snapshot's whole segment list per registration, and a
  FULL index registers one segment per newly-interned block shard (165,311
  measured mid-run on the kernel) -- the same O(R^2) trap item 43 Stage 7
  fixed for the pre-52 schema, re-introduced and re-fixed while building
  item 52.
- **Semantic definition** — per-family `MAX(offset + count)` over every
  DERIVED row: the pre-52 formula, which every resolver's view of the world
  still implies. The equality is *not* trivial -- it holds only because an
  interned list's stored total equals the sum of its entries' counts, which
  is what makes the entries' prefix chain dense.
- **Resolver under test** — `SymbolNormResolver` and `locate_in_family`
  (crates/codekb-store/src/facts.rs) / `CallSiteResolver`
  (crates/codekb-validate/src/validate.rs): derived rows sorted by
  `(offset, count)`, lookup = last row with `offset <= v`; encoded
  sort-free as "among derived rows with `off <= v`, maximize `(off, cnt)`".

Invariants, asserted inside `d_step` after every action:
- **O1** segment-level writer high water == derived-row semantic max
  (including after deletions -- the subset-safety claim in
  `next_registration_offsets`' doc comment).
- **O2** nonzero family-1 intervals of live DERIVED rows are pairwise
  disjoint.
- **O3** every id inside a live derived row's interval resolves to exactly
  that row's `(shard, local)`; the id at the high water is not covered.

## State-space reductions (why this finishes where TLC did not)

1. Single sequential process -- the real writer is flock-serialized, so
   there are no interleavings to explore, only value choices.
2. All derived computation inside `d_step` (zero intermediate states).
3. `hidden` scratch variables and proctype locals zeroed at each `d_step`
   end -- residual values otherwise split otherwise-identical states
   (observed: the un-hidden model stored 1.4e8 states and hit an 8 GB
   memory cap; the reduced model stores 411,284).
   Scratch separation matters for correctness too, not just size: SPIN
   re-evaluates a `for` range's bound on every iteration, so the invariant
   checker's own row-under-test interval must live in variables the resolver
   inline never touches (`oo`/`oc`) -- sharing them produced a spurious O3
   counterexample while the model was being written.
4. Canonical shard naming (first-appearance indices) kills shard-identity
   symmetry.
5. Bounds chosen against the historical bug shapes, which need only three
   registrations: MAXSEG=3 segments, MAXL=2 interned lists of MAXE=2
   entries, counts in 0..2 (family 2 restricted to {0,2} -- its only role is
   the second lexicographic dimension), at most 2 deletions.

## Historical-bug variants (the model's teeth)

Both shipped, were caught live on the Linux kernel index, and are encoded
as `#ifdef` variants that MUST fail:

- `-DRESOLVER_NO_TIEBREAK` -- the 3a3e0cd bug: derived rows sorted by
  offset only over a GROUP-major flattening, so a later group's zero-count
  row shadows the covering row inside an offset tie. SPIN finds the O3
  violation after 2,032 states: register a shard, then a later-interned
  zero-count shard, then a segment re-sharing the first list at the same
  offset -- and an id inside the covering row's interval stops resolving.
- `-DWRITER_NO_TIEBREAK` -- the pre-86f2fcc hazard at segment granularity:
  high water from the segment with maximal `end1` alone, ties resolved by an
  arbitrary pick (encoded as the first tied slot), so a tie on the first
  family silently understates another family's high water. SPIN finds the O1
  violation after 110 states.

## How to run

```sh
cd specs/spin
spin -a registration_offsets.pml            # current implementation: must pass
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c
./pan -m100000                               # expect: errors: 0, ~411k states

spin -a -DRESOLVER_NO_TIEBREAK registration_offsets.pml   # must FAIL (O3)
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c && ./pan -m100000

spin -a -DWRITER_NO_TIEBREAK registration_offsets.pml     # must FAIL (O1)
gcc -O2 -DSAFETY -DCOLLAPSE -DMEMLIM=8192 -o pan pan.c && ./pan -m100000

spin -t -p [-D<variant>] registration_offsets.pml          # replay a trail
```

Check `spin -a`'s own exit status: a Promela syntax error in a variant
branch leaves the previous `pan.c` in place, so a stale binary can silently
re-run the BASE model and report `errors: 0` for a variant that never
compiled (this happened while reworking the model for item 52).

`-DMEMLIM=8192` caps pan at 8 GB so a state-space mistake aborts instead of
OOMing the machine (62 GB host with an OOM history).

## Fidelity caveats

- Two families stand in for the five real ones; the tie/lexicographic
  structure is identical.
- Offsets are assigned by the model's own writer rule, mirroring the
  append-only `snapshot_registrations` semantics; the SQL mechanics (one
  `MAX(base + total)` aggregate; the two-step segment-then-entry probe in
  `locate_in_family`) are abstracted to the selection rules they implement.
- Interning is modeled by identity of the list index, not by hashing: the
  content-hash step (`registration_list_hash`) is a lookup key, not part of
  the offset algebra.
- Counts are bounded 0..2, segments to 3, list entries to 2; the invariants
  are structural (tie handling), not magnitude-dependent.
