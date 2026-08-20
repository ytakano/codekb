/*
 * SPIN model of codekb's registration-offset rules (plan/codekb.md item 43).
 *
 * Models, with TWO fact families (the tie structure needs no more):
 *   - the WRITER high-water rule (crates/codekb-store/src/reuse.rs
 *     next_registration_offsets): next offsets come from the registration row
 *     that is lexicographically greatest by (off1, off2, cnt1, cnt2), plus
 *     that row's counts; semantically it must equal the per-family
 *     MAX(offset + count) over all rows (the original formula).
 *   - the RESOLVER rule (crates/codekb-store/src/facts.rs SymbolNormResolver,
 *     crates/codekb-validate CallSiteResolver): entries sorted ascending by
 *     (offset, count), lookup(v) = last entry with offset <= v, covered iff
 *     v - offset < count. Equivalently (used here, avoiding sorting): among
 *     rows with off <= v, take the row maximizing (off, cnt); covered iff
 *     v - off < cnt.
 *
 * Historical-bug variants, each of which MUST make an assertion fail
 * (the model's teeth -- both bugs shipped and were caught on the kernel):
 *   -DRESOLVER_NO_TIEBREAK  the 3a3e0cd bug: entries sorted by offset ONLY,
 *     over a GROUP-major pre-order (all of shard A's registrations, then
 *     shard B's, ...) with a stable sort, so partition_point can pick a
 *     later group's zero-count row within an offset tie. Encoded as: among
 *     rows with off <= v, maximize (off, groupPos) where groupPos is the
 *     group-major flatten position.
 *   -DWRITER_NO_TIEBREAK  the pre-86f2fcc hazard: high water from a row with
 *     maximal off1 alone, ties resolved nondeterministically (no count
 *     tie-break).
 *
 * State reduction vs the TLA+ attempt: single sequential process (the real
 * writer is flock-serialized), all invariant computation inside d_step
 * (zero intermediate states), canonical shard naming, counts 0..2,
 * at most MAXR registrations ever (deletes allowed but slots are not
 * reused, mirroring append-only snapshot_shards rows within a snapshot).
 */

#define MAXR 4      /* total registrations ever (the historical bug shapes need 3) */
#define MAXS 4      /* distinct shards                     */
#define MAXC 2      /* per-family count upper bound        */
#define MAXOFF (MAXR * MAXC + 1)

/* Registration table. Slot i is used iff i < nregs; alive[i] = 0 marks a
 * deleted registration (DeleteRegistration checks the subset-safety claim
 * in next_registration_offsets' doc comment). */
byte nregs = 0;
byte off1[MAXR]; byte off2[MAXR];
byte cnt1[MAXR]; byte cnt2[MAXR];
byte shard[MAXR];           /* canonical shard index                */
bool alive[MAXR];
byte nshards = 0;
byte ndeletes = 0;  /* subset-safety needs few deletes; cap to bound the space */
byte shardCnt1[MAXS]; byte shardCnt2[MAXS];  /* a shard's fixed counts */

/* Scratch (deterministic, assigned and consumed within one d_step).
 * `hidden` excludes them from the state vector -- without this, residual
 * scratch values split otherwise-identical states and explode the space. */
hidden byte hw1, hw2;       /* writer-under-test's next offsets     */
hidden byte mx1, mx2;       /* semantic per-family MAX(off+cnt)     */
hidden byte best, i, j, v, cover, cshard, clocal;

/* ---- writer under test ------------------------------------------------ */
/* Lexicographic max over (off1, off2, cnt1, cnt2) among ALIVE rows, then
 * next_f = off_f + cnt_f. (The real code reaches the same row via an
 * index-backed MAX(symbol_offset) plus a tie scan; the selection rule is
 * what matters.) */
#ifndef WRITER_NO_TIEBREAK
inline writer_next() {
  best = 255;
  for (i : 0 .. MAXR-1) {
    if
    :: i < nregs && alive[i] ->
       if
       :: best == 255 -> best = i
       :: best != 255 &&
          (off1[i] > off1[best]
           || (off1[i] == off1[best] && off2[i] > off2[best])
           || (off1[i] == off1[best] && off2[i] == off2[best]
               && cnt1[i] > cnt1[best])
           || (off1[i] == off1[best] && off2[i] == off2[best]
               && cnt1[i] == cnt1[best] && cnt2[i] > cnt2[best])) -> best = i
       :: else -> skip
       fi
    :: else -> skip
    fi
  }
  if
  :: best == 255 -> hw1 = 0; hw2 = 0
  :: else -> hw1 = off1[best] + cnt1[best]; hw2 = off2[best] + cnt2[best]
  fi
}
#else
/* BUG VARIANT: max off1 alone, no count tie-break (the pre-86f2fcc hazard:
 * SQL returns an arbitrary row among offset ties). The dangerous arbitrary
 * pick is any row other than the chronologically last; taking the FIRST
 * tied slot (a zero-count row registered before the covering one) encodes
 * it concretely. */
inline writer_next() {
  best = 255;
  for (i : 0 .. MAXR-1) {
    if
    :: i < nregs && alive[i] &&
       (best == 255 || off1[i] > off1[best]) -> best = i
    :: else -> skip
    fi
  }
  if
  :: best == 255 -> hw1 = 0; hw2 = 0
  :: else -> hw1 = off1[best] + cnt1[best]; hw2 = off2[best] + cnt2[best]
  fi
}
#endif

/* ---- semantic definition ---------------------------------------------- */
inline semantic_max() {
  mx1 = 0; mx2 = 0;
  for (i : 0 .. MAXR-1) {
    if
    :: i < nregs && alive[i] ->
       if :: off1[i] + cnt1[i] > mx1 -> mx1 = off1[i] + cnt1[i] :: else -> skip fi;
       if :: off2[i] + cnt2[i] > mx2 -> mx2 = off2[i] + cnt2[i] :: else -> skip fi
    :: else -> skip
    fi
  }
}

/* ---- resolver under test (family 1; family 2 is symmetric and the tie
 * structure is identical, so checking one family suffices) --------------- */
/* Sets cover/cshard/clocal for virtual id v. */
inline resolve1() {
  best = 255;
  for (j : 0 .. MAXR-1) {
    if
    :: j < nregs && alive[j] && off1[j] <= v ->
       if
       :: best == 255 -> best = j
#ifndef RESOLVER_NO_TIEBREAK
       /* current impl: among off-ties prefer larger count */
       :: best != 255 &&
          (off1[j] > off1[best]
           || (off1[j] == off1[best] && cnt1[j] > cnt1[best])) -> best = j
#else
       /* BUG VARIANT: stable sort by offset over GROUP-major order = among
        * off-ties the LARGEST group-major flatten position wins. Flatten
        * position orders by (shard, slot); shards are canonical (first
        * appearance order), matching the Vec<ShardGroup> flattening. */
       :: best != 255 &&
          (off1[j] > off1[best]
           || (off1[j] == off1[best]
               && (shard[j] > shard[best]
                   || (shard[j] == shard[best] && j > best)))) -> best = j
#endif
       :: else -> skip
       fi
    :: else -> skip
    fi
  }
  if
  :: best != 255 && v - off1[best] < cnt1[best] ->
     cover = 1; cshard = shard[best]; clocal = v - off1[best]
  :: else -> cover = 0; cshard = 255; clocal = 255
  fi
}

/* ---- invariant check, run inside d_step after every action ------------- */
/* O1: writer == semantic max (holds for any subset => also after deletes).
 * O2: nonzero family-1 intervals of alive rows are pairwise disjoint.
 * O3: for every alive row and every v in its family-1 interval, the
 *     resolver returns exactly (that row's shard, v - off); and the id at
 *     the high water is not covered. */
inline check_invariants() {
  writer_next();
  semantic_max();
  assert(hw1 == mx1 && hw2 == mx2);          /* O1 */
  for (i : 0 .. MAXR-1) {
    if
    :: i < nregs && alive[i] && cnt1[i] > 0 ->
       for (j : 0 .. MAXR-1) {
         if
         :: j < nregs && alive[j] && cnt1[j] > 0 && j != i ->
            assert(off1[i] + cnt1[i] <= off1[j]
                   || off1[j] + cnt1[j] <= off1[i])   /* O2 */
         :: else -> skip
         fi
       };
       for (v : off1[i] .. off1[i] + cnt1[i] - 1) {
          resolve1();
          assert(cover == 1 && cshard == shard[i]
                 && clocal == v - off1[i])            /* O3 */
       }
    :: else -> skip
    fi
  }
  v = mx1;
  resolve1();
  assert(cover == 0)                                   /* O3: beyond high water */
}

active proctype Writer() {
  byte c1, c2, s, target;
  do
  :: nregs < MAXR ->            /* RegisterFresh: new shard, nondet counts */
     if :: c1 = 0 :: c1 = 1 :: c1 = 2 fi;
     if :: c2 = 0 :: c2 = 2 fi;  /* {0,2} suffices for the 2nd lex dimension */
     d_step {
       shardCnt1[nshards] = c1; shardCnt2[nshards] = c2;
       writer_next();
       off1[nregs] = hw1; off2[nregs] = hw2;
       cnt1[nregs] = c1;  cnt2[nregs] = c2;
       shard[nregs] = nshards; alive[nregs] = 1;
       nshards++; nregs++;
       check_invariants();
       c1 = 0; c2 = 0; s = 0; target = 0
     }
  :: nregs < MAXR && nshards > 0 ->   /* RegisterShared: existing shard */
     if :: s = 0 :: s = 1 :: s = 2 :: s = 3 fi;
     d_step {
       if
       :: s < nshards ->
          writer_next();
          off1[nregs] = hw1; off2[nregs] = hw2;
          cnt1[nregs] = shardCnt1[s]; cnt2[nregs] = shardCnt2[s];
          shard[nregs] = s; alive[nregs] = 1;
          nregs++;
          check_invariants()
       :: else -> skip
       fi;
       c1 = 0; c2 = 0; s = 0; target = 0
     }
  :: nregs > 0 && ndeletes < 2 ->   /* DeleteRegistration: subset safety */
     if :: target = 0 :: target = 1 :: target = 2 :: target = 3 fi;
     d_step {
       if
       :: target < nregs && alive[target] ->
          alive[target] = 0; ndeletes++;
          check_invariants()
       :: else -> skip
       fi;
       c1 = 0; c2 = 0; s = 0; target = 0
     }
  :: nregs == MAXR && ndeletes == 2 -> break   /* bounded run exhausted: valid end */
  od
}
