/*
 * SPIN model of codekb's registration-offset rules
 * (plan/codekb.md item 43, reworked for item 52's compressed model).
 *
 * Since migration 14 a snapshot's registrations are stored as SEGMENTS --
 * one row per (context, seq) carrying five BASE offsets plus a reference to
 * an interned LIST of shards -- while every reader still sees DERIVED
 * per-shard rows (`offset = segment base + entry prefix`). This model checks
 * the two halves against each other, with TWO fact families (the tie
 * structure needs no more):
 *
 *   - the WRITER high-water rule (crates/codekb-store/src/reuse.rs
 *     next_registration_offsets): the lexicographic maximum of the segments'
 *     stored END vectors (base + list total), reached in the real code by an
 *     index-backed MAX(end_symbol_offset) plus a tie scan. It must equal the
 *     per-family MAX(offset + count)
 *     over every DERIVED row -- the pre-52 formula every resolver's view of
 *     the world still implies. That equality is O1 and is NOT trivial: it
 *     holds only because an interned list's stored total equals the sum of
 *     its entries' counts, which is what makes the entries' prefix chain
 *     dense.
 *   - the RESOLVER rule (crates/codekb-store/src/facts.rs SymbolNormResolver
 *     and locate_in_family, crates/codekb-validate CallSiteResolver): among
 *     DERIVED rows with offset <= v, take the row maximizing (offset,
 *     count); covered iff v - offset < count.
 *
 * Historical-bug variants, each of which MUST make an assertion fail
 * (the model's teeth -- both bugs shipped and were caught on the kernel):
 *   -DRESOLVER_NO_TIEBREAK  the 3a3e0cd bug: derived rows sorted by offset
 *     ONLY, over a GROUP-major pre-order (all of shard A's registrations,
 *     then shard B's, ...) with a stable sort, so partition_point can pick a
 *     later group's zero-count row within an offset tie. Encoded as: among
 *     rows with off <= v, maximize (off, groupPos) where groupPos is the
 *     group-major flatten position.
 *   -DWRITER_NO_TIEBREAK  the pre-86f2fcc hazard, at segment granularity:
 *     high water from the segment with maximal end1 alone, ties resolved by
 *     an arbitrary pick (encoded as the FIRST tied slot), so a tie on the
 *     first family silently understates another family's high water.
 *
 * State reduction (unchanged discipline, see README): single sequential
 * process (the real writer is flock-serialized), all invariant computation
 * inside d_step (zero intermediate states), canonical shard/list naming,
 * counts 0..2, bounded segment/list/entry counts, deletes allowed but slots
 * are never reused (mirroring append-only rows within a snapshot).
 */

#define MAXSEG 3          /* segments ever registered (bug shapes need 2-3) */
#define MAXL   2          /* interned lists                                 */
#define MAXE   2          /* entries per interned list                      */
#define MAXS   4          /* distinct shards                                */
#define MAXENT (MAXL*MAXE)

/* ---- interned registration lists -------------------------------------- */
byte nlists = 0;
byte listLen[MAXL];
byte total1[MAXL]; byte total2[MAXL];        /* stored per-family totals    */
byte entCnt1[MAXENT]; byte entCnt2[MAXENT];  /* each entry's shard counts   */
byte entPre1[MAXENT]; byte entPre2[MAXENT];  /* prefix sums within the list */
byte entShard[MAXENT];                       /* canonical shard index       */

/* ---- segments --------------------------------------------------------- */
byte nsegs = 0;
byte segBase1[MAXSEG]; byte segBase2[MAXSEG];
byte segEnd1[MAXSEG];  byte segEnd2[MAXSEG];   /* base + list total, stored */
byte segList[MAXSEG];
bool segAlive[MAXSEG];

byte nshards = 0;
byte ndeletes = 0;  /* subset-safety needs few deletes; cap to bound the space */

/* Scratch (deterministic, assigned and consumed within one d_step).
 * `hidden` excludes them from the state vector -- without this, residual
 * scratch values split otherwise-identical states and explode the space. */
hidden byte hw1, hw2;          /* writer-under-test's next offsets          */
hidden byte mx1, mx2;          /* semantic per-derived-row MAX(off+cnt)     */
hidden byte i, k, v, best;
hidden byte rj, rk, rbs, rbk;  /* resolver scan + best (segment, entry)     */
hidden byte cover, cshard, clocal;
hidden byte doff, dcnt, boff, bcnt, e;
/* Separate scratch for check_invariants' OWN row under test: resolve1()
 * clobbers doff/dcnt/boff/bcnt, and SPIN re-evaluates a `for` range's bound
 * on every iteration, so the O3 loop's interval must live in variables the
 * resolver never touches. */
hidden byte oo, oc;
/* Group-major shard indices the RESOLVER_NO_TIEBREAK variant compares. */
hidden byte bsh, dsh;

/* ---- writer under test ------------------------------------------------ */
/* Each segment stores its END vector (base + interned list total) as plain
 * columns; the writer picks the segment whose end vector is lexicographic
 * maximum among ALIVE segments -- reached in the real code by an
 * index-backed MAX(end_symbol_offset) plus a tie scan (the aggregate form
 * `MAX(base + total)` over a join is quadratic at full-index segment
 * counts, which is why the end columns exist -- see
 * next_registration_offsets' doc comment). */
#ifndef WRITER_NO_TIEBREAK
inline writer_next() {
  best = 255;
  for (i : 0 .. MAXSEG-1) {
    if
    :: i < nsegs && segAlive[i] ->
       if
       :: best == 255 -> best = i
       :: best != 255 && (segEnd1[i] > segEnd1[best] || (segEnd1[i] == segEnd1[best] && segEnd2[i] > segEnd2[best])) -> best = i
       :: else -> skip
       fi
    :: else -> skip
    fi
  }
  if
  :: best == 255 -> hw1 = 0; hw2 = 0
  :: else -> hw1 = segEnd1[best]; hw2 = segEnd2[best]
  fi
}
#else
/* BUG VARIANT: maximal end1 alone, arbitrary tie pick (encoded as the FIRST
 * tied slot -- a zero-symbol-total segment registered before a segment whose
 * OTHER family advanced), so the second family's high water is understated:
 * the shape of the pre-86f2fcc hazard at segment granularity. */
inline writer_next() {
  best = 255;
  for (i : 0 .. MAXSEG-1) {
    if
    :: i < nsegs && segAlive[i] && (best == 255 || segEnd1[i] > segEnd1[best]) -> best = i
    :: else -> skip
    fi
  }
  if
  :: best == 255 -> hw1 = 0; hw2 = 0
  :: else -> hw1 = segEnd1[best]; hw2 = segEnd2[best]
  fi
}
#endif

/* ---- semantic definition, over DERIVED rows --------------------------- */
inline semantic_max() {
  mx1 = 0; mx2 = 0;
  for (i : 0 .. MAXSEG-1) {
    if
    :: i < nsegs && segAlive[i] ->
       for (k : 0 .. MAXE-1) {
         if
         :: k < listLen[segList[i]] ->
            e = segList[i]*MAXE + k;
            if
            :: segBase1[i] + entPre1[e] + entCnt1[e] > mx1 ->
               mx1 = segBase1[i] + entPre1[e] + entCnt1[e]
            :: else -> skip
            fi;
            if
            :: segBase2[i] + entPre2[e] + entCnt2[e] > mx2 ->
               mx2 = segBase2[i] + entPre2[e] + entCnt2[e]
            :: else -> skip
            fi
         :: else -> skip
         fi
       }
    :: else -> skip
    fi
  }
}

/* ---- resolver under test (family 1; family 2 is symmetric and the tie
 * structure is identical, so checking one family suffices) --------------- */
/* Sets cover/cshard/clocal for virtual id v, scanning DERIVED rows. */
inline resolve1() {
  rbs = 255; rbk = 255;
  for (rj : 0 .. MAXSEG-1) {
    if
    :: rj < nsegs && segAlive[rj] ->
       for (rk : 0 .. MAXE-1) {
         if
         :: rk < listLen[segList[rj]] ->
            doff = segBase1[rj] + entPre1[segList[rj]*MAXE + rk];
            dcnt = entCnt1[segList[rj]*MAXE + rk];
            if
            :: doff <= v ->
               if
               :: rbs == 255 -> rbs = rj; rbk = rk
               :: else ->
                  boff = segBase1[rbs] + entPre1[segList[rbs]*MAXE + rbk];
                  bcnt = entCnt1[segList[rbs]*MAXE + rbk];
#ifndef RESOLVER_NO_TIEBREAK
                  /* current impl: among off-ties prefer larger count */
                  if
                  :: doff > boff || (doff == boff && dcnt > bcnt) ->
                     rbs = rj; rbk = rk
                  :: else -> skip
                  fi
#else
                  /* BUG VARIANT: stable sort by offset over GROUP-major
                   * order = among off-ties the LARGEST group-major flatten
                   * position wins. Flatten position orders by (shard, then
                   * encounter), matching the Vec<ShardGroup> flattening.
                   * (One line: SPIN will not parse a guard continued onto
                   * the next line here.) */
                  bsh = entShard[segList[rbs]*MAXE + rbk];
                  dsh = entShard[segList[rj]*MAXE + rk];
                  if
                  :: doff > boff || (doff == boff && (dsh > bsh || (dsh == bsh && (rj > rbs || (rj == rbs && rk > rbk))))) ->
                     rbs = rj; rbk = rk
                  :: else -> skip
                  fi
#endif
               fi
            :: else -> skip
            fi
         :: else -> skip
         fi
       }
    :: else -> skip
    fi
  }
  if
  :: rbs != 255 ->
     boff = segBase1[rbs] + entPre1[segList[rbs]*MAXE + rbk];
     bcnt = entCnt1[segList[rbs]*MAXE + rbk];
     if
     :: v - boff < bcnt ->
        cover = 1; cshard = entShard[segList[rbs]*MAXE + rbk]; clocal = v - boff
     :: else -> cover = 0; cshard = 255; clocal = 255
     fi
  :: else -> cover = 0; cshard = 255; clocal = 255
  fi
}

/* ---- invariant check, run inside d_step after every action ------------- */
/* O1: the SEGMENT-level writer high water equals the DERIVED-row semantic
 *     max (holds for any subset of segments => also after deletes).
 * O2: nonzero family-1 intervals of derived rows are pairwise disjoint.
 * O3: for every derived row and every v in its family-1 interval, the
 *     resolver returns exactly (that row's shard, v - off); and the id at
 *     the high water is not covered. */
inline check_invariants() {
  writer_next();
  semantic_max();
  assert(hw1 == mx1 && hw2 == mx2);                      /* O1 */
  for (i : 0 .. MAXSEG-1) {
    if
    :: i < nsegs && segAlive[i] ->
       for (k : 0 .. MAXE-1) {
         if
         :: k < listLen[segList[i]] && entCnt1[segList[i]*MAXE + k] > 0 ->
            oo = segBase1[i] + entPre1[segList[i]*MAXE + k];
            oc = entCnt1[segList[i]*MAXE + k];
            /* O2 against every other derived row */
            for (rj : 0 .. MAXSEG-1) {
              if
              :: rj < nsegs && segAlive[rj] ->
                 for (rk : 0 .. MAXE-1) {
                   if
                   :: rk < listLen[segList[rj]] && entCnt1[segList[rj]*MAXE + rk] > 0 && (rj != i || rk != k) ->
                      boff = segBase1[rj] + entPre1[segList[rj]*MAXE + rk];
                      bcnt = entCnt1[segList[rj]*MAXE + rk];
                      assert(oo + oc <= boff || boff + bcnt <= oo)         /* O2 */
                   :: else -> skip
                   fi
                 }
              :: else -> skip
              fi
            };
            /* O3 over this row's own interval */
            for (v : oo .. oo + oc - 1) {
               resolve1();
               assert(cover == 1
                      && cshard == entShard[segList[i]*MAXE + k]
                      && clocal == v - oo)                                 /* O3 */
            }
         :: else -> skip
         fi
       }
    :: else -> skip
    fi
  };
  v = mx1;
  resolve1();
  assert(cover == 0)                                     /* O3: beyond high water */
}

active proctype Writer() {
  byte c1a, c2a, c1b, c2b, llen, l, target;
  do
  :: nsegs < MAXSEG && nlists < MAXL ->
     /* RegisterFresh: intern a NEW list (1 or 2 fresh shards, nondet
      * counts) and register it as the next segment -- the store's
      * register_shard / register_existing_blocks / ingest paths. */
     if :: llen = 1 :: llen = 2 fi;
     if :: c1a = 0 :: c1a = 1 :: c1a = 2 fi;
     if :: c2a = 0 :: c2a = 2 fi;  /* {0,2} suffices for the 2nd dimension */
     if :: c1b = 0 :: c1b = 1 :: c1b = 2 fi;
     if :: c2b = 0 :: c2b = 2 fi;
     d_step {
       if
       :: llen <= MAXE && nshards + llen <= MAXS ->
          /* intern the list: entries carry their shards' counts, prefixes
           * are the running sums, totals the full sums (the store's
           * intern_registration_list). */
          listLen[nlists] = llen;
          entCnt1[nlists*MAXE + 0] = c1a; entCnt2[nlists*MAXE + 0] = c2a;
          entPre1[nlists*MAXE + 0] = 0;   entPre2[nlists*MAXE + 0] = 0;
          entShard[nlists*MAXE + 0] = nshards;
          if
          :: llen == 2 ->
             entCnt1[nlists*MAXE + 1] = c1b; entCnt2[nlists*MAXE + 1] = c2b;
             entPre1[nlists*MAXE + 1] = c1a; entPre2[nlists*MAXE + 1] = c2a;
             entShard[nlists*MAXE + 1] = nshards + 1;
             total1[nlists] = c1a + c1b; total2[nlists] = c2a + c2b
          :: else ->
             total1[nlists] = c1a; total2[nlists] = c2a
          fi;
          nshards = nshards + llen;

          writer_next();
          segBase1[nsegs] = hw1; segBase2[nsegs] = hw2;
          segEnd1[nsegs] = hw1 + total1[nlists];
          segEnd2[nsegs] = hw2 + total2[nlists];
          segList[nsegs] = nlists; segAlive[nsegs] = 1;
          nlists++; nsegs++;
          check_invariants()
       :: else -> skip
       fi;
       c1a = 0; c2a = 0; c1b = 0; c2b = 0; llen = 0; l = 0; target = 0
     }
  :: nsegs < MAXSEG && nlists > 0 ->
     /* RegisterShared: a segment referencing an EXISTING interned list --
      * the compression itself (a reused context, or a sibling translation
      * unit whose known-block run is byte-identical). */
     if :: l = 0 :: l = 1 fi;
     d_step {
       if
       :: l < nlists ->
          writer_next();
          segBase1[nsegs] = hw1; segBase2[nsegs] = hw2;
          segEnd1[nsegs] = hw1 + total1[l];
          segEnd2[nsegs] = hw2 + total2[l];
          segList[nsegs] = l; segAlive[nsegs] = 1;
          nsegs++;
          check_invariants()
       :: else -> skip
       fi;
       c1a = 0; c2a = 0; c1b = 0; c2b = 0; llen = 0; l = 0; target = 0
     }
  :: nsegs > 0 && ndeletes < 2 ->
     /* DeleteSegment: subset safety (GC drops a whole snapshot's segments;
      * the high-water rule must keep holding for any subset). */
     if :: target = 0 :: target = 1 :: target = 2 fi;
     d_step {
       if
       :: target < nsegs && segAlive[target] ->
          segAlive[target] = 0; ndeletes++;
          check_invariants()
       :: else -> skip
       fi;
       c1a = 0; c2a = 0; c1b = 0; c2b = 0; llen = 0; l = 0; target = 0
     }
  :: nsegs == MAXSEG && ndeletes == 2 -> break  /* bounded run exhausted */
  od
}
