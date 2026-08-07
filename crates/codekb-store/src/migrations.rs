//! Embedded SQLite migrations, tracked via `PRAGMA user_version`.
//!
//! Each entry in [`MIGRATIONS`] is the SQL executed by one migration step;
//! step `n` (1-based) takes the database from `user_version = n - 1` to
//! `user_version = n`. Adding a new migration means appending a new entry
//! here — existing entries must never be edited once released, since a
//! database already at that version must not see it run again.

use rusqlite::Connection;

use crate::error::StoreError;

/// Migration 1 (plan/codekb.md Phase 1): the snapshot lifecycle table, the
/// build-context/file/extractor-run tables scoped to a snapshot, and the
/// index that makes "find the active snapshot" cheap.
///
/// Fact tables are intentionally not part of this migration: they land with
/// the extractors that populate them (plan/codekb.md Phase 1 scope note).
const MIGRATION_1: &str = r"
CREATE TABLE snapshots (
    id INTEGER PRIMARY KEY,
    state TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    tool_version TEXT NOT NULL,
    created_at TEXT NOT NULL,
    activated_at TEXT
);

CREATE TABLE build_contexts (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    language TEXT NOT NULL,
    identity_hash TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, identity_hash)
);

CREATE TABLE files (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    path TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, path)
);

CREATE TABLE extractor_runs (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    build_context_id INTEGER,
    extractor_name TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    protocol_version INTEGER,
    status TEXT NOT NULL,
    diagnostics TEXT,
    PRIMARY KEY (snapshot_id, id)
);

CREATE INDEX idx_snapshots_state ON snapshots(state);
";

/// SQL executed by each migration step, in order.
const MIGRATIONS: &[&str] = &[MIGRATION_1];

/// Run every migration needed to bring `conn` up to the current schema
/// version.
///
/// Idempotent: when `conn`'s `PRAGMA user_version` already equals
/// [`MIGRATIONS`]'s length, no migration runs. Rejects, without modifying
/// anything, a database whose `user_version` is newer than this build
/// supports, so an older binary can never silently downgrade a database
/// written by a newer one.
///
/// # Errors
///
/// Returns [`StoreError::NewerSchema`] if `conn`'s schema version is newer
/// than this build supports, [`StoreError::Corruption`] if `PRAGMA
/// user_version` holds a value that cannot be a schema version, and
/// [`StoreError::Migration`] if a migration statement fails.
pub(crate) fn run_migrations(conn: &mut Connection) -> Result<(), StoreError> {
    let current = current_user_version(conn)?;
    let target = u32::try_from(MIGRATIONS.len()).map_err(|_| StoreError::IdOverflow)?;
    if current > target {
        return Err(StoreError::NewerSchema {
            found: current,
            supported: target,
        });
    }

    let start = usize::try_from(current).map_err(|_| StoreError::IdOverflow)?;
    for (offset, sql) in MIGRATIONS.iter().enumerate().skip(start) {
        let to = u32::try_from(offset)
            .map_err(|_| StoreError::IdOverflow)?
            .checked_add(1)
            .ok_or(StoreError::IdOverflow)?;
        let from = to.checked_sub(1).ok_or(StoreError::IdOverflow)?;
        apply_migration(conn, sql, from, to)?;
    }
    Ok(())
}

fn current_user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::Corruption(format!("PRAGMA user_version is out of range: {raw}")))
}

fn apply_migration(conn: &mut Connection, sql: &str, from: u32, to: u32) -> Result<(), StoreError> {
    let tx = conn
        .transaction()
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.execute_batch(sql)
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.pragma_update(None, "user_version", to)
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.commit()
        .map_err(|source| StoreError::Migration { from, to, source })
}
