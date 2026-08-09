//! Semantic fact storage: evidence, symbols, relations, call sites, and call
//! targets (plan/codekb.md Phase 2, migration 2 in `migrations.rs`).
//!
//! [`Store::ingest_batch`] writes one [`FactBatch`] atomically: evidence
//! first, then symbols, relations, call sites, and call targets, all inside
//! one `rusqlite` transaction, so a mid-batch failure (most commonly a
//! duplicate fact ID from a misbehaving extractor) leaves the snapshot
//! exactly as it was before the call — the "malformed extractor output
//! cannot corrupt a snapshot" contract (plan/codekb.md Phase 2 acceptance
//! criteria). Ingestion is subject to the same mutability guard as
//! `contexts.rs`: it is rejected once a snapshot leaves the mutable part of
//! the lifecycle.
//!
//! Fact IDs are never re-allocated here: they are stored exactly as the
//! extractor or importer assigned them in the batch. Making those IDs dense
//! and contiguous within a snapshot (when an importer does not already
//! guarantee that) is Phase 5's job (semantic normalization), not this
//! crate's.
//!
//! [`Store::ingest_session`] is the offset-deriving counterpart callers use
//! instead of [`Store::ingest_batch`] when more than one extractor
//! session's batch is ingested into the same snapshot: it shifts `batch`'s
//! ids past whatever that fact family already holds in `snapshot`, deriving
//! that offset from the snapshot's own stored state instead of requiring
//! the caller to track it (see that method's doc comment for the
//! equivalence argument).
//!
//! # Enum-to-`TEXT` encoding
//!
//! Two different techniques are used for the enums stored as `TEXT` columns,
//! matching the split the task called for:
//!
//! * [`SnapshotState`](codekb_schema::SnapshotState) and
//!   [`Language`](codekb_schema::Language) (in `store.rs`/`contexts.rs`) use
//!   an explicit `match`, because there are few variants and the on-disk
//!   vocabulary is worth seeing at a glance.
//! * The larger fact vocabularies here (`SymbolKind`, `RelationKind`,
//!   `DispatchKind`, `FactOrigin`, `SemanticAuthority`, `Visibility`,
//!   `EdgeModality`, `CandidateCompleteness`) go through [`enum_to_text`] /
//!   [`enum_from_text`], which round-trip through `serde_json` instead of a
//!   hand-maintained match table. Every one of these enums serializes to a
//!   bare `snake_case` JSON string (`#[serde(rename_all = "snake_case")]`, no
//!   variant carries data), so this is exactly the wire vocabulary
//!   `docs/semantic-model.md` and the extractor protocol already define —
//!   going through `serde_json` guarantees the on-disk text can never drift
//!   from that vocabulary, which a hand-written match table for eight
//!   variants apiece could.
//!
//! [`Resolution`](codekb_schema::Resolution) is the one exception: its
//! `Unresolved` variant carries a [`ResolutionFailure`], which itself carries
//! an arbitrary `Other(String)` reason. That can't be squeezed into a bare
//! `TEXT` enum tag, so [`resolution_to_sql`]/[`resolution_from_sql`] persist
//! the full `serde_json` encoding of the failure (a JSON string for the fixed
//! reasons, a JSON object for `Other`) in the `failure` column instead.
//!
//! # Prepared-statement caching
//!
//! The seven per-row `insert_*` helpers below (plus the three per-file
//! statements in `contexts.rs`'s `record_file`) each call
//! [`rusqlite::Connection::prepare_cached`] instead of
//! [`rusqlite::Connection::execute`], so a large [`FactBatch`] does not
//! re-parse and re-plan the same `INSERT` SQL text on every row: the first
//! call per statement per connection prepares it, and every later call
//! (including across separate [`Store::ingest_batch`] calls, since the
//! cache lives on the `Connection` behind [`Store`]'s mutex, not on the
//! transaction) reuses the cached `rusqlite_bind`-ready statement. This is a
//! pure performance change: the `INSERT` text, parameter order, and the
//! [`map_duplicate`] error mapping applied to the result are unchanged, so
//! `ingest_batch`'s atomicity and duplicate-detection behavior are identical
//! to the uncached form.
//!
//! `rusqlite`'s statement cache defaults to 16 entries
//! (`STATEMENT_CACHE_DEFAULT_CAPACITY`) per `Connection`. This module and
//! `record_file` together use 10 distinct cached SQL strings (7 fact-table
//! inserts here, plus `record_file`'s existing-row lookup, next-ID query,
//! and insert), all comfortably under that default, so the capacity is left
//! at its default rather than raised via
//! [`rusqlite::Connection::set_prepared_statement_cache_capacity`]. If a
//! future change adds enough additional hot-path statements sharing this
//! connection to approach 16 distinct entries, that capacity should be
//! raised explicitly rather than silently evicting and re-preparing.

use codekb_schema::{
    CallSiteFact, CallSiteId, CallTargetFact, Evidence, EvidenceId, FactBatch, FileId,
    RelationFact, Resolution, ResolutionFailure, SemanticAuthority, SnapshotId, SourceSpan,
    StableSymbolKey, SymbolFact, SymbolId, TypeId,
};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::contexts::{ensure_mutable, language_from_text, language_to_text};
use crate::error::StoreError;
use crate::offsets::{derive_offsets, offset_batch};
use crate::store::{
    Store, build_context_id_to_sql, i64_to_u32, snapshot_id_to_sql, snapshot_state_conn,
    sql_to_build_context_id, sql_to_file_id,
};

/// Counts of rows written by one [`Store::ingest_batch`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IngestStats {
    /// Number of file-table entries inserted.
    pub files: usize,
    /// Number of type-table entries inserted.
    pub types: usize,
    /// Number of symbols inserted.
    pub symbols: usize,
    /// Number of relations inserted.
    pub relations: usize,
    /// Number of call sites inserted.
    pub call_sites: usize,
    /// Number of call targets inserted.
    pub call_targets: usize,
    /// Number of evidence records inserted.
    pub evidence: usize,
}

/// Counts of fact rows currently stored for one snapshot, as reported by
/// [`Store::fact_counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FactCounts {
    /// Number of extractor file-table entries stored.
    pub files: usize,
    /// Number of extractor type-table entries stored.
    pub types: usize,
    /// Number of symbols stored.
    pub symbols: usize,
    /// Number of relations stored.
    pub relations: usize,
    /// Number of call sites stored.
    pub call_sites: usize,
    /// Number of call targets stored.
    pub call_targets: usize,
    /// Number of evidence records stored.
    pub evidence: usize,
}

impl Store {
    /// Atomically ingest `batch` into `snapshot`.
    ///
    /// Inserts evidence, then symbols, then relations, then call sites, then
    /// call targets, all in one transaction. Fact IDs are taken from `batch`
    /// as-is; this method never re-allocates them (see the module docs).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, and [`StoreError::DuplicateFact`] if any fact in
    /// `batch` collides with an existing primary key — in either case
    /// nothing in `batch` is committed. Returns [`StoreError::IdOverflow`] if
    /// a fact ID does not fit its storage width.
    pub fn ingest_batch(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
    ) -> Result<IngestStats, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let stats = ingest_batch_in_tx(&tx, snapshot, batch)?;
        tx.commit()?;
        Ok(stats)
    }

    /// Ingests `batch` into `snapshot` after shifting its ids past whatever
    /// that fact family already holds in `snapshot` -- the offset-management
    /// seam that lets a caller ingest more than one extractor session's
    /// batch into the same snapshot without tracking the offsets itself
    /// (`plan/codekb.md`'s O-3 shard-sharing redesign, commit 1: "move
    /// fact-id offset management from callers into `codekb-store`").
    ///
    /// Before this method existed, a caller ingesting several sessions'
    /// batches into one snapshot (`codekb-cli`'s update orchestration) had
    /// to thread a `crate::offsets::FactOffsets` value through every
    /// [`Store::ingest_batch`] call itself, shifting each batch with
    /// [`crate::offsets::FactOffsets::shift`] before ingesting it.
    /// `ingest_session` does the same shift, but derives the offsets it
    /// needs from `snapshot`'s own stored state
    /// ([`derive_offsets`]) instead of requiring the caller to have
    /// replayed every previous call to arrive at the same numbers.
    ///
    /// # Why deriving offsets from `MAX(id) + 1` is equivalent to the
    /// value a threaded `FactOffsets` would hold
    ///
    /// See [`derive_offsets`]'s own doc comment for the full argument: in
    /// short, every producer of a threaded `FactOffsets` value (`shift`
    /// itself, and [`Store::copy_shard`]'s count-based advance) always
    /// leaves each family's offset at exactly `MAX(id) + 1` over what that
    /// family holds in the snapshot so far, and `FactOffsets::default()`
    /// (all zero) already equals that over an empty snapshot -- so by
    /// induction, the value `derive_offsets` reads directly from
    /// `snapshot`'s rows is, at any point in an update, identical to
    /// whatever a threaded `FactOffsets` would hold at that same point.
    ///
    /// The offsets are derived and `batch` is ingested inside one
    /// transaction (mutability is checked first, inside the same
    /// transaction, exactly as [`Store::ingest_batch`] does): `codekb
    /// update` is already single-writer-per-repository via
    /// `.codekb/update.lock`, so nothing can concurrently add a row to
    /// `snapshot` between the two steps in practice, but keeping them in
    /// one transaction makes that a local, checkable invariant rather than
    /// a fact about a lock this crate cannot see.
    ///
    /// `batch` itself is never mutated: its ids are copied into a shifted
    /// clone before ingestion, so a caller that still holds `batch` after
    /// this call sees its original, unshifted ids (unlike the old
    /// `FactOffsets::shift`-then-`ingest_batch` sequence, which shifted the
    /// caller's own batch in place).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::DuplicateFact`] if any shifted fact
    /// collides with an existing primary key, and [`StoreError::IdOverflow`]
    /// if deriving an offset or shifting an id would not fit its storage
    /// width. In every error case, nothing from `batch` is committed.
    pub fn ingest_session(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
    ) -> Result<IngestStats, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let offsets = derive_offsets(&tx, snapshot)?;
        let mut shifted = batch.clone();
        offset_batch(&mut shifted, &offsets)?;
        let stats = ingest_batch_in_tx(&tx, snapshot, &shifted)?;
        tx.commit()?;
        Ok(stats)
    }

    /// Count the fact rows currently stored for `snapshot`.
    ///
    /// Available regardless of `snapshot`'s lifecycle state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_counts(&self, snapshot: SnapshotId) -> Result<FactCounts, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        Ok(FactCounts {
            files: count_rows(&guard, "fact_files", snapshot_sql)?,
            types: count_rows(&guard, "fact_types", snapshot_sql)?,
            symbols: count_rows(&guard, "symbols", snapshot_sql)?,
            relations: count_rows(&guard, "relations", snapshot_sql)?,
            call_sites: count_rows(&guard, "call_sites", snapshot_sql)?,
            call_targets: count_rows(&guard, "call_targets", snapshot_sql)?,
            evidence: count_rows(&guard, "evidence", snapshot_sql)?,
        })
    }

    /// The extractor file table of `snapshot`, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_files(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<codekb_schema::FileFact>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, relative_path FROM fact_files WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut files = Vec::new();
        for row in rows {
            let (id, relative_path) = row?;
            files.push(codekb_schema::FileFact {
                id: FileId(u32::try_from(id).map_err(|_| {
                    StoreError::Corruption("fact_files.id out of range".to_owned())
                })?),
                relative_path,
            });
        }
        Ok(files)
    }

    /// The extractor type table of `snapshot`, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_types(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<codekb_schema::TypeFact>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, name, symbol_id FROM fact_types WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut types = Vec::new();
        for row in rows {
            let (id, name, symbol_sql) = row?;
            let symbol = match symbol_sql {
                None => None,
                Some(raw) => Some(SymbolId(u32::try_from(raw).map_err(|_| {
                    StoreError::Corruption("fact_types.symbol_id out of range".to_owned())
                })?)),
            };
            types.push(codekb_schema::TypeFact {
                id: TypeId(u32::try_from(id).map_err(|_| {
                    StoreError::Corruption("fact_types.id out of range".to_owned())
                })?),
                name,
                symbol,
            });
        }
        Ok(types)
    }

    /// Look up every symbol in `snapshot` with qualified name `name`.
    ///
    /// More than one symbol may share a qualified name (overloads); results
    /// are ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn symbol_by_qualified_name(
        &self,
        snapshot: SnapshotId,
        name: &str,
    ) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, stable_schema_version, stable_language, stable_package, \
             stable_semantic_path, stable_kind, stable_fingerprint, language, kind, \
             display_name, qualified_name, def_file_id, def_start_line, def_start_col, \
             def_end_line, def_end_col, build_context_id, visibility, evidence_id \
             FROM symbols WHERE snapshot_id = ?1 AND qualified_name = ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql, name], read_symbol_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(symbol_from_row(row?)?);
        }
        Ok(out)
    }

    /// List every call site in `snapshot` whose caller is `caller`, ordered
    /// by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallSiteFact`] (including an unrepresentable
    /// `Resolution`/completeness/failure combination).
    pub fn call_sites_by_caller(
        &self,
        snapshot: SnapshotId,
        caller: SymbolId,
    ) -> Result<Vec<CallSiteFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let caller_sql = symbol_id_to_sql(caller);
        let mut stmt = guard.prepare(
            "SELECT id, caller_id, span_file_id, span_start_line, span_start_col, \
             span_end_line, span_end_col, dispatch, declared_target_id, receiver_type_id, \
             resolution_state, completeness, failure, build_context_id, evidence_id \
             FROM call_sites WHERE snapshot_id = ?1 AND caller_id = ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql, caller_sql], read_call_site_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(call_site_from_row(row?)?);
        }
        Ok(out)
    }

    /// List every call target of `call_site` in `snapshot`, ordered by
    /// target ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallTargetFact`].
    pub fn call_targets_of(
        &self,
        snapshot: SnapshotId,
        call_site: CallSiteId,
    ) -> Result<Vec<CallTargetFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let call_site_sql = call_site_id_to_sql(call_site);
        let mut stmt = guard.prepare(
            "SELECT call_site_id, target_id, modality, evidence_id FROM call_targets \
             WHERE snapshot_id = ?1 AND call_site_id = ?2 ORDER BY target_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql, call_site_sql], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (call_site_id, target_id, modality, evidence_id) = row?;
            out.push(CallTargetFact {
                call_site: sql_to_call_site_id(call_site_id)?,
                target: sql_to_symbol_id(target_id)?,
                modality: enum_from_text(&modality)?,
                evidence: sql_to_evidence_id(evidence_id)?,
            });
        }
        Ok(out)
    }

    /// List every relation in `snapshot` whose subject is `subject`, ordered
    /// by `(kind, object, build_context)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn relations_of(
        &self,
        snapshot: SnapshotId,
        subject: SymbolId,
    ) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let subject_sql = symbol_id_to_sql(subject);
        let mut stmt = guard.prepare(
            "SELECT subject_id, kind, object_id, build_context_id, evidence_id FROM relations \
             WHERE snapshot_id = ?1 AND subject_id = ?2 ORDER BY kind, object_id, build_context_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql, subject_sql], read_relation_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(relation_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every symbol stored in `snapshot`, ordered by ID, regardless of
    /// qualified name.
    ///
    /// Unlike [`Store::symbol_by_qualified_name`], this is not scoped to one
    /// name: it is meant for callers that reconstruct a whole snapshot's
    /// facts (for example, a golden-fixture harness checking store
    /// read-back), not for interactive symbol lookup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn all_symbols(&self, snapshot: SnapshotId) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, stable_schema_version, stable_language, stable_package, \
             stable_semantic_path, stable_kind, stable_fingerprint, language, kind, \
             display_name, qualified_name, def_file_id, def_start_line, def_start_col, \
             def_end_line, def_end_col, build_context_id, visibility, evidence_id \
             FROM symbols WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_symbol_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(symbol_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every relation stored in `snapshot`, ordered by
    /// `(subject, kind, object, build_context)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn all_relations(&self, snapshot: SnapshotId) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT subject_id, kind, object_id, build_context_id, evidence_id FROM relations \
             WHERE snapshot_id = ?1 \
             ORDER BY subject_id, kind, object_id, build_context_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_relation_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(relation_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every call site stored in `snapshot`, ordered by ID, regardless of
    /// caller.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallSiteFact`] (including an unrepresentable
    /// `Resolution`/completeness/failure combination).
    pub fn all_call_sites(&self, snapshot: SnapshotId) -> Result<Vec<CallSiteFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, caller_id, span_file_id, span_start_line, span_start_col, \
             span_end_line, span_end_col, dispatch, declared_target_id, receiver_type_id, \
             resolution_state, completeness, failure, build_context_id, evidence_id \
             FROM call_sites WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_call_site_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(call_site_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every call target stored in `snapshot`, ordered by
    /// `(call_site, target)`, regardless of which call site it belongs to.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallTargetFact`].
    pub fn all_call_targets(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<CallTargetFact>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT call_site_id, target_id, modality, evidence_id FROM call_targets \
             WHERE snapshot_id = ?1 ORDER BY call_site_id, target_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (call_site_id, target_id, modality, evidence_id) = row?;
            out.push(CallTargetFact {
                call_site: sql_to_call_site_id(call_site_id)?,
                target: sql_to_symbol_id(target_id)?,
                modality: enum_from_text(&modality)?,
                evidence: sql_to_evidence_id(evidence_id)?,
            });
        }
        Ok(out)
    }

    /// Every evidence record stored in `snapshot`, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into an [`Evidence`] record.
    pub fn all_evidence(&self, snapshot: SnapshotId) -> Result<Vec<Evidence>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, \
             source_file_id, source_start_line, source_start_col, source_end_line, source_end_col, \
             expansion_file_id, expansion_start_line, expansion_start_col, expansion_end_line, expansion_end_col, \
             origin, extractor_version, build_context_id, semantic_authority \
             FROM evidence WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_evidence_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(evidence_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every symbol stored in `snapshot`, paired with the
    /// [`SemanticAuthority`] recorded on its evidence, ordered by symbol ID.
    ///
    /// A [`SymbolFact`] carries only an [`EvidenceId`]; Phase 5
    /// normalization (`codekb-normalize`) needs each symbol's authority to
    /// pick a stable-key group's canonical representative
    /// (docs/semantic-model.md section 8), so this joins through to
    /// `evidence.semantic_authority` here instead of making every caller of
    /// [`Store::all_symbols`] do it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn symbols_with_authority(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(SymbolFact, SemanticAuthority)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT s.id, s.stable_schema_version, s.stable_language, s.stable_package, \
             s.stable_semantic_path, s.stable_kind, s.stable_fingerprint, s.language, s.kind, \
             s.display_name, s.qualified_name, s.def_file_id, s.def_start_line, s.def_start_col, \
             s.def_end_line, s.def_end_col, s.build_context_id, s.visibility, s.evidence_id, \
             e.semantic_authority \
             FROM symbols s JOIN evidence e \
               ON e.snapshot_id = s.snapshot_id AND e.id = s.evidence_id \
             WHERE s.snapshot_id = ?1 ORDER BY s.id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((read_symbol_row(row)?, row.get::<_, String>(19)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (symbol_row, authority) = row?;
            out.push((symbol_from_row(symbol_row)?, enum_from_text(&authority)?));
        }
        Ok(out)
    }
}

/// Inserts every fact in `batch` into `snapshot`'s fact tables, in an
/// already-open transaction, without opening its own transaction or
/// checking `snapshot`'s mutability -- the body [`Store::ingest_batch`] and
/// [`Store::ingest_session`] share, so mutability is checked exactly once
/// per call and the offset derivation `ingest_session` adds runs inside the
/// same transaction as the insert it justifies (see that method's doc
/// comment).
fn ingest_batch_in_tx(
    tx: &Connection,
    snapshot: SnapshotId,
    batch: &FactBatch,
) -> Result<IngestStats, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;

    for file in &batch.files {
        insert_fact_file(tx, snapshot_sql, snapshot, file)?;
    }
    for ty in &batch.types {
        insert_fact_type(tx, snapshot_sql, snapshot, ty)?;
    }
    for evidence in &batch.evidence {
        insert_evidence(tx, snapshot_sql, snapshot, evidence)?;
    }
    for symbol in &batch.symbols {
        insert_symbol(tx, snapshot_sql, snapshot, symbol)?;
    }
    for relation in &batch.relations {
        insert_relation(tx, snapshot_sql, snapshot, relation)?;
    }
    for call_site in &batch.call_sites {
        insert_call_site(tx, snapshot_sql, snapshot, call_site)?;
    }
    for call_target in &batch.call_targets {
        insert_call_target(tx, snapshot_sql, snapshot, call_target)?;
    }

    Ok(IngestStats {
        files: batch.files.len(),
        types: batch.types.len(),
        symbols: batch.symbols.len(),
        relations: batch.relations.len(),
        call_sites: batch.call_sites.len(),
        call_targets: batch.call_targets.len(),
        evidence: batch.evidence.len(),
    })
}

fn count_rows(
    conn: &Connection,
    table: &'static str,
    snapshot_sql: i64,
) -> Result<usize, StoreError> {
    // `table` is always one of this module's own hardcoded fact-table names
    // (never caller-supplied), so building the statement text with `format!`
    // carries no injection risk; `rusqlite` has no bind-parameter syntax for
    // table identifiers.
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE snapshot_id = ?1");
    let count: i64 = conn.query_row(&sql, params![snapshot_sql], |row| row.get(0))?;
    usize::try_from(count).map_err(|_| StoreError::IdOverflow)
}

/// Runs `result` and maps a primary-key (or other uniqueness) constraint
/// violation to [`StoreError::DuplicateFact`] naming `table`; any other
/// `rusqlite` error is passed through unchanged.
pub(crate) fn map_duplicate(
    result: rusqlite::Result<usize>,
    table: &'static str,
    snapshot: SnapshotId,
) -> Result<(), StoreError> {
    match result {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(StoreError::DuplicateFact { table, snapshot })
        }
        Err(other) => Err(StoreError::Sqlite(other)),
    }
}

fn insert_fact_file(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    file: &codekb_schema::FileFact,
) -> Result<(), StoreError> {
    let id = file_id_to_sql(file.id);
    let mut stmt = tx.prepare_cached(
        "INSERT INTO fact_files (snapshot_id, id, relative_path) VALUES (?1, ?2, ?3)",
    )?;
    map_duplicate(
        stmt.execute(params![snapshot_sql, id, file.relative_path]),
        "fact_files",
        snapshot,
    )
}

fn insert_fact_type(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    ty: &codekb_schema::TypeFact,
) -> Result<(), StoreError> {
    let id = i64::from(ty.id.0);
    let symbol_sql = ty.symbol.map(|s| i64::from(s.0));
    let mut stmt = tx.prepare_cached(
        "INSERT INTO fact_types (snapshot_id, id, name, symbol_id) VALUES (?1, ?2, ?3, ?4)",
    )?;
    map_duplicate(
        stmt.execute(params![snapshot_sql, id, ty.name, symbol_sql]),
        "fact_types",
        snapshot,
    )
}

fn insert_evidence(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    evidence: &Evidence,
) -> Result<(), StoreError> {
    let id = evidence_id_to_sql(evidence.id)?;
    let source = span_to_sql_opt(evidence.source_span.as_ref());
    let expansion = span_to_sql_opt(evidence.expansion_span.as_ref());
    let origin = enum_to_text(&evidence.origin)?;
    let build_context_sql = build_context_id_to_sql(evidence.build_context);
    let semantic_authority = enum_to_text(&evidence.semantic_authority)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO evidence (
            snapshot_id, id,
            source_file_id, source_start_line, source_start_col, source_end_line, source_end_col,
            expansion_file_id, expansion_start_line, expansion_start_col, expansion_end_line, expansion_end_col,
            origin, extractor_version, build_context_id, semantic_authority
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )?;
    map_duplicate(
        stmt.execute(params![
            snapshot_sql,
            id,
            source.0,
            source.1,
            source.2,
            source.3,
            source.4,
            expansion.0,
            expansion.1,
            expansion.2,
            expansion.3,
            expansion.4,
            origin,
            evidence.extractor_version,
            build_context_sql,
            semantic_authority,
        ]),
        "evidence",
        snapshot,
    )
}

fn insert_symbol(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    symbol: &SymbolFact,
) -> Result<(), StoreError> {
    let id = symbol_id_to_sql(symbol.id);
    let stable = &symbol.stable_key;
    let stable_schema_version = i64::from(stable.schema_version);
    let stable_language = language_to_text(stable.language);
    let stable_kind = enum_to_text(&stable.kind)?;
    let stable_fingerprint = format!("{:032x}", stable.signature_fingerprint);
    let language = language_to_text(symbol.language);
    let kind = enum_to_text(&symbol.kind)?;
    let definition = span_to_sql_opt(symbol.definition.as_ref());
    let build_context_sql = build_context_id_to_sql(symbol.build_context);
    let visibility = enum_to_text(&symbol.visibility)?;
    let evidence_sql = evidence_id_to_sql(symbol.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO symbols (
            snapshot_id, id,
            stable_schema_version, stable_language, stable_package, stable_semantic_path,
            stable_kind, stable_fingerprint,
            language, kind, display_name, qualified_name,
            def_file_id, def_start_line, def_start_col, def_end_line, def_end_col,
            build_context_id, visibility, evidence_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
    )?;
    map_duplicate(
        stmt.execute(params![
            snapshot_sql,
            id,
            stable_schema_version,
            stable_language,
            stable.package_or_crate,
            stable.semantic_path,
            stable_kind,
            stable_fingerprint,
            language,
            kind,
            symbol.display_name,
            symbol.qualified_name,
            definition.0,
            definition.1,
            definition.2,
            definition.3,
            definition.4,
            build_context_sql,
            visibility,
            evidence_sql,
        ]),
        "symbols",
        snapshot,
    )
}

fn insert_relation(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    relation: &RelationFact,
) -> Result<(), StoreError> {
    let subject = symbol_id_to_sql(relation.subject);
    let kind = enum_to_text(&relation.kind)?;
    let object = symbol_id_to_sql(relation.object);
    let build_context_sql = build_context_id_to_sql(relation.build_context);
    let evidence_sql = evidence_id_to_sql(relation.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO relations (snapshot_id, subject_id, kind, object_id, build_context_id, evidence_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    map_duplicate(
        stmt.execute(params![
            snapshot_sql,
            subject,
            kind,
            object,
            build_context_sql,
            evidence_sql
        ]),
        "relations",
        snapshot,
    )
}

fn insert_call_site(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    call_site: &CallSiteFact,
) -> Result<(), StoreError> {
    let id = call_site_id_to_sql(call_site.id);
    let caller = symbol_id_to_sql(call_site.caller);
    let span = span_to_sql(&call_site.span);
    let dispatch = enum_to_text(&call_site.dispatch)?;
    let declared_target = call_site.declared_target.map(symbol_id_to_sql);
    let receiver_type = call_site.receiver_type.map(type_id_to_sql);
    let (resolution_state, completeness, failure) = resolution_to_sql(&call_site.resolution)?;
    let build_context_sql = build_context_id_to_sql(call_site.build_context);
    let evidence_sql = evidence_id_to_sql(call_site.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO call_sites (
            snapshot_id, id, caller_id,
            span_file_id, span_start_line, span_start_col, span_end_line, span_end_col,
            dispatch, declared_target_id, receiver_type_id,
            resolution_state, completeness, failure,
            build_context_id, evidence_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )?;
    map_duplicate(
        stmt.execute(params![
            snapshot_sql,
            id,
            caller,
            span.0,
            span.1,
            span.2,
            span.3,
            span.4,
            dispatch,
            declared_target,
            receiver_type,
            resolution_state,
            completeness,
            failure,
            build_context_sql,
            evidence_sql,
        ]),
        "call_sites",
        snapshot,
    )
}

fn insert_call_target(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    call_target: &CallTargetFact,
) -> Result<(), StoreError> {
    let call_site = call_site_id_to_sql(call_target.call_site);
    let target = symbol_id_to_sql(call_target.target);
    let modality = enum_to_text(&call_target.modality)?;
    let evidence_sql = evidence_id_to_sql(call_target.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO call_targets (snapshot_id, call_site_id, target_id, modality, evidence_id) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    map_duplicate(
        stmt.execute(params![
            snapshot_sql,
            call_site,
            target,
            modality,
            evidence_sql
        ]),
        "call_targets",
        snapshot,
    )
}

/// Encodes `Resolution` as `(resolution_state, completeness, failure)`.
fn resolution_to_sql(
    resolution: &Resolution,
) -> Result<(&'static str, Option<String>, Option<String>), StoreError> {
    match resolution {
        Resolution::Exact => Ok(("exact", None, None)),
        Resolution::CandidateSet(completeness) => {
            Ok(("candidate_set", Some(enum_to_text(completeness)?), None))
        }
        Resolution::Unresolved(failure) => {
            let encoded = serde_json::to_string(failure).map_err(|source| {
                StoreError::Corruption(format!("failed to encode resolution failure: {source}"))
            })?;
            Ok(("unresolved", None, Some(encoded)))
        }
    }
}

/// Reconstructs `Resolution` from `(resolution_state, completeness, failure)`,
/// rejecting any combination that is not one of the three representable
/// shapes (for example `candidate_set` with a `NULL` completeness) as
/// [`StoreError::Corruption`].
fn resolution_from_sql(
    state: &str,
    completeness: Option<String>,
    failure: Option<String>,
) -> Result<Resolution, StoreError> {
    match state {
        "exact" => {
            if completeness.is_some() || failure.is_some() {
                return Err(StoreError::Corruption(
                    "exact resolution must not carry a completeness or failure".to_owned(),
                ));
            }
            Ok(Resolution::Exact)
        }
        "candidate_set" => {
            if failure.is_some() {
                return Err(StoreError::Corruption(
                    "candidate_set resolution must not carry a failure".to_owned(),
                ));
            }
            let completeness = completeness.ok_or_else(|| {
                StoreError::Corruption("candidate_set resolution missing completeness".to_owned())
            })?;
            Ok(Resolution::CandidateSet(enum_from_text(&completeness)?))
        }
        "unresolved" => {
            if completeness.is_some() {
                return Err(StoreError::Corruption(
                    "unresolved resolution must not carry a completeness".to_owned(),
                ));
            }
            let failure = failure.ok_or_else(|| {
                StoreError::Corruption("unresolved resolution missing failure".to_owned())
            })?;
            let failure: ResolutionFailure = serde_json::from_str(&failure).map_err(|source| {
                StoreError::Corruption(format!("invalid resolution failure encoding: {source}"))
            })?;
            Ok(Resolution::Unresolved(failure))
        }
        other => Err(StoreError::Corruption(format!(
            "unrecognized resolution_state {other:?}"
        ))),
    }
}

/// Raw columns of one `symbols` row, read before the fallible conversion
/// into a [`SymbolFact`] in [`symbol_from_row`].
struct SymbolRow {
    id: i64,
    stable_schema_version: i64,
    stable_language: String,
    stable_package: String,
    stable_semantic_path: String,
    stable_kind: String,
    stable_fingerprint: String,
    language: String,
    kind: String,
    display_name: String,
    qualified_name: String,
    def_file_id: Option<i64>,
    def_start_line: Option<i64>,
    def_start_col: Option<i64>,
    def_end_line: Option<i64>,
    def_end_col: Option<i64>,
    build_context_id: i64,
    visibility: String,
    evidence_id: i64,
}

fn read_symbol_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolRow> {
    Ok(SymbolRow {
        id: row.get(0)?,
        stable_schema_version: row.get(1)?,
        stable_language: row.get(2)?,
        stable_package: row.get(3)?,
        stable_semantic_path: row.get(4)?,
        stable_kind: row.get(5)?,
        stable_fingerprint: row.get(6)?,
        language: row.get(7)?,
        kind: row.get(8)?,
        display_name: row.get(9)?,
        qualified_name: row.get(10)?,
        def_file_id: row.get(11)?,
        def_start_line: row.get(12)?,
        def_start_col: row.get(13)?,
        def_end_line: row.get(14)?,
        def_end_col: row.get(15)?,
        build_context_id: row.get(16)?,
        visibility: row.get(17)?,
        evidence_id: row.get(18)?,
    })
}

fn symbol_from_row(row: SymbolRow) -> Result<SymbolFact, StoreError> {
    let stable_key = StableSymbolKey {
        schema_version: i64_to_u32(row.stable_schema_version)?,
        language: language_from_text(&row.stable_language)?,
        package_or_crate: row.stable_package,
        semantic_path: row.stable_semantic_path,
        kind: enum_from_text(&row.stable_kind)?,
        signature_fingerprint: u128::from_str_radix(&row.stable_fingerprint, 16).map_err(|_| {
            StoreError::Corruption(format!(
                "invalid stable fingerprint hex: {:?}",
                row.stable_fingerprint
            ))
        })?,
    };
    let definition = sql_to_span_opt(
        row.def_file_id,
        row.def_start_line,
        row.def_start_col,
        row.def_end_line,
        row.def_end_col,
    )?;
    Ok(SymbolFact {
        id: sql_to_symbol_id(row.id)?,
        stable_key,
        language: language_from_text(&row.language)?,
        kind: enum_from_text(&row.kind)?,
        display_name: row.display_name,
        qualified_name: row.qualified_name,
        definition,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        visibility: enum_from_text(&row.visibility)?,
        evidence: sql_to_evidence_id(row.evidence_id)?,
    })
}

/// Raw columns of one `call_sites` row, read before the fallible conversion
/// into a [`CallSiteFact`] in [`call_site_from_row`].
struct CallSiteRow {
    id: i64,
    caller_id: i64,
    span_file_id: i64,
    span_start_line: i64,
    span_start_col: i64,
    span_end_line: i64,
    span_end_col: i64,
    dispatch: String,
    declared_target_id: Option<i64>,
    receiver_type_id: Option<i64>,
    resolution_state: String,
    completeness: Option<String>,
    failure: Option<String>,
    build_context_id: i64,
    evidence_id: i64,
}

fn read_call_site_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CallSiteRow> {
    Ok(CallSiteRow {
        id: row.get(0)?,
        caller_id: row.get(1)?,
        span_file_id: row.get(2)?,
        span_start_line: row.get(3)?,
        span_start_col: row.get(4)?,
        span_end_line: row.get(5)?,
        span_end_col: row.get(6)?,
        dispatch: row.get(7)?,
        declared_target_id: row.get(8)?,
        receiver_type_id: row.get(9)?,
        resolution_state: row.get(10)?,
        completeness: row.get(11)?,
        failure: row.get(12)?,
        build_context_id: row.get(13)?,
        evidence_id: row.get(14)?,
    })
}

fn call_site_from_row(row: CallSiteRow) -> Result<CallSiteFact, StoreError> {
    let span = SourceSpan {
        file: sql_to_file_id(row.span_file_id)?,
        start_line: i64_to_u32(row.span_start_line)?,
        start_col: i64_to_u32(row.span_start_col)?,
        end_line: i64_to_u32(row.span_end_line)?,
        end_col: i64_to_u32(row.span_end_col)?,
    };
    let declared_target = row.declared_target_id.map(sql_to_symbol_id).transpose()?;
    let receiver_type = row.receiver_type_id.map(sql_to_type_id).transpose()?;
    let resolution = resolution_from_sql(&row.resolution_state, row.completeness, row.failure)?;
    Ok(CallSiteFact {
        id: sql_to_call_site_id(row.id)?,
        caller: sql_to_symbol_id(row.caller_id)?,
        span,
        dispatch: enum_from_text(&row.dispatch)?,
        declared_target,
        receiver_type,
        resolution,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        evidence: sql_to_evidence_id(row.evidence_id)?,
    })
}

/// Raw columns of one `relations` row, read before the fallible conversion
/// into a [`RelationFact`] in [`relation_from_row`].
type RelationRow = (i64, String, i64, i64, i64);

fn read_relation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RelationRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn relation_from_row(row: RelationRow) -> Result<RelationFact, StoreError> {
    let (subject_id, kind, object_id, build_context_id, evidence_id) = row;
    Ok(RelationFact {
        subject: sql_to_symbol_id(subject_id)?,
        kind: enum_from_text(&kind)?,
        object: sql_to_symbol_id(object_id)?,
        build_context: sql_to_build_context_id(build_context_id)?,
        evidence: sql_to_evidence_id(evidence_id)?,
    })
}

/// Raw columns of one `evidence` row, read before the fallible conversion
/// into an [`Evidence`] record in [`evidence_from_row`].
struct EvidenceRow {
    id: i64,
    source_file_id: Option<i64>,
    source_start_line: Option<i64>,
    source_start_col: Option<i64>,
    source_end_line: Option<i64>,
    source_end_col: Option<i64>,
    expansion_file_id: Option<i64>,
    expansion_start_line: Option<i64>,
    expansion_start_col: Option<i64>,
    expansion_end_line: Option<i64>,
    expansion_end_col: Option<i64>,
    origin: String,
    extractor_version: String,
    build_context_id: i64,
    semantic_authority: String,
}

fn read_evidence_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EvidenceRow> {
    Ok(EvidenceRow {
        id: row.get(0)?,
        source_file_id: row.get(1)?,
        source_start_line: row.get(2)?,
        source_start_col: row.get(3)?,
        source_end_line: row.get(4)?,
        source_end_col: row.get(5)?,
        expansion_file_id: row.get(6)?,
        expansion_start_line: row.get(7)?,
        expansion_start_col: row.get(8)?,
        expansion_end_line: row.get(9)?,
        expansion_end_col: row.get(10)?,
        origin: row.get(11)?,
        extractor_version: row.get(12)?,
        build_context_id: row.get(13)?,
        semantic_authority: row.get(14)?,
    })
}

fn evidence_from_row(row: EvidenceRow) -> Result<Evidence, StoreError> {
    let source_span = sql_to_span_opt(
        row.source_file_id,
        row.source_start_line,
        row.source_start_col,
        row.source_end_line,
        row.source_end_col,
    )?;
    let expansion_span = sql_to_span_opt(
        row.expansion_file_id,
        row.expansion_start_line,
        row.expansion_start_col,
        row.expansion_end_line,
        row.expansion_end_col,
    )?;
    Ok(Evidence {
        id: sql_to_evidence_id(row.id)?,
        source_span,
        expansion_span,
        origin: enum_from_text(&row.origin)?,
        extractor_version: row.extractor_version,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        semantic_authority: enum_from_text(&row.semantic_authority)?,
    })
}

/// Columns of a nullable `SourceSpan` group: `(file, start_line, start_col,
/// end_line, end_col)`, all `Some` or all `None` together.
type NullableSpanCols = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Encodes a `SourceSpan` group as `(file, start_line, start_col, end_line,
/// end_col)` in `i64`, or all-`None` when there is no span.
fn span_to_sql_opt(span: Option<&SourceSpan>) -> NullableSpanCols {
    match span {
        Some(span) => {
            let (file, start_line, start_col, end_line, end_col) = span_to_sql(span);
            (
                Some(file),
                Some(start_line),
                Some(start_col),
                Some(end_line),
                Some(end_col),
            )
        }
        None => (None, None, None, None, None),
    }
}

fn span_to_sql(span: &SourceSpan) -> (i64, i64, i64, i64, i64) {
    (
        file_id_to_sql(span.file),
        i64::from(span.start_line),
        i64::from(span.start_col),
        i64::from(span.end_line),
        i64::from(span.end_col),
    )
}

/// Reconstructs an optional `SourceSpan` from a nullable column group.
///
/// The five columns must be either all `NULL` (no span) or all populated (a
/// span); any other combination is [`StoreError::Corruption`].
fn sql_to_span_opt(
    file: Option<i64>,
    start_line: Option<i64>,
    start_col: Option<i64>,
    end_line: Option<i64>,
    end_col: Option<i64>,
) -> Result<Option<SourceSpan>, StoreError> {
    match (file, start_line, start_col, end_line, end_col) {
        (None, None, None, None, None) => Ok(None),
        (Some(file), Some(start_line), Some(start_col), Some(end_line), Some(end_col)) => {
            Ok(Some(SourceSpan {
                file: sql_to_file_id(file)?,
                start_line: i64_to_u32(start_line)?,
                start_col: i64_to_u32(start_col)?,
                end_line: i64_to_u32(end_line)?,
                end_col: i64_to_u32(end_col)?,
            }))
        }
        _ => Err(StoreError::Corruption(
            "inconsistent nullable source span column group".to_owned(),
        )),
    }
}

/// Serializes a fact enum whose `serde` representation is always a bare
/// `snake_case` string (see the module docs) to the `TEXT` stored in a fact
/// table column.
pub(crate) fn enum_to_text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => Ok(text),
        Ok(other) => Err(StoreError::Corruption(format!(
            "expected enum to serialize as a JSON string, got {other:?}"
        ))),
        Err(source) => Err(StoreError::Corruption(format!(
            "failed to serialize enum value: {source}"
        ))),
    }
}

/// Inverse of [`enum_to_text`]: unrecognized text is
/// [`StoreError::Corruption`] rather than a panic, so a hand-edited or
/// otherwise corrupted database row is reported instead of crashing the
/// read.
pub(crate) fn enum_from_text<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .map_err(|_| StoreError::Corruption(format!("unrecognized enum value {text:?}")))
}

pub(crate) fn file_id_to_sql(id: FileId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn symbol_id_to_sql(id: SymbolId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn sql_to_symbol_id(value: i64) -> Result<SymbolId, StoreError> {
    i64_to_u32(value).map(SymbolId)
}

pub(crate) fn call_site_id_to_sql(id: CallSiteId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn sql_to_call_site_id(value: i64) -> Result<CallSiteId, StoreError> {
    i64_to_u32(value).map(CallSiteId)
}

fn type_id_to_sql(id: TypeId) -> i64 {
    i64::from(id.0)
}

fn sql_to_type_id(value: i64) -> Result<TypeId, StoreError> {
    i64_to_u32(value).map(TypeId)
}

fn evidence_id_to_sql(id: EvidenceId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::IdOverflow)
}

fn sql_to_evidence_id(value: i64) -> Result<EvidenceId, StoreError> {
    u64::try_from(value)
        .map(EvidenceId)
        .map_err(|_| StoreError::IdOverflow)
}
