//! Phase 5 normalization tables: `norm_symbols`, `norm_symbol_map`, and
//! `norm_files` (migration 5 in `migrations.rs`).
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

use codekb_schema::{
    FileId, SemanticAuthority, SnapshotId, SnapshotState, StableSymbolKey, SymbolId, SymbolKind,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::contexts::{language_from_text, language_to_text};
use crate::error::StoreError;
use crate::facts::{
    enum_from_text, enum_to_text, file_id_to_sql, map_duplicate, sql_to_symbol_id, symbol_id_to_sql,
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
    /// Atomically writes Phase 5 normalization output for `snapshot`:
    /// every [`NormSymbol`] row, the session-symbol-to-norm-id map, and the
    /// extractor-local-file-to-snapshot-file reconciliation map.
    ///
    /// `symbol_map` pairs a (post-offset) session [`SymbolId`] with the
    /// [`NormSymbol::id`] of the group it belongs to. `file_map` pairs a
    /// (post-offset) extractor-local file ID (`FactBatch::files`' `FileId`
    /// space) with the reconciled snapshot `files`-table [`FileId`], or
    /// `None` when no snapshot file matched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotNormalizing`] if `snapshot` is not
    /// currently `Normalizing`, [`StoreError::DuplicateFact`] if any row
    /// collides with an existing primary key or the `norm_symbols` stable-
    /// key uniqueness constraint (in either case nothing is committed), and
    /// [`StoreError::IdOverflow`] if an ID does not fit its storage width.
    pub fn write_normalization(
        &self,
        snapshot: SnapshotId,
        symbols: &[NormSymbol],
        symbol_map: &[(SymbolId, u32)],
        file_map: &[(FileId, Option<FileId>)],
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_normalizing(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        for symbol in symbols {
            insert_norm_symbol(&tx, snapshot_sql, snapshot, symbol)?;
        }
        for (symbol_id, norm_id) in symbol_map {
            insert_norm_symbol_map(&tx, snapshot_sql, snapshot, *symbol_id, *norm_id)?;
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
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn norm_symbols(&self, snapshot: SnapshotId) -> Result<Vec<NormSymbol>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, stable_schema_version, stable_language, stable_package, \
             stable_semantic_path, stable_kind, stable_fingerprint, display_name, \
             qualified_name, kind, canonical_symbol_id, authority, representative_count, \
             corroborated_by_lower_authority \
             FROM norm_symbols WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], read_norm_symbol_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(norm_symbol_from_row(row?)?);
        }
        Ok(out)
    }

    /// The norm ID `symbol` was mapped to in `snapshot`, if normalization
    /// has run and included it.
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
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let symbol_sql = symbol_id_to_sql(symbol);
        let norm_id: Option<i64> = guard
            .query_row(
                "SELECT norm_id FROM norm_symbol_map WHERE snapshot_id = ?1 AND symbol_id = ?2",
                params![snapshot_sql, symbol_sql],
                |row| row.get(0),
            )
            .optional()?;
        norm_id.map(i64_to_u32).transpose()
    }

    /// Every session [`SymbolId`] mapped to `norm_id` in `snapshot`,
    /// ordered by ID.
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
        let mut stmt = guard.prepare(
            "SELECT symbol_id FROM norm_symbol_map \
             WHERE snapshot_id = ?1 AND norm_id = ?2 ORDER BY symbol_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql, norm_id_sql], |row| {
            row.get::<_, i64>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql_to_symbol_id(row?)?);
        }
        Ok(out)
    }

    /// Every session-symbol-to-norm-id mapping recorded in `snapshot`, as
    /// `(symbol_id, norm_id)` pairs ordered by `symbol_id`.
    ///
    /// Unlike [`Store::norm_id_of`] (one session symbol at a time) or
    /// [`Store::session_symbols_of`] (one norm id's members at a time), this
    /// reads the whole map in a single query. A caller that must translate
    /// every symbol referenced by a large fact set -- for example
    /// `codekb-graph` mapping every call-site caller and call-target target
    /// to its norm id while loading a call graph -- would otherwise issue
    /// one query per symbol.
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
        let mut stmt = guard.prepare(
            "SELECT symbol_id, norm_id FROM norm_symbol_map \
             WHERE snapshot_id = ?1 ORDER BY symbol_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (symbol_id, norm_id) = row?;
            out.push((sql_to_symbol_id(symbol_id)?, i64_to_u32(norm_id)?));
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

fn insert_norm_symbol(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    row: &NormSymbol,
) -> Result<(), StoreError> {
    let id = i64::from(row.id);
    let stable = &row.stable_key;
    let stable_schema_version = i64::from(stable.schema_version);
    let stable_language = language_to_text(stable.language);
    let stable_kind = enum_to_text(&stable.kind)?;
    let stable_fingerprint = format!("{:032x}", stable.signature_fingerprint);
    let kind = enum_to_text(&row.kind)?;
    let canonical_symbol_id = symbol_id_to_sql(row.canonical_symbol_id);
    let authority = enum_to_text(&row.authority)?;
    let representative_count = i64::from(row.representative_count);

    map_duplicate(
        tx.execute(
            "INSERT INTO norm_symbols (
                snapshot_id, id,
                stable_schema_version, stable_language, stable_package, stable_semantic_path,
                stable_kind, stable_fingerprint,
                display_name, qualified_name, kind,
                canonical_symbol_id, authority, representative_count, corroborated_by_lower_authority
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                snapshot_sql,
                id,
                stable_schema_version,
                stable_language,
                stable.package_or_crate,
                stable.semantic_path,
                stable_kind,
                stable_fingerprint,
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

fn insert_norm_symbol_map(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    symbol_id: SymbolId,
    norm_id: u32,
) -> Result<(), StoreError> {
    map_duplicate(
        tx.execute(
            "INSERT INTO norm_symbol_map (snapshot_id, symbol_id, norm_id) VALUES (?1, ?2, ?3)",
            params![
                snapshot_sql,
                symbol_id_to_sql(symbol_id),
                i64::from(norm_id)
            ],
        ),
        "norm_symbol_map",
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
