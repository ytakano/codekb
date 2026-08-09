//! Shard-level fact reconstruction and copying for incremental updates
//! (plan/codekb.md Phase 11: "reuse unchanged shard facts").
//!
//! A "shard" is every fact ingested for one build context — the C++
//! translation unit or Rust crate instance that context represents
//! ([`codekb_schema::SemanticShardKey`]). [`Store::shard_batch`]
//! reconstructs one shard's [`FactBatch`] from an already-ingested snapshot;
//! `copy_shard` copies one shard's facts into a new snapshot entirely inside
//! SQLite, without ever materializing them as Rust structs. `codekb update`
//! calls [`Store::reuse_session`] (the offset-deriving wrapper `copy_shard`
//! itself no longer needs to be `pub` for -- see that method's doc comment)
//! to carry an unchanged shard's facts forward into the new snapshot instead
//! of re-running the extractor.
//!
//! # Which facts belong to a shard
//!
//! [`codekb_schema::SymbolFact`], [`codekb_schema::RelationFact`],
//! [`codekb_schema::CallSiteFact`], and [`codekb_schema::Evidence`] all carry
//! `build_context` directly, so membership is a plain filter. Call targets
//! ([`codekb_schema::CallTargetFact`]) do not — plan section 7.4's `struct
//! CallTargetFact` only names its owning [`codekb_schema::CallSiteId`] — so a
//! call target belongs to a shard exactly when its call site does.
//! `files`/`types` are session-wide extractor tables
//! ([`Store::fact_files`]/[`Store::fact_types`]) shared by every shard in a
//! snapshot; a shard's slice of each is whatever a span or `receiver_type`
//! inside the shard's own facts actually references.
//!
//! # `shard_batch` vs `copy_shard` vs `shard_file_paths`
//!
//! [`Store::shard_batch`] reconstructs a shard's *entire* [`FactBatch`] --
//! every symbol, relation, call site, evidence record, and the file/type
//! slice they reference -- decoding every OTHER fact family in `snapshot`
//! along the way (`all_symbols`/`all_relations`/... are `O(whole snapshot)`
//! scans; see each reader's own doc comment). Two callers used to pay that
//! full cost for two different narrower needs, both now served by a
//! purpose-built, cheaper method instead:
//!
//! * `copy_shard`'s own predecessor used to reconstruct a shard only to
//!   immediately re-encode it into another snapshot unchanged
//!   (`codekb-cli/src/commands/update/incremental.rs`'s `reuse_shard`):
//!   doing that round trip through `shard_batch` -> [`retag_context`] ->
//!   [`crate::FactOffsets::shift`] -> `Store::ingest_batch` decoded and
//!   re-encoded every fact row in Rust (dogfooding on this repository
//!   measured this as the dominant cost of a no-op `codekb update`: dozens
//!   of shards, each re-scanning every fact already in the previous
//!   snapshot). [`Store::copy_shard`] expresses the same copy as one
//!   `INSERT ... SELECT` per fact family (joined against a per-family
//!   `TEMP` id-mapping table -- see its own doc comment for why a dense
//!   renumbering, not a shift, is required), so SQLite does the filtering,
//!   id-mapping, and row copying in one pass without any fact ever crossing
//!   the `rusqlite` boundary as a Rust value.
//! * `codekb status`'s staleness check (`codekb-cli/src/commands/status.rs`'s
//!   `compute_stale_contexts`) and the incremental update's own invalidation
//!   decision (`incremental.rs`'s `decide_shard`) only ever read
//!   `batch.files`' relative paths back, to compare a file's recorded hash
//!   against a fresh read from disk -- never any other fact family
//!   `shard_batch` reconstructs. After `copy_shard`'s fix removed the
//!   dominant cost above, dogfooding a second, larger repository found this
//!   was the next one: `shard_batch` called once per candidate shard just
//!   for its file list is still `O(shards x whole snapshot)`.
//!   [`Store::shard_file_paths`] answers exactly that narrower question
//!   directly in SQL, reading back only the resulting path strings.
//!
//! No production code calls [`Store::shard_batch`] anymore as of the second
//! fix above, but it is kept rather than deleted: this module's own tests
//! use it as the independent oracle [`Store::copy_shard`]'s and
//! [`Store::shard_file_paths`]'s tests check against.

use std::collections::BTreeSet;

use codekb_schema::{BuildContextId, CallSiteId, FactBatch, FileId, SnapshotId, TypeFact, TypeId};
use rusqlite::{Connection, named_params};

use crate::FactOffsets;
use crate::contexts::ensure_mutable;
use crate::error::StoreError;
use crate::store::{Store, build_context_id_to_sql, snapshot_id_to_sql, snapshot_state_conn};

impl Store {
    /// Reconstructs the [`FactBatch`] shard belonging to `context` within
    /// `snapshot`: every symbol, relation, call site, and evidence record
    /// whose `build_context` is `context`; every call target of one of
    /// those call sites; and the slice of `snapshot`'s extractor file/type
    /// tables (`fact_files`/`fact_types`) that shard's facts reference.
    ///
    /// Ordering is deterministic: every fact family is filtered from its
    /// `Store::all_*`/`fact_*` reader, each of which already orders by ID
    /// (or, for call targets, `(call_site, target)`), and filtering
    /// preserves that order.
    ///
    /// A [`TypeFact`] included here keeps its `symbol` link only when that
    /// symbol is itself part of this shard (its `build_context` is
    /// `context`); a type whose interning symbol lives in a different
    /// context (or was never turned into a symbol at all) gets `symbol:
    /// None` here rather than a dangling reference into a shard that will
    /// not necessarily travel with it. This is the one field
    /// [`Store::shard_batch`] does not reproduce byte-for-byte from the
    /// original batch, and it is a deliberate, documented narrowing, not a
    /// bug: a type record only ever needs its `symbol` link to survive
    /// shard-reuse when the type and its owning symbol are reused together.
    ///
    /// # Errors
    ///
    /// Returns any [`StoreError`] the underlying `Store::all_*`/`fact_*`
    /// readers can return.
    pub fn shard_batch(
        &self,
        snapshot: SnapshotId,
        context: BuildContextId,
    ) -> Result<FactBatch, StoreError> {
        let symbols: Vec<_> = self
            .all_symbols(snapshot)?
            .into_iter()
            .filter(|symbol| symbol.build_context == context)
            .collect();
        let relations: Vec<_> = self
            .all_relations(snapshot)?
            .into_iter()
            .filter(|relation| relation.build_context == context)
            .collect();
        let call_sites: Vec<_> = self
            .all_call_sites(snapshot)?
            .into_iter()
            .filter(|call_site| call_site.build_context == context)
            .collect();
        let evidence: Vec<_> = self
            .all_evidence(snapshot)?
            .into_iter()
            .filter(|record| record.build_context == context)
            .collect();

        let call_site_ids: BTreeSet<CallSiteId> =
            call_sites.iter().map(|call_site| call_site.id).collect();
        let call_targets: Vec<_> = self
            .all_call_targets(snapshot)?
            .into_iter()
            .filter(|target| call_site_ids.contains(&target.call_site))
            .collect();

        let mut file_ids: BTreeSet<FileId> = BTreeSet::new();
        for symbol in &symbols {
            if let Some(definition) = &symbol.definition {
                file_ids.insert(definition.file);
            }
        }
        for call_site in &call_sites {
            file_ids.insert(call_site.span.file);
        }
        for record in &evidence {
            if let Some(span) = &record.source_span {
                file_ids.insert(span.file);
            }
            if let Some(span) = &record.expansion_span {
                file_ids.insert(span.file);
            }
        }
        let files: Vec<_> = self
            .fact_files(snapshot)?
            .into_iter()
            .filter(|file| file_ids.contains(&file.id))
            .collect();

        let mut type_ids: BTreeSet<TypeId> = BTreeSet::new();
        for call_site in &call_sites {
            if let Some(receiver) = call_site.receiver_type {
                type_ids.insert(receiver);
            }
        }
        let symbol_ids: BTreeSet<_> = symbols.iter().map(|symbol| symbol.id).collect();
        let types: Vec<TypeFact> = self
            .fact_types(snapshot)?
            .into_iter()
            .filter(|ty| type_ids.contains(&ty.id))
            .map(|ty| TypeFact {
                symbol: ty.symbol.filter(|symbol| symbol_ids.contains(symbol)),
                ..ty
            })
            .collect();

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

    /// The distinct relative paths of `context`'s shard's referenced
    /// `fact_files` rows within `snapshot`, ordered by `fact_files.id` for
    /// determinism -- exactly [`Store::shard_batch`]'s `files`, projected
    /// down to just [`codekb_schema::FileFact::relative_path`].
    ///
    /// A lightweight alternative for callers that only need this one
    /// projection: `decide_shard`'s and `compute_stale_contexts`'s
    /// file-hash comparisons (`codekb-cli`) both used to call
    /// [`Store::shard_batch`] purely to read `batch.files`, paying its
    /// `O(whole snapshot)` decode of every OTHER fact family (symbols,
    /// relations, call sites, evidence) to get a handful of path strings --
    /// dogfooding on this repository found this was, after `copy_shard`'s
    /// own fix, the dominant remaining cost of a no-op `codekb update` on a
    /// larger repository. `shard_file_paths` expresses the same membership
    /// test ([`FILE_MEMBERSHIP`], the identical SQL fragment
    /// [`build_file_map`] uses for `copy_shard`'s own `fact_files` copy, so
    /// the two can never disagree about which files belong to a shard)
    /// directly in SQL and reads back only the resulting path strings.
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
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let context_sql = build_context_id_to_sql(context);

        let sql = format!(
            "SELECT relative_path FROM fact_files
             WHERE snapshot_id = :from_snap AND id IN ({FILE_MEMBERSHIP})
             ORDER BY id"
        );
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(
            named_params! { ":from_snap": snapshot_sql, ":from_ctx": context_sql },
            |row| row.get::<_, String>(0),
        )?;
        let mut paths = Vec::new();
        for row in rows {
            paths.push(row?);
        }
        Ok(paths)
    }
}

/// Counts of rows copied by one shard copy (`copy_shard_in_tx`, the shared
/// body of [`Store::copy_shard`]/[`Store::reuse_session`]), one field per
/// fact family, mirroring [`crate::IngestStats`]'s field set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CopyStats {
    /// Number of `fact_files` rows copied.
    pub files: usize,
    /// Number of `fact_types` rows copied.
    pub types: usize,
    /// Number of symbols copied.
    pub symbols: usize,
    /// Number of relations copied.
    pub relations: usize,
    /// Number of call sites copied.
    pub call_sites: usize,
    /// Number of call targets copied.
    pub call_targets: usize,
    /// Number of evidence records copied.
    pub evidence: usize,
}

/// Result of one [`Store::reuse_session`] call: [`CopyStats`] plus the
/// half-open `[file_id_start, file_id_end)` range of [`FileId`]s this call
/// wrote into the destination snapshot's `fact_files` table.
///
/// A shard copy's file ids always land in one compact range
/// (`Store::copy_shard`'s doc comment: dense per-generation renumbering), so
/// every row [`Store::fact_files`] returns for the destination snapshot
/// whose id falls in `[file_id_start, file_id_end)` is exactly -- and only
/// -- a file this call's copy just wrote. `codekb-cli`'s
/// `incremental::reuse_shard` uses this range to look up which file rows to
/// record a content hash against, replacing the old
/// `old_offset`/`new_offset` snapshot it used to take of a caller-threaded
/// `crate::FactOffsets` before and after its own `copy_shard` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReuseStats {
    /// Row counts copied, one field per fact family.
    pub copy: CopyStats,
    /// The first [`FileId`] (inclusive) this call wrote into the
    /// destination snapshot's `fact_files` table.
    pub file_id_start: FileId,
    /// One past the last [`FileId`] this call wrote (exclusive) -- equal to
    /// `file_id_start` when this shard referenced no files.
    pub file_id_end: FileId,
}

/// Snapshot/build-context identifiers shared by every per-family copy helper
/// below, pre-converted to their SQL-bound `i64` form. Exists purely to keep
/// those helpers under clippy's too-many-arguments limit; it carries no
/// behavior of its own.
struct CopyCtx {
    /// Destination snapshot, kept in its domain form (not just `to_sql`) so
    /// a [`StoreError::DuplicateFact`] can name it.
    to_snapshot: SnapshotId,
    to_sql: i64,
    to_ctx_sql: i64,
    from_sql: i64,
    from_ctx_sql: i64,
}

impl Store {
    /// Copies the shard belonging to `from_context` within `from_snapshot`
    /// into `to_snapshot` under `to_context`, entirely inside SQLite.
    ///
    /// This is the fast path for the operation [`Store::shard_batch`] used
    /// to require a full round trip through Rust for (see the module docs).
    /// Per fact family, this first builds a `TEMP` mapping table
    /// `(old_id, new_id)` of the shard's own ids, densely renumbered —
    /// `new_id = off + ROW_NUMBER() OVER (ORDER BY old_id) - 1` — then
    /// copies every row via `INSERT ... SELECT ... JOIN`, looking up each id
    /// column and cross-reference through the matching family's map.
    ///
    /// # Why renumber instead of shift
    ///
    /// An earlier version added the running offset directly to each
    /// *absolute* source id (`new_id = old_id + off`). That collapses to
    /// the same thing as renumbering only when a shard's source ids are
    /// already dense and 0-based (true for a freshly extracted batch, which
    /// is all [`crate::FactOffsets::shift`] ever sees). It is not true of a
    /// *repeatedly reused* shard: shifting bakes the destination's `off` into
    /// the id itself, so the next generation shifts that already-shifted
    /// value again, growing every reused shard's ids by roughly the
    /// snapshot's cumulative size on every no-change update -- reachable
    /// within a handful of `codekb update` runs (found in acceptance:
    /// repeated no-change updates on a larger repository began failing with
    /// `IdOverflow` after a few generations). Renumbering is immune: each
    /// generation's map is built fresh from that generation's own row
    /// *count*, not from whatever value the previous generation happened to
    /// leave behind, so a shard whose row count is unchanged always lands on
    /// exactly the same compact `[off, off + count)` range, generation after
    /// generation.
    ///
    /// `NULL` cross-references (`def_file_id`, `declared_target_id`,
    /// `receiver_type_id`, an evidence span's file, ...) stay `NULL`: they
    /// are looked up via `LEFT JOIN`, which yields `NULL` both when the
    /// source column itself is `NULL` and when it is non-`NULL` but does not
    /// match any row in that family's map (`fact_types.symbol_id` pointing
    /// outside this shard is exactly the latter case, matching
    /// [`Store::shard_batch`]'s documented narrowing).
    ///
    /// `offsets` is advanced by each family's row count (`off + count`),
    /// which -- being exactly the width of the compact range just used -- is
    /// simultaneously the count-based and max-based rule; a family this
    /// shard contributed nothing to is left unchanged (`count == 0`). The
    /// whole copy, including building and dropping the per-family temp
    /// tables, runs in one transaction: either every family's rows land in
    /// `to_snapshot` and `offsets` advances, or nothing does.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SameSnapshotCopy`] if `from_snapshot ==
    /// to_snapshot`, [`StoreError::FrozenSnapshot`] if `to_snapshot` is not
    /// in a mutable state, [`StoreError::DuplicateFact`] if any copied row
    /// collides with an existing primary key in `to_snapshot` (the whole
    /// transaction is rolled back, so nothing from this call is committed),
    /// and [`StoreError::IdOverflow`] if a copied id or an advanced offset
    /// does not fit its storage width.
    ///
    /// `pub(crate)` as of the `Store::ingest_session`/`Store::reuse_session`
    /// seam (`plan/codekb.md`'s O-3 shard-sharing redesign, commit 1): both
    /// callers outside this crate that used to call `copy_shard` directly
    /// (`codekb-cli`'s `incremental::reuse_shard`, and `codekb-bench`'s
    /// `bench_shard_reuse`, each threading a [`FactOffsets`] it maintained
    /// itself) now call [`Store::reuse_session`] instead, which derives the
    /// offset this method still needs and then calls this same method --
    /// see that method's doc comment. Kept as its own method (rather than
    /// folded entirely into `reuse_session`) so this crate's own tests below
    /// can still probe the plain copy in isolation, with a hand-built
    /// [`FactOffsets`] of their choosing.
    pub(crate) fn copy_shard(
        &self,
        from_snapshot: SnapshotId,
        from_context: BuildContextId,
        to_snapshot: SnapshotId,
        to_context: BuildContextId,
        offsets: &mut FactOffsets,
    ) -> Result<CopyStats, StoreError> {
        if from_snapshot == to_snapshot {
            return Err(StoreError::SameSnapshotCopy {
                snapshot: from_snapshot,
            });
        }

        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, to_snapshot)?;

        let ctx = CopyCtx {
            to_snapshot,
            to_sql: snapshot_id_to_sql(to_snapshot)?,
            to_ctx_sql: build_context_id_to_sql(to_context),
            from_sql: snapshot_id_to_sql(from_snapshot)?,
            from_ctx_sql: build_context_id_to_sql(from_context),
        };

        let sym_off = i64::from(offsets.symbols);
        let file_off = i64::from(offsets.files);
        let type_off = i64::from(offsets.types);
        let cs_off = i64::from(offsets.call_sites);
        let ev_off = i64::try_from(offsets.evidence).map_err(|_| StoreError::IdOverflow)?;

        // Defensive: a temp table left behind by an earlier call on this
        // same connection (should not happen -- see `drop_id_maps`'s doc
        // comment -- but costs nothing to guard against) must not collide
        // with this call's `CREATE TEMP TABLE`.
        drop_id_maps(&tx)?;
        build_evidence_map(&tx, &ctx, ev_off)?;
        build_symbol_map(&tx, &ctx, sym_off)?;
        build_call_site_map(&tx, &ctx, cs_off)?;
        build_file_map(&tx, &ctx, file_off)?;
        build_type_map(&tx, &ctx, type_off)?;

        let evidence = copy_evidence(&tx, &ctx)?;
        let symbols = copy_symbols(&tx, &ctx)?;
        let relations = copy_relations(&tx, &ctx)?;
        let call_sites = copy_call_sites(&tx, &ctx)?;
        let call_targets = copy_call_targets(&tx, &ctx)?;
        let files = copy_fact_files(&tx, &ctx)?;
        let types = copy_fact_types(&tx, &ctx)?;

        // Each family's map spans exactly `[off, off + count)`: advancing by
        // the row count this call itself just copied is simultaneously
        // "count-based" and "max-based" (see the doc comment above).
        offsets.evidence = advance_by_count_u64(offsets.evidence, evidence)?;
        offsets.symbols = advance_by_count_u32(offsets.symbols, symbols)?;
        offsets.call_sites = advance_by_count_u32(offsets.call_sites, call_sites)?;
        offsets.files = advance_by_count_u32(offsets.files, files)?;
        offsets.types = advance_by_count_u32(offsets.types, types)?;

        drop_id_maps(&tx)?;
        tx.commit()?;
        Ok(CopyStats {
            files,
            types,
            symbols,
            relations,
            call_sites,
            call_targets,
            evidence,
        })
    }

    /// Copies `from_context`'s shard from `from_snapshot` into `to_snapshot`
    /// under `to_context`, like [`Store::copy_shard`], but derives the
    /// per-family id offset it needs from `to_snapshot`'s own stored state
    /// (via [`crate::offsets::derive_offsets`]) instead of requiring the
    /// caller to thread a [`FactOffsets`] itself -- the `reuse`-side half of
    /// the `Store::ingest_session`/`Store::reuse_session` seam
    /// (`plan/codekb.md`'s O-3 shard-sharing redesign, commit 1: "move
    /// fact-id offset management from callers into `codekb-store`").
    ///
    /// # Why deriving the offset here is equivalent to the value a
    /// threaded `FactOffsets` would hold
    ///
    /// See [`crate::offsets::derive_offsets`]'s doc comment for the full
    /// argument: `copy_shard`'s own count-based advance always leaves each
    /// family's offset at exactly `MAX(id) + 1` over what `to_snapshot`
    /// holds for that family, the same invariant [`crate::offsets::FactOffsets::shift`]
    /// preserves for a freshly extracted batch, so reading it back directly
    /// from `to_snapshot`'s rows recovers exactly what a threaded
    /// `FactOffsets` would hold at this point.
    ///
    /// The offset is derived in its own short-lived read (via
    /// [`Store::lock`]), then `copy_shard` opens its own transaction to
    /// perform the copy: `codekb update` is already
    /// single-writer-per-repository via `.codekb/update.lock`, so nothing
    /// can concurrently add a row to `to_snapshot` between the two steps in
    /// practice -- unlike [`Store::ingest_session`], this does not need the
    /// derivation and the write in one transaction to make that a *local*
    /// invariant, since `copy_shard` already re-validates `to_snapshot`'s
    /// mutability itself before writing anything.
    ///
    /// [`ReuseStats::file_id_start`]/[`ReuseStats::file_id_end`] name the
    /// half-open range of [`FileId`]s this call wrote into `to_snapshot`'s
    /// `fact_files` table -- exactly what `copy_shard`'s caller used to
    /// compute itself from the `FactOffsets` value before and after its own
    /// `copy_shard` call (`codekb-cli`'s `incremental::reuse_shard` reads
    /// this range back to know which of `to_snapshot`'s file rows are this
    /// shard's, without decoding the whole shard -- see
    /// [`Store::shard_file_paths`]'s doc comment for the cost that avoids).
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Store::copy_shard`], plus whatever
    /// [`StoreError`] deriving the offset can produce.
    pub fn reuse_session(
        &self,
        from_snapshot: SnapshotId,
        from_context: BuildContextId,
        to_snapshot: SnapshotId,
        to_context: BuildContextId,
    ) -> Result<ReuseStats, StoreError> {
        if from_snapshot == to_snapshot {
            return Err(StoreError::SameSnapshotCopy {
                snapshot: from_snapshot,
            });
        }

        let mut offsets = {
            let guard = self.lock()?;
            crate::offsets::derive_offsets(&guard, to_snapshot)?
        };
        let file_id_start = FileId(offsets.files);
        let copy = self.copy_shard(
            from_snapshot,
            from_context,
            to_snapshot,
            to_context,
            &mut offsets,
        )?;
        let file_id_end = FileId(offsets.files);
        Ok(ReuseStats {
            copy,
            file_id_start,
            file_id_end,
        })
    }
}

/// Like [`crate::facts::map_duplicate`], but keeps the row count an `INSERT
/// ... SELECT` reports instead of discarding it:
/// [`rusqlite::Connection::execute`]'s return value already is
/// `sqlite3_changes()`, and [`Store::copy_shard`] needs that count for both
/// [`CopyStats`] and advancing `offsets`.
fn map_duplicate_rows(
    result: rusqlite::Result<usize>,
    table: &'static str,
    snapshot: SnapshotId,
) -> Result<usize, StoreError> {
    match result {
        Ok(rows) => Ok(rows),
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(StoreError::DuplicateFact { table, snapshot })
        }
        Err(other) => Err(StoreError::Sqlite(other)),
    }
}

/// Every `TEMP` id-mapping table [`Store::copy_shard`] builds, in no
/// particular order (each is independent -- `DROP TABLE IF EXISTS` on a
/// nonexistent table is a no-op).
const ID_MAP_TABLES: [&str; 5] = [
    "map_evidence",
    "map_symbols",
    "map_call_sites",
    "map_files",
    "map_types",
];

/// Drops every temp id-mapping table, if present.
///
/// Called both before and after building this call's own maps: after, since
/// leaving them around would collide with the next `copy_shard` call on this
/// same connection (`TEMP` tables persist for the connection's lifetime, not
/// just one transaction -- a `ROLLBACK` undoes their creation, but a
/// successful `COMMIT` does not drop them); before, defensively, in case a
/// past version of this code (or a future bug) ever left one behind.
/// `table` is always one of [`ID_MAP_TABLES`]'s own hardcoded names, never
/// caller-supplied, so building the statement text with `format!` carries no
/// injection risk.
fn drop_id_maps(tx: &Connection) -> Result<(), StoreError> {
    for table in ID_MAP_TABLES {
        tx.execute(&format!("DROP TABLE IF EXISTS {table}"), [])?;
    }
    Ok(())
}

fn build_symbol_map(tx: &Connection, ctx: &CopyCtx, off: i64) -> Result<(), StoreError> {
    tx.execute(
        "CREATE TEMP TABLE map_symbols (old_id INTEGER PRIMARY KEY, new_id INTEGER NOT NULL)",
        [],
    )?;
    tx.execute(
        "INSERT INTO map_symbols (old_id, new_id)
         SELECT id, :off + ROW_NUMBER() OVER (ORDER BY id) - 1
         FROM symbols WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx",
        named_params! {
            ":off": off,
            ":from_snap": ctx.from_sql,
            ":from_ctx": ctx.from_ctx_sql,
        },
    )?;
    Ok(())
}

fn build_evidence_map(tx: &Connection, ctx: &CopyCtx, off: i64) -> Result<(), StoreError> {
    tx.execute(
        "CREATE TEMP TABLE map_evidence (old_id INTEGER PRIMARY KEY, new_id INTEGER NOT NULL)",
        [],
    )?;
    tx.execute(
        "INSERT INTO map_evidence (old_id, new_id)
         SELECT id, :off + ROW_NUMBER() OVER (ORDER BY id) - 1
         FROM evidence WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx",
        named_params! {
            ":off": off,
            ":from_snap": ctx.from_sql,
            ":from_ctx": ctx.from_ctx_sql,
        },
    )?;
    Ok(())
}

fn build_call_site_map(tx: &Connection, ctx: &CopyCtx, off: i64) -> Result<(), StoreError> {
    tx.execute(
        "CREATE TEMP TABLE map_call_sites (old_id INTEGER PRIMARY KEY, new_id INTEGER NOT NULL)",
        [],
    )?;
    tx.execute(
        "INSERT INTO map_call_sites (old_id, new_id)
         SELECT id, :off + ROW_NUMBER() OVER (ORDER BY id) - 1
         FROM call_sites WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx",
        named_params! {
            ":off": off,
            ":from_snap": ctx.from_sql,
            ":from_ctx": ctx.from_ctx_sql,
        },
    )?;
    Ok(())
}

/// The `fact_files` id membership test for one shard: every file id a
/// symbol's definition, a call site's span, or an evidence record's
/// source/expansion span references, within `(:from_snap, :from_ctx)`.
/// `IS NOT NULL` on every nullable column keeps a spurious `NULL` row out of
/// the `UNION` -- unlike the old `id IN (...)` filter this replaced, this
/// query's result becomes actual rows in [`build_file_map`]'s temp table,
/// and an `INTEGER PRIMARY KEY` column silently autoassigns a rowid for an
/// inserted `NULL` rather than rejecting it.
const FILE_MEMBERSHIP: &str = "
    SELECT def_file_id AS old_id FROM symbols
      WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx AND def_file_id IS NOT NULL
    UNION
    SELECT source_file_id FROM evidence
      WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx AND source_file_id IS NOT NULL
    UNION
    SELECT expansion_file_id FROM evidence
      WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx AND expansion_file_id IS NOT NULL
    UNION
    SELECT span_file_id FROM call_sites
      WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx
";

fn build_file_map(tx: &Connection, ctx: &CopyCtx, off: i64) -> Result<(), StoreError> {
    tx.execute(
        "CREATE TEMP TABLE map_files (old_id INTEGER PRIMARY KEY, new_id INTEGER NOT NULL)",
        [],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO map_files (old_id, new_id)
             SELECT old_id, :off + ROW_NUMBER() OVER (ORDER BY old_id) - 1
             FROM ({FILE_MEMBERSHIP})"
        ),
        named_params! {
            ":off": off,
            ":from_snap": ctx.from_sql,
            ":from_ctx": ctx.from_ctx_sql,
        },
    )?;
    Ok(())
}

fn build_type_map(tx: &Connection, ctx: &CopyCtx, off: i64) -> Result<(), StoreError> {
    tx.execute(
        "CREATE TEMP TABLE map_types (old_id INTEGER PRIMARY KEY, new_id INTEGER NOT NULL)",
        [],
    )?;
    tx.execute(
        "INSERT INTO map_types (old_id, new_id)
         SELECT old_id, :off + ROW_NUMBER() OVER (ORDER BY old_id) - 1
         FROM (
             SELECT DISTINCT receiver_type_id AS old_id FROM call_sites
             WHERE snapshot_id = :from_snap AND build_context_id = :from_ctx
               AND receiver_type_id IS NOT NULL
         )",
        named_params! {
            ":off": off,
            ":from_snap": ctx.from_sql,
            ":from_ctx": ctx.from_ctx_sql,
        },
    )?;
    Ok(())
}

fn copy_evidence(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO evidence (
                snapshot_id, id,
                source_file_id, source_start_line, source_start_col, source_end_line, source_end_col,
                expansion_file_id, expansion_start_line, expansion_start_col, expansion_end_line, expansion_end_col,
                origin, extractor_version, build_context_id, semantic_authority
             )
             SELECT :to_snap, m.new_id,
                fs.new_id, e.source_start_line, e.source_start_col, e.source_end_line, e.source_end_col,
                fx.new_id, e.expansion_start_line, e.expansion_start_col, e.expansion_end_line, e.expansion_end_col,
                e.origin, e.extractor_version, :to_ctx, e.semantic_authority
             FROM evidence e
             JOIN map_evidence m ON m.old_id = e.id
             LEFT JOIN map_files fs ON fs.old_id = e.source_file_id
             LEFT JOIN map_files fx ON fx.old_id = e.expansion_file_id
             WHERE e.snapshot_id = :from_snap AND e.build_context_id = :from_ctx",
            named_params! {
                ":to_snap": ctx.to_sql,
                ":to_ctx": ctx.to_ctx_sql,
                ":from_snap": ctx.from_sql,
                ":from_ctx": ctx.from_ctx_sql,
            },
        ),
        "evidence",
        ctx.to_snapshot,
    )
}

fn copy_symbols(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO symbols (
                snapshot_id, id,
                stable_schema_version, stable_language, stable_package, stable_semantic_path,
                stable_kind, stable_fingerprint,
                language, kind, display_name, qualified_name,
                def_file_id, def_start_line, def_start_col, def_end_line, def_end_col,
                build_context_id, visibility, evidence_id
             )
             SELECT :to_snap, m.new_id,
                s.stable_schema_version, s.stable_language, s.stable_package, s.stable_semantic_path,
                s.stable_kind, s.stable_fingerprint,
                s.language, s.kind, s.display_name, s.qualified_name,
                fm.new_id, s.def_start_line, s.def_start_col, s.def_end_line, s.def_end_col,
                :to_ctx, s.visibility, em.new_id
             FROM symbols s
             JOIN map_symbols m ON m.old_id = s.id
             JOIN map_evidence em ON em.old_id = s.evidence_id
             LEFT JOIN map_files fm ON fm.old_id = s.def_file_id
             WHERE s.snapshot_id = :from_snap AND s.build_context_id = :from_ctx",
            named_params! {
                ":to_snap": ctx.to_sql,
                ":to_ctx": ctx.to_ctx_sql,
                ":from_snap": ctx.from_sql,
                ":from_ctx": ctx.from_ctx_sql,
            },
        ),
        "symbols",
        ctx.to_snapshot,
    )
}

fn copy_relations(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO relations (snapshot_id, subject_id, kind, object_id, build_context_id, evidence_id)
             SELECT :to_snap, sm.new_id, r.kind, om.new_id, :to_ctx, em.new_id
             FROM relations r
             JOIN map_symbols sm ON sm.old_id = r.subject_id
             JOIN map_symbols om ON om.old_id = r.object_id
             JOIN map_evidence em ON em.old_id = r.evidence_id
             WHERE r.snapshot_id = :from_snap AND r.build_context_id = :from_ctx",
            named_params! {
                ":to_snap": ctx.to_sql,
                ":to_ctx": ctx.to_ctx_sql,
                ":from_snap": ctx.from_sql,
                ":from_ctx": ctx.from_ctx_sql,
            },
        ),
        "relations",
        ctx.to_snapshot,
    )
}

fn copy_call_sites(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO call_sites (
                snapshot_id, id, caller_id,
                span_file_id, span_start_line, span_start_col, span_end_line, span_end_col,
                dispatch, declared_target_id, receiver_type_id,
                resolution_state, completeness, failure,
                build_context_id, evidence_id
             )
             SELECT :to_snap, m.new_id, cm.new_id,
                fm.new_id, cs.span_start_line, cs.span_start_col, cs.span_end_line, cs.span_end_col,
                cs.dispatch, dtm.new_id, rtm.new_id,
                cs.resolution_state, cs.completeness, cs.failure,
                :to_ctx, em.new_id
             FROM call_sites cs
             JOIN map_call_sites m ON m.old_id = cs.id
             JOIN map_symbols cm ON cm.old_id = cs.caller_id
             JOIN map_evidence em ON em.old_id = cs.evidence_id
             JOIN map_files fm ON fm.old_id = cs.span_file_id
             LEFT JOIN map_symbols dtm ON dtm.old_id = cs.declared_target_id
             LEFT JOIN map_types rtm ON rtm.old_id = cs.receiver_type_id
             WHERE cs.snapshot_id = :from_snap AND cs.build_context_id = :from_ctx",
            named_params! {
                ":to_snap": ctx.to_sql,
                ":to_ctx": ctx.to_ctx_sql,
                ":from_snap": ctx.from_sql,
                ":from_ctx": ctx.from_ctx_sql,
            },
        ),
        "call_sites",
        ctx.to_snapshot,
    )
}

/// Call targets carry no `build_context_id` of their own (see the module
/// docs' "which facts belong to a shard"), so membership here is entirely
/// the `JOIN map_call_sites` -- a call target's own row only survives the
/// join when its call site is one this same call copied into `map_call_sites`.
fn copy_call_targets(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO call_targets (snapshot_id, call_site_id, target_id, modality, evidence_id)
             SELECT :to_snap, csm.new_id, sm.new_id, ct.modality, em.new_id
             FROM call_targets ct
             JOIN map_call_sites csm ON csm.old_id = ct.call_site_id
             JOIN map_symbols sm ON sm.old_id = ct.target_id
             JOIN map_evidence em ON em.old_id = ct.evidence_id
             WHERE ct.snapshot_id = :from_snap",
            named_params! { ":to_snap": ctx.to_sql, ":from_snap": ctx.from_sql },
        ),
        "call_targets",
        ctx.to_snapshot,
    )
}

/// Copies the slice of `fact_files` this shard's symbols/evidence/call sites
/// reference (see the module docs' "which facts belong to a shard") --
/// exactly [`build_file_map`]'s membership, since the `JOIN` restricts to
/// precisely that map's rows.
fn copy_fact_files(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO fact_files (snapshot_id, id, relative_path)
             SELECT :to_snap, m.new_id, ff.relative_path
             FROM fact_files ff
             JOIN map_files m ON m.old_id = ff.id
             WHERE ff.snapshot_id = :from_snap",
            named_params! { ":to_snap": ctx.to_sql, ":from_snap": ctx.from_sql },
        ),
        "fact_files",
        ctx.to_snapshot,
    )
}

/// Copies the slice of `fact_types` this shard's call sites' `receiver_type`
/// reference, narrowing `symbol_id` to `NULL` when it does not point at a
/// symbol this same shard also copies (see [`Store::shard_batch`]'s doc
/// comment for why) -- the `LEFT JOIN map_symbols` yields `NULL` both when
/// `symbol_id` itself is `NULL` and when it does not match any row this
/// shard's own [`build_symbol_map`] produced.
fn copy_fact_types(tx: &Connection, ctx: &CopyCtx) -> Result<usize, StoreError> {
    map_duplicate_rows(
        tx.execute(
            "INSERT INTO fact_types (snapshot_id, id, name, symbol_id)
             SELECT :to_snap, m.new_id, ft.name, sm.new_id
             FROM fact_types ft
             JOIN map_types m ON m.old_id = ft.id
             LEFT JOIN map_symbols sm ON sm.old_id = ft.symbol_id
             WHERE ft.snapshot_id = :from_snap",
            named_params! { ":to_snap": ctx.to_sql, ":from_snap": ctx.from_sql },
        ),
        "fact_types",
        ctx.to_snapshot,
    )
}

/// Advances a `u32` fact-family offset by `count` (the number of rows this
/// call just copied for that family): `off.checked_add(count)`.
fn advance_by_count_u32(off: u32, count: usize) -> Result<u32, StoreError> {
    let count_u32 = u32::try_from(count).map_err(|_| StoreError::IdOverflow)?;
    off.checked_add(count_u32).ok_or(StoreError::IdOverflow)
}

/// Like [`advance_by_count_u32`], for the one `u64`-offset family
/// (evidence).
fn advance_by_count_u64(off: u64, count: usize) -> Result<u64, StoreError> {
    let count_u64 = u64::try_from(count).map_err(|_| StoreError::IdOverflow)?;
    off.checked_add(count_u64).ok_or(StoreError::IdOverflow)
}

/// Rewrites every fact's `build_context` field in `batch` to `new_context`.
///
/// Used when reusing a shard's facts across snapshots (plan/codekb.md
/// Phase 11): [`Store::shard_batch`] reconstructs the shard tagged with its
/// *old* build context id, but the new snapshot interns a fresh
/// [`BuildContextId`] for the same logical context (dense ids are assigned
/// per snapshot in intern order, so old and new are not expected to
/// coincide), so every fact carrying a `build_context` field must be
/// retagged before the batch can be ingested into the new snapshot. Files,
/// types, and call targets carry no `build_context` field of their own and
/// are left unchanged.
pub fn retag_context(batch: &mut FactBatch, new_context: BuildContextId) {
    for symbol in &mut batch.symbols {
        symbol.build_context = new_context;
    }
    for relation in &mut batch.relations {
        relation.build_context = new_context;
    }
    for call_site in &mut batch.call_sites {
        call_site.build_context = new_context;
    }
    for record in &mut batch.evidence {
        record.build_context = new_context;
    }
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

    use super::retag_context;
    use crate::{FactOffsets, Store, StoreError};

    fn span(file: u32, line: u32) -> SourceSpan {
        SourceSpan {
            file: codekb_schema::FileId(file),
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
    /// exact partition can tell them apart without relying on IDs, which
    /// `FactOffsets::shift` deliberately makes non-obvious.
    fn one_shard_batch(build_context: codekb_schema::BuildContextId, tag: &str) -> FactBatch {
        let main_file = FileFact {
            id: codekb_schema::FileId(0),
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
    fn shard_batch_reconstructs_an_exact_partition_of_two_ingested_shards() {
        let store = open("partition");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");

        let mut offsets = FactOffsets::default();
        let mut batch_a = one_shard_batch(context_a, "a");
        offsets.shift(&mut batch_a).expect("shift a");
        store.ingest_batch(snapshot, &batch_a).expect("ingest a");

        let mut batch_b = one_shard_batch(context_b, "b");
        offsets.shift(&mut batch_b).expect("shift b");
        store.ingest_batch(snapshot, &batch_b).expect("ingest b");

        let shard_a = store.shard_batch(snapshot, context_a).expect("shard a");
        let shard_b = store.shard_batch(snapshot, context_b).expect("shard b");

        // Exact partition: every fact from the ingested batches appears in
        // exactly one shard's reconstruction.
        assert_eq!(shard_a.symbols, batch_a.symbols);
        assert_eq!(shard_a.relations, batch_a.relations);
        assert_eq!(shard_a.call_sites, batch_a.call_sites);
        assert_eq!(shard_a.call_targets, batch_a.call_targets);
        assert_eq!(shard_a.evidence, batch_a.evidence);
        assert_eq!(shard_a.files, batch_a.files);
        assert_eq!(shard_a.types, batch_a.types);

        assert_eq!(shard_b.symbols, batch_b.symbols);
        assert_eq!(shard_b.relations, batch_b.relations);
        assert_eq!(shard_b.call_sites, batch_b.call_sites);
        assert_eq!(shard_b.call_targets, batch_b.call_targets);
        assert_eq!(shard_b.evidence, batch_b.evidence);
        assert_eq!(shard_b.files, batch_b.files);
        assert_eq!(shard_b.types, batch_b.types);

        // Union covers everything the snapshot holds; intersection is empty.
        let all_symbols = store.all_symbols(snapshot).expect("all symbols");
        assert_eq!(
            all_symbols.len(),
            shard_a.symbols.len() + shard_b.symbols.len()
        );
        let ids_a: std::collections::HashSet<_> =
            shard_a.symbols.iter().map(|symbol| symbol.id).collect();
        let ids_b: std::collections::HashSet<_> =
            shard_b.symbols.iter().map(|symbol| symbol.id).collect();
        assert!(ids_a.is_disjoint(&ids_b));

        let all_call_targets = store.all_call_targets(snapshot).expect("all call targets");
        assert_eq!(
            all_call_targets.len(),
            shard_a.call_targets.len() + shard_b.call_targets.len()
        );
    }

    #[test]
    fn shard_batch_drops_a_type_symbol_link_that_points_outside_the_shard() {
        let store = open("dangling-type-symbol");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");

        let mut batch = one_shard_batch(context, "solo");
        // Point the type's `symbol` at an id that this batch never defines
        // as a symbol -- simulating a type interned in one context whose
        // owning symbol lives elsewhere.
        batch.types[0].symbol = Some(SymbolId(999));
        store.ingest_batch(snapshot, &batch).expect("ingest");

        let shard = store.shard_batch(snapshot, context).expect("shard");
        assert_eq!(shard.types.len(), 1);
        assert_eq!(shard.types[0].symbol, None);
    }

    /// [`Store::shard_file_paths`] must return exactly the same file paths
    /// [`Store::shard_batch`]'s `files` does -- a subset of `snapshot`'s
    /// whole `fact_files` table, scoped to one context -- on a two-shard
    /// snapshot where a naive query could leak the other shard's file.
    #[test]
    fn shard_file_paths_matches_shard_batch_files_on_a_two_shard_snapshot() {
        let store = open("shard-file-paths-partition");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");

        let mut offsets = FactOffsets::default();
        let mut batch_a = one_shard_batch(context_a, "a");
        offsets.shift(&mut batch_a).expect("shift a");
        store.ingest_batch(snapshot, &batch_a).expect("ingest a");
        let mut batch_b = one_shard_batch(context_b, "b");
        offsets.shift(&mut batch_b).expect("shift b");
        store.ingest_batch(snapshot, &batch_b).expect("ingest b");

        for (context, batch) in [(context_a, &batch_a), (context_b, &batch_b)] {
            let expected: Vec<String> = store
                .shard_batch(snapshot, context)
                .expect("shard_batch")
                .files
                .into_iter()
                .map(|file| file.relative_path)
                .collect();
            let actual = store
                .shard_file_paths(snapshot, context)
                .expect("shard_file_paths");
            assert_eq!(actual, expected);
            // Sanity: this is exactly `batch`'s one file, not the other
            // shard's -- a naive "every fact_files row in the snapshot"
            // query would fail this.
            assert_eq!(
                actual,
                vec![batch.files.first().expect("one file").relative_path.clone()]
            );
        }
    }

    #[test]
    fn shard_file_paths_of_an_empty_shard_is_empty() {
        let store = open("shard-file-paths-empty");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        // No facts ever ingested for `context`.
        let paths = store
            .shard_file_paths(snapshot, context)
            .expect("shard_file_paths");
        assert_eq!(paths, Vec::<String>::new());
    }

    #[test]
    fn retag_context_rewrites_every_build_context_field_and_nothing_else() {
        let context = codekb_schema::BuildContextId(0);
        let new_context = codekb_schema::BuildContextId(7);
        let mut batch = one_shard_batch(context, "x");
        let files_before = batch.files.clone();
        let types_before = batch.types.clone();
        let call_targets_before = batch.call_targets.clone();

        retag_context(&mut batch, new_context);

        assert!(
            batch
                .symbols
                .iter()
                .all(|symbol| symbol.build_context == new_context)
        );
        assert!(
            batch
                .relations
                .iter()
                .all(|relation| relation.build_context == new_context)
        );
        assert!(
            batch
                .call_sites
                .iter()
                .all(|call_site| call_site.build_context == new_context)
        );
        assert!(
            batch
                .evidence
                .iter()
                .all(|record| record.build_context == new_context)
        );
        // Fields with no `build_context` of their own are untouched.
        assert_eq!(batch.files, files_before);
        assert_eq!(batch.types, types_before);
        assert_eq!(batch.call_targets, call_targets_before);
    }

    /// `all_symbols(snapshot)`'s stable keys, order-independent -- an
    /// id-independent projection of "which symbols exist".
    fn symbol_stable_keys(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> std::collections::HashSet<StableSymbolKey> {
        store
            .all_symbols(snapshot)
            .expect("all_symbols")
            .into_iter()
            .map(|symbol| symbol.stable_key)
            .collect()
    }

    /// `SymbolId -> StableSymbolKey` for `snapshot`, used to translate a
    /// fact's raw (snapshot-local, renumbering-sensitive) symbol references
    /// into an id-independent identity before comparing two snapshots.
    fn symbol_key_by_id(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> std::collections::HashMap<SymbolId, StableSymbolKey> {
        store
            .all_symbols(snapshot)
            .expect("all_symbols")
            .into_iter()
            .map(|symbol| (symbol.id, symbol.stable_key))
            .collect()
    }

    /// Bumps `key`'s count in `multiset` by one, via `checked_add` (this
    /// helper, not the counting call sites, is where that arithmetic lives,
    /// so `copy_shard_matches_the_shard_batch_round_trip`'s bodies stay
    /// readable).
    fn bump<K: std::hash::Hash + Eq>(multiset: &mut std::collections::HashMap<K, usize>, key: K) {
        let count = multiset.entry(key).or_insert(0);
        *count = count.checked_add(1).expect("multiset count overflow");
    }

    /// `all_relations(snapshot)`'s `(subject key, kind, object key)` triples,
    /// as a multiset (a `HashMap` counting occurrences) -- an id-independent
    /// projection of "which relations exist", robust to `copy_shard`
    /// renumbering `snapshot`'s raw `SymbolId`s differently than the
    /// `shard_batch` round trip did.
    fn relation_key_multiset(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> std::collections::HashMap<(StableSymbolKey, RelationKind, StableSymbolKey), usize> {
        let keys = symbol_key_by_id(store, snapshot);
        let mut multiset = std::collections::HashMap::new();
        for relation in store.all_relations(snapshot).expect("all_relations") {
            let subject_key = keys
                .get(&relation.subject)
                .cloned()
                .expect("relation subject must resolve to a copied symbol");
            let object_key = keys
                .get(&relation.object)
                .cloned()
                .expect("relation object must resolve to a copied symbol");
            bump(&mut multiset, (subject_key, relation.kind, object_key));
        }
        multiset
    }

    /// `all_call_sites(snapshot)`'s `(caller key, dispatch, resolution)`
    /// triples, as a multiset -- an id-independent projection of "which call
    /// sites exist", same rationale as [`relation_key_multiset`].
    fn call_site_key_multiset(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> std::collections::HashMap<(StableSymbolKey, DispatchKind, Resolution), usize> {
        let keys = symbol_key_by_id(store, snapshot);
        let mut multiset = std::collections::HashMap::new();
        for call_site in store.all_call_sites(snapshot).expect("all_call_sites") {
            let caller_key = keys
                .get(&call_site.caller)
                .cloned()
                .expect("call site caller must resolve to a copied symbol");
            bump(
                &mut multiset,
                (caller_key, call_site.dispatch, call_site.resolution),
            );
        }
        multiset
    }

    /// `fact_files(snapshot)`'s relative paths, order- and id-independent.
    fn file_path_set(
        store: &Store,
        snapshot: codekb_schema::SnapshotId,
    ) -> std::collections::HashSet<String> {
        store
            .fact_files(snapshot)
            .expect("fact_files")
            .into_iter()
            .map(|file| file.relative_path)
            .collect()
    }

    /// The equivalence anchor the plan calls for: against the same 2-shard
    /// source snapshot, the old `shard_batch` -> `retag_context` ->
    /// `FactOffsets::shift` -> `ingest_batch` round trip and `copy_shard`
    /// must describe the *same shard*, and neither must leak `context_b`'s
    /// facts into a copy of `context_a`'s shard.
    ///
    /// This compares id-*independent* projections (stable symbol keys,
    /// relation/call-site shapes keyed by those stable keys, and the set of
    /// file paths) rather than raw facts: `copy_shard` now assigns dense ids
    /// per generation (`Store::copy_shard`'s doc comment explains why), so
    /// its raw ids are not expected to coincide with the old path's, only
    /// the structure they describe.
    #[test]
    fn copy_shard_matches_the_shard_batch_round_trip() {
        let store = open("copy-equivalence");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context_a = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        let context_b = store
            .intern_build_context(source, Language::Cxx, "hash-b", "{}")
            .expect("intern b");

        let mut source_offsets = FactOffsets::default();
        let mut batch_a = one_shard_batch(context_a, "a");
        source_offsets.shift(&mut batch_a).expect("shift a");
        store.ingest_batch(source, &batch_a).expect("ingest a");
        let mut batch_b = one_shard_batch(context_b, "b");
        source_offsets.shift(&mut batch_b).expect("shift b");
        store.ingest_batch(source, &batch_b).expect("ingest b");

        // Old path: copy `context_a`'s shard into a fresh snapshot.
        let old_dest = store.create_snapshot(1, "t").expect("create old dest");
        let old_ctx = store
            .intern_build_context(old_dest, Language::Cxx, "reused", "{}")
            .expect("intern old dest ctx");
        let mut old_batch = store.shard_batch(source, context_a).expect("shard_batch");
        retag_context(&mut old_batch, old_ctx);
        let mut old_offsets = FactOffsets::default();
        old_offsets.shift(&mut old_batch).expect("shift old batch");
        store
            .ingest_batch(old_dest, &old_batch)
            .expect("ingest old batch");

        // New path: `copy_shard`, into a second fresh snapshot.
        let new_dest = store.create_snapshot(1, "t").expect("create new dest");
        let new_ctx = store
            .intern_build_context(new_dest, Language::Cxx, "reused", "{}")
            .expect("intern new dest ctx");
        let mut new_offsets = FactOffsets::default();
        store
            .copy_shard(source, context_a, new_dest, new_ctx, &mut new_offsets)
            .expect("copy_shard");

        assert_eq!(
            symbol_stable_keys(&store, old_dest),
            symbol_stable_keys(&store, new_dest),
            "symbol identities must match modulo id renumbering"
        );
        assert_eq!(
            relation_key_multiset(&store, old_dest),
            relation_key_multiset(&store, new_dest),
            "relation shapes must match modulo id renumbering"
        );
        assert_eq!(
            call_site_key_multiset(&store, old_dest),
            call_site_key_multiset(&store, new_dest),
            "call site shapes must match modulo id renumbering"
        );
        assert_eq!(
            file_path_set(&store, old_dest),
            file_path_set(&store, new_dest),
            "file paths must match modulo id renumbering"
        );

        // No cross-shard leakage: only `context_a`'s one symbol, never
        // `context_b`'s.
        assert_eq!(store.all_symbols(new_dest).expect("symbols").len(), 1);
    }

    /// The seam this commit adds (`plan/codekb.md`'s O-3 shard-sharing
    /// redesign, commit 1): `Store::reuse_session` must derive exactly the
    /// offset a caller-threaded [`FactOffsets`] would have held (see that
    /// method's doc comment for the equivalence argument), on a
    /// destination snapshot that already holds an unrelated shard (so the
    /// offset is genuinely nonzero, not the trivial zero case). Copying the
    /// same source shard into two otherwise-identical destination snapshots
    /// -- one via the old `FactOffsets` threaded by hand through
    /// `copy_shard`, one via `reuse_session` alone -- must produce
    /// byte-identical stored facts, and `ReuseStats`'s file-id range must
    /// match exactly what the threaded offset advanced through.
    #[test]
    fn reuse_session_matches_copy_shard_with_the_threaded_offset() {
        let store = open("reuse-session-equivalence");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        let mut batch = one_shard_batch(context, "a");
        let mut source_offsets = FactOffsets::default();
        source_offsets
            .shift(&mut batch)
            .expect("shift source batch");
        store
            .ingest_batch(source, &batch)
            .expect("ingest source batch");

        // Old path: an unrelated prior shard already occupies the
        // destination snapshot's low ids, then `copy_shard` is called with
        // an offset threaded by hand.
        let old_dest = store.create_snapshot(1, "t").expect("create old dest");
        let old_prior_ctx = store
            .intern_build_context(old_dest, Language::Cxx, "prior", "{}")
            .expect("intern old prior ctx");
        let mut old_offsets = FactOffsets::default();
        let mut old_prior_batch = one_shard_batch(old_prior_ctx, "prior");
        old_offsets
            .shift(&mut old_prior_batch)
            .expect("shift old prior batch");
        store
            .ingest_batch(old_dest, &old_prior_batch)
            .expect("ingest old prior batch");
        let old_reuse_ctx = store
            .intern_build_context(old_dest, Language::Cxx, "reused", "{}")
            .expect("intern old reuse ctx");
        let file_id_start_expected = FileId(old_offsets.files);
        let old_stats = store
            .copy_shard(source, context, old_dest, old_reuse_ctx, &mut old_offsets)
            .expect("copy_shard");
        let file_id_end_expected = FileId(old_offsets.files);

        // New path: an identical destination snapshot, but `reuse_session`
        // derives the offset itself instead of being handed one.
        let new_dest = store.create_snapshot(1, "t").expect("create new dest");
        let new_prior_ctx = store
            .intern_build_context(new_dest, Language::Cxx, "prior", "{}")
            .expect("intern new prior ctx");
        let mut new_offsets = FactOffsets::default();
        let mut new_prior_batch = one_shard_batch(new_prior_ctx, "prior");
        new_offsets
            .shift(&mut new_prior_batch)
            .expect("shift new prior batch");
        store
            .ingest_batch(new_dest, &new_prior_batch)
            .expect("ingest new prior batch");
        let new_reuse_ctx = store
            .intern_build_context(new_dest, Language::Cxx, "reused", "{}")
            .expect("intern new reuse ctx");
        let reuse_stats = store
            .reuse_session(source, context, new_dest, new_reuse_ctx)
            .expect("reuse_session");

        assert_eq!(reuse_stats.copy, old_stats);
        assert_eq!(reuse_stats.file_id_start, file_id_start_expected);
        assert_eq!(reuse_stats.file_id_end, file_id_end_expected);
        assert_eq!(
            store.all_symbols(old_dest).expect("old symbols"),
            store.all_symbols(new_dest).expect("new symbols")
        );
        assert_eq!(
            store.all_relations(old_dest).expect("old relations"),
            store.all_relations(new_dest).expect("new relations")
        );
        assert_eq!(
            store.all_call_sites(old_dest).expect("old call sites"),
            store.all_call_sites(new_dest).expect("new call sites")
        );
        assert_eq!(
            store.all_call_targets(old_dest).expect("old call targets"),
            store.all_call_targets(new_dest).expect("new call targets")
        );
        assert_eq!(
            store.all_evidence(old_dest).expect("old evidence"),
            store.all_evidence(new_dest).expect("new evidence")
        );
        assert_eq!(
            store.fact_files(old_dest).expect("old files"),
            store.fact_files(new_dest).expect("new files")
        );
        assert_eq!(
            store.fact_types(old_dest).expect("old types"),
            store.fact_types(new_dest).expect("new types")
        );
    }

    #[test]
    fn reuse_session_rejects_copying_a_snapshot_into_itself() {
        let store = open("reuse-session-same-snapshot");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");

        let err = store
            .reuse_session(snapshot, context, snapshot, context)
            .expect_err("reuse_session into the same snapshot must fail");
        assert!(matches!(
            err,
            StoreError::SameSnapshotCopy { snapshot: s } if s == snapshot
        ));
    }

    #[test]
    fn reuse_session_rejects_a_frozen_destination_snapshot() {
        let store = open("reuse-session-frozen-dest");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        let batch = one_shard_batch(context, "solo");
        store.ingest_batch(source, &batch).expect("ingest");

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

    #[test]
    fn copy_shard_keeps_null_columns_null_under_a_nonzero_offset() {
        let store = open("copy-null-safety");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Rust, "hash", "{}")
            .expect("intern");

        let evidence_id = EvidenceId(0);
        let symbol = SymbolFact {
            id: SymbolId(0),
            stable_key: key("app::no_def", 0x2),
            language: Language::Rust,
            kind: SymbolKind::Function,
            display_name: "no_def".to_owned(),
            qualified_name: "app::no_def".to_owned(),
            definition: None,
            build_context: context,
            visibility: Visibility::Public,
            evidence: evidence_id,
        };
        let call_site = CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(0, 1),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: context,
            evidence: evidence_id,
        };
        let evidence = Evidence {
            id: evidence_id,
            source_span: None,
            expansion_span: None,
            origin: FactOrigin::RustAnalyzer,
            extractor_version: "1.0.0".to_owned(),
            build_context: context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        let batch = FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: vec![symbol],
            relations: Vec::new(),
            call_sites: vec![call_site],
            call_targets: Vec::new(),
            evidence: vec![evidence],
        };
        store.ingest_batch(source, &batch).expect("ingest");

        // The destination already holds an unrelated shard, so `offsets`
        // starts nonzero -- proving `NULL + offset` stays `NULL` rather than
        // landing on some shifted value.
        let dest = store.create_snapshot(1, "t").expect("create dest");
        let unrelated_ctx = store
            .intern_build_context(dest, Language::Rust, "unrelated", "{}")
            .expect("intern unrelated");
        let mut offsets = FactOffsets::default();
        let mut unrelated_batch = one_shard_batch(unrelated_ctx, "unrelated");
        offsets
            .shift(&mut unrelated_batch)
            .expect("shift unrelated");
        store
            .ingest_batch(dest, &unrelated_batch)
            .expect("ingest unrelated");
        assert_ne!(
            offsets,
            FactOffsets::default(),
            "offsets must be nonzero before the copy under test"
        );

        let new_ctx = store
            .intern_build_context(dest, Language::Rust, "target", "{}")
            .expect("intern target");
        store
            .copy_shard(source, context, dest, new_ctx, &mut offsets)
            .expect("copy_shard");

        let copied_symbols = store.all_symbols(dest).expect("all_symbols");
        let copied = copied_symbols
            .iter()
            .find(|s| s.qualified_name == "app::no_def")
            .expect("copied symbol present");
        assert_eq!(copied.definition, None);

        let copied_call_sites = store.all_call_sites(dest).expect("all_call_sites");
        let copied_call = copied_call_sites
            .iter()
            .find(|c| c.caller == copied.id)
            .expect("copied call site present");
        assert_eq!(copied_call.declared_target, None);
        assert_eq!(copied_call.receiver_type, None);

        let copied_evidence = store.all_evidence(dest).expect("all_evidence");
        let matching = copied_evidence
            .iter()
            .find(|e| e.build_context == new_ctx)
            .expect("copied evidence present");
        assert_eq!(matching.source_span, None);
        assert_eq!(matching.expansion_span, None);
    }

    #[test]
    fn copy_shard_narrows_a_type_symbol_link_that_points_outside_the_shard() {
        let store = open("copy-type-narrowing");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern");

        let mut batch = one_shard_batch(context, "solo");
        batch.types[0].symbol = Some(SymbolId(999));
        store.ingest_batch(source, &batch).expect("ingest");

        let dest = store.create_snapshot(1, "t").expect("create dest");
        let new_ctx = store
            .intern_build_context(dest, Language::Cxx, "target", "{}")
            .expect("intern target");
        let mut offsets = FactOffsets::default();
        store
            .copy_shard(source, context, dest, new_ctx, &mut offsets)
            .expect("copy_shard");

        let types = store.fact_types(dest).expect("fact_types");
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].symbol, None);
    }

    /// Regression for the id-growth defect acceptance found: repeatedly
    /// copying the SAME two-shard snapshot forward, generation after
    /// generation (each generation a fresh destination snapshot, `copy_shard`
    /// applied to both shards in the same order every time -- exactly
    /// `codekb update`'s no-change shape), must keep every family's max id
    /// bounded, not growing.
    ///
    /// `context_a` is always copied first (`off = 0` for every family), so
    /// it can never expose the bug on its own; `context_b` is always copied
    /// second, so every generation's copy of it sees a *nonzero* incoming
    /// offset -- the shape that an id-*shifting* implementation compounds
    /// generation over generation (each generation's shift gets folded into
    /// the next generation's source id, then shifted again). A dense
    /// per-generation renumbering (`Store::copy_shard`'s fix) recomputes
    /// each family's `[off, off + count)` range from that generation's own
    /// row count every time, so -- both shards' sizes being unchanged across
    /// generations -- every generation must land on exactly the same max id.
    #[test]
    fn copy_shard_ids_stay_bounded_across_repeated_generations() {
        let store = open("copy-repeated-generations");

        let mut snapshot = store.create_snapshot(1, "t").expect("create gen0");
        let mut context_a = store
            .intern_build_context(snapshot, Language::Rust, "a", "{}")
            .expect("intern a gen0");
        let mut context_b = store
            .intern_build_context(snapshot, Language::Rust, "b", "{}")
            .expect("intern b gen0");
        let mut gen0_offsets = FactOffsets::default();
        let mut batch_a = one_shard_batch(context_a, "a");
        gen0_offsets.shift(&mut batch_a).expect("shift a");
        store.ingest_batch(snapshot, &batch_a).expect("ingest a");
        let mut batch_b = one_shard_batch(context_b, "b");
        gen0_offsets.shift(&mut batch_b).expect("shift b");
        store.ingest_batch(snapshot, &batch_b).expect("ingest b");

        let mut max_symbol_id_per_generation = Vec::new();
        for _generation in 0..5 {
            let dest = store.create_snapshot(1, "t").expect("create dest");
            let dest_context_a = store
                .intern_build_context(dest, Language::Rust, "a", "{}")
                .expect("intern a dest");
            let dest_context_b = store
                .intern_build_context(dest, Language::Rust, "b", "{}")
                .expect("intern b dest");
            let mut offsets = FactOffsets::default();
            store
                .copy_shard(snapshot, context_a, dest, dest_context_a, &mut offsets)
                .expect("copy a");
            store
                .copy_shard(snapshot, context_b, dest, dest_context_b, &mut offsets)
                .expect("copy b");

            let symbols = store.all_symbols(dest).expect("all_symbols");
            let max_id = symbols
                .iter()
                .map(|symbol| symbol.id.0)
                .max()
                .expect("at least one symbol");
            max_symbol_id_per_generation.push(max_id);

            snapshot = dest;
            context_a = dest_context_a;
            context_b = dest_context_b;
        }

        // Both shards are exactly one symbol every generation, so the
        // bounded (fixed-point) shape is `off(=1 for b) + count(=1) - 1 =
        // 1`: `context_a` at id 0, `context_b` at id 1, forever.
        let first = *max_symbol_id_per_generation
            .first()
            .expect("at least one generation");
        assert_eq!(first, 1, "generation 0 must already be at the bounded max");
        assert!(
            max_symbol_id_per_generation.iter().all(|&id| id == first),
            "symbol ids must stay bounded across generations, got {max_symbol_id_per_generation:?}"
        );
    }

    #[test]
    fn copy_shard_rejects_copying_a_snapshot_into_itself() {
        let store = open("copy-same-snapshot");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        let mut offsets = FactOffsets::default();

        let err = store
            .copy_shard(snapshot, context, snapshot, context, &mut offsets)
            .expect_err("copy_shard into the same snapshot must fail");
        assert!(matches!(
            err,
            StoreError::SameSnapshotCopy { snapshot: s } if s == snapshot
        ));
    }

    #[test]
    fn copy_shard_rejects_a_frozen_destination_snapshot() {
        let store = open("copy-frozen-dest");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern");
        let batch = one_shard_batch(context, "solo");
        store.ingest_batch(source, &batch).expect("ingest");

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

        let mut offsets = FactOffsets::default();
        let err = store
            .copy_shard(
                source,
                context,
                dest,
                codekb_schema::BuildContextId(0),
                &mut offsets,
            )
            .expect_err("copy_shard into a Ready snapshot must fail");
        assert!(matches!(
            err,
            StoreError::FrozenSnapshot { snapshot: s, state: SnapshotState::Ready } if s == dest
        ));
    }

    #[test]
    fn copy_shard_rolls_back_the_whole_transaction_on_a_primary_key_collision() {
        let store = open("copy-pk-collision");
        let source = store.create_snapshot(1, "t").expect("create source");
        let context = store
            .intern_build_context(source, Language::Cxx, "hash-a", "{}")
            .expect("intern source ctx");
        let batch = one_shard_batch(context, "solo");
        store.ingest_batch(source, &batch).expect("ingest source");

        // The destination already has a shard whose facts occupy exactly
        // the same ids `one_shard_batch` always assigns (symbol/call
        // site/type id 0, evidence ids 0/1), so copying with all-zero
        // offsets collides.
        let dest = store.create_snapshot(1, "t").expect("create dest");
        let other_ctx = store
            .intern_build_context(dest, Language::Cxx, "other", "{}")
            .expect("intern dest ctx");
        let colliding_batch = one_shard_batch(other_ctx, "colliding");
        store
            .ingest_batch(dest, &colliding_batch)
            .expect("ingest colliding");
        let before = store.fact_counts(dest).expect("fact_counts before");

        let target_ctx = store
            .intern_build_context(dest, Language::Cxx, "target", "{}")
            .expect("intern target ctx");
        let mut offsets = FactOffsets::default();
        let err = store
            .copy_shard(source, context, dest, target_ctx, &mut offsets)
            .expect_err("copy_shard must fail on a primary key collision");
        assert!(matches!(err, StoreError::DuplicateFact { .. }));

        let after = store.fact_counts(dest).expect("fact_counts after");
        assert_eq!(
            before, after,
            "a failed copy_shard must not commit any partial rows"
        );
    }
}
