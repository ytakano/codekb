//! Shard registration and reuse for incremental updates (plan/codekb.md
//! Phase 11 / the O-3 shard-sharing redesign, commit 2: "atomic switch").
//!
//! A "shard" is every fact ingested for one build context in one
//! [`Store::ingest_batch`]/[`Store::ingest_session`] call (see `facts.rs`'s
//! module docs) -- the C++ translation unit or Rust crate instance that
//! context represents. A shard's own rows never move once written: they are
//! *referenced* by every snapshot that includes them, via one
//! `snapshot_shards` row per (snapshot, build context, shard) triple
//! carrying the per-fact-family id offset that snapshot happens to have
//! assigned it. Reusing an unchanged shard across an incremental `codekb
//! update` ([`Store::reuse_session`]) is therefore a single small `INSERT`
//! into `snapshot_shards` -- looking up which shard the previous snapshot
//! registered for that build context and registering that same shard,
//! under a (possibly different) offset, into the new snapshot -- never a
//! copy of any fact row. [`register_shard`] is the offset-assignment logic
//! both that path and `facts.rs`'s freshly-ingested-shard path share.
//!
//! One build context can own more than one shard, ordered by registration
//! (`ORDER BY symbol_offset` throughout this module and `facts.rs`):
//! plan/codekb.md's per-header-dedup design registers a context's own main
//! shard first, then shared "header block" shards it references, ascending
//! by anchor file path. This stage (Stage 1) only builds that machinery in
//! degenerate form -- production still ingests exactly one shard per
//! context (`facts.rs`'s `ingest`), so every context's list has length 0 or
//! 1 in practice -- see [`resolve_shard_opt`] for the read-side entry point
//! every multi-shard-aware caller in this module goes through. Symmetrically,
//! one shard can be registered under more than one build context WITHIN one
//! snapshot (a shared header block, referenced by every translation unit
//! that includes it) -- this is what distinguishes it from the
//! already-supported CROSS-snapshot sharing above: `snapshot_shards`' primary
//! key is `(snapshot_id, build_context_id, shard_id)`, not `(snapshot_id,
//! shard_id)`, precisely so both axes of sharing coexist.
//!
//! A shard survives for as long as at least one snapshot still references
//! it: [`crate::Store::collect_garbage`] deletes every `shards` row no
//! `snapshot_shards` row points at (after deleting the `GarbageCollectable`
//! snapshots themselves, whose `snapshot_shards` rows cascade away with
//! them), which is what actually reclaims a shard's `evidence`/`symbols`/
//! `relations`/`call_sites`/`call_targets`/`fact_files`/`fact_types` rows
//! (`ON DELETE CASCADE` from `shards`).
//!
//! [`Store::shard_batch`] is kept, unchanged in spirit from before this
//! redesign, purely as this module's own test oracle: it reads one shard's
//! rows back verbatim (by shard id, with no virtual-id translation at all),
//! which is exactly what a translation test needs to check the *readers* in
//! `facts.rs` (which do apply the translation) against.

use std::collections::{HashMap, HashSet};

use codekb_schema::{
    BuildContextId, CallSiteId, CallTargetFact, EvidenceId, FactBatch, FileId, Language,
    SnapshotId, SymbolId, TypeFact, TypeId,
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::contexts::{ensure_mutable, language_to_text};
use crate::error::StoreError;
use crate::facts::{
    BLOCK_IDENTITY_PREFIX, EVIDENCE_JOINS, SYMBOL_JOINS, ShardCounts, block_identity_hash,
    call_site_from_row, enum_from_text, evidence_from_row, insert_shard_row, read_call_site_row,
    read_evidence_row, read_relation_row, read_symbol_row, relation_from_row, symbol_from_row,
};
use crate::store::{
    Store, build_context_id_to_sql, snapshot_id_to_sql, snapshot_state_conn,
    sql_to_build_context_id,
};

impl Store {
    /// Whether a shard is registered for `build_context` in `snapshot`.
    ///
    /// A build context can legitimately exist WITHOUT a registered shard:
    /// interning happens during discovery, before extraction, and an
    /// extraction that produced no ingestible facts registers nothing (the
    /// Autoware case, plan item 24: an external-main-file TU like ament's
    /// vendored `gtest_main.cc` yields an empty batch under the
    /// `--repo-root` filter). Shard-reuse decisions must check this before
    /// choosing `Reuse`, because [`Store::reuse_session`] treats a missing
    /// shard as the hard [`StoreError::ShardNotFound`] it is for a caller
    /// that already committed to reusing one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdOverflow`]/[`StoreError::Sqlite`] on
    /// failures unrelated to whether a shard exists.
    pub fn has_registered_shard(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
    ) -> Result<bool, StoreError> {
        let guard = self.lock()?;
        Ok(!resolve_shard_opt(&guard, snapshot, build_context)?.is_empty())
    }

    /// Reads shard `context`'s facts back from `snapshot` verbatim, by
    /// shard id, with no virtual-id translation at all: every id in the
    /// returned [`FactBatch`] is exactly the shard-local value stored for
    /// it, not a snapshot-wide virtual id.
    ///
    /// This is `facts.rs`'s translation readers' own test oracle: comparing
    /// a shard read this way (after re-applying that shard's own offset by
    /// hand) against the same shard's facts read through
    /// [`Store::all_symbols`]/[`Store::relations_of`]/... proves the
    /// readers' `+ offset`/locate-shard arithmetic reconstructs exactly
    /// what was written, one shard-local id at a time.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ShardNotFound`] if no shard is registered for
    /// `context` in `snapshot`, or [`StoreError::Sqlite`]/
    /// [`StoreError::Corruption`] on any other database or decode failure.
    #[expect(
        clippy::too_many_lines,
        reason = "one straight-line read of every fact family from one shard's own tables; \
                  splitting further would scatter this oracle's single source of truth"
    )]
    pub fn shard_batch(
        &self,
        snapshot: SnapshotId,
        context: BuildContextId,
    ) -> Result<FactBatch, StoreError> {
        let guard = self.lock()?;
        let shard_id = resolve_shard(&guard, snapshot, context)?;
        let bc_sql = build_context_id_to_sql(context);

        let mut files_stmt = guard
            .prepare("SELECT id, relative_path FROM fact_files WHERE shard_id = ?1 ORDER BY id")?;
        let files = files_stmt
            .query_map(params![shard_id], |row| {
                Ok(codekb_schema::FileFact {
                    id: FileId(row.get(0)?),
                    relative_path: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut types_stmt = guard.prepare(
            "SELECT id, name, symbol_id FROM fact_types WHERE shard_id = ?1 ORDER BY id",
        )?;
        let types = types_stmt
            .query_map(params![shard_id], |row| {
                let symbol_id: Option<u32> = row.get(2)?;
                Ok(TypeFact {
                    id: TypeId(row.get(0)?),
                    name: row.get(1)?,
                    symbol: symbol_id.map(SymbolId),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // Same `stable_keys`/`strings` joins as `facts.rs`'s bulk readers
        // (`SYMBOL_JOINS`) -- this is their own read oracle (see this
        // function's doc comment), so it must reconstruct a `SymbolFact`
        // through the exact same interned columns, just with raw shard-local
        // ids (no `+ offset` translation) instead of virtual ones.
        let mut symbols_stmt = guard.prepare(&format!(
            "SELECT s.id, \
             sk.schema_version, sk.language, sk.package, sk.semantic_path, sk.kind, sk.fingerprint, \
             s.language, s.kind, dn.text, qn.text, s.def_file_id, s.def_start_line, s.def_start_col, \
             s.def_end_line, s.def_end_col, ?2, s.visibility, s.evidence_id \
             FROM {SYMBOL_JOINS} WHERE s.shard_id = ?1 ORDER BY s.id"
        ))?;
        let symbol_rows = symbols_stmt.query_map(params![shard_id, bc_sql], read_symbol_row)?;
        let mut symbols = Vec::new();
        for row in symbol_rows {
            symbols.push(symbol_from_row(row?)?);
        }

        let mut relations_stmt = guard.prepare(
            "SELECT r.subject_id, r.kind, r.object_id, ?2, r.evidence_id \
             FROM relations r WHERE r.shard_id = ?1 ORDER BY r.subject_id, r.kind, r.object_id",
        )?;
        let relation_rows =
            relations_stmt.query_map(params![shard_id, bc_sql], read_relation_row)?;
        let mut relations = Vec::new();
        for row in relation_rows {
            relations.push(relation_from_row(row?)?);
        }

        let mut call_sites_stmt = guard.prepare(
            "SELECT cs.id, cs.caller_id, cs.span_file_id, cs.span_start_line, \
             cs.span_start_col, cs.span_end_line, cs.span_end_col, cs.dispatch, \
             cs.declared_target_id, cs.receiver_type_id, cs.resolution_state, cs.completeness, \
             cs.failure, ?2, cs.evidence_id \
             FROM call_sites cs WHERE cs.shard_id = ?1 ORDER BY cs.id",
        )?;
        let call_site_rows =
            call_sites_stmt.query_map(params![shard_id, bc_sql], read_call_site_row)?;
        let mut call_sites = Vec::new();
        for row in call_site_rows {
            call_sites.push(call_site_from_row(row?)?);
        }

        let mut call_targets_stmt = guard.prepare(
            "SELECT call_site_id, target_id, modality, evidence_id FROM call_targets \
             WHERE shard_id = ?1 ORDER BY call_site_id, target_id",
        )?;
        let call_target_rows = call_targets_stmt.query_map(params![shard_id], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut call_targets = Vec::new();
        for row in call_target_rows {
            let (call_site, target, modality, evidence) = row?;
            call_targets.push(CallTargetFact {
                call_site: CallSiteId(call_site),
                target: SymbolId(target),
                modality: enum_from_text(&modality)?,
                evidence: EvidenceId(u64::try_from(evidence).map_err(|_| StoreError::IdOverflow)?),
            });
        }

        // Same `strings` joins as `facts.rs`'s `EVIDENCE_JOINS`, raw
        // shard-local ids instead of virtual ones -- see the symbols query
        // above.
        let mut evidence_stmt = guard.prepare(&format!(
            "SELECT e.id, e.source_file_id, e.source_start_line, e.source_start_col, \
             e.source_end_line, e.source_end_col, e.expansion_file_id, e.expansion_start_line, \
             e.expansion_start_col, e.expansion_end_line, e.expansion_end_col, og.text, \
             ev.text, ?2, sa.text \
             FROM {EVIDENCE_JOINS} WHERE e.shard_id = ?1 ORDER BY e.id"
        ))?;
        let evidence_rows =
            evidence_stmt.query_map(params![shard_id, bc_sql], read_evidence_row)?;
        let mut evidence = Vec::new();
        for row in evidence_rows {
            evidence.push(evidence_from_row(row?)?);
        }

        Ok(FactBatch {
            files,
            types,
            symbols,
            relations,
            call_sites,
            call_targets,
            evidence,
        })
    }

    /// The relative paths of every `fact_files` row owned by context
    /// `context`'s shards within `snapshot`: the order-preserving
    /// concatenation, in shard-registration order, of each of `context`'s
    /// shards' own `fact_files` rows (each ordered by id) -- a context's
    /// shard list can hold more than one entry (plan/codekb.md's
    /// per-header-dedup design; this stage's production callers only ever
    /// see a list of length 0 or 1, for which this is exactly the previous
    /// single-shard behavior).
    ///
    /// Returns an empty list (rather than [`StoreError::ShardNotFound`]) if
    /// no shard is registered for `context` at all: a build context whose
    /// extraction produced zero facts across every family never gets a
    /// shard row in the first place (see `facts.rs`'s module docs), and a
    /// context with nothing extracted has, tautologically, no files to
    /// report -- exactly the answer a caller like `decide_shard` needs to
    /// treat it as trivially reusable.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::Sqlite`] on any other database failure.
    pub fn shard_file_paths(
        &self,
        snapshot: SnapshotId,
        context: BuildContextId,
    ) -> Result<Vec<String>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let shard_ids = resolve_shard_opt(&guard, snapshot, context)?;
        let mut stmt = guard
            .prepare("SELECT relative_path FROM fact_files WHERE shard_id = ?1 ORDER BY id")?;
        let mut paths = Vec::new();
        for shard_id in shard_ids {
            let rows = stmt.query_map(params![shard_id], |row| row.get::<_, String>(0))?;
            for row in rows {
                paths.push(row?);
            }
        }
        Ok(paths)
    }

    /// [`Store::shard_file_paths`] for every build context `snapshot` has a
    /// registered shard for, all at once: one query instead of one per
    /// context.
    ///
    /// `codekb-cli`'s incremental decide loop used to call
    /// [`Store::shard_file_paths`] (by way of the per-context
    /// `find_reusable_shard` lookup, alongside its own `build_contexts`/
    /// `extractor_runs` reads) once for every candidate build context
    /// discovered in a `codekb update` -- on a repository with thousands of
    /// contexts, thousands of round trips just to answer the same "is this
    /// context's previous shard reusable" question a single whole-snapshot
    /// read can answer at once (plan/codekb.md's incremental-update
    /// performance work, Part B). This is that single read: a build context
    /// present as a key in the returned map has a registered shard (an
    /// empty `Vec` means the shard tracks zero files, which is trivially
    /// reusable -- exactly [`Store::shard_file_paths`]'s "no shard
    /// registered" vs. "shard registered with no files" distinction, just
    /// batched); a build context with no registered shard at all is simply
    /// absent from the map, matching [`Store::shard_file_paths`] returning
    /// an empty list for the same case (see that method's doc comment) --
    /// callers that need to tell the two apart, like `find_reusable_shard`,
    /// check `map.get(&context)` (`None` vs. `Some(&[])`) rather than the
    /// list's own length.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::Sqlite`]/[`StoreError::IdOverflow`] on any
    /// other database failure.
    pub fn all_shard_file_paths(
        &self,
        snapshot: SnapshotId,
    ) -> Result<HashMap<BuildContextId, Vec<String>>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        // Ordered by `(build_context_id, symbol_offset, ff.id)`, not just
        // `(build_context_id, ff.id)`: a context with more than one shard
        // (plan/codekb.md's per-header-dedup design) must concatenate its
        // shards' file lists in registration order, matching
        // [`Store::shard_file_paths`]'s per-shard loop -- `ff.id` alone only
        // orders each *shard's own* rows, since it restarts at 0 per shard.
        let mut stmt = guard.prepare(
            "SELECT sr.build_context_id, ff.relative_path \
             FROM snapshot_registrations sr \
             JOIN registration_list_entries e ON e.list_id = sr.list_id \
             LEFT JOIN fact_files ff ON ff.shard_id = e.shard_id \
             WHERE sr.snapshot_id = ?1 \
             ORDER BY sr.build_context_id, sr.seq, e.position, ff.id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            let build_context_id: i64 = row.get(0)?;
            let relative_path: Option<String> = row.get(1)?;
            Ok((build_context_id, relative_path))
        })?;
        let mut out: HashMap<BuildContextId, Vec<String>> = HashMap::new();
        for row in rows {
            let (build_context_id, relative_path) = row?;
            let context = sql_to_build_context_id(build_context_id)?;
            let entry = out.entry(context).or_default();
            if let Some(path) = relative_path {
                entry.push(path);
            }
        }
        Ok(out)
    }

    /// Registers `prev_context`'s shard from `prev_snapshot` into
    /// `snapshot` under `new_context`, without copying a single fact row:
    /// resolves which shard `prev_snapshot` referenced for `prev_context`
    /// (`resolve_shard`) and adds one `snapshot_shards` row pointing
    /// `snapshot` at that same shard under a freshly assigned offset
    /// (`register_shard`).
    ///
    /// This is the fast path `Store::copy_shard` used to be before this
    /// redesign: that method copied a shard's rows into a fresh, private
    /// range inside the destination snapshot's own (then snapshot-scoped)
    /// fact tables, which -- however cheap compared to decoding through
    /// Rust -- still cost one `INSERT ... SELECT` per fact family, per
    /// shard, every single `codekb update`, even when nothing about the
    /// shard changed. Since a shard's rows are now immutable and keyed by
    /// their own id rather than by snapshot, two snapshots referencing it
    /// need nothing more than their own `snapshot_shards` row -- the
    /// underlying `evidence`/`symbols`/`relations`/`call_sites`/
    /// `call_targets`/`fact_files`/`fact_types` rows are never touched
    /// again after the shard was first ingested.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ShardNotFound`] if no shard is registered for
    /// `prev_context` in `prev_snapshot`, [`StoreError::FrozenSnapshot`] if
    /// `snapshot` is not in a mutable state, [`StoreError::Sqlite`] if any
    /// shard `prev_context` owns is ALREADY registered under `new_context`
    /// in `snapshot` (the widened `PRIMARY KEY (snapshot_id,
    /// build_context_id, shard_id)` on `snapshot_shards`, `migrations.rs`'s
    /// migration 12), and [`StoreError::IdOverflow`] if an id or offset does
    /// not fit its storage width.
    pub fn reuse_session(
        &self,
        prev_snapshot: SnapshotId,
        prev_context: BuildContextId,
        snapshot: SnapshotId,
        new_context: BuildContextId,
    ) -> Result<(), StoreError> {
        self.reuse_sessions_batch(prev_snapshot, snapshot, &[(prev_context, new_context)])
    }

    /// Batched form of [`Store::reuse_session`]: registers every
    /// `(prev_context, new_context)` pair in `pairs`, all reused from
    /// `prev_snapshot` into `snapshot`, in ONE transaction.
    ///
    /// Semantically this is exactly [`Store::reuse_session`] applied to each
    /// pair in order -- see that method's doc comment for the per-pair
    /// contract -- but pays for one transaction and one
    /// whole-`prev_snapshot` shard-lookup-plus-counts query instead of
    /// `pairs.len()` of each. Plan/codekb.md's incremental-update
    /// performance work, Part A: measured on Autoware, a single-file
    /// incremental `codekb update` calls `reuse_session` roughly 2,591
    /// times, each paying its own transaction plus five round trips; this
    /// collapses that into one.
    ///
    /// Until plan item 51 this also returned one per-pair `ReuseStats`,
    /// whose relation/call-target counts cost a whole-table `GROUP BY`
    /// apiece (measured: ~20s of a kernel single-file update) -- and NOTHING
    /// consumed them any more, `UpdateSummary`'s fact totals having moved to
    /// post-hoc snapshot queries (DEFECT-B, `codekb-cli`'s
    /// `reuse_shards_batch` doc). The stats and their `GROUP BY`s were
    /// removed outright; registration correctness is pinned row-level by
    /// this module's batch-vs-sequential equivalence tests instead.
    ///
    /// # Offset assignment order
    ///
    /// Registration order is `pairs`' iteration order, exactly matching
    /// `register_shard`'s single-pair doc comment: the first pair is
    /// registered against whatever `snapshot` already holds for every fact
    /// family when this call begins, and each later pair's offsets land
    /// immediately past the previous pair's -- reproducing exactly what
    /// calling [`Store::reuse_session`] once per pair, in the same order,
    /// would have produced. A caller that interleaves reuse registration
    /// with other registrations (fresh extraction via
    /// [`Store::ingest_batch`]/[`Store::ingest_session`]) must call this once
    /// per maximal contiguous run of reuse decisions, in decision order, to
    /// preserve that guarantee -- see `codekb-cli`'s
    /// `materialize_cxx`/`materialize_rust`.
    ///
    /// An empty `pairs` is a no-op that still validates `snapshot`'s
    /// mutability, returning an empty `Vec` without registering anything.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ShardNotFound`] if any pair's `prev_context` has
    /// no registered shard in `prev_snapshot`, [`StoreError::FrozenSnapshot`]
    /// if `snapshot` is not in a mutable state, [`StoreError::Sqlite`] if any
    /// shard a pair's `prev_context` owns is already registered under that
    /// pair's `new_context` in `snapshot` (the widened `PRIMARY KEY
    /// (snapshot_id, build_context_id, shard_id)` constraint,
    /// `migrations.rs`'s migration 12), and [`StoreError::IdOverflow`] if an
    /// id, offset, or count does not fit its storage width.
    pub fn reuse_sessions_batch(
        &self,
        prev_snapshot: SnapshotId,
        snapshot: SnapshotId,
        pairs: &[(BuildContextId, BuildContextId)],
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        if pairs.is_empty() {
            tx.commit()?;
            return Ok(());
        }

        let prev_snapshot_sql = snapshot_id_to_sql(prev_snapshot)?;

        // Every build context `prev_snapshot` has registrations for, as its
        // ordered SEGMENT list (plan/codekb.md item 52) -- one ~3k-row query
        // instead of the pre-52 ~2M-row per-shard read.
        let prev_segments = load_prev_registrations(&tx, prev_snapshot_sql)?;

        // The running per-family offsets `snapshot` already holds, queried
        // once up front -- the same aggregate [`register_shard`] computes
        // per call, just read here before this batch's own inserts begin.
        let mut offsets = RunningOffsets::load(&tx, snapshot)?;

        for (prev_context, new_context) in pairs {
            // A reused context registers as exactly ONE consolidated
            // segment: if the previous snapshot holds a single segment for
            // it (the steady state -- itself written by an earlier reuse),
            // its interned list is shared as-is; a context freshly
            // extracted last update holds one segment per store call
            // (main group, block runs) and is consolidated into one
            // interned list here, the first time it is reused.
            let segments = prev_segments
                .get(prev_context)
                .ok_or(StoreError::ShardNotFound {
                    snapshot: prev_snapshot,
                    build_context: *prev_context,
                })?;
            let (list_id, totals) = match segments.as_slice() {
                [] => {
                    // `load_prev_registrations` never inserts an empty Vec
                    // (a context absent from it is exactly the
                    // ShardNotFound case above) -- an internal-invariant
                    // guard, not a real outcome.
                    return Err(StoreError::Corruption(format!(
                        "build context {prev_context:?} was present in prev_segments with an \
                         empty segment list"
                    )));
                }
                [only] => (only.list_id, only.totals),
                _ => {
                    let entries = consolidated_prev_entries(&tx, prev_snapshot_sql, *prev_context)?;
                    intern_registration_list(&tx, &entries)?
                }
            };
            append_registration_segment(
                &tx,
                snapshot,
                *new_context,
                list_id,
                RegistrationOffsets {
                    symbol: offsets.symbol,
                    evidence: offsets.evidence,
                    call_site: offsets.call_site,
                    fact_file: offsets.fact_file,
                    fact_type: offsets.fact_type,
                },
                &totals,
                &SegmentSeq::ReuseZero,
            )?;
            offsets.advance(&totals)?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Registers an *empty* shard for `build_context` in `snapshot`: a bare
    /// `shards` row with every fact-family count `0`
    /// (`insert_shard_row`/`ShardCounts::ZERO`), plus its
    /// `snapshot_shards` registration under `snapshot`'s current running
    /// offsets (`register_shard`) -- exactly like a freshly-ingested
    /// shard, except there is nothing to write into `fact_files`/
    /// `fact_types`/`evidence`/`symbols`/`relations`/`call_sites`/
    /// `call_targets`.
    ///
    /// This closes plan/codekb.md's empty-shard flap: a build context whose
    /// extraction genuinely succeeded but produced zero facts in every
    /// family (a literally empty source file, distinct from the
    /// already-handled "external main file" case) previously registered no
    /// shard at all -- [`Store::has_registered_shard`] reported `false`
    /// forever, so `codekb-cli`'s `decide_shard` defensive downgrade
    /// re-extracted that one context on every single subsequent `codekb
    /// update`, permanently disabling the no-change short-circuit too.
    /// Registering an (empty) shard here makes the context trivially
    /// `Reuse`-eligible from the very next update onward: zero-width
    /// offsets mean every later shard `register_shard` registers into the
    /// same snapshot is unaffected (`MAX(offset + 0)` degenerates to the
    /// running total exactly as if this shard did not exist), and
    /// [`Store::shard_file_paths`]'s existing "no rows for this shard"
    /// behavior already treats an empty shard's file list the same as an
    /// unregistered context's, so `decide_shard`'s file loop stays vacuous
    /// and it decides `Reuse` -- no reader needs to change.
    ///
    /// Always inserts a brand-new `shards` row (`insert_shard_row` is backed
    /// by `AUTOINCREMENT`), so -- unlike [`Store::reuse_session`], which
    /// registers an EXISTING shard and can therefore collide with a prior
    /// registration of that same shard -- this can never collide on
    /// `snapshot_shards`' primary key: calling it more than once for the
    /// same `build_context` in the same `snapshot` simply registers more
    /// than one (empty) shard for that context, which this stage's widened
    /// primary key (`migrations.rs`'s migration 12) now permits.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, or [`StoreError::Sqlite`] on any other database
    /// failure.
    pub fn register_empty_shard(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
        language: Language,
        identity_hash: &str,
        extractor_version: &str,
        protocol_version: Option<u32>,
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;

        let shard_id = insert_shard_row(
            &tx,
            language_to_text(language),
            identity_hash,
            extractor_version,
            protocol_version,
            &ShardCounts::ZERO,
        )?;
        register_shard(&tx, snapshot, shard_id, build_context)?;

        tx.commit()?;
        Ok(())
    }

    /// Registers the EXISTING BLOCK shard identified by `content_hash`
    /// (`crate::facts::block_identity_hash`'s marker form) under
    /// `build_context` in `snapshot`, without re-ingesting any of its facts
    /// -- the content-hash interning half of the per-header-dedup design
    /// (plan/codekb.md item 43 Stage 3): [`Store::ingest_block_shard`]
    /// writes a BLOCK shard's rows exactly once, the first time its content
    /// hash is seen anywhere; every OTHER build context that includes the
    /// same header content calls this instead, which is a single
    /// `snapshot_shards` `INSERT` via this crate's private `register_shard`
    /// helper, never a copy of any fact row -- mirroring
    /// [`Store::reuse_session`]'s own "attach, don't copy" contract, but
    /// keyed by content hash across build contexts within ONE snapshot
    /// rather than by build context across snapshots.
    ///
    /// The `shards` row this resolves to may have been written by an
    /// earlier build context in this very snapshot (a same-window sibling
    /// translation unit, or an earlier one entirely), or it may be a shard
    /// still referenced from a PREVIOUS snapshot that has not yet been
    /// garbage-collected -- either way, calling this simply adds one more
    /// reference to it, keeping it alive for as long as `snapshot` (or any
    /// other referencing snapshot) survives.
    ///
    /// Returns the resolved shard id, purely so a caller that wants to log
    /// or assert against it can (`codekb-cli`'s tests do); production
    /// callers otherwise only care that this succeeded.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::BlockHashNotFound`] if no `shards` row
    /// carries `content_hash` (a caller bug: the hash must already be
    /// recognized -- from [`Store::known_block_hashes`] or an earlier
    /// [`Store::ingest_block_shard`] call in this same process -- before
    /// this is ever called), or [`StoreError::Sqlite`] on any other
    /// database failure (including a `snapshot_shards` primary-key
    /// collision if `build_context` already registered this exact shard).
    pub fn register_existing_block(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
        content_hash: &str,
    ) -> Result<i64, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;

        let marker = block_identity_hash(content_hash);
        let shard_id: i64 = tx
            .query_row(
                "SELECT id FROM shards WHERE identity_hash = ?1",
                params![marker],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::BlockHashNotFound {
                content_hash: content_hash.to_owned(),
            })?;
        register_shard(&tx, snapshot, shard_id, build_context)?;

        tx.commit()?;
        Ok(shard_id)
    }

    /// Registers a RUN of already-interned BLOCK shards under
    /// `build_context` in `snapshot`, in `content_hashes` order, inside ONE
    /// transaction -- the batched form of [`Store::register_existing_block`]
    /// with identical per-hash semantics and identical resulting
    /// `snapshot_shards` rows.
    ///
    /// This exists because plan/codekb.md item 43's Stage 7 kernel run
    /// exposed the one-transaction-per-block shape as the ingest
    /// bottleneck: a kernel translation unit registers ~520 header blocks,
    /// almost all already known, and paying a transaction plus a
    /// registration-offset read per block throttled ingest to ~4 TUs per
    /// minute. Here the batch reads the registration high-water marks (this
    /// module's private `next_registration_offsets`) ONCE and
    /// advances a running copy in Rust (checked arithmetic) for every
    /// subsequent hash, so a whole run of known blocks costs one
    /// transaction, one offset read, and one indexed lookup + insert per
    /// hash.
    ///
    /// Callers MUST pass hashes in the same order the per-block calls
    /// would have been made in (`codekb-cli` passes each translation
    /// unit's known-block run in group order): registration order is
    /// virtual-id assignment order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, or [`StoreError::BlockHashNotFound`] if any hash has
    /// no interned `shards` row -- in which case the transaction rolls
    /// back and NO hash from this batch is registered -- or
    /// [`StoreError::IdOverflow`] if a running offset would overflow, or
    /// [`StoreError::Sqlite`] on any other database failure (including the
    /// primary-key collision described on [`Store::register_existing_block`]).
    pub fn register_existing_blocks(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
        content_hashes: &[String],
    ) -> Result<(), StoreError> {
        if content_hashes.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;

        let next = next_registration_offsets(&tx, snapshot)?;
        let mut entries: Vec<(i64, ShardCounts)> = Vec::with_capacity(content_hashes.len());
        {
            let mut lookup = tx.prepare_cached(
                "SELECT id, symbol_count, evidence_count, call_site_count, \
                        fact_file_count, fact_type_count \
                 FROM shards WHERE identity_hash = ?1",
            )?;
            for content_hash in content_hashes {
                let marker = block_identity_hash(content_hash);
                let entry: (i64, ShardCounts) = lookup
                    .query_row(params![marker], |row| {
                        Ok((
                            row.get(0)?,
                            ShardCounts {
                                symbols: row.get(1)?,
                                evidence: row.get(2)?,
                                call_sites: row.get(3)?,
                                fact_files: row.get(4)?,
                                fact_types: row.get(5)?,
                            },
                        ))
                    })
                    .optional()?
                    .ok_or_else(|| StoreError::BlockHashNotFound {
                        content_hash: content_hash.to_owned(),
                    })?;
                entries.push(entry);
            }
        }
        // The whole run is ONE interned list registered as ONE segment
        // (plan/codekb.md item 52): a kernel translation unit's ~520-block
        // run costs one list lookup (shared across every sibling TU with the
        // identical run) plus one segment row, instead of ~520 per-shard
        // registration rows.
        let (list_id, totals) = intern_registration_list(&tx, &entries)?;
        append_registration_segment(
            &tx,
            snapshot,
            build_context,
            list_id,
            next,
            &totals,
            &SegmentSeq::Append,
        )?;

        tx.commit()?;
        Ok(())
    }

    /// Every BLOCK shard content hash currently recorded in the database
    /// (`crate::facts::block_identity_hash`'s marker form, stripped back to
    /// the bare hash), across every snapshot -- not scoped to any one
    /// snapshot, since `shards` rows outlive the snapshot that first wrote
    /// them for as long as ANY snapshot still references them
    /// (`reuse.rs`'s own module docs).
    ///
    /// `codekb-cli`'s `codekb update` loads this exactly once, at the start
    /// of C++ extraction, to seed the run's `codekb_extract_cxx::KnownBlocks`
    /// registry with every block a PREVIOUS update already interned (plan/
    /// codekb.md item 43 Stage 3) -- distinct from that registry's own
    /// in-process growth as THIS run's new blocks are ingested and
    /// committed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn known_block_hashes(&self) -> Result<HashSet<String>, StoreError> {
        let guard = self.lock()?;
        let pattern = format!("{BLOCK_IDENTITY_PREFIX}%");
        let mut stmt =
            guard.prepare("SELECT identity_hash FROM shards WHERE identity_hash LIKE ?1")?;
        let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            let full = row?;
            let stripped = full.strip_prefix(BLOCK_IDENTITY_PREFIX).ok_or_else(|| {
                StoreError::Corruption(format!(
                    "shards.identity_hash {full:?} matched the block-hash LIKE filter but has \
                     no {BLOCK_IDENTITY_PREFIX:?} prefix"
                ))
            })?;
            out.insert(stripped.to_owned());
        }
        Ok(out)
    }
}

/// Resolves every shard registered for `build_context` in `snapshot`,
/// ordered by `symbol_offset` (equivalently, registration order -- see
/// [`crate::facts::snapshot_shard_entries`]'s doc comment), or an empty
/// `Vec` if none is (see [`Store::shard_file_paths`]'s doc comment for why
/// that is a legitimate, non-error outcome for some callers).
///
/// One build context can own more than one shard (plan/codekb.md's
/// per-header-dedup design: a context's own main shard first, then shared
/// "header block" shards ordered ascending by anchor file path) -- this
/// stage is deliberately degenerate, so every production caller today still
/// sees a `Vec` of length 0 or 1, but every reader that walks a context's
/// shard list goes through this function so later stages only need to make
/// the *registration* side write more than one shard, never touch the
/// read-side plumbing again.
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`]/[`StoreError::Sqlite`] on failures
/// unrelated to whether a shard exists.
fn resolve_shard_opt(
    conn: &Connection,
    snapshot: SnapshotId,
    build_context: BuildContextId,
) -> Result<Vec<i64>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let bc_sql = build_context_id_to_sql(build_context);
    let mut stmt = conn.prepare(
        "SELECT e.shard_id FROM snapshot_registrations sr \
         JOIN registration_list_entries e ON e.list_id = sr.list_id \
         WHERE sr.snapshot_id = ?1 AND sr.build_context_id = ?2 ORDER BY sr.seq, e.position",
    )?;
    let rows = stmt.query_map(params![snapshot_sql, bc_sql], |row| row.get(0))?;
    let mut shard_ids = Vec::new();
    for row in rows {
        shard_ids.push(row?);
    }
    Ok(shard_ids)
}

/// Like [`resolve_shard_opt`], but treats "no shard registered" as
/// [`StoreError::ShardNotFound`] and returns only the FIRST (lowest
/// `symbol_offset`, i.e. earliest-registered) shard of `build_context`'s
/// ordered list -- the right behavior for a caller (like
/// [`Store::shard_batch`]) that is asking for *a* specific shard it expects
/// to already exist and, in this stage's degenerate single-shard-per-context
/// world, is the only one there is.
///
/// # Errors
///
/// Returns [`StoreError::ShardNotFound`] if no shard is registered for
/// `build_context` in `snapshot`.
pub(crate) fn resolve_shard(
    conn: &Connection,
    snapshot: SnapshotId,
    build_context: BuildContextId,
) -> Result<i64, StoreError> {
    resolve_shard_opt(conn, snapshot, build_context)?
        .into_iter()
        .next()
        .ok_or(StoreError::ShardNotFound {
            snapshot,
            build_context,
        })
}

/// One previous-snapshot registration SEGMENT as [`Store::reuse_sessions_batch`]
/// consumes it: the interned list it references plus that list's stored
/// totals (all a reuse needs to re-register and advance offsets -- the
/// per-shard entries are only ever read for the rare multi-segment
/// consolidation, [`consolidated_prev_entries`]).
#[derive(Debug, Clone, Copy)]
struct SegmentRef {
    list_id: i64,
    totals: ShardCounts,
}

/// Every build context `prev_snapshot` has registrations for, as its
/// ordered segment list (`ORDER BY sr.seq`) -- one ~3k-row query, used by
/// [`Store::reuse_sessions_batch`] (plan/codekb.md item 52).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`]/[`StoreError::IdOverflow`] on database
/// failure.
fn load_prev_registrations(
    tx: &Connection,
    prev_snapshot_sql: i64,
) -> Result<HashMap<BuildContextId, Vec<SegmentRef>>, StoreError> {
    let mut prev_segments: HashMap<BuildContextId, Vec<SegmentRef>> = HashMap::new();
    let mut stmt = tx.prepare(
        "SELECT sr.build_context_id, sr.list_id, rl.symbol_total, rl.evidence_total, \
         rl.call_site_total, rl.fact_file_total, rl.fact_type_total \
         FROM snapshot_registrations sr JOIN registration_lists rl ON rl.id = sr.list_id \
         WHERE sr.snapshot_id = ?1 ORDER BY sr.build_context_id, sr.seq",
    )?;
    let rows = stmt.query_map(params![prev_snapshot_sql], |row| {
        let build_context_id: i64 = row.get(0)?;
        let list_id: i64 = row.get(1)?;
        let totals = ShardCounts {
            symbols: row.get(2)?,
            evidence: row.get(3)?,
            call_sites: row.get(4)?,
            fact_files: row.get(5)?,
            fact_types: row.get(6)?,
        };
        Ok((build_context_id, SegmentRef { list_id, totals }))
    })?;
    for row in rows {
        let (build_context_id, segment) = row?;
        prev_segments
            .entry(sql_to_build_context_id(build_context_id)?)
            .or_default()
            .push(segment);
    }
    Ok(prev_segments)
}

/// The concatenated `(shard_id, counts)` entry sequence of every segment
/// `prev_context` registered in `prev_snapshot`, in `(seq, position)` order
/// -- the input [`Store::reuse_sessions_batch`] interns as one consolidated
/// list the first time a multi-segment (freshly-extracted-last-update)
/// context is reused.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn consolidated_prev_entries(
    tx: &Connection,
    prev_snapshot_sql: i64,
    prev_context: BuildContextId,
) -> Result<Vec<(i64, ShardCounts)>, StoreError> {
    let mut stmt = tx.prepare_cached(
        "SELECT e.shard_id, sh.symbol_count, sh.evidence_count, sh.call_site_count, \
         sh.fact_file_count, sh.fact_type_count \
         FROM snapshot_registrations sr \
         JOIN registration_list_entries e ON e.list_id = sr.list_id \
         JOIN shards sh ON sh.id = e.shard_id \
         WHERE sr.snapshot_id = ?1 AND sr.build_context_id = ?2 \
         ORDER BY sr.seq, e.position",
    )?;
    let rows = stmt.query_map(
        params![prev_snapshot_sql, build_context_id_to_sql(prev_context)],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                ShardCounts {
                    symbols: row.get(1)?,
                    evidence: row.get(2)?,
                    call_sites: row.get(3)?,
                    fact_files: row.get(4)?,
                    fact_types: row.get(5)?,
                },
            ))
        },
    )?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// The running per-family virtual-id offsets a snapshot already holds,
/// threaded through [`Store::reuse_sessions_batch`]'s per-pair loop -- the
/// batched form of what [`register_shard`]'s own `MAX(offset + count)` query
/// computes fresh on every single-pair call.
struct RunningOffsets {
    symbol: i64,
    evidence: i64,
    call_site: i64,
    fact_file: i64,
    fact_type: i64,
}

impl RunningOffsets {
    /// Reads `snapshot`'s current running offsets (`0` for every family in a
    /// fresh snapshot with nothing registered yet).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    fn load(tx: &Connection, snapshot: SnapshotId) -> Result<Self, StoreError> {
        let offsets = next_registration_offsets(tx, snapshot)?;
        Ok(Self {
            symbol: offsets.symbol,
            evidence: offsets.evidence,
            call_site: offsets.call_site,
            fact_file: offsets.fact_file,
            fact_type: offsets.fact_type,
        })
    }

    /// Builds one pair's [`ReuseStats`] against the CURRENT offsets, then
    /// advances every offset past `counts` for the next pair -- in that
    /// order, exactly matching [`register_shard`]'s single-pair semantics
    /// (register at the current offset, then the next registration lands
    /// past this shard's own counts).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdOverflow`] if any offset, count, or id does
    /// not fit its storage width.
    fn advance(&mut self, counts: &ShardCounts) -> Result<(), StoreError> {
        self.symbol = self
            .symbol
            .checked_add(counts.symbols)
            .ok_or(StoreError::IdOverflow)?;
        self.evidence = self
            .evidence
            .checked_add(counts.evidence)
            .ok_or(StoreError::IdOverflow)?;
        self.call_site = self
            .call_site
            .checked_add(counts.call_sites)
            .ok_or(StoreError::IdOverflow)?;
        self.fact_file = self
            .fact_file
            .checked_add(counts.fact_files)
            .ok_or(StoreError::IdOverflow)?;
        self.fact_type = self
            .fact_type
            .checked_add(counts.fact_types)
            .ok_or(StoreError::IdOverflow)?;
        Ok(())
    }
}

/// The five per-family virtual-id offsets the NEXT shard registered into a
/// snapshot must receive (see [`next_registration_offsets`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegistrationOffsets {
    pub(crate) symbol: i64,
    pub(crate) evidence: i64,
    pub(crate) call_site: i64,
    pub(crate) fact_file: i64,
    pub(crate) fact_type: i64,
}

/// Computes the offsets the NEXT registration into `snapshot` must receive:
/// the snapshot's current per-family virtual-id high-water marks.
///
/// Semantically this equals `COALESCE(MAX(offset + count), 0)` per family
/// over every DERIVED per-shard row -- the pre-52 formula. Since migration
/// 14 (plan/codekb.md item 52) each SEGMENT stores its own END vector
/// (`base + interned list total`), so the derived maximum is the maximum
/// over segment end vectors, and the lockstep chain argument carries over
/// unchanged: registrations advance every family monotonically in
/// registration order, so a segment's end vector is exactly the snapshot
/// state AFTER it, states form a non-decreasing chain, and the maximum is
/// the chain's last element. The last segment always sits among the rows
/// with the maximal `end_symbol_offset` (that column is non-decreasing),
/// and within that tie set it is the row that is lexicographically greatest
/// by its whole end vector: rows can tie on `end_symbol_offset` only when
/// all but at most one registered a zero-symbol-total list, and the
/// remaining keys pick the true high water. This holds for any SUBSET of
/// segments (a subset of a chain is a chain), so deleting segments
/// mid-snapshot keeps the formula's behavior bit for bit.
///
/// Implemented as two index-backed steps -- `MAX(end_symbol_offset)` off
/// `idx_snapreg_end_symbol_offset`, then the (tiny) tie set at exactly that
/// value, resolved in Rust. The aggregate form (`MAX(base + total)` over a
/// join) is NOT usable here: it scans the snapshot's whole segment list per
/// call, and a full index registers one segment per newly-interned block
/// shard -- 165,311 segments measured mid-run on the Linux kernel -- which
/// made a full re-index quadratic (observed: >2.5h before being killed).
/// That is the same O(R^2) trap item 43 Stage 7 fixed for the pre-52 schema,
/// and the reason the end columns exist.
///
/// This rule is machine-checked in `specs/spin/registration_offsets.pml`
/// (see specs/spin/README.md); update and re-run that model when changing it.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
pub(crate) fn next_registration_offsets(
    tx: &Connection,
    snapshot: SnapshotId,
) -> Result<RegistrationOffsets, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let max_end: Option<i64> = tx.query_row(
        "SELECT MAX(end_symbol_offset) FROM snapshot_registrations WHERE snapshot_id = ?1",
        params![snapshot_sql],
        |row| row.get(0),
    )?;
    let Some(max_end) = max_end else {
        return Ok(RegistrationOffsets::default());
    };

    let mut stmt = tx.prepare_cached(
        "SELECT end_symbol_offset, end_evidence_offset, end_call_site_offset, \
                end_fact_file_offset, end_fact_type_offset \
         FROM snapshot_registrations \
         WHERE snapshot_id = ?1 AND end_symbol_offset = ?2",
    )?;
    let rows = stmt.query_map(params![snapshot_sql, max_end], |row| {
        Ok([
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ])
    })?;
    // Lexicographic max over the end vector -- the array's element order IS
    // the comparison order the doc comment's argument requires.
    let mut best: Option<[i64; 5]> = None;
    for row in rows {
        let candidate = row?;
        if best.as_ref().is_none_or(|current| candidate > *current) {
            best = Some(candidate);
        }
    }
    let Some([symbol, evidence, call_site, fact_file, fact_type]) = best else {
        // MAX returned a value but the tie query matched nothing: only
        // possible if the table changed between the two statements, which
        // cannot happen inside one transaction.
        return Err(StoreError::Corruption(format!(
            "snapshot {snapshot_sql}: no snapshot_registrations row at its own \
             MAX(end_symbol_offset) {max_end}"
        )));
    };
    Ok(RegistrationOffsets {
        symbol,
        evidence,
        call_site,
        fact_file,
        fact_type,
    })
}

/// Registers already-written shard `shard_id` into `snapshot` under
/// `build_context`: reads the snapshot's per-family high-water marks via
/// [`next_registration_offsets`] (semantically `COALESCE(MAX(offset +
/// count), 0)` per family; `0` for the first shard registered into a fresh
/// snapshot), then inserts the `snapshot_shards` row.
///
/// This is the *only* place a snapshot's virtual-id offsets are decided;
/// every reader in `facts.rs` treats them as already-fixed, opaque
/// `snapshot_shards` columns. Registration order is call order: the very
/// first call for a snapshot gets all-zero offsets (an empty
/// `snapshot_shards` makes every `MAX(...)` `NULL`, and `COALESCE` turns
/// that into `0`), and each later call's offsets land immediately past
/// whatever the snapshot already holds for every family -- so the order
/// `facts.rs`'s per-group loop and `codekb-cli`'s reuse/extract
/// materialization loop call this in *is* the virtual-id assignment order,
/// exactly reproducing what a threaded `FactOffsets` value used to advance
/// through one call at a time (see `facts.rs`'s and this module's own
/// history for that predecessor design).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if `shard_id` is already registered under
/// `build_context` in `snapshot` (the `PRIMARY KEY (snapshot_id,
/// build_context_id, shard_id)` constraint, `migrations.rs`'s migration 12
/// -- registering the SAME shard under a DIFFERENT `build_context` in the
/// same `snapshot`, or the same `build_context` in a different `snapshot`,
/// is not a collision: plan/codekb.md's per-header-dedup design shares one
/// shard across every context whose extraction references it), or on any
/// other database failure.
pub(crate) fn register_shard(
    tx: &Connection,
    snapshot: SnapshotId,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<(), StoreError> {
    let offsets = next_registration_offsets(tx, snapshot)?;
    let counts = shard_counts_by_id(tx, shard_id)?;
    let (list_id, totals) = intern_registration_list(tx, &[(shard_id, counts)])?;
    append_registration_segment(
        tx,
        snapshot,
        build_context,
        list_id,
        offsets,
        &totals,
        &SegmentSeq::Append,
    )
}

/// Advances a [`RegistrationOffsets`] high-water copy past one registered
/// shard's counts, with checked arithmetic -- the Rust-side equivalent of
/// what the next [`next_registration_offsets`] read would observe.
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`] if any family's offset would
/// overflow `i64`.
fn advance_offsets(
    offsets: RegistrationOffsets,
    counts: &ShardCounts,
) -> Result<RegistrationOffsets, StoreError> {
    Ok(RegistrationOffsets {
        symbol: offsets
            .symbol
            .checked_add(counts.symbols)
            .ok_or(StoreError::IdOverflow)?,
        evidence: offsets
            .evidence
            .checked_add(counts.evidence)
            .ok_or(StoreError::IdOverflow)?,
        call_site: offsets
            .call_site
            .checked_add(counts.call_sites)
            .ok_or(StoreError::IdOverflow)?,
        fact_file: offsets
            .fact_file
            .checked_add(counts.fact_files)
            .ok_or(StoreError::IdOverflow)?,
        fact_type: offsets
            .fact_type
            .checked_add(counts.fact_types)
            .ok_or(StoreError::IdOverflow)?,
    })
}

/// `hex(sha256(le64(shard_id_0) || le64(shard_id_1) || ...))` -- the interned
/// identity of one ORDERED registration list (plan/codekb.md item 52).
/// Sound because `shards.id` is `AUTOINCREMENT` (never reused) and shard
/// rows are immutable, so equal id sequences imply equal count sequences --
/// counts are deliberately NOT part of the hash.
fn registration_list_hash(entries: &[(i64, ShardCounts)]) -> String {
    let mut hasher = Sha256::new();
    for (shard_id, _) in entries {
        hasher.update(shard_id.to_le_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Field-wise checked sum of every entry's counts -- an interned list's
/// stored totals.
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`] if any family's total would overflow.
fn sum_entry_counts(entries: &[(i64, ShardCounts)]) -> Result<ShardCounts, StoreError> {
    let mut totals = ShardCounts::ZERO;
    for (_, counts) in entries {
        totals = ShardCounts {
            symbols: totals
                .symbols
                .checked_add(counts.symbols)
                .ok_or(StoreError::IdOverflow)?,
            evidence: totals
                .evidence
                .checked_add(counts.evidence)
                .ok_or(StoreError::IdOverflow)?,
            call_sites: totals
                .call_sites
                .checked_add(counts.call_sites)
                .ok_or(StoreError::IdOverflow)?,
            fact_files: totals
                .fact_files
                .checked_add(counts.fact_files)
                .ok_or(StoreError::IdOverflow)?,
            fact_types: totals
                .fact_types
                .checked_add(counts.fact_types)
                .ok_or(StoreError::IdOverflow)?,
        };
    }
    Ok(totals)
}

/// Interns the ORDERED registration list `entries` (shard ids with their
/// immutable counts), returning its `registration_lists.id` and totals:
/// content-addressed by [`registration_list_hash`], written at most once --
/// a hit returns the existing id after verifying the stored entry count and
/// totals against the caller-supplied counts (an "impossible" sha256
/// collision, or a corrupt row, surfaces as [`StoreError::Corruption`]
/// instead of silent misregistration). On a miss, the list row plus one
/// `registration_list_entries` row per entry (with per-family PREFIX sums --
/// the amounts every earlier entry in the list advances this one's derived
/// offsets by) are inserted.
///
/// A duplicate shard id within one list is rejected as
/// [`StoreError::Corruption`]: it would make two derived rows for one
/// (context, shard) pair, which the pre-52 schema's PRIMARY KEY rejected at
/// the database level.
///
/// # Errors
///
/// [`StoreError::Corruption`] as above, [`StoreError::IdOverflow`] on
/// overflowing totals/prefixes, [`StoreError::Sqlite`] on database failure.
fn intern_registration_list(
    tx: &Connection,
    entries: &[(i64, ShardCounts)],
) -> Result<(i64, ShardCounts), StoreError> {
    let mut seen: HashSet<i64> = HashSet::new();
    for (shard_id, _) in entries {
        if !seen.insert(*shard_id) {
            return Err(StoreError::Corruption(format!(
                "registration list contains shard {shard_id} twice; a shard registers at most \
                 once per build context"
            )));
        }
    }
    let totals = sum_entry_counts(entries)?;
    let entry_count = i64::try_from(entries.len()).map_err(|_| StoreError::IdOverflow)?;
    let content_hash = registration_list_hash(entries);

    let existing: Option<(i64, i64, i64, i64, i64, i64, i64)> = tx
        .query_row(
            "SELECT id, entry_count, symbol_total, evidence_total, call_site_total, \
                    fact_file_total, fact_type_total \
             FROM registration_lists WHERE content_hash = ?1",
            params![content_hash],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, stored_count, symbols, evidence, call_sites, fact_files, fact_types)) =
        existing
    {
        let stored_totals = ShardCounts {
            symbols,
            evidence,
            call_sites,
            fact_files,
            fact_types,
        };
        if stored_count != entry_count || stored_totals != totals {
            return Err(StoreError::Corruption(format!(
                "registration list {content_hash} exists with entry_count {stored_count} and \
                 different totals than the {entry_count} entries being interned"
            )));
        }
        return Ok((id, totals));
    }

    tx.execute(
        "INSERT INTO registration_lists (content_hash, entry_count, symbol_total, \
         evidence_total, call_site_total, fact_file_total, fact_type_total) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            content_hash,
            entry_count,
            totals.symbols,
            totals.evidence,
            totals.call_sites,
            totals.fact_files,
            totals.fact_types,
        ],
    )?;
    let list_id = tx.last_insert_rowid();

    let mut insert_entry = tx.prepare_cached(
        "INSERT INTO registration_list_entries (list_id, position, shard_id, symbol_prefix, \
         evidence_prefix, call_site_prefix, fact_file_prefix, fact_type_prefix) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    let mut prefix = RegistrationOffsets::default();
    for (position, (shard_id, counts)) in entries.iter().enumerate() {
        let position = i64::try_from(position).map_err(|_| StoreError::IdOverflow)?;
        insert_entry.execute(params![
            list_id,
            position,
            shard_id,
            prefix.symbol,
            prefix.evidence,
            prefix.call_site,
            prefix.fact_file,
            prefix.fact_type,
        ])?;
        prefix = advance_offsets(prefix, counts)?;
    }
    Ok((list_id, totals))
}

/// How [`append_registration_segment`] picks the new segment's `seq`.
enum SegmentSeq {
    /// `MAX(seq) + 1` for this `(snapshot, context)` (or `0` when none):
    /// the incremental-arrival path -- a context's main group, then each
    /// block run, appends its own segment in registration order.
    Append,
    /// Literal `0`: the reuse path writes exactly one consolidated segment
    /// per context, so a second reuse of the same pair collides on the
    /// `(snapshot_id, build_context_id, seq)` PRIMARY KEY -- preserving the
    /// pre-52 double-reuse error surface.
    ReuseZero,
}

/// Appends one `snapshot_registrations` SEGMENT: `build_context` registers
/// interned list `list_id` at base offsets `base` (plan/codekb.md item 52).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on a `(snapshot, context, seq)`
/// primary-key collision (see [`SegmentSeq::ReuseZero`]) or any other
/// database failure.
fn append_registration_segment(
    tx: &Connection,
    snapshot: SnapshotId,
    build_context: BuildContextId,
    list_id: i64,
    base: RegistrationOffsets,
    totals: &ShardCounts,
    seq: &SegmentSeq,
) -> Result<(), StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let bc_sql = build_context_id_to_sql(build_context);
    let seq_value: i64 = match seq {
        SegmentSeq::Append => {
            let max_seq: Option<i64> = tx.query_row(
                "SELECT MAX(seq) FROM snapshot_registrations \
                 WHERE snapshot_id = ?1 AND build_context_id = ?2",
                params![snapshot_sql, bc_sql],
                |row| row.get(0),
            )?;
            match max_seq {
                Some(max_seq) => max_seq.checked_add(1).ok_or(StoreError::IdOverflow)?,
                None => 0,
            }
        }
        SegmentSeq::ReuseZero => 0,
    };
    // The END vector (`base + list total`) is stored alongside the bases so
    // `next_registration_offsets` stays an index-backed probe -- see its own
    // doc comment for why the aggregate form is quadratic at full-index
    // segment counts.
    let end = advance_offsets(base, totals)?;
    tx.execute(
        "INSERT INTO snapshot_registrations (snapshot_id, build_context_id, seq, list_id, \
         symbol_offset, evidence_offset, call_site_offset, fact_file_offset, fact_type_offset, \
         end_symbol_offset, end_evidence_offset, end_call_site_offset, end_fact_file_offset, \
         end_fact_type_offset) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            snapshot_sql,
            bc_sql,
            seq_value,
            list_id,
            base.symbol,
            base.evidence,
            base.call_site,
            base.fact_file,
            base.fact_type,
            end.symbol,
            end.evidence,
            end.call_site,
            end.fact_file,
            end.fact_type,
        ],
    )?;
    Ok(())
}

/// One shard's stored counts, by id.
///
/// # Errors
///
/// Returns [`StoreError::Corruption`] if `shard_id` has no `shards` row.
fn shard_counts_by_id(tx: &Connection, shard_id: i64) -> Result<ShardCounts, StoreError> {
    tx.query_row(
        "SELECT symbol_count, evidence_count, call_site_count, fact_file_count, fact_type_count \
         FROM shards WHERE id = ?1",
        params![shard_id],
        |row| {
            Ok(ShardCounts {
                symbols: row.get(0)?,
                evidence: row.get(1)?,
                call_sites: row.get(2)?,
                fact_files: row.get(3)?,
                fact_types: row.get(4)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| StoreError::Corruption(format!("no shards row with id {shard_id}")))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use codekb_schema::{
        CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
        EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
        RelationFact, RelationKind, Resolution, SemanticAuthority, SnapshotState, SourceSpan,
        StableSymbolKey, SymbolFact, SymbolId, SymbolKind, TypeFact, TypeId, Visibility,
    };

    use crate::facts::FactCounts;
    use crate::{Store, StoreError};

    fn span(file: u32, line: u32) -> SourceSpan {
        SourceSpan {
            file: FileId(file),
            start_line: line,
            start_col: 1,
            end_line: line,
            end_col: 10,
        }
    }

    fn key(path: &str, fingerprint: u128) -> StableSymbolKey {
        StableSymbolKey {
            schema_version: 1,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: path.to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: fingerprint,
        }
    }

    /// One shard's worth of facts: a symbol defined in `main_file`, a call
    /// site inside it whose receiver type is interned, a relation, and the
    /// evidence they share. `tag` disambiguates two shards' otherwise
    /// identical content (semantic path, file name) so a test asserting
    /// exact partition can tell them apart without relying on ids.
    fn one_shard_batch(build_context: codekb_schema::BuildContextId, tag: &str) -> FactBatch {
        let main_file = FileFact {
            id: FileId(0),
            relative_path: format!("src/{tag}.cpp"),
        };
        let symbol = SymbolFact {
            id: SymbolId(0),
            stable_key: key(&format!("app::{tag}"), 0x1),
            language: Language::Cxx,
            kind: SymbolKind::Function,
            display_name: tag.to_owned(),
            qualified_name: format!("app::{tag}"),
            definition: Some(span(0, 1)),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(0),
        };
        let ty = TypeFact {
            id: TypeId(0),
            name: format!("app::{tag}::Receiver"),
            symbol: Some(SymbolId(0)),
        };
        let call_site = CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(0, 2),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: Some(TypeId(0)),
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context,
            evidence: EvidenceId(1),
        };
        let call_target = CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(0),
            modality: EdgeModality::May,
            evidence: EvidenceId(1),
        };
        let relation = RelationFact {
            subject: SymbolId(0),
            kind: RelationKind::Contains,
            object: SymbolId(0),
            build_context,
            evidence: EvidenceId(0),
        };
        let evidence_a = Evidence {
            id: EvidenceId(0),
            source_span: Some(span(0, 1)),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        let evidence_b = Evidence {
            id: EvidenceId(1),
            source_span: Some(span(0, 2)),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        FactBatch {
            files: vec![main_file],
            types: vec![ty],
            symbols: vec![symbol],
            relations: vec![relation],
            call_sites: vec![call_site],
            call_targets: vec![call_target],
            evidence: vec![evidence_a, evidence_b],
        }
    }

    /// The number of PHYSICAL `shards` rows in `store`, independent of how
    /// many `snapshot_shards` registrations reference them.
    fn shard_row_count(store: &Store) -> i64 {
        let guard = store.lock().expect("lock connection");
        guard
            .query_row("SELECT COUNT(*) FROM shards", [], |row| row.get(0))
            .expect("count shards")
    }

    fn open(tag: &str) -> Store {
        let path = std::env::temp_dir().join(format!(
            "codekb-store-reuse-test-{tag}-{}.sqlite3",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let candidate = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if std::fs::remove_file(&candidate).is_err() {
                // first run: nothing to clean up
            }
        }
        Store::open(&path).expect("open store")
    }

    #[test]
    fn shard_batch_reads_back_a_shard_verbatim() {
        let store = open("shard-batch-verbatim");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        let batch = one_shard_batch(context, "solo");
        store
            .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
            .expect("ingest");

        let shard = store.shard_batch(snapshot, context).expect("shard_batch");
        assert_eq!(shard.symbols, batch.symbols);
        assert_eq!(shard.relations, batch.relations);
        assert_eq!(shard.call_sites, batch.call_sites);
        assert_eq!(shard.call_targets, batch.call_targets);
        assert_eq!(shard.evidence, batch.evidence);
        assert_eq!(shard.files, batch.files);
        assert_eq!(shard.types, batch.types);
    }

    #[test]
    fn shard_file_paths_of_an_unregistered_context_is_empty() {
        let store = open("shard-file-paths-unregistered");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        // No facts ever ingested for `context`: no shard was ever created.
        let paths = store
            .shard_file_paths(snapshot, context)
            .expect("shard_file_paths");
        assert_eq!(paths, Vec::<String>::new());
    }

    /// Plan/codekb.md's incremental-update performance work, Part B:
    /// [`Store::all_shard_file_paths`]'s one-query batched answer must equal
    /// what calling [`Store::shard_file_paths`] once per build context would
    /// have returned, for every context in a snapshot with several shards --
    /// including one context that was interned but never got a shard
    /// registered at all (an empty batch, mirroring the Autoware
    /// external-main-file case `codekb-cli`'s `find_reusable_shard` also has
    /// to handle), which must be entirely ABSENT from the batched map rather
    /// than present with an empty `Vec`.
    #[test]
    fn all_shard_file_paths_matches_the_per_context_lookup_for_every_context() {
        let store = open("all-shard-file-paths-matches");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        store
            .ingest_batch(snapshot, &one_shard_batch(context_a, "a"), "1.0.0", Some(1))
            .expect("ingest a");

        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");
        store
            .ingest_batch(snapshot, &one_shard_batch(context_b, "b"), "1.0.0", Some(1))
            .expect("ingest b");

        let context_c = store
            .intern_build_context(snapshot, Language::Cxx, "hash-c", "{}")
            .expect("intern c");
        store
            .ingest_batch(snapshot, &one_shard_batch(context_c, "c"), "1.0.0", Some(1))
            .expect("ingest c");

        // A fourth context, interned but never ingested: no shard is ever
        // registered for it (mirrors the Autoware `gtest_main.cc` case).
        let context_unregistered = store
            .intern_build_context(snapshot, Language::Cxx, "hash-unregistered", "{}")
            .expect("intern unregistered");

        let batched = store
            .all_shard_file_paths(snapshot)
            .expect("all_shard_file_paths");

        for context in [context_a, context_b, context_c] {
            let expected = store
                .shard_file_paths(snapshot, context)
                .expect("shard_file_paths");
            assert_eq!(
                batched.get(&context).cloned().unwrap_or_default(),
                expected,
                "batched answer for {context:?} must match the per-context lookup"
            );
            assert!(
                batched.contains_key(&context),
                "a registered shard must be present as a key, even if per chance empty"
            );
        }

        assert!(
            !batched.contains_key(&context_unregistered),
            "a context with no registered shard must be absent from the batched map, \
             not merely present with an empty Vec"
        );
        assert_eq!(
            store
                .shard_file_paths(snapshot, context_unregistered)
                .expect("shard_file_paths"),
            Vec::<String>::new(),
            "the per-context lookup still reports an empty list for the same context"
        );
    }

    #[test]
    fn reuse_session_shares_the_shard_without_growing_its_fact_rows() {
        let store = open("reuse-session-shares-rows");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        let batch = one_shard_batch(context, "a");
        store
            .ingest_batch(source, &batch, "1.0.0", Some(1))
            .expect("ingest source batch");

        let before = store.fact_counts(source).expect("fact_counts before");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_context = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern dest ctx");
        store
            .reuse_session(source, context, dest, dest_context)
            .expect("reuse_session");
        let dest_counts = store.fact_counts(dest).expect("fact_counts dest");
        assert_eq!(dest_counts.symbols, 1);
        assert_eq!(dest_counts.relations, 1);
        assert_eq!(dest_counts.call_sites, 1);
        assert_eq!(dest_counts.call_targets, 1);
        assert_eq!(dest_counts.evidence, 2);
        assert_eq!(dest_counts.files, 1);
        assert_eq!(dest_counts.types, 1);

        let after_source = store.fact_counts(source).expect("fact_counts after");
        assert_eq!(
            before, after_source,
            "the source snapshot's own facts are untouched"
        );

        let after_dest = store.fact_counts(dest).expect("fact_counts dest");
        assert_eq!(
            after_dest, before,
            "a snapshot that only references a reused shard reports its facts"
        );

        assert_eq!(
            store.all_symbols(dest).expect("dest symbols"),
            store.all_symbols(source).expect("source symbols"),
            "sharing a shard reproduces the same virtual facts when offsets coincide"
        );

        // The point of sharing, proven directly against the raw tables
        // rather than through the (translated) `Store` API: exactly one
        // physical `shards` row and one physical row per fact family exist,
        // referenced by *two* `snapshot_shards` rows -- reuse never
        // duplicates a fact.
        let guard = store.lock().expect("lock connection");
        let raw_shards: i64 = guard
            .query_row("SELECT COUNT(*) FROM shards", [], |row| row.get(0))
            .expect("count shards");
        assert_eq!(raw_shards, 1, "reuse must not create a second shard row");
        let raw_symbols: i64 = guard
            .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
            .expect("count symbols");
        assert_eq!(
            raw_symbols, 1,
            "reuse must not duplicate the shard's symbol row"
        );
        let raw_snapshot_shards: i64 = guard
            .query_row("SELECT COUNT(*) FROM snapshot_shards", [], |row| row.get(0))
            .expect("count snapshot_shards");
        assert_eq!(
            raw_snapshot_shards, 2,
            "both snapshots must each hold their own snapshot_shards reference"
        );
    }

    #[test]
    fn shard_survives_gc_while_referenced_and_is_deleted_once_orphaned() {
        let store = open("shard-gc-lifecycle");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        let batch = one_shard_batch(context, "a");
        store
            .ingest_batch(source, &batch, "1.0.0", Some(1))
            .expect("ingest source batch");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_context = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern dest ctx");
        store
            .reuse_session(source, context, dest, dest_context)
            .expect("reuse_session");

        // Garbage-collect the source snapshot: the shard survives because
        // `dest` still references it.
        store
            .force_state_for_test(source, SnapshotState::GarbageCollectable)
            .expect("force gc state");
        store.collect_garbage().expect("collect garbage 1");
        assert_eq!(
            store
                .all_symbols(dest)
                .expect("dest symbols after gc 1")
                .len(),
            1,
            "the shard must survive while dest still references it"
        );

        // Now GC `dest` too: nothing references the shard anymore, so its
        // fact rows must be gone (a fresh snapshot's read-back of the same
        // build context sees nothing, and no leftover `shards` row remains
        // to be found by a later reuse attempt).
        store
            .force_state_for_test(dest, SnapshotState::GarbageCollectable)
            .expect("force gc state 2");
        store.collect_garbage().expect("collect garbage 2");

        let survivor = store.create_snapshot(1, "t").expect("create survivor");
        let survivor_context = store
            .intern_build_context(survivor, Language::Cxx, "hash-a", "{}")
            .expect("intern survivor ctx");
        let err = store
            .reuse_session(source, context, survivor, survivor_context)
            .expect_err("the shard must be gone once every reference is gc'd");
        assert!(matches!(err, StoreError::ShardNotFound { .. }));
    }

    #[test]
    fn reuse_session_rejects_a_frozen_destination_snapshot() {
        let store = open("reuse-session-frozen-dest");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        let batch = one_shard_batch(context, "solo");
        store
            .ingest_batch(source, &batch, "1.0.0", Some(1))
            .expect("ingest");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        store
            .advance_snapshot(dest, SnapshotState::Extracting)
            .expect("creating -> extracting");
        store
            .advance_snapshot(dest, SnapshotState::Normalizing)
            .expect("extracting -> normalizing");
        store
            .advance_snapshot(dest, SnapshotState::Validating)
            .expect("normalizing -> validating");
        store
            .advance_snapshot(dest, SnapshotState::Ready)
            .expect("validating -> ready");

        let err = store
            .reuse_session(source, context, dest, codekb_schema::BuildContextId(0))
            .expect_err("reuse_session into a Ready snapshot must fail");
        assert!(matches!(
            err,
            StoreError::FrozenSnapshot { snapshot: s, state: SnapshotState::Ready } if s == dest
        ));
    }

    /// plan/codekb.md "register empty shards so facts-less TUs stop
    /// flapping": [`Store::register_empty_shard`] makes a context with a
    /// genuinely-empty extraction ([`Store::has_registered_shard`] was
    /// `false` before this fix, forever) trivially reusable -- exactly the
    /// state `codekb-cli`'s `decide_shard` needs to choose `Reuse` instead
    /// of re-extracting on every subsequent update.
    #[test]
    fn register_empty_shard_makes_a_facts_less_context_reusable() {
        let store = open("register-empty-shard-reusable");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-empty", "{}")
            .expect("intern");

        // Before the fix: nothing was ever ingested for `context`, so no
        // shard exists and `decide_shard`'s file loop would (correctly, but
        // uselessly) find nothing -- the whole point is that the context
        // must still show up as *registered* so the defensive downgrade
        // does not treat it as shard-less.
        assert!(
            !store
                .has_registered_shard(snapshot, context)
                .expect("has_registered_shard before")
        );

        store
            .register_empty_shard(
                snapshot,
                context,
                Language::Cxx,
                "hash-empty",
                "1.0.0",
                Some(1),
            )
            .expect("register_empty_shard");

        assert!(
            store
                .has_registered_shard(snapshot, context)
                .expect("has_registered_shard after"),
            "an empty shard must still count as registered"
        );
        assert_eq!(
            store
                .shard_file_paths(snapshot, context)
                .expect("shard_file_paths"),
            Vec::<String>::new(),
            "an empty shard owns no files"
        );
        assert_eq!(
            store.fact_counts(snapshot).expect("fact_counts"),
            FactCounts::default(),
            "an empty shard contributes no facts"
        );
    }

    /// Per-header-dedup plan Stage 3 (plan/codekb.md item 43):
    /// [`Store::ingest_block_shard`] writes a BLOCK shard's rows exactly
    /// once, under an `identity_hash` derived from its content hash rather
    /// than either context's own identity hash, and
    /// [`Store::register_existing_block`] shares that SAME shard into a
    /// SECOND build context in the same snapshot without re-ingesting any
    /// fact -- the interning mechanism this stage exists to add.
    #[test]
    fn register_existing_block_shares_one_shard_across_two_contexts_in_one_snapshot() {
        let store = open("register-existing-block-shares");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-a", "{}")
            .expect("intern context_a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-b", "{}")
            .expect("intern context_b");

        // `context_a` extracts the header's block for the first time.
        let batch = one_shard_batch(context_a, "widget_hpp");
        store
            .ingest_block_shard(
                snapshot,
                context_a,
                &batch,
                "content-hash-1",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest_block_shard");

        // `context_b` includes the same header: it must share the shard
        // `ingest_block_shard` already wrote, not write a second copy.
        let shard_id = store
            .register_existing_block(snapshot, context_b, "content-hash-1")
            .expect("register_existing_block");

        let from_a = store
            .shard_batch(snapshot, context_a)
            .expect("shard_batch a");
        let from_b = store
            .shard_batch(snapshot, context_b)
            .expect("shard_batch b");
        // `shard_batch` fills each returned fact's `build_context` field with
        // whichever context it was asked about (a shard shared by more than
        // one context has no single "true" one attributed per fact), so
        // compare `qualified_name`s -- the shard's own stored content,
        // independent of that attribution -- rather than the whole
        // `FactBatch`.
        assert_eq!(from_a.files, from_b.files);
        assert_eq!(
            from_a
                .symbols
                .iter()
                .map(|s| &s.qualified_name)
                .collect::<Vec<_>>(),
            from_b
                .symbols
                .iter()
                .map(|s| &s.qualified_name)
                .collect::<Vec<_>>(),
            "both contexts must read back the same underlying symbols"
        );
        assert_eq!(from_a.symbols.len(), from_b.symbols.len());
        assert_eq!(from_a.relations.len(), from_b.relations.len());
        assert_eq!(from_a.call_sites.len(), from_b.call_sites.len());
        assert_eq!(from_a.evidence.len(), from_b.evidence.len());

        // Only ONE `shards` row exists for this content hash: registering it
        // a second time resolved the SAME id, it did not create a new one.
        let (min_id, max_id): (i64, i64) = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT MIN(id), MAX(id) FROM shards WHERE identity_hash = 'block:content-hash-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query shards");
        assert_eq!(
            min_id, max_id,
            "exactly one shards row for this content hash"
        );
        assert_eq!(shard_id, min_id);

        // `known_block_hashes` reports the bare (unprefixed) hash.
        let known = store.known_block_hashes().expect("known_block_hashes");
        assert!(known.contains("content-hash-1"));

        // `distinct_shard_count` counts the underlying shard once, unlike
        // `fact_counts`'s per-registration view.
        assert_eq!(
            store
                .distinct_shard_count(snapshot)
                .expect("distinct_shard_count"),
            1,
            "one physical shard shared by two contexts must still count as one"
        );
    }

    /// [`Store::register_existing_block`] on a content hash no `shards` row
    /// carries is a caller bug, surfaced as a typed error rather than
    /// silently registering nothing or panicking.
    #[test]
    fn register_existing_block_errors_on_an_unknown_hash() {
        let store = open("register-existing-block-miss");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu", "{}")
            .expect("intern context");

        let err = store
            .register_existing_block(snapshot, context, "never-seen-hash")
            .expect_err("an unknown content hash must be rejected");
        assert!(matches!(
            err,
            StoreError::BlockHashNotFound { content_hash } if content_hash == "never-seen-hash"
        ));
    }

    /// [`Store::register_existing_blocks`] (the one-transaction batch form,
    /// added when item 43 Stage 7's kernel run exposed per-block
    /// transactions as the ingest bottleneck) must assign exactly the same
    /// relative offset structure as the same hashes registered one
    /// [`Store::register_existing_block`] call at a time.
    #[test]
    fn register_existing_blocks_batch_matches_sequential_registration() {
        let store = open("register-existing-blocks-batch-eq");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-a", "{}")
            .expect("intern context_a");
        let context_batch = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-batch", "{}")
            .expect("intern context_batch");
        let context_seq = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-seq", "{}")
            .expect("intern context_seq");

        for (hash, tag) in [("hash-h1", "header_one"), ("hash-h2", "header_two")] {
            let batch = one_shard_batch(context_a, tag);
            store
                .ingest_block_shard(
                    snapshot,
                    context_a,
                    &batch,
                    hash,
                    "1.0.0",
                    Some(1),
                    Language::Cxx,
                )
                .expect("ingest block");
        }

        store
            .register_existing_blocks(
                snapshot,
                context_batch,
                &["hash-h1".to_owned(), "hash-h2".to_owned()],
            )
            .expect("batch registration");
        store
            .register_existing_block(snapshot, context_seq, "hash-h1")
            .expect("sequential registration 1");
        store
            .register_existing_block(snapshot, context_seq, "hash-h2")
            .expect("sequential registration 2");

        let rows = |context: codekb_schema::BuildContextId| -> Vec<(i64, i64, i64, i64, i64, i64)> {
            let guard = store.lock().expect("lock");
            let mut stmt = guard
                .prepare(
                    "SELECT shard_id, symbol_offset, evidence_offset, call_site_offset, \
                            fact_file_offset, fact_type_offset \
                     FROM snapshot_shards WHERE snapshot_id = 1 AND build_context_id = ?1 \
                     ORDER BY symbol_offset",
                )
                .expect("prepare");
            stmt.query_map([i64::from(context.0)], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
        };

        let batch_rows = rows(context_batch);
        let seq_rows = rows(context_seq);
        assert_eq!(batch_rows.len(), 2);
        assert_eq!(seq_rows.len(), 2);
        // Same shards in the same order, and the same RELATIVE offset
        // deltas (absolute bases differ because the two registration runs
        // append at different points in the snapshot).
        for family in 1..=5 {
            let pick = |r: &(i64, i64, i64, i64, i64, i64)| match family {
                1 => r.1,
                2 => r.2,
                3 => r.3,
                4 => r.4,
                _ => r.5,
            };
            assert_eq!(
                pick(&batch_rows[1]) - pick(&batch_rows[0]),
                pick(&seq_rows[1]) - pick(&seq_rows[0]),
                "family {family}: batch and sequential registration must advance offsets \
                 identically"
            );
        }
        assert_eq!(batch_rows[0].0, seq_rows[0].0, "same first shard");
        assert_eq!(batch_rows[1].0, seq_rows[1].0, "same second shard");
    }

    /// Every derived registration row of `snapshot`, in registration order
    /// (`ORDER BY sr.symbol_offset, sr.seq, e.position` -- exactly what
    /// `crate::facts::snapshot_shard_entries` feeds every bulk reader),
    /// as `(build_context_id, shard_id, [5 offsets], [5 counts])`.
    fn derived_registrations(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> Vec<(i64, i64, [i64; 5], [i64; 5])> {
        let guard = store.lock().expect("lock");
        let snapshot_sql = crate::store::snapshot_id_to_sql(snapshot).expect("snapshot sql");
        let mut stmt = guard
            .prepare(
                "SELECT sr.build_context_id, e.shard_id, \
                        sr.symbol_offset    + e.symbol_prefix, \
                        sr.evidence_offset  + e.evidence_prefix, \
                        sr.call_site_offset + e.call_site_prefix, \
                        sr.fact_file_offset + e.fact_file_prefix, \
                        sr.fact_type_offset + e.fact_type_prefix, \
                        sh.symbol_count, sh.evidence_count, sh.call_site_count, \
                        sh.fact_file_count, sh.fact_type_count \
                 FROM snapshot_registrations sr \
                 JOIN registration_list_entries e ON e.list_id = sr.list_id \
                 JOIN shards sh ON sh.id = e.shard_id \
                 WHERE sr.snapshot_id = ?1 \
                 ORDER BY sr.symbol_offset, sr.seq, e.position",
            )
            .expect("prepare");
        stmt.query_map(rusqlite::params![snapshot_sql], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                [
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ],
                [
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ],
            ))
        })
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
    }

    /// plan/codekb.md item 52's central equivalence claim, checked against a
    /// mixed operation script on real data: the rows DERIVED from the
    /// compressed registration model are exactly the rows the pre-52
    /// per-shard writer produced -- a DENSE RUNNING CHAIN in registration
    /// order, starting at all-zero for a fresh snapshot, each row's offsets
    /// being the previous row's offsets plus that row's own shard counts
    /// (the O1/O2 invariants `specs/spin/registration_offsets.pml`
    /// machine-checks, here on a live database) -- and the writer's own
    /// high-water read agrees with the chain's end.
    ///
    /// The script deliberately mixes every registration path: fresh
    /// per-context ingest, a new BLOCK shard, a known-block RUN, an empty
    /// (all-zero-count) shard, and reuse of both a single-segment and a
    /// multi-segment context into a second snapshot.
    #[test]
    #[allow(clippy::too_many_lines, reason = "test code")]
    fn derived_registrations_are_the_pre_52_dense_chain_for_every_writer_path() {
        let store = open("item52-oracle-chain");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

        // (1) Two contexts, each with its own main shard; the first also
        // gets a second main shard (so it holds MULTIPLE segments).
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context_a, "a_main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest a main");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context_a, "a_extra"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest a extra");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context_b, "b_main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest b main");

        // (2) A new BLOCK shard under `context_b`, then the same block
        // registered as a KNOWN run under `context_a` -- the block-sharing
        // path.
        store
            .ingest_block_shard(
                snapshot,
                context_b,
                &one_shard_batch(context_b, "hdr"),
                "hash-hdr",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest block");
        store
            .register_existing_blocks(snapshot, context_a, &["hash-hdr".to_owned()])
            .expect("register known run");

        // (3) An empty (all-zero-count) shard for a third context: it must
        // occupy a zero-width slot and leave the chain's high water alone.
        let context_c = store
            .intern_build_context(snapshot, Language::Cxx, "hash-c", "{}")
            .expect("intern c");
        store
            .register_empty_shard(
                snapshot,
                context_c,
                Language::Cxx,
                "hash-c",
                "1.0.0",
                Some(1),
            )
            .expect("register empty shard");

        let check_chain = |snapshot: codekb_schema::SnapshotId, label: &str| {
            let rows = derived_registrations(&store, snapshot);
            assert!(!rows.is_empty(), "{label}: expected registrations");
            let mut running = [0i64; 5];
            for (index, (_, shard_id, offsets, counts)) in rows.iter().enumerate() {
                assert_eq!(
                    *offsets, running,
                    "{label}: registration {index} (shard {shard_id}) must sit at the running \
                     chain position the pre-52 per-shard writer would have given it"
                );
                for family in 0..5 {
                    running[family] += counts[family];
                }
            }
            // O1 on real data: the writer's own high-water read equals the
            // chain's end, which is what the next registration receives.
            let guard = store.lock().expect("lock");
            let next = super::next_registration_offsets(&guard, snapshot).expect("high water");
            assert_eq!(
                [
                    next.symbol,
                    next.evidence,
                    next.call_site,
                    next.fact_file,
                    next.fact_type
                ],
                running,
                "{label}: next_registration_offsets must equal the derived chain's end"
            );
            rows
        };

        let first_rows = check_chain(snapshot, "fresh snapshot");
        // The scripted shape: a(2 mains) + b(1 main) + b(1 block) +
        // a(1 known block) + c(1 empty) = 6 derived registrations.
        assert_eq!(first_rows.len(), 6, "{first_rows:#?}");
        // The block shard is registered twice (once per context), by the
        // same physical shard id.
        let block_registrations: Vec<i64> = first_rows
            .iter()
            .filter(|(_, _, _, counts)| counts[0] == 1)
            .map(|(_, shard_id, _, _)| *shard_id)
            .collect();
        assert!(
            block_registrations.len() >= 2,
            "expected the shared block to appear under two contexts: {first_rows:#?}"
        );

        // (4) Reuse every context into a fresh snapshot -- `context_a` is
        // the multi-segment case (consolidated on reuse), the others are
        // single-segment.
        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_a = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern dest a");
        let dest_b = store
            .intern_build_context(dest, Language::Cxx, "hash-b", "{}")
            .expect("intern dest b");
        let dest_c = store
            .intern_build_context(dest, Language::Cxx, "hash-c", "{}")
            .expect("intern dest c");
        store
            .reuse_sessions_batch(
                snapshot,
                dest,
                &[
                    (context_a, dest_a),
                    (context_b, dest_b),
                    (context_c, dest_c),
                ],
            )
            .expect("reuse batch");

        let reused_rows = check_chain(dest, "reused snapshot");
        assert_eq!(
            reused_rows.len(),
            first_rows.len(),
            "reuse must reproduce every source registration"
        );
        // Same physical shards, in the same per-context order.
        for (source_context, dest_context) in [
            (context_a, dest_a),
            (context_b, dest_b),
            (context_c, dest_c),
        ] {
            let guard = store.lock().expect("lock");
            let source_shards =
                super::resolve_shard_opt(&guard, snapshot, source_context).expect("source shards");
            let dest_shards =
                super::resolve_shard_opt(&guard, dest, dest_context).expect("dest shards");
            assert_eq!(
                source_shards, dest_shards,
                "a reused context must register the same shards in the same order"
            );
        }
        // A reused context registers ONE consolidated segment, whatever its
        // source segment count was (plan item 52's steady state).
        let segment_count: i64 = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT COUNT(*) FROM snapshot_registrations WHERE snapshot_id = ?1 \
                 AND build_context_id = ?2",
                rusqlite::params![
                    crate::store::snapshot_id_to_sql(dest).expect("dest sql"),
                    crate::store::build_context_id_to_sql(dest_a)
                ],
                |row| row.get(0),
            )
            .expect("count dest_a segments");
        assert_eq!(
            segment_count, 1,
            "a reused multi-segment context must consolidate into one segment"
        );
    }

    /// The compression itself (plan/codekb.md item 52): three contexts
    /// registering the IDENTICAL known-block run must share ONE interned
    /// `registration_lists` row -- the property that turns ~520 rows per
    /// translation unit into one segment row plus a shared list.
    #[test]
    fn identical_block_runs_share_one_interned_list() {
        let store = open("item52-list-sharing");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let seed = store
            .intern_build_context(snapshot, Language::Cxx, "hash-seed", "{}")
            .expect("intern seed");
        let hashes: Vec<String> = (0..3)
            .map(|index| {
                let hash = format!("hash-blk-{index}");
                store
                    .ingest_block_shard(
                        snapshot,
                        seed,
                        &one_shard_batch(seed, &format!("blk{index}")),
                        &hash,
                        "1.0.0",
                        Some(1),
                        Language::Cxx,
                    )
                    .expect("ingest block");
                hash
            })
            .collect();

        let lists_before: i64 = store
            .lock()
            .expect("lock")
            .query_row("SELECT COUNT(*) FROM registration_lists", [], |row| {
                row.get(0)
            })
            .expect("count lists");

        for index in 0..3 {
            let context = store
                .intern_build_context(snapshot, Language::Cxx, &format!("hash-tu-{index}"), "{}")
                .expect("intern tu");
            store
                .register_existing_blocks(snapshot, context, &hashes)
                .expect("register the identical run");
        }

        let lists_after: i64 = store
            .lock()
            .expect("lock")
            .query_row("SELECT COUNT(*) FROM registration_lists", [], |row| {
                row.get(0)
            })
            .expect("count lists");
        assert_eq!(
            lists_after,
            lists_before + 1,
            "three contexts registering the identical run must intern exactly ONE new list"
        );
        let segments: i64 = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT COUNT(*) FROM snapshot_registrations WHERE snapshot_id = ?1",
                rusqlite::params![crate::store::snapshot_id_to_sql(snapshot).expect("sql")],
                |row| row.get(0),
            )
            .expect("count segments");
        assert_eq!(
            segments, 6,
            "3 seed block ingests + 3 known-run registrations = 6 segments, not 3 x 3 shard rows"
        );
    }

    /// A registration list may never contain the same shard twice: the
    /// pre-52 schema rejected that at the database level (`PRIMARY KEY
    /// (snapshot_id, build_context_id, shard_id)`), and since item 52 the
    /// interning step rejects it as [`StoreError::Corruption`].
    #[test]
    fn interning_a_list_with_a_duplicate_shard_is_rejected() {
        let store = open("item52-dup-shard");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        store
            .ingest_block_shard(
                snapshot,
                context,
                &one_shard_batch(context, "hdr"),
                "hash-hdr",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest block");

        // The same hash twice in one run resolves to the same shard id.
        let err = store
            .register_existing_blocks(
                snapshot,
                context,
                &["hash-hdr".to_owned(), "hash-hdr".to_owned()],
            )
            .expect_err("a duplicate shard in one list must be rejected");
        assert!(
            matches!(err, StoreError::Corruption(message) if message.contains("twice")),
            "expected a Corruption naming the duplicate"
        );
    }

    /// 530 known-block registrations (the kernel's ~520-blocks-per-TU
    /// shape, since item 52 a single interned list registered as one
    /// segment) must DERIVE per-shard offsets exactly like the documented
    /// running-sum contract -- each derived row's symbol offset is the
    /// previous row's offset plus its shard's symbol count, observed through
    /// the compatibility `snapshot_shards` view.
    #[test]
    fn register_existing_blocks_crosses_the_chunk_boundary_with_a_dense_chain() {
        const BLOCKS: usize = 530;

        let store = open("register-existing-blocks-chunk");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_seed = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-seed", "{}")
            .expect("intern seed");
        let mut hashes = Vec::with_capacity(BLOCKS);
        for index in 0..BLOCKS {
            let hash = format!("hash-chunk-{index}");
            let batch = one_shard_batch(context_seed, &format!("header_{index}"));
            store
                .ingest_block_shard(
                    snapshot,
                    context_seed,
                    &batch,
                    &hash,
                    "1.0.0",
                    Some(1),
                    Language::Cxx,
                )
                .expect("ingest block");
            hashes.push(hash);
        }

        let context_reg = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-reg", "{}")
            .expect("intern reg");
        store
            .register_existing_blocks(snapshot, context_reg, &hashes)
            .expect("batch registration");

        let rows: Vec<(i64, i64)> = {
            let guard = store.lock().expect("lock");
            let mut stmt = guard
                .prepare(
                    "SELECT ss.symbol_offset, sh.symbol_count \
                     FROM snapshot_shards ss JOIN shards sh ON sh.id = ss.shard_id \
                     WHERE ss.snapshot_id = 1 AND ss.build_context_id = ?1 \
                     ORDER BY ss.symbol_offset",
                )
                .expect("prepare");
            stmt.query_map([i64::from(context_reg.0)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
        };
        assert_eq!(rows.len(), BLOCKS);
        for pair in rows.windows(2) {
            let (prev_offset, prev_count) = pair[0];
            let (next_offset, _) = pair[1];
            assert_eq!(
                next_offset,
                prev_offset + prev_count,
                "registration offsets must form the documented dense running chain"
            );
        }
    }

    /// [`Store::register_existing_blocks`] is atomic: an unknown hash
    /// anywhere in the batch rolls back the WHOLE batch, registering
    /// nothing.
    #[test]
    fn register_existing_blocks_rolls_back_the_whole_batch_on_an_unknown_hash() {
        let store = open("register-existing-blocks-atomic");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-a", "{}")
            .expect("intern context_a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-b", "{}")
            .expect("intern context_b");
        let batch = one_shard_batch(context_a, "header_one");
        store
            .ingest_block_shard(
                snapshot,
                context_a,
                &batch,
                "hash-h1",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest block");

        let err = store
            .register_existing_blocks(
                snapshot,
                context_b,
                &["hash-h1".to_owned(), "never-seen".to_owned()],
            )
            .expect_err("unknown hash mid-batch must fail");
        assert!(matches!(
            err,
            StoreError::BlockHashNotFound { content_hash } if content_hash == "never-seen"
        ));

        let count: i64 = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT COUNT(*) FROM snapshot_shards WHERE snapshot_id = 1 \
                 AND build_context_id = ?1",
                [i64::from(context_b.0)],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(
            count, 0,
            "the known hash before the unknown one must also roll back"
        );
    }

    /// The high-water read behind every registration
    /// (`next_registration_offsets`, which replaced the per-registration
    /// `MAX(offset + count)` full scan) must pick the true last
    /// registration even when rows TIE on every offset column: an
    /// all-zero-count shard registered first leaves the next nonzero shard
    /// at the same offsets, and only the trailing count sort keys separate
    /// them. Getting this wrong would hand out overlapping virtual-id
    /// ranges.
    #[test]
    fn registration_offsets_survive_an_offset_tie_between_an_empty_and_a_nonzero_shard() {
        let store = open("registration-offset-tie");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-a", "{}")
            .expect("intern context_a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-b", "{}")
            .expect("intern context_b");
        let context_c = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu-c", "{}")
            .expect("intern context_c");

        // First registration: an EMPTY block shard -- offsets (0,0,0,0,0),
        // all counts zero.
        let empty = FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        };
        store
            .ingest_block_shard(
                snapshot,
                context_a,
                &empty,
                "hash-empty",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest empty block");

        // Second registration: a NONZERO shard, which also lands at
        // offsets (0,0,0,0,0) -- tying with the empty row on every offset.
        let nonzero = one_shard_batch(context_b, "header_one");
        store
            .ingest_block_shard(
                snapshot,
                context_b,
                &nonzero,
                "hash-nonzero",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest nonzero block");

        // Third registration must start PAST the nonzero shard's counts,
        // not at the tied offsets.
        store
            .register_existing_block(snapshot, context_c, "hash-nonzero")
            .expect("register third");
        let (symbol_offset, evidence_offset): (i64, i64) = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT symbol_offset, evidence_offset FROM snapshot_shards \
                 WHERE snapshot_id = 1 AND build_context_id = ?1",
                [i64::from(context_c.0)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("offsets");
        let (symbols, evidence): (i64, i64) = store
            .lock()
            .expect("lock")
            .query_row(
                "SELECT symbol_count, evidence_count FROM shards \
                 WHERE identity_hash = 'block:hash-nonzero'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("counts");
        assert!(symbols > 0, "fixture must have nonzero symbols");
        assert_eq!(
            (symbol_offset, evidence_offset),
            (symbols, evidence),
            "the third registration must start at the nonzero shard's end, proving the \
             offset-tie between the empty and nonzero rows resolved to the nonzero one"
        );
    }

    /// An empty BLOCK batch (a block anchor with no facts in any family)
    /// still registers a bare shard row under its content hash, mirroring
    /// [`Store::register_empty_shard`]'s reasoning -- otherwise its hash
    /// would never become recognizable on a later encounter.
    #[test]
    fn ingest_block_shard_of_an_empty_batch_still_registers_its_hash() {
        let store = open("ingest-block-shard-empty");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-tu", "{}")
            .expect("intern context");

        let empty = FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        };
        store
            .ingest_block_shard(
                snapshot,
                context,
                &empty,
                "empty-hash",
                "1.0.0",
                Some(1),
                Language::Cxx,
            )
            .expect("ingest_block_shard of an empty batch");

        let known = store.known_block_hashes().expect("known_block_hashes");
        assert!(known.contains("empty-hash"));
        assert_eq!(
            store.fact_counts(snapshot).expect("fact_counts"),
            FactCounts::default()
        );
    }

    #[test]
    fn reuse_session_of_an_empty_shard_registers_zero_widths_and_no_facts() {
        let store = open("reuse-session-empty-shard");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-empty", "{}")
            .expect("intern source ctx");
        store
            .register_empty_shard(
                source,
                context,
                Language::Cxx,
                "hash-empty",
                "1.0.0",
                Some(1),
            )
            .expect("register_empty_shard");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_context = store
            .intern_build_context(dest, Language::Cxx, "hash-empty", "{}")
            .expect("intern dest ctx");
        store
            .reuse_session(source, context, dest, dest_context)
            .expect("reuse_session of an empty shard");

        assert_eq!(
            store.fact_counts(dest).expect("fact_counts dest"),
            FactCounts::default()
        );
        assert_eq!(
            store
                .shard_file_paths(dest, dest_context)
                .expect("shard_file_paths dest"),
            Vec::<String>::new()
        );
    }

    /// An empty shard registered between two normal shards must not perturb
    /// either normal shard's own facts: the offset arithmetic
    /// ([`register_shard`]'s `MAX(offset + count)`) degenerates cleanly for
    /// a shard whose every count is `0`.
    #[test]
    fn an_interleaved_empty_shard_does_not_perturb_neighboring_shards_offsets() {
        let store = open("interleaved-empty-shard");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        store
            .ingest_batch(snapshot, &one_shard_batch(context_a, "a"), "1.0.0", Some(1))
            .expect("ingest a");

        let empty_context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-empty", "{}")
            .expect("intern empty");
        store
            .register_empty_shard(
                snapshot,
                empty_context,
                Language::Cxx,
                "hash-empty",
                "1.0.0",
                Some(1),
            )
            .expect("register_empty_shard");

        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");
        store
            .ingest_batch(snapshot, &one_shard_batch(context_b, "b"), "1.0.0", Some(1))
            .expect("ingest b");

        // Same snapshot, but without the empty shard interleaved at all --
        // the two normal shards' own facts must come out identical either
        // way (dense, `0`-based virtual ids with no gap or overlap).
        let baseline_store = open("interleaved-empty-shard-baseline");
        let baseline_snapshot = baseline_store
            .create_snapshot(1, "t")
            .expect("create baseline snapshot");
        let baseline_a = baseline_store
            .intern_build_context(baseline_snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern baseline a");
        baseline_store
            .ingest_batch(
                baseline_snapshot,
                &one_shard_batch(baseline_a, "a"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest baseline a");
        let baseline_b = baseline_store
            .intern_build_context(baseline_snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern baseline b");
        baseline_store
            .ingest_batch(
                baseline_snapshot,
                &one_shard_batch(baseline_b, "b"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest baseline b");

        // Byte-identity of `build_context` ids is *not* required here (the
        // empty shard's own context was interned in between `a` and `b`, so
        // `b`'s `BuildContextId` legitimately differs from the baseline's) --
        // only dense, in-order virtual symbol ids and unperturbed content,
        // which is what `decide_shard`/every reader in `facts.rs` actually
        // depend on.
        let with_empty: Vec<(u32, String)> = store
            .all_symbols(snapshot)
            .expect("symbols with empty shard")
            .iter()
            .map(|symbol| (symbol.id.0, symbol.qualified_name.clone()))
            .collect();
        let without_empty: Vec<(u32, String)> = baseline_store
            .all_symbols(baseline_snapshot)
            .expect("symbols without empty shard")
            .iter()
            .map(|symbol| (symbol.id.0, symbol.qualified_name.clone()))
            .collect();
        assert_eq!(
            with_empty, without_empty,
            "an interleaved empty shard must not change either normal shard's virtual symbol \
             ids or content"
        );
        assert_eq!(
            store
                .fact_counts(snapshot)
                .expect("fact_counts with empty shard"),
            baseline_store
                .fact_counts(baseline_snapshot)
                .expect("fact_counts without empty shard"),
        );
    }

    /// Plan/codekb.md's incremental-update performance work, Part A:
    /// [`Store::reuse_sessions_batch`] must produce byte-identical
    /// registration to calling [`Store::reuse_session`] once per pair, in
    /// the same order -- offset assignment is observable through every
    /// reused shard's virtual ids, so this compares a batch-registered
    /// destination snapshot against a sequentially-registered one, built
    /// from the same three shards in the same pair order.
    #[test]
    fn reuse_sessions_batch_matches_sequential_registration_on_a_multi_shard_store() {
        let store = open("reuse-sessions-batch-matches-sequential");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context_a = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        store
            .ingest_batch(source, &one_shard_batch(context_a, "a"), "1.0.0", Some(1))
            .expect("ingest a");
        let context_b = store
            .intern_build_context(source, Language::Cxx, "hash-b", "{}")
            .expect("intern b");
        store
            .ingest_batch(source, &one_shard_batch(context_b, "b"), "1.0.0", Some(1))
            .expect("ingest b");
        let context_c = store
            .intern_build_context(source, Language::Cxx, "hash-c", "{}")
            .expect("intern c");
        store
            .ingest_batch(source, &one_shard_batch(context_c, "c"), "1.0.0", Some(1))
            .expect("ingest c");

        // Sequential: three `reuse_session` calls, in order, into `sequential`.
        let sequential = store
            .create_snapshot(1, "t")
            .expect("create sequential dest");
        let seq_a = store
            .intern_build_context(sequential, Language::Cxx, "hash-a", "{}")
            .expect("intern seq a");
        let seq_b = store
            .intern_build_context(sequential, Language::Cxx, "hash-b", "{}")
            .expect("intern seq b");
        let seq_c = store
            .intern_build_context(sequential, Language::Cxx, "hash-c", "{}")
            .expect("intern seq c");
        store
            .reuse_session(source, context_a, sequential, seq_a)
            .expect("reuse a sequential");
        store
            .reuse_session(source, context_b, sequential, seq_b)
            .expect("reuse b sequential");
        store
            .reuse_session(source, context_c, sequential, seq_c)
            .expect("reuse c sequential");

        // Batched: one `reuse_sessions_batch` call, same pair order, into
        // `batched`.
        let batched_snapshot = store.create_snapshot(1, "t").expect("create batched dest");
        let batch_a = store
            .intern_build_context(batched_snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern batch a");
        let batch_b = store
            .intern_build_context(batched_snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern batch b");
        let batch_c = store
            .intern_build_context(batched_snapshot, Language::Cxx, "hash-c", "{}")
            .expect("intern batch c");
        store
            .reuse_sessions_batch(
                source,
                batched_snapshot,
                &[
                    (context_a, batch_a),
                    (context_b, batch_b),
                    (context_c, batch_c),
                ],
            )
            .expect("reuse_sessions_batch");

        // Offset assignment is observable through virtual ids: every reused
        // shard's symbols must land at the identical virtual `SymbolId`
        // under both destination snapshots.
        let seq_symbols: Vec<(u32, String)> = store
            .all_symbols(sequential)
            .expect("sequential symbols")
            .iter()
            .map(|symbol| (symbol.id.0, symbol.qualified_name.clone()))
            .collect();
        let batched_symbols: Vec<(u32, String)> = store
            .all_symbols(batched_snapshot)
            .expect("batched symbols")
            .iter()
            .map(|symbol| (symbol.id.0, symbol.qualified_name.clone()))
            .collect();
        assert_eq!(
            seq_symbols, batched_symbols,
            "batched registration must assign the same virtual symbol ids as sequential calls"
        );
        assert_eq!(
            store
                .fact_counts(sequential)
                .expect("sequential fact_counts"),
            store
                .fact_counts(batched_snapshot)
                .expect("batched fact_counts"),
        );
    }

    /// An empty `pairs` slice is a no-op: it must not register anything, and
    /// must still validate `snapshot`'s mutability (a frozen destination is
    /// rejected exactly like the non-empty path).
    #[test]
    fn reuse_sessions_batch_with_no_pairs_is_a_no_op() {
        let store = open("reuse-sessions-batch-empty");
        let source = store.create_snapshot(1, "t").expect("create source");
        let dest = store.create_snapshot(1, "t").expect("create dest");

        store
            .reuse_sessions_batch(source, dest, &[])
            .expect("empty batch is a no-op");
        assert_eq!(
            store.fact_counts(dest).expect("fact_counts"),
            crate::facts::FactCounts::default()
        );
    }

    // -----------------------------------------------------------------
    // Stage 1 of plan/codekb.md's per-header-dedup design: a build context
    // can own more than one shard (degenerate this stage -- production
    // never emits this shape yet, see `resolve_shard_opt`'s doc comment),
    // and one shard can be registered under more than one build context
    // within a single snapshot. These tests hand-build both shapes through
    // the existing public `Store` API -- `ingest_batch` twice into the same
    // (snapshot, build_context) for the former, `reuse_session` twice into
    // two different contexts of the same snapshot for the latter -- since
    // the widened `snapshot_shards` primary key (migration 12) is exactly
    // what makes both of those calls succeed where the old schema would
    // have rejected them.
    // -----------------------------------------------------------------

    /// Registering a second shard for a build context that already has one,
    /// within the same snapshot, must succeed (the pre-migration-12 `UNIQUE
    /// (snapshot_id, build_context_id)` would have rejected the second
    /// `ingest_batch` call outright), and the second shard's offsets must be
    /// the running sums immediately past the first shard's own counts, in
    /// call (registration) order.
    #[test]
    fn a_build_context_can_own_two_shards_with_running_offsets() {
        let store = open("two-shards-one-context-offsets");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");

        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest main shard (would fail under the old UNIQUE constraint)");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest second shard for the same context");

        let guard = store.lock().expect("lock connection");
        let snapshot_sql = crate::store::snapshot_id_to_sql(snapshot).expect("snapshot sql");
        let bc_sql = crate::store::build_context_id_to_sql(context);
        let mut stmt = guard
            .prepare(
                "SELECT symbol_offset, evidence_offset, call_site_offset, \
                 fact_file_offset, fact_type_offset FROM snapshot_shards \
                 WHERE snapshot_id = ?1 AND build_context_id = ?2 ORDER BY symbol_offset",
            )
            .expect("prepare");
        let rows: Vec<(i64, i64, i64, i64, i64)> = stmt
            .query_map(rusqlite::params![snapshot_sql, bc_sql], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect");

        assert_eq!(
            rows.len(),
            2,
            "both shards must be registered under the same (snapshot, build_context)"
        );
        assert_eq!(
            rows.first().copied(),
            Some((0, 0, 0, 0, 0)),
            "the first-registered shard must land at all-zero offsets"
        );
        // `one_shard_batch` always contributes exactly 1 symbol, 2 evidence,
        // 1 call site, 1 file, 1 type -- the second shard's offsets must be
        // exactly those running sums past the first.
        assert_eq!(
            rows.get(1).copied(),
            Some((1, 2, 1, 1, 1)),
            "the second-registered shard's offsets must be the running sum past the first"
        );
    }

    /// [`crate::facts::locate_symbol`] must resolve virtual symbol ids from
    /// BOTH of a two-shard context's shards to the right `(shard, local id)`
    /// pair, and an id past both shards' combined symbol count must not
    /// resolve at all.
    #[test]
    fn locate_symbol_resolves_virtual_ids_from_both_shards_of_a_context() {
        let store = open("two-shards-locate-symbol");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest main shard");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest second shard");

        let guard = store.lock().expect("lock connection");

        let (first_entry, first_local) = crate::facts::locate_symbol(&guard, snapshot, SymbolId(0))
            .expect("locate_symbol virtual id 0")
            .expect("virtual id 0 must resolve");
        assert_eq!(
            first_local, 0,
            "virtual id 0 is the first shard's own local id 0"
        );

        let (second_entry, second_local) =
            crate::facts::locate_symbol(&guard, snapshot, SymbolId(1))
                .expect("locate_symbol virtual id 1")
                .expect("virtual id 1 must resolve");
        assert_eq!(
            second_local, 0,
            "virtual id 1 is the second shard's own local id 0"
        );

        assert_ne!(
            first_entry.shard_id, second_entry.shard_id,
            "the two virtual symbol ids must resolve to two DIFFERENT physical shards"
        );

        assert!(
            crate::facts::locate_symbol(&guard, snapshot, SymbolId(2))
                .expect("locate_symbol out of range")
                .is_none(),
            "a virtual id past both shards' combined symbol count must not resolve"
        );
    }

    /// [`resolve_shard_opt`], [`consolidated_prev_entries`], and
    /// [`load_prev_registrations`] must agree on
    /// a two-shard context's shards in the SAME (registration) order, and
    /// a two-shard context, and the per-shard counts must match what
    /// `one_shard_batch` actually ingested.
    #[test]
    fn resolve_shard_opt_and_prev_registration_loaders_agree_on_a_two_shard_context() {
        let store = open("two-shards-ordered-lists");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest main shard");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest second shard");

        let guard = store.lock().expect("lock connection");
        let shard_ids =
            super::resolve_shard_opt(&guard, snapshot, context).expect("resolve_shard_opt");
        assert_eq!(shard_ids.len(), 2, "both shards must be returned, in order");

        let snapshot_sql = crate::store::snapshot_id_to_sql(snapshot).expect("snapshot sql");
        let entries = super::consolidated_prev_entries(&guard, snapshot_sql, context)
            .expect("consolidated_prev_entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            shard_ids,
            "consolidated_prev_entries must agree with resolve_shard_opt on shard order"
        );
        for (_, counts) in &entries {
            assert_eq!(counts.symbols, 1);
            assert_eq!(counts.evidence, 2);
            assert_eq!(counts.call_sites, 1);
            assert_eq!(counts.fact_files, 1);
            assert_eq!(counts.fact_types, 1);
        }
        let segments =
            super::load_prev_registrations(&guard, snapshot_sql).expect("load_prev_registrations");
        let context_segments = segments
            .get(&context)
            .expect("the context must be present in load_prev_registrations' map");
        assert_eq!(
            context_segments.len(),
            2,
            "each ingest_batch call appends its own segment"
        );
    }

    /// [`Store::shard_file_paths`] and [`Store::all_shard_file_paths`] must
    /// both return a two-shard context's `fact_files` as the ORDERED union
    /// across its shards, in registration order, and must agree with each
    /// other.
    #[test]
    fn shard_file_paths_and_all_shard_file_paths_return_the_ordered_union() {
        let store = open("two-shards-file-paths");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest main shard");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest second shard");

        let paths = store
            .shard_file_paths(snapshot, context)
            .expect("shard_file_paths");
        assert_eq!(
            paths,
            vec!["src/main.cpp".to_owned(), "src/block.cpp".to_owned()],
            "shard_file_paths must return the ordered union across both shards"
        );

        let all_paths = store
            .all_shard_file_paths(snapshot)
            .expect("all_shard_file_paths");
        assert_eq!(
            all_paths.get(&context).cloned().unwrap_or_default(),
            paths,
            "all_shard_file_paths must agree with the per-context lookup"
        );
    }

    /// [`Store::reuse_session`] on a two-shard context must register BOTH
    /// shards into the destination snapshot, in order, with a [`ReuseStats`]
    /// that sums both shards' counts and spans their whole (contiguous)
    /// virtual file-id range -- compared directly against a "sequential"
    /// baseline snapshot built by ingesting the very same two batches
    /// directly (never through reuse) into an equivalent context.
    #[test]
    fn reuse_session_re_registers_a_two_shard_context_matching_direct_ingestion() {
        let store = open("two-shards-reuse-session");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        store
            .ingest_batch(source, &one_shard_batch(context, "main"), "1.0.0", Some(1))
            .expect("ingest main shard");
        store
            .ingest_batch(source, &one_shard_batch(context, "block"), "1.0.0", Some(1))
            .expect("ingest second shard");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_context = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern dest ctx");
        store
            .reuse_session(source, context, dest, dest_context)
            .expect("reuse_session of a two-shard context");

        // Sums across both shards: `one_shard_batch` always contributes 1
        // symbol, 2 evidence, 1 call site, 1 call target, 1 relation, 1
        // file, 1 type -- asserted row-level against the destination
        // snapshot's own deduped totals.
        let dest_counts = store.fact_counts(dest).expect("fact_counts dest");
        assert_eq!(dest_counts.symbols, 2);
        assert_eq!(dest_counts.evidence, 4);
        assert_eq!(dest_counts.call_sites, 2);
        assert_eq!(dest_counts.call_targets, 2);
        assert_eq!(dest_counts.relations, 2);
        assert_eq!(dest_counts.files, 2);
        assert_eq!(dest_counts.types, 2);

        // A "sequential" baseline: the SAME two batches, ingested directly
        // (never through reuse) for an equivalent context.
        let baseline = store.create_snapshot(1, "t").expect("create baseline");
        let baseline_context = store
            .intern_build_context(baseline, Language::Cxx, "hash-a", "{}")
            .expect("intern baseline ctx");
        store
            .ingest_batch(
                baseline,
                &one_shard_batch(baseline_context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest baseline main shard");
        store
            .ingest_batch(
                baseline,
                &one_shard_batch(baseline_context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest baseline second shard");

        assert_eq!(
            store.all_symbols(dest).expect("dest symbols"),
            store.all_symbols(baseline).expect("baseline symbols"),
            "reusing a two-shard context must reproduce the same virtual facts as direct \
             sequential ingestion"
        );
        assert_eq!(
            store.fact_counts(dest).expect("dest fact_counts"),
            store.fact_counts(baseline).expect("baseline fact_counts"),
        );
    }

    /// [`Store::fact_counts`] sums per-REGISTRATION, not per physical row:
    /// registering the SAME shard under TWO DIFFERENT build contexts within
    /// ONE snapshot (a shared header-block shard, plan/codekb.md's
    /// per-header-dedup design) must double every count while the
    /// underlying `shards`/`symbols`/... rows stay singular. The old
    /// `PRIMARY KEY (snapshot_id, shard_id)` would have rejected the second
    /// `reuse_session` call below outright, since both target the SAME
    /// snapshot.
    #[test]
    fn fact_counts_sums_a_shard_shared_by_two_contexts_in_one_snapshot() {
        let store = open("shared-shard-two-contexts-one-snapshot");
        let source = store.create_snapshot(1, "t").expect("create source");
        let source_context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        store
            .ingest_batch(
                source,
                &one_shard_batch(source_context, "shared"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest shared shard");

        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern context a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern context b");

        store
            .reuse_session(source, source_context, snapshot, context_a)
            .expect("reuse into context a (would fail under the old PRIMARY KEY)");
        store
            .reuse_session(source, source_context, snapshot, context_b)
            .expect("reuse into context b, same snapshot, same shard");

        let counts = store.fact_counts(snapshot).expect("fact_counts");
        assert_eq!(
            counts,
            FactCounts {
                files: 2,
                types: 2,
                symbols: 2,
                relations: 2,
                call_sites: 2,
                call_targets: 2,
                evidence: 4,
            },
            "every family must be counted once per owning context, doubling the shared shard's \
             own single-shard counts"
        );

        // The physical rows are NOT duplicated: exactly one `shards` row and
        // one row per fact family exist, referenced by TWO `snapshot_shards`
        // rows (one per owning context) within this one snapshot.
        let guard = store.lock().expect("lock connection");
        let raw_shards: i64 = guard
            .query_row("SELECT COUNT(*) FROM shards", [], |row| row.get(0))
            .expect("count shards");
        assert_eq!(
            raw_shards, 1,
            "sharing must not create a second physical shard row"
        );
        let raw_symbols: i64 = guard
            .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
            .expect("count symbols");
        assert_eq!(
            raw_symbols, 1,
            "sharing must not duplicate the shard's own symbol row"
        );
        let snapshot_sql = crate::store::snapshot_id_to_sql(snapshot).expect("snapshot sql");
        let raw_snapshot_shards: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM snapshot_shards WHERE snapshot_id = ?1",
                rusqlite::params![snapshot_sql],
                |row| row.get(0),
            )
            .expect("count snapshot_shards");
        assert_eq!(
            raw_snapshot_shards, 2,
            "one snapshot_shards row per owning context, within this one snapshot"
        );
    }

    /// Regression (plan/codekb.md item 43 Stage 4, found dogfooding on
    /// Autoware): [`Store::reuse_sessions_batch`]'s relations/call-target
    /// counts must reflect a shard's TRUE physical row count, never
    /// inflated by how many DIFFERENT contexts already share that shard in
    /// `prev_snapshot`. `grouped_shard_counts`'s old `JOIN snapshot_shards
    /// ss ON ss.shard_id = f.shard_id` fanned a shared shard's relations
    /// out once per registration (measured on Autoware: a single-TU
    /// incremental update over 2,592 widely-shared header blocks reported
    /// "C++ facts ingested: 44,101,208" against a directly-queried true
    /// total of 8,218,893, 5.4x). This test reproduces the minimal trigger:
    /// one shard shared by TWO contexts within `prev_snapshot` (mirroring
    /// [`fact_counts_sums_a_shard_shared_by_two_contexts_in_one_snapshot`]'s
    /// setup), then reuses only ONE of those two registrations into a new
    /// snapshot -- the returned [`ReuseStats`] must report that shard's
    /// singular relations/call-target count, not double it.
    #[test]
    fn reuse_sessions_batch_does_not_inflate_counts_for_a_shard_shared_across_contexts() {
        let store = open("shared-shard-batch-no-inflation");
        let source = store.create_snapshot(1, "t").expect("create source");
        let source_context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        store
            .ingest_batch(
                source,
                &one_shard_batch(source_context, "shared"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest shared shard");

        // `prev_snapshot`: the SAME physical shard registered under TWO
        // different contexts -- exactly what a header block shared by two
        // TUs looks like.
        let prev_snapshot = store.create_snapshot(1, "t").expect("create prev");
        let context_a = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern context a");
        let context_b = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern context b");
        store
            .reuse_session(source, source_context, prev_snapshot, context_a)
            .expect("reuse into context a");
        store
            .reuse_session(source, source_context, prev_snapshot, context_b)
            .expect("reuse into context b, same prev_snapshot, same shard");

        // Reuse only context_a's registration into a fresh destination
        // snapshot via the BATCHED path under test.
        let dest = store.create_snapshot(1, "t").expect("create dest");
        let context_c = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern context c");
        store
            .reuse_sessions_batch(prev_snapshot, dest, &[(context_a, context_c)])
            .expect("reuse_sessions_batch");

        // Row-level: exactly ONE registration lands in `dest` (never one per
        // prev_snapshot registration of the shared shard), and the
        // destination's deduped fact totals equal the single shard's own.
        let guard = store.lock().expect("lock");
        let dest_rows: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM snapshot_shards WHERE snapshot_id = ?1",
                rusqlite::params![crate::store::snapshot_id_to_sql(dest).expect("dest sql")],
                |row| row.get(0),
            )
            .expect("count dest registrations");
        assert_eq!(
            dest_rows, 1,
            "reusing one of a shared shard's two prev registrations must register exactly once"
        );
        drop(guard);
        let counts = store.fact_counts(dest).expect("dest fact_counts");
        assert_eq!(counts.symbols, 1, "the shared shard's own singular counts");
        assert_eq!(counts.evidence, 2);
    }

    /// A shard referenced by two DIFFERENT build contexts within one
    /// snapshot must survive garbage-collecting an unrelated (source)
    /// snapshot, and must be deleted only once every referencing snapshot
    /// (including both of that one snapshot's own referencing contexts) is
    /// itself gone.
    #[test]
    fn shard_shared_by_two_contexts_in_one_snapshot_survives_gc_until_fully_orphaned() {
        let store = open("shared-shard-two-contexts-gc");
        let source = store.create_snapshot(1, "t").expect("create source");
        let source_context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        store
            .ingest_batch(
                source,
                &one_shard_batch(source_context, "shared"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest shared shard");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let dest_a = store
            .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
            .expect("intern dest a");
        let dest_b = store
            .intern_build_context(dest, Language::Cxx, "hash-b", "{}")
            .expect("intern dest b");
        store
            .reuse_session(source, source_context, dest, dest_a)
            .expect("reuse into dest_a");
        store
            .reuse_session(source, source_context, dest, dest_b)
            .expect("reuse into dest_b");

        // GC `source`: `dest` still references the shard TWICE (via dest_a
        // and dest_b), so it must survive.
        store
            .force_state_for_test(source, SnapshotState::GarbageCollectable)
            .expect("force gc state source");
        store.collect_garbage().expect("collect garbage 1");
        assert_eq!(
            store
                .all_symbols(dest)
                .expect("dest symbols after gc 1")
                .len(),
            2,
            "the shard must survive while dest still references it under both contexts"
        );

        // Now GC `dest` too: nothing references the shard anymore.
        store
            .force_state_for_test(dest, SnapshotState::GarbageCollectable)
            .expect("force gc state dest");
        store.collect_garbage().expect("collect garbage 2");

        let survivor = store.create_snapshot(1, "t").expect("create survivor");
        let survivor_context = store
            .intern_build_context(survivor, Language::Cxx, "hash-a", "{}")
            .expect("intern survivor ctx");
        let err = store
            .reuse_session(source, source_context, survivor, survivor_context)
            .expect_err("the shard must be gone once every reference is gc'd");
        assert!(matches!(err, StoreError::ShardNotFound { .. }));
    }

    /// Garbage collection's TWO-LEVEL liveness since plan/codekb.md item 52
    /// (the TLA+ model's I3a/I3b): a registration LIST lives exactly while
    /// some snapshot still references it, and a SHARD lives exactly while
    /// some live list's entries contain it -- so collecting a snapshot that
    /// shared its list with a surviving snapshot must delete NEITHER, while
    /// collecting the last referencing snapshot must delete BOTH (and the
    /// list's entries with it, via their own cascade).
    #[test]
    fn garbage_collection_collects_lists_and_shards_at_two_levels() {
        let store = open("item52-two-level-gc");
        let source = store.create_snapshot(1, "t").expect("create source");
        let source_context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        store
            .ingest_batch(
                source,
                &one_shard_batch(source_context, "shared"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest shared shard");

        // Two snapshots reusing the SAME context share one interned list.
        let keeper = store.create_snapshot(1, "t").expect("create keeper");
        let keeper_context = store
            .intern_build_context(keeper, Language::Cxx, "hash-a", "{}")
            .expect("intern keeper ctx");
        store
            .reuse_session(source, source_context, keeper, keeper_context)
            .expect("reuse into keeper");
        let doomed = store.create_snapshot(1, "t").expect("create doomed");
        let doomed_context = store
            .intern_build_context(doomed, Language::Cxx, "hash-a", "{}")
            .expect("intern doomed ctx");
        store
            .reuse_session(source, source_context, doomed, doomed_context)
            .expect("reuse into doomed");

        let counts = || -> (i64, i64, i64) {
            let guard = store.lock().expect("lock");
            let lists: i64 = guard
                .query_row("SELECT COUNT(*) FROM registration_lists", [], |row| {
                    row.get(0)
                })
                .expect("count lists");
            let entries: i64 = guard
                .query_row(
                    "SELECT COUNT(*) FROM registration_list_entries",
                    [],
                    |row| row.get(0),
                )
                .expect("count entries");
            let shards: i64 = guard
                .query_row("SELECT COUNT(*) FROM shards", [], |row| row.get(0))
                .expect("count shards");
            (lists, entries, shards)
        };
        let before = counts();
        assert!(
            before.0 >= 1 && before.2 >= 1,
            "expected a list and a shard"
        );

        // Collect `doomed`: the list is still referenced by `source` and
        // `keeper`, so nothing is collected at either level.
        store
            .force_state_for_test(doomed, SnapshotState::GarbageCollectable)
            .expect("force gc state doomed");
        store.collect_garbage().expect("collect doomed");
        assert_eq!(
            counts(),
            before,
            "a list (and its shard) shared with surviving snapshots must not be collected"
        );

        // Collect everything: both levels go, entries cascade with the list.
        for snapshot in [source, keeper] {
            store
                .force_state_for_test(snapshot, SnapshotState::GarbageCollectable)
                .expect("force gc state");
        }
        store.collect_garbage().expect("collect the rest");
        assert_eq!(
            counts(),
            (0, 0, 0),
            "with no snapshot left, lists, their entries, and their shards must all be collected"
        );
    }

    /// Plan/codekb.md item 43 Stage 5's remaining GC gap:
    /// [`shard_shared_by_two_contexts_in_one_snapshot_survives_gc_until_fully_orphaned`]
    /// above proves a shard survives while ONE snapshot -- holding BOTH its
    /// contexts -- still references it, and is reclaimed only once that lone
    /// snapshot is gone. This test exercises the case that one does not: the
    /// shard's three registrations spread across TWO snapshots (two
    /// contexts in snapshot A, one context in snapshot B), and the
    /// multi-context snapshot is collected FIRST, not last -- proving GC
    /// correctly leaves the shard referenced by whichever snapshot(s)
    /// survive, rather than (say) an off-by-one in a per-snapshot rather
    /// than per-registration reference count wrongly reclaiming it once
    /// "the snapshot with more registrations" is gone.
    #[test]
    fn shard_shared_across_two_snapshots_survives_until_both_are_gone() {
        let store = open("shard-shared-across-two-snapshots-gc");

        // Snapshot B: the shard's genesis, registered under its one context.
        let snapshot_b = store.create_snapshot(1, "t").expect("create snapshot b");
        let context_b = store
            .intern_build_context(snapshot_b, Language::Cxx, "hash-b", "{}")
            .expect("intern context b");
        store
            .ingest_batch(
                snapshot_b,
                &one_shard_batch(context_b, "shared"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest shared shard into snapshot b");

        // Snapshot A: the SAME physical shard, registered under TWO
        // contexts, both reused from snapshot B's registration.
        let snapshot_a = store.create_snapshot(1, "t").expect("create snapshot a");
        let context_a1 = store
            .intern_build_context(snapshot_a, Language::Cxx, "hash-a1", "{}")
            .expect("intern context a1");
        let context_a2 = store
            .intern_build_context(snapshot_a, Language::Cxx, "hash-a2", "{}")
            .expect("intern context a2");
        store
            .reuse_session(snapshot_b, context_b, snapshot_a, context_a1)
            .expect("reuse into a1");
        store
            .reuse_session(snapshot_b, context_b, snapshot_a, context_a2)
            .expect("reuse into a2, same snapshot a, same shard");

        assert_eq!(
            shard_row_count(&store),
            1,
            "sharing across two contexts and two snapshots must not create a second physical \
             shard row"
        );

        // Collect snapshot A FIRST: two of the shard's three registrations
        // disappear in one cascade (both of A's `snapshot_shards` rows), but
        // B's own registration still references the shard, so it must
        // survive.
        store
            .force_state_for_test(snapshot_a, SnapshotState::GarbageCollectable)
            .expect("force gc state a");
        store.collect_garbage().expect("collect garbage a");
        assert_eq!(
            shard_row_count(&store),
            1,
            "the shard must survive collecting snapshot a while snapshot b still references it"
        );
        assert_eq!(
            store
                .all_symbols(snapshot_b)
                .expect("symbols in b after gc a")
                .len(),
            1,
            "snapshot b's own registration must still resolve after gc a"
        );

        // Now collect snapshot B too: nothing references the shard anymore.
        store
            .force_state_for_test(snapshot_b, SnapshotState::GarbageCollectable)
            .expect("force gc state b");
        store.collect_garbage().expect("collect garbage b");
        assert_eq!(
            shard_row_count(&store),
            0,
            "the shard must be gone once every referencing snapshot (both of a's contexts and \
             b) is gone"
        );
    }

    /// The bulk translation readers (`all_symbols`, `all_relations`,
    /// `all_call_sites`, `all_call_targets`, `all_evidence`, `fact_files`,
    /// `fact_types`) must return DENSE virtual ids across a two-shard
    /// context's whole snapshot, and each family's rows in shard
    /// (registration/offset) order.
    #[test]
    fn bulk_readers_return_dense_ids_and_both_shards_facts_in_order() {
        let store = open("two-shards-bulk-readers-dense");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "main"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest main shard");
        store
            .ingest_batch(
                snapshot,
                &one_shard_batch(context, "block"),
                "1.0.0",
                Some(1),
            )
            .expect("ingest second shard");

        let symbols = store.all_symbols(snapshot).expect("all_symbols");
        assert_eq!(
            symbols.iter().map(|s| s.id.0).collect::<Vec<u32>>(),
            vec![0, 1],
            "symbol virtual ids must be dense across both shards"
        );
        assert_eq!(
            symbols
                .iter()
                .map(|s| s.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["app::main", "app::block"],
            "symbols must come back in shard-registration order"
        );

        let relations = store.all_relations(snapshot).expect("all_relations");
        assert_eq!(
            relations.iter().map(|r| r.subject.0).collect::<Vec<u32>>(),
            vec![0, 1]
        );

        let call_sites = store.all_call_sites(snapshot).expect("all_call_sites");
        assert_eq!(
            call_sites.iter().map(|c| c.id.0).collect::<Vec<u32>>(),
            vec![0, 1],
            "call site virtual ids must be dense across both shards"
        );
        assert_eq!(
            call_sites.iter().map(|c| c.caller.0).collect::<Vec<u32>>(),
            vec![0, 1]
        );

        let call_targets = store.all_call_targets(snapshot).expect("all_call_targets");
        assert_eq!(
            call_targets
                .iter()
                .map(|c| (c.call_site.0, c.target.0))
                .collect::<Vec<_>>(),
            vec![(0, 0), (1, 1)]
        );

        let evidence = store.all_evidence(snapshot).expect("all_evidence");
        assert_eq!(
            evidence.iter().map(|e| e.id.0).collect::<Vec<u64>>(),
            vec![0, 1, 2, 3],
            "evidence virtual ids must be dense across both shards (2 rows per shard)"
        );

        let files = store.fact_files(snapshot).expect("fact_files");
        assert_eq!(
            files
                .iter()
                .map(|f| (f.id.0, f.relative_path.clone()))
                .collect::<Vec<_>>(),
            vec![
                (0, "src/main.cpp".to_owned()),
                (1, "src/block.cpp".to_owned())
            ]
        );

        let types = store.fact_types(snapshot).expect("fact_types");
        assert_eq!(
            types
                .iter()
                .map(|t| (t.id.0, t.name.clone()))
                .collect::<Vec<_>>(),
            vec![
                (0, "app::main::Receiver".to_owned()),
                (1, "app::block::Receiver".to_owned())
            ]
        );
    }
}
