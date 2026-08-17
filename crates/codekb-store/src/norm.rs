//! Phase 5 normalization tables: `norm_symbols` and `norm_files` (migration 5
//! in `migrations.rs`; `norm_symbols` restructured, and the third table this
//! module used to own -- `norm_symbol_map` -- eliminated outright, by
//! migration 11).
//!
//! This module owns only the SQL: reading and writing the `norm_*` tables
//! through typed [`Store`] methods. The *logic* that decides which session
//! symbols share a stable key, which one is canonical, and which
//! extractor-local file matches which snapshot file lives in the
//! `codekb-normalize` crate (plan/codekb.md Phase 5), which calls
//! [`Store::write_normalization`] with its results. Keeping the split this
//! way mirrors `facts.rs`'s relationship to the extractors that decide
//! *what* facts to ingest: this crate never decides fact content, only
//! stores it durably and atomically.
//!
//! [`Store::write_normalization`] requires `snapshot` to be exactly in the
//! `Normalizing` lifecycle state (not merely "some mutable state", unlike
//! [`crate::contexts::ensure_mutable`]'s guard on build contexts/files/
//! extractor runs): normalization output belongs to one specific pipeline
//! step, and accepting it from `Creating`, `Extracting`, or `Validating`
//! would let a caller record it before the facts it summarizes are even
//! fully ingested, or after the snapshot has moved on.
//!
//! # Symbol -> norm mappings are derived, not materialized
//!
//! Migration 11 (plan/codekb.md item 7 follow-on) dropped `norm_symbol_map`
//! entirely: on the Autoware index it held 4,561,573 rows -- one per session
//! symbol -- that were fully rewritten on every `codekb update`, yet every
//! one of those rows said nothing [`Store::all_symbols`]'s own
//! `stable_key_id` column and `norm_symbols.stable_key_id` didn't already
//! say together. [`Store::norm_id_of`], [`Store::session_symbols_of`], and
//! [`Store::all_norm_symbol_map`] below now answer the exact same questions
//! by joining `symbols.stable_key_id` to `norm_symbols.stable_key_id`
//! (through the `UNIQUE (snapshot_id, stable_key_id)` index migration 11
//! gave `norm_symbols`) instead of reading a materialized row. This is why
//! [`Store::write_normalization`] no longer takes a `symbol_map` parameter
//! at all: once every [`NormSymbol`] row names its group's stable key, the
//! mapping from any session symbol to its norm id already follows from that
//! symbol's own `stable_key_id`, with nothing further to write.

use std::collections::HashMap;

use codekb_schema::{
    FileId, SemanticAuthority, SnapshotId, SnapshotState, StableSymbolKey, SymbolId, SymbolKind,
};
use rusqlite::{Connection, OptionalExtension, named_params, params};

use crate::contexts::language_from_text;
use crate::error::StoreError;
use crate::facts::{
    enum_from_text, enum_to_text, file_id_to_sql, locate_symbol, lookup_stable_key_id,
    map_duplicate, offset_i64, shard_symbol_stable_keys_conn, snapshot_shard_entries,
    sql_to_symbol_id, stable_key_tuple, symbol_id_to_sql,
};
use crate::store::{Store, i64_to_u32, snapshot_id_to_sql, snapshot_state_conn, sql_to_file_id};

/// Rejects `snapshot` unless it is exactly `Normalizing` (see this module's
/// doc comment for why that is stricter than [`crate::contexts::ensure_mutable`]).
///
/// `pub(crate)` so `widen.rs`'s Part 3 overlay writes ([`Store::write_widened_call_targets`],
/// [`Store::write_effective_completeness`]) share this exact guard with
/// [`Store::write_normalization`] instead of duplicating it.
pub(crate) fn ensure_normalizing(
    conn: &Connection,
    snapshot: SnapshotId,
) -> Result<(), StoreError> {
    let state = snapshot_state_conn(conn, snapshot)?;
    if state != SnapshotState::Normalizing {
        return Err(StoreError::NotNormalizing { snapshot, state });
    }
    Ok(())
}

/// One normalized (stable-key) symbol identity: a row of `norm_symbols`.
///
/// Used both to write normalization output
/// ([`Store::write_normalization`]) and to read it back
/// ([`Store::norm_symbols`]) -- the two are the same shape, so one type
/// serves both directions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormSymbol {
    /// Dense norm ID, `0`-based per snapshot.
    pub id: u32,
    /// The stable key every member of this group shares.
    pub stable_key: StableSymbolKey,
    /// Display name of the canonical representative.
    pub display_name: String,
    /// Qualified name of the canonical representative.
    pub qualified_name: String,
    /// [`SymbolKind`] of the canonical representative (mirrors
    /// [`codekb_schema::SymbolFact::kind`]). This is measured to diverge from
    /// `stable_key.kind` for real extractor output, not just "in principle":
    /// plan item 7's interning work found 100 of 109,746 stable keys (the
    /// Autoware `src/core` snapshot) whose session symbols carry more than
    /// one distinct `qualified_name`, `display_name`, `kind`, or `language`.
    /// That divergence is exactly why those four columns stay per-symbol
    /// (interned individually in `codekb-store`'s `symbols` table) rather
    /// than folded into the shared `stable_keys` row.
    pub kind: SymbolKind,
    /// The session symbol chosen to represent this group.
    pub canonical_symbol_id: SymbolId,
    /// [`SemanticAuthority`] of the canonical representative.
    pub authority: SemanticAuthority,
    /// How many session symbols share this stable key.
    pub representative_count: u32,
    /// Whether the group contained a member with strictly lower
    /// [`SemanticAuthority`] than the canonical representative.
    pub corroborated_by_lower_authority: bool,
}

impl Store {
    /// Atomically writes Phase 5 normalization output for `snapshot`: every
    /// [`NormSymbol`] row and the extractor-local-file-to-snapshot-file
    /// reconciliation map.
    ///
    /// Unlike before migration 11, there is no separate symbol-to-norm-id
    /// map to write: each [`NormSymbol::stable_key`] resolves to the
    /// `stable_keys.id` every session symbol sharing that key already
    /// carries (this module's own doc comment), so writing the group's
    /// identity row is the only write normalization needs -- the mapping
    /// from any session symbol to its norm id is derived at read time by
    /// [`Store::norm_id_of`]/[`Store::session_symbols_of`]/
    /// [`Store::all_norm_symbol_map`] instead. `file_map` pairs a
    /// (post-offset) extractor-local file ID (`FactBatch::files`' `FileId`
    /// space) with the reconciled snapshot `files`-table [`FileId`], or
    /// `None` when no snapshot file matched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotNormalizing`] if `snapshot` is not
    /// currently `Normalizing`, [`StoreError::DuplicateFact`] if any row
    /// collides with an existing primary key or the `norm_symbols` stable-
    /// key uniqueness constraint (in either case nothing is committed),
    /// [`StoreError::IdOverflow`] if an ID does not fit its storage width,
    /// and [`StoreError::Corruption`] if a [`NormSymbol::stable_key`] names
    /// a key that was never interned into `stable_keys` -- normalization
    /// only ever reads back stable keys `codekb-store` already interned
    /// during ingest, so a miss here is an internal invariant violation, not
    /// something this write path should silently repair by interning a new
    /// key of its own.
    pub fn write_normalization(
        &self,
        snapshot: SnapshotId,
        symbols: &[NormSymbol],
        file_map: &[(FileId, Option<FileId>)],
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_normalizing(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        for symbol in symbols {
            insert_norm_symbol(&tx, snapshot_sql, snapshot, symbol)?;
        }
        for (fact_file_id, file_id) in file_map {
            insert_norm_file(&tx, snapshot_sql, snapshot, *fact_file_id, *file_id)?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Every normalized symbol identity stored in `snapshot`, ordered by
    /// [`NormSymbol::id`].
    ///
    /// Reconstructs each row's [`NormSymbol::stable_key`] with one `CROSS
    /// JOIN` to `stable_keys` through `norm_symbols.stable_key_id`
    /// (migration 11) -- byte-identical to what used to be stored directly
    /// on `norm_symbols`, since `stable_key_tuple` (`facts.rs`) writes
    /// `stable_keys` with the exact same encoders (`language_to_text`,
    /// `enum_to_text`, `format!("{:032x}", ...)`) the private
    /// `insert_norm_symbol` uses to resolve a key to its id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn norm_symbols(&self, snapshot: SnapshotId) -> Result<Vec<NormSymbol>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT n.id, sk.schema_version, sk.language, sk.package, sk.semantic_path, \
             sk.kind, sk.fingerprint, n.display_name, n.qualified_name, n.kind, \
             n.canonical_symbol_id, n.authority, n.representative_count, \
             n.corroborated_by_lower_authority \
             FROM norm_symbols n CROSS JOIN stable_keys sk ON sk.id = n.stable_key_id \
             WHERE n.snapshot_id = ?1 ORDER BY n.id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_norm_symbol_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(norm_symbol_from_row(row?)?);
        }
        Ok(out)
    }

    /// The small `(stable_key_id -> norm_id)` map every session symbol's
    /// norm id is derived from (this module's own doc comment) -- the exact
    /// map [`Store::all_norm_symbol_map`] builds as a private local variable
    /// before translating every session symbol's *virtual* id through it.
    ///
    /// Exposed as its own method (plan/codekb.md item 43 Stage 6c) so a
    /// caller that already has its own per-distinct-physical-shard local id
    /// (via [`Store::shard_symbol_stable_keys`], typically fed through
    /// [`Store::build_symbol_norm_resolver`] or resolved directly against a
    /// local `stable_key_id`) can translate it to a norm id without paying
    /// for [`Store::all_norm_symbol_map`]'s per-*registration* virtual-id
    /// scan -- on a snapshot with widely-shared header BLOCK shards, that
    /// scan's cost is the snapshot's synthesized session count, which can be
    /// orders of magnitude larger than this map's own size (bounded by the
    /// number of distinct norm symbols).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored id does not fit its storage
    /// width.
    pub fn stable_key_norm_map(
        &self,
        snapshot: SnapshotId,
    ) -> Result<HashMap<u32, u32>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt =
            guard.prepare("SELECT stable_key_id, id FROM norm_symbols WHERE snapshot_id = ?1")?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (stable_key_id, norm_id) = row?;
            map.insert(i64_to_u32(stable_key_id)?, i64_to_u32(norm_id)?);
        }
        Ok(map)
    }

    /// The norm ID `symbol` was mapped to in `snapshot`, if normalization
    /// has run and included it.
    ///
    /// Derived, not a materialized-row lookup (this module's own doc
    /// comment): locates `symbol`'s shard and shard-local id, then joins
    /// that one row's `stable_key_id` straight into `norm_symbols` via the
    /// `UNIQUE (snapshot_id, stable_key_id)` index migration 11 gave it --
    /// a pure index-probe chain, not a scan.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored norm ID does not fit its
    /// storage width.
    pub fn norm_id_of(
        &self,
        snapshot: SnapshotId,
        symbol: SymbolId,
    ) -> Result<Option<u32>, StoreError> {
        let guard = self.lock()?;
        let Some((shard, local_id)) = locate_symbol(&guard, snapshot, symbol)? else {
            return Ok(None);
        };
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let norm_id: Option<i64> = guard
            .query_row(
                "SELECT ns.id FROM symbols s \
                 CROSS JOIN norm_symbols ns \
                     ON ns.stable_key_id = s.stable_key_id AND ns.snapshot_id = ?1 \
                 WHERE s.shard_id = ?2 AND s.id = ?3",
                params![snapshot_sql, shard.shard_id, local_id],
                |row| row.get(0),
            )
            .optional()?;
        norm_id.map(i64_to_u32).transpose()
    }

    /// Every session [`SymbolId`] mapped to `norm_id` in `snapshot`,
    /// ordered by ID.
    ///
    /// Derived, not a materialized-row lookup: resolves `norm_id`'s own
    /// `stable_key_id`, then scans `symbols` per shard (in
    /// the private `snapshot_shard_entries`'s ascending-offset order, which yields
    /// ascending virtual ids -- see [`Store::all_norm_symbol_map`]'s doc
    /// comment) for every session symbol carrying that same `stable_key_id`.
    /// This module deliberately does not add an index on
    /// `symbols(stable_key_id)` for this scan: measured at ~66MB on the
    /// Autoware index, adding one back would hand back roughly half of
    /// plan/codekb.md item 7's own interning savings for a reader with zero
    /// production callers (this method is exercised by tests only). `norm_id`
    /// naming no known norm row is treated as "no members", not an error --
    /// consistent with `norm_id_of`'s "unknown id" convention.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored symbol ID does not fit its
    /// storage width.
    pub fn session_symbols_of(
        &self,
        snapshot: SnapshotId,
        norm_id: u32,
    ) -> Result<Vec<SymbolId>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let norm_id_sql = i64::from(norm_id);
        let stable_key_id: Option<i64> = guard
            .query_row(
                "SELECT stable_key_id FROM norm_symbols WHERE snapshot_id = ?1 AND id = ?2",
                params![snapshot_sql, norm_id_sql],
                |row| row.get(0),
            )
            .optional()?;
        let Some(stable_key_id) = stable_key_id else {
            return Ok(Vec::new());
        };

        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(
            "SELECT id + :off FROM symbols WHERE shard_id = :shard AND stable_key_id = :key \
             ORDER BY id",
        )?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":off": shard.symbol_offset,
                    ":key": stable_key_id,
                },
                |row| row.get::<_, i64>(0),
            )?;
            for row in rows {
                out.push(sql_to_symbol_id(row?)?);
            }
        }
        Ok(out)
    }

    /// Every session-symbol-to-norm-id mapping recorded in `snapshot`, as
    /// `(symbol_id, norm_id)` pairs ordered by `symbol_id`.
    ///
    /// Unlike [`Store::norm_id_of`] (one session symbol at a time) or
    /// [`Store::session_symbols_of`] (one norm id's members at a time), this
    /// reads the whole map in a single call. Derived: loads the (small,
    /// ~110k on the Autoware index) `stable_key_id -> norm_id` map from
    /// `norm_symbols` once, then scans `symbols` per shard (in the private
    /// `snapshot_shard_entries`'s ascending-offset order, so the result
    /// comes out ordered by ascending virtual id, matching what the old
    /// materialized table's own `ORDER BY symbol_id` produced) translating
    /// each row's `stable_key_id` through that map -- measured at 0.52s on
    /// the Autoware index, against 0.35s for the old direct table scan it
    /// replaced, an acceptable trade for eliminating the table's 4.56
    /// million rewritten rows on every `codekb update`. A session symbol
    /// whose `stable_key_id` has no `norm_symbols` row (normalization has
    /// not run yet, or does not cover this snapshot) is simply omitted, not
    /// an error -- exactly like the old table's absence of a row for it.
    ///
    /// **Memory warning**: the per-shard scan above iterates
    /// `snapshot_shard_entries` -- one entry per REGISTRATION, not one per
    /// physical shard -- so this materializes one `(symbol_id, norm_id)`
    /// pair per SYNTHESIZED session (the 4.56-million-row Autoware
    /// measurement above predates plan/codekb.md item 43's shard sharing,
    /// where the physical-to-synthesized ratio can be much larger).
    /// Superseded for production use by `codekb-query`'s `SymbolNormResolver`
    /// (per-shard norm vectors plus registration binary search, O(physical
    /// symbols + registrations) memory, plan/codekb.md item 43 Stage 6d) and
    /// `codekb-logic`/`-graph`'s norm-keyed physical scans (Stage 6c); kept
    /// only as a cross-crate equivalence oracle for tests, never called from
    /// production code (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored ID does not fit its storage
    /// width.
    pub fn all_norm_symbol_map(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(SymbolId, u32)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let mut key_to_norm: HashMap<i64, i64> = HashMap::new();
        {
            let mut stmt = guard
                .prepare("SELECT stable_key_id, id FROM norm_symbols WHERE snapshot_id = ?1")?;
            let rows = stmt.query_map(params![snapshot_sql], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (stable_key_id, norm_id) = row?;
                key_to_norm.insert(stable_key_id, norm_id);
            }
        }

        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            for (local_symbol_id, stable_key_id) in
                shard_symbol_stable_keys_conn(&guard, shard.shard_id)?
            {
                if let Some(&norm_id) = key_to_norm.get(&stable_key_id) {
                    let symbol_id = offset_i64(local_symbol_id, shard.symbol_offset)?;
                    out.push((sql_to_symbol_id(symbol_id)?, i64_to_u32(norm_id)?));
                }
            }
        }
        Ok(out)
    }

    /// Every extractor-local-file-to-snapshot-file reconciliation recorded
    /// in `snapshot`, as `(fact_file_id, file_id)` pairs ordered by
    /// `fact_file_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored file ID does not fit its
    /// storage width.
    pub fn norm_files(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(FileId, Option<FileId>)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT fact_file_id, file_id FROM norm_files \
             WHERE snapshot_id = ?1 ORDER BY fact_file_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (fact_file_id, file_id) = row?;
            out.push((
                sql_to_file_id(fact_file_id)?,
                file_id.map(sql_to_file_id).transpose()?,
            ));
        }
        Ok(out)
    }
}

/// Writes one `norm_symbols` row, resolving `row.stable_key` to its
/// `stable_keys.id` via [`lookup_stable_key_id`] -- a read-only lookup, not
/// [`crate::facts::insert_or_lookup_stable_key`]'s intern-or-create: a
/// [`NormSymbol`] passed to [`Store::write_normalization`] names a key that
/// `codekb-store` already interned when the session symbols it groups were
/// ingested, so a miss here means that invariant was violated somewhere
/// upstream, not that this write should paper over it by minting a new
/// `stable_keys` row of its own.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure, and
/// [`StoreError::Corruption`] if `row.stable_key` was never interned.
fn insert_norm_symbol(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    row: &NormSymbol,
) -> Result<(), StoreError> {
    let id = i64::from(row.id);
    let tuple = stable_key_tuple(&row.stable_key)?;
    let stable_key_id = lookup_stable_key_id(tx, &tuple)?.ok_or_else(|| {
        StoreError::Corruption(format!(
            "stable key {:?} was not interned before normalization",
            row.stable_key
        ))
    })?;
    let kind = enum_to_text(&row.kind)?;
    let canonical_symbol_id = symbol_id_to_sql(row.canonical_symbol_id);
    let authority = enum_to_text(&row.authority)?;
    let representative_count = i64::from(row.representative_count);

    map_duplicate(
        tx.execute(
            "INSERT INTO norm_symbols (
                snapshot_id, id, stable_key_id,
                display_name, qualified_name, kind,
                canonical_symbol_id, authority, representative_count, corroborated_by_lower_authority
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                snapshot_sql,
                id,
                stable_key_id,
                row.display_name,
                row.qualified_name,
                kind,
                canonical_symbol_id,
                authority,
                representative_count,
                row.corroborated_by_lower_authority,
            ],
        ),
        "norm_symbols",
        snapshot,
    )
}

fn insert_norm_file(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    fact_file_id: FileId,
    file_id: Option<FileId>,
) -> Result<(), StoreError> {
    let file_id_sql = file_id.map(file_id_to_sql);
    map_duplicate(
        tx.execute(
            "INSERT INTO norm_files (snapshot_id, fact_file_id, file_id) VALUES (?1, ?2, ?3)",
            params![snapshot_sql, file_id_to_sql(fact_file_id), file_id_sql],
        ),
        "norm_files",
        snapshot,
    )
}

/// Raw columns of one `norm_symbols` row, read before the fallible
/// conversion into a [`NormSymbol`] in [`norm_symbol_from_row`].
struct NormSymbolRow {
    id: i64,
    stable_schema_version: i64,
    stable_language: String,
    stable_package: String,
    stable_semantic_path: String,
    stable_kind: String,
    stable_fingerprint: String,
    display_name: String,
    qualified_name: String,
    kind: String,
    canonical_symbol_id: i64,
    authority: String,
    representative_count: i64,
    corroborated_by_lower_authority: bool,
}

fn read_norm_symbol_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NormSymbolRow> {
    Ok(NormSymbolRow {
        id: row.get(0)?,
        stable_schema_version: row.get(1)?,
        stable_language: row.get(2)?,
        stable_package: row.get(3)?,
        stable_semantic_path: row.get(4)?,
        stable_kind: row.get(5)?,
        stable_fingerprint: row.get(6)?,
        display_name: row.get(7)?,
        qualified_name: row.get(8)?,
        kind: row.get(9)?,
        canonical_symbol_id: row.get(10)?,
        authority: row.get(11)?,
        representative_count: row.get(12)?,
        corroborated_by_lower_authority: row.get(13)?,
    })
}

fn norm_symbol_from_row(row: NormSymbolRow) -> Result<NormSymbol, StoreError> {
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
    Ok(NormSymbol {
        id: i64_to_u32(row.id)?,
        stable_key,
        display_name: row.display_name,
        qualified_name: row.qualified_name,
        kind: enum_from_text(&row.kind)?,
        canonical_symbol_id: sql_to_symbol_id(row.canonical_symbol_id)?,
        authority: enum_from_text(&row.authority)?,
        representative_count: i64_to_u32(row.representative_count)?,
        corroborated_by_lower_authority: row.corroborated_by_lower_authority,
    })
}
