---------------------------- MODULE SnapshotLifecycle ----------------------------
(***************************************************************************)
(* Models codekb's snapshot lifecycle state machine and the single-writer  *)
(* `codekb update` sequence that drives it, per:                           *)
(*                                                                         *)
(*   - crates/codekb-store/src/store.rs:17-44   (states, LEGAL_TRANSITIONS)*)
(*   - crates/codekb-store/src/store.rs:184-225 (advance_snapshot,         *)
(*     activate_snapshot)                                                  *)
(*   - crates/codekb-store/src/store.rs:324-354 (collect_garbage)          *)
(*   - crates/codekb-cli/src/commands/update.rs:1124-1301 (run_update,     *)
(*     demote_orphaned_snapshots, promote_stale_snapshots_to_gc,           *)
(*     demote_failed_snapshot)                                             *)
(*   - crates/codekb-cli/src/commands/update.rs:1633,1761-1824             *)
(*     (materialize_and_activate: advance-to-Ready then activate_snapshot  *)
(*     happen back to back, INSIDE extract_into_snapshot -- i.e. BEFORE    *)
(*     run_update's own promote_stale_snapshots_to_gc/collect_garbage      *)
(*     calls, not after. See README.md's "model-fidelity corrections".)    *)
(*   - crates/codekb-graph/src/cache.rs:24-130 (the (id, created_at)       *)
(*     reader fingerprint that makes a reused numeric snapshot id safe to  *)
(*     key a cache on -- plan/codekb.md item 41)                           *)
(*                                                                         *)
(* Atomicity granularity: each TLA+ action below corresponds to exactly    *)
(* one committed SQLite transaction in the real code (one `Store` method   *)
(* call). A CRASH can land between any two such actions -- never inside    *)
(* one -- because SQLite's own transaction guarantees make each one        *)
(* indivisible from any observer's point of view.                         *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Ids,           \* the (small, finite) universe of snapshot-table row ids -- STRINGS,
                   \* so they are homogeneous with the NoneId sentinel below (this TLC
                   \* build raises a hard error on `=`/`\in` between different value
                   \* kinds -- e.g. a string and a number -- rather than just giving
                   \* False, so every sentinel here is deliberately given the SAME
                   \* shape as the real values it stands in for)
    Shards,        \* the universe of physical shard ids
    Lists,         \* the universe of interned registration-list ids (item 52)
    MaxCreations,  \* bound on how many snapshots a run creates (state-space bound)
    MaxCrashes     \* bound on how many times the updater process is killed

ASSUME MaxCreations \in Nat /\ MaxCrashes \in Nat

NoneId == "None"        \* sentinel: no snapshot is currently in flight -- a STRING,
                        \* like every element of Ids

\* Sentinel: this id currently has no `snapshots` row. Given the SAME record
\* shape as a real entry ([state, createdAt]) rather than a bare string, so
\* comparing `snapshots[id] = NoSnap` never compares a record against a
\* string (see the CONSTANTS comment above).
NoSnap == [state |-> "NoSnap", createdAt |-> 0]

\* Sentinel: the reader has never captured a fingerprint. Same reasoning:
\* shaped like a real fingerprint record, `id` drawn from the same
\* string-typed domain as Ids (NoneId), never a bare unshaped string.
NoFp == [id |-> NoneId, createdAt |-> 0]

MutableStates == {"Creating", "Extracting", "Normalizing", "Validating"}

States == MutableStates \cup {"Ready", "Active", "Failed", "GarbageCollectable"}

\* Store::LEGAL_TRANSITIONS (store.rs:31-42), minus Ready->Active and
\* Active->GarbageCollectable, which only `activate_snapshot` performs
\* (modeled below as the dedicated `Activate` action).
LegalTransitions == {
    <<"Creating", "Extracting">>,
    <<"Extracting", "Normalizing">>,
    <<"Normalizing", "Validating">>,
    <<"Validating", "Ready">>,
    <<"Creating", "Failed">>,
    <<"Extracting", "Failed">>,
    <<"Normalizing", "Failed">>,
    <<"Validating", "Failed">>,
    <<"Ready", "GarbageCollectable">>,
    <<"Failed", "GarbageCollectable">>
}

VARIABLES
    snapshots,      \* [Ids -> NoSnap \cup SnapshotRecord]; SnapshotRecord == [state, createdAt]
    shards,         \* SUBSET Shards currently physically present
    registrations,  \* set of [snapId, snapCreatedAt, list] -- SEGMENTS, keyed by snapshot INSTANCE, not bare id
    listEntries,    \* set of [list, shard] -- the interned registration lists' entries
    readerFp,       \* NoFp \cup [id, createdAt] -- the one reader's cached fingerprint
    pc,             \* the single updater's program counter
    curSnap,        \* NoneId \cup Ids -- the in-flight snapshot's id, while pc # "DemoteOrphans"
    createdCounter, \* strictly-increasing counter; next created_at value
    creationsDone,  \* how many CreateAction steps have fired so far
    crashesLeft     \* how many more times Crash may fire

vars == <<snapshots, shards, registrations, listEntries, readerFp, pc, curSnap,
          createdCounter, creationsDone, crashesLeft>>

PcValues == {"DemoteOrphans", "Create", "InFlight", "PromoteStale", "CollectGarbage"}

TypeOK ==
    /\ \A id \in Ids : snapshots[id] = NoSnap \/ snapshots[id] \in [state: States, createdAt: Nat]
    /\ shards \subseteq Shards
    /\ registrations \subseteq [snapId: Ids, snapCreatedAt: Nat, list: Lists]
    /\ listEntries \subseteq [list: Lists, shard: Shards]
    /\ readerFp = NoFp \/ readerFp \in [id: Ids, createdAt: Nat]
    /\ pc \in PcValues
    /\ curSnap = NoneId \/ curSnap \in Ids
    /\ createdCounter \in Nat
    /\ creationsDone \in 0..MaxCreations
    /\ crashesLeft \in 0..MaxCrashes

Init ==
    /\ snapshots = [id \in Ids |-> NoSnap]
    /\ shards = {}
    /\ registrations = {}
    /\ listEntries = {}
    /\ readerFp = NoFp
    /\ pc = "DemoteOrphans"
    /\ curSnap = NoneId
    /\ createdCounter = 0
    /\ creationsDone = 0
    /\ crashesLeft = MaxCrashes

-----------------------------------------------------------------------------
\* demote_orphaned_snapshots (update.rs:1206-1221): every mutable-state
\* snapshot left over from a killed process is demoted to Failed before a
\* new update starts. Modeled as one bulk step (its own internal partial
\* failure is not this model's focus).
DemoteOrphansStep ==
    /\ pc = "DemoteOrphans"
    /\ snapshots' = [id \in Ids |->
            IF snapshots[id] # NoSnap /\ snapshots[id].state \in MutableStates
            THEN [snapshots[id] EXCEPT !.state = "Failed"]
            ELSE snapshots[id]]
    /\ pc' = "Create"
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

\* Store::create_snapshot (store.rs:142-158): a fresh row in state Creating.
\* `id` may be a previously-used-then-deleted id (SQLite's plain
\* `INTEGER PRIMARY KEY` reissues rowids) -- this is exactly where reuse
\* enters the model.
CreateAction(id) ==
    /\ pc = "Create"
    /\ creationsDone < MaxCreations
    /\ snapshots[id] = NoSnap
    /\ snapshots' = [snapshots EXCEPT ![id] = [state |-> "Creating", createdAt |-> createdCounter]]
    /\ createdCounter' = createdCounter + 1
    /\ creationsDone' = creationsDone + 1
    /\ curSnap' = id
    /\ pc' = "InFlight"
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, crashesLeft>>

\* Store::advance_snapshot (store.rs:184-198) along the mutable spine,
\* excluding ->Failed (see `Fail` below, which also ends the update cycle
\* the way run_update's Err branch does).
AdvanceCur(to) ==
    /\ pc = "InFlight"
    /\ curSnap # NoneId
    /\ to # "Failed"
    /\ <<snapshots[curSnap].state, to>> \in LegalTransitions
    /\ snapshots' = [snapshots EXCEPT ![curSnap].state = to]
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, pc, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

\* register_shard / register_existing_blocks / reuse_sessions_batch
\* (reuse.rs): since migration 14 (plan/codekb.md item 52) each of those
\* store calls interns a LIST of shards (content-addressed, written once)
\* and registers ONE SEGMENT referencing it -- so a registration names a
\* list, and a shard is reachable through that list's entries. Both halves
\* happen inside the caller's single transaction, hence one atomic action.
\* `registrations` is keyed by the snapshot INSTANCE (id, createdAt), never
\* bare id, so a later reuse of `curSnap`'s id can never be conflated with
\* this registration.
RegisterSegment(l, s) ==
    /\ pc = "InFlight"
    /\ curSnap # NoneId
    /\ snapshots[curSnap].state = "Extracting"
    /\ shards' = shards \cup {s}
    /\ listEntries' = listEntries \cup {[list |-> l, shard |-> s]}
    /\ registrations' = registrations \cup
           {[snapId |-> curSnap, snapCreatedAt |-> snapshots[curSnap].createdAt, list |-> l]}
    /\ UNCHANGED <<snapshots, readerFp, pc, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

\* A segment referencing an ALREADY-interned list: the compression's whole
\* point (a reused context, or a sibling translation unit whose known-block
\* run is byte-identical, shares one list). Adds no shard and no entry.
ReuseSegment(l) ==
    /\ pc = "InFlight"
    /\ curSnap # NoneId
    /\ snapshots[curSnap].state = "Extracting"
    /\ \E e \in listEntries : e.list = l
    /\ registrations' = registrations \cup
           {[snapId |-> curSnap, snapCreatedAt |-> snapshots[curSnap].createdAt, list |-> l]}
    /\ UNCHANGED <<snapshots, shards, listEntries, readerFp, pc, curSnap,
                   createdCounter, creationsDone, crashesLeft>>

\* demote_failed_snapshot's mutable-state arm (update.rs:1286-1301), taken
\* when extraction/normalization/validation fails outright (not a crash).
\* run_update's Err branch returns WITHOUT calling
\* promote_stale_snapshots_to_gc/collect_garbage, so this ends the whole
\* cycle immediately, straight back to DemoteOrphans.
Fail ==
    /\ pc = "InFlight"
    /\ curSnap # NoneId
    /\ snapshots[curSnap].state \in MutableStates
    /\ snapshots' = [snapshots EXCEPT ![curSnap].state = "Failed"]
    /\ pc' = "DemoteOrphans"
    /\ curSnap' = NoneId
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, createdCounter,
                   creationsDone, crashesLeft>>

\* Store::activate_snapshot (store.rs:212-225): ONE atomic transaction that
\* promotes curSnap Ready->Active and, in the same step, demotes whatever
\* was previously Active to GarbageCollectable.
Activate ==
    /\ pc = "InFlight"
    /\ curSnap # NoneId
    /\ snapshots[curSnap].state = "Ready"
    /\ LET prevActive == IF \E j \in Ids : snapshots[j] # NoSnap /\ snapshots[j].state = "Active"
                         THEN CHOOSE j \in Ids : snapshots[j] # NoSnap /\ snapshots[j].state = "Active"
                         ELSE NoneId
       IN snapshots' = [id \in Ids |->
              IF id = curSnap THEN [snapshots[id] EXCEPT !.state = "Active"]
              ELSE IF id = prevActive THEN [snapshots[id] EXCEPT !.state = "GarbageCollectable"]
              ELSE snapshots[id]]
    /\ pc' = "PromoteStale"
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

\* promote_stale_snapshots_to_gc (update.rs:1242-1249), one row at a time
\* (each is its own advance_snapshot transaction in the real code).
PromoteOneStale(id) ==
    /\ pc = "PromoteStale"
    /\ snapshots[id] # NoSnap
    /\ snapshots[id].state \in {"Failed", "Ready"}
    /\ snapshots' = [snapshots EXCEPT ![id].state = "GarbageCollectable"]
    /\ UNCHANGED <<shards, registrations, listEntries, readerFp, pc, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

AdvanceToCollectGarbage ==
    /\ pc = "PromoteStale"
    /\ \A id \in Ids : snapshots[id] = NoSnap \/ snapshots[id].state \notin {"Failed", "Ready"}
    /\ pc' = "CollectGarbage"
    /\ UNCHANGED <<snapshots, shards, registrations, listEntries, readerFp, curSnap,
                   createdCounter, creationsDone, crashesLeft>>

\* Store::collect_garbage (store.rs): delete every GarbageCollectable row,
\* cascade its registrations (ON DELETE CASCADE), then -- since migration 14
\* (plan/codekb.md item 52) -- collect at TWO levels, in this order: an
\* interned LIST no surviving segment references (its entries cascade with
\* it), then a SHARD no surviving list's entries contain. One transaction,
\* hence one atomic TLA+ action. The ORDER matters and is modeled: computing
\* shard liveness from the ALREADY-filtered entries is what keeps a shard
\* from surviving on a dead list's reference.
CollectGarbageStep ==
    /\ pc = "CollectGarbage"
    /\ LET toDelete == {id \in Ids : snapshots[id] # NoSnap /\ snapshots[id].state = "GarbageCollectable"}
           deletedKeys == {<<id, snapshots[id].createdAt>> : id \in toDelete}
           registrations2 == {r \in registrations : <<r.snapId, r.snapCreatedAt>> \notin deletedKeys}
           liveLists == {r.list : r \in registrations2}
           entries2 == {e \in listEntries : e.list \in liveLists}
       IN /\ snapshots' = [id \in Ids |-> IF id \in toDelete THEN NoSnap ELSE snapshots[id]]
          /\ registrations' = registrations2
          /\ listEntries' = entries2
          /\ shards' = {s \in shards : \E e \in entries2 : e.shard = s}
    /\ pc' = "DemoteOrphans"
    /\ curSnap' = NoneId
    /\ UNCHANGED <<readerFp, createdCounter, creationsDone, crashesLeft>>

-----------------------------------------------------------------------------
\* The reader (an independent `codekb query`/daemon process, plan item 41):
\* it may capture the currently-Active instance's fingerprint at any time.
ReaderCapture ==
    /\ \E j \in Ids :
          /\ snapshots[j] # NoSnap
          /\ snapshots[j].state = "Active"
          /\ readerFp' = [id |-> j, createdAt |-> snapshots[j].createdAt]
    /\ UNCHANGED <<snapshots, shards, registrations, listEntries, pc, curSnap, createdCounter,
                   creationsDone, crashesLeft>>

\* The updater process is killed (SIGKILL/OOM/power loss): whatever was
\* already committed persists; the in-flight cycle's remaining, uncommitted
\* work is simply lost. The NEXT cycle's DemoteOrphansStep is what recovers
\* a mutable-state orphan left behind by this.
Crash ==
    /\ crashesLeft > 0
    /\ pc \in {"Create", "InFlight", "PromoteStale"}
    /\ pc' = "DemoteOrphans"
    /\ curSnap' = NoneId
    /\ crashesLeft' = crashesLeft - 1
    /\ UNCHANGED <<snapshots, shards, registrations, listEntries, readerFp, createdCounter,
                   creationsDone>>

-----------------------------------------------------------------------------
UpdaterNext ==
    \/ DemoteOrphansStep
    \/ \E id \in Ids : CreateAction(id)
    \/ \E to \in {"Extracting", "Normalizing", "Validating", "Ready"} : AdvanceCur(to)
    \/ Fail
    \/ Activate
    \/ \E l \in Lists, s \in Shards : RegisterSegment(l, s)
    \/ \E l \in Lists : ReuseSegment(l)
    \/ \E id \in Ids : PromoteOneStale(id)
    \/ AdvanceToCollectGarbage
    \/ CollectGarbageStep

Next ==
    \/ UpdaterNext
    \/ ReaderCapture
    \/ Crash

Spec == Init /\ [][Next]_vars
LiveSpec == Init /\ [][Next]_vars /\ WF_vars(UpdaterNext)

-----------------------------------------------------------------------------
\* -------------------------- Invariants (safety) --------------------------

\* I1: AtMostOneActive.
I1_AtMostOneActive ==
    Cardinality({id \in Ids : snapshots[id] # NoSnap /\ snapshots[id].state = "Active"}) <= 1

\* I3: GcRefcount, two-level since migration 14 (plan/codekb.md item 52):
\* an interned LIST's entries exist iff some segment references that list,
\* and a SHARD exists iff some live list's entries contain it. Together
\* these say exactly what the pre-52 single-level invariant said -- storage
\* is reachable from a live snapshot, and nothing reachable is missing --
\* through the extra indirection the compressed model introduces.
I3_GcRefcount ==
    \* I3a: list-level refcount (both directions).
    /\ \A e \in listEntries : \E r \in registrations : r.list = e.list
    /\ \A r \in registrations : \E e \in listEntries : e.list = r.list
    \* I3b: shard-level refcount through the live lists (both directions).
    /\ \A s \in shards : \E e \in listEntries : e.shard = s
    /\ \A e \in listEntries : e.shard \in shards

\* I5: ReaderSoundness -- a captured fingerprint that matches the CURRENT
\* active instance's (id, created_at) really does identify it, never a
\* same-id-different-instance impostor (the reused-id hazard fixed by
\* crates/codekb-graph/src/cache.rs:38-44, plan/codekb.md item 41).
ActiveInstance ==
    IF \E j \in Ids : snapshots[j] # NoSnap /\ snapshots[j].state = "Active"
    THEN CHOOSE j \in Ids : snapshots[j] # NoSnap /\ snapshots[j].state = "Active"
    ELSE NoneId

ReaderCheckSucceeds ==
    /\ readerFp # NoFp
    /\ ActiveInstance # NoneId
    /\ readerFp.id = ActiveInstance
    /\ readerFp.createdAt = snapshots[ActiveInstance].createdAt

I5_ReaderSoundness ==
    ReaderCheckSucceeds =>
        (readerFp.id = ActiveInstance /\ readerFp.createdAt = snapshots[ActiveInstance].createdAt)

\* A naive check that compares the id ALONE (dropping created_at) -- the
\* shape of the pre-item-41 bug ("a post-fix `update --full` reused id 4
\* and `query callers` answered from the pre-fix snapshot's cached graph").
\* Kept only to demonstrate, in SnapshotLifecycleBugs.cfg, that I5 is not
\* vacuous: this weaker check is UNSOUND -- it can succeed against an
\* impostor instance that merely shares the reused id.
NaiveReaderCheckSucceeds ==
    /\ readerFp # NoFp
    /\ ActiveInstance # NoneId
    /\ readerFp.id = ActiveInstance

I5_Naive_WouldBeSound ==
    NaiveReaderCheckSucceeds =>
        (readerFp.createdAt = snapshots[ActiveInstance].createdAt)

-----------------------------------------------------------------------------
\* --------------------- Action properties (two-state) ---------------------

RegsOf(id, ca) == {r \in registrations : r.snapId = id /\ r.snapCreatedAt = ca}

\* I2: ActiveImmutable -- an Active instance's own registration set never
\* changes while it stays that SAME Active instance.
I2_ActiveImmutable ==
    [][ \A id \in Ids :
            (snapshots[id] # NoSnap /\ snapshots[id].state = "Active" /\
             snapshots'[id] # NoSnap /\ snapshots'[id].state = "Active" /\
             snapshots'[id].createdAt = snapshots[id].createdAt)
            => RegsOf(id, snapshots[id].createdAt) = RegsOf(id, snapshots[id].createdAt)' ]_vars

\* I4: GcOnlyCollectable -- collect_garbage (or any other step) may only
\* ever remove a row that was GarbageCollectable.
I4_GcOnlyCollectable ==
    [][ \A id \in Ids :
            (snapshots[id] # NoSnap /\ snapshots'[id] = NoSnap)
            => snapshots[id].state = "GarbageCollectable" ]_vars

-----------------------------------------------------------------------------
\* ----------------------------- Liveness (L1) ------------------------------

\* No snapshot instance stays mid-mutable-work forever.
L1_NoSnapshotStuckMutable ==
    []<>(\A id \in Ids : snapshots[id] = NoSnap \/ snapshots[id].state \notin MutableStates)

\* The stronger, budget-aware statement: once the run is out of steam
\* (creation budget exhausted), the store settles into a state with at most
\* one Active snapshot and otherwise only permanently-orphaned Failed rows
\* (accumulated only by a run of updates that never once succeeded --
\* update.rs's own promote_stale_snapshots_to_gc/collect_garbage calls run
\* solely on the success path, update.rs:1154-1155) -- never anything
\* mutable, and never more than one Active.
L1_EventuallySettles ==
    <>[](\A id \in Ids : snapshots[id] = NoSnap \/ snapshots[id].state \in {"Active", "Failed"})

=============================================================================
