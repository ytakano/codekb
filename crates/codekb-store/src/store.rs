//! The SQLite-backed snapshot store: connection lifecycle, migrations, and
//! the snapshot lifecycle state machine (plan/codekb.md Phase 1).

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use codekb_schema::{BuildContextId, FileId, SnapshotId, SnapshotState};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::StoreError;
use crate::facts::InternCache;
use crate::migrations::run_migrations;

/// Lifecycle states in which a snapshot's build contexts, files, and
/// extractor runs may still be recorded. Every other state (`Ready`,
/// `Active`, `Failed`, `GarbageCollectable`) is immutable.
pub(crate) const MUTABLE_STATES: [SnapshotState; 4] = [
    SnapshotState::Creating,
    SnapshotState::Extracting,
    SnapshotState::Normalizing,
    SnapshotState::Validating,
];

/// `(from, to)` pairs [`Store::advance_snapshot`] accepts.
///
/// This is deliberately narrower than the plan's full state diagram:
/// `Ready -> Active` is performed only by [`Store::activate_snapshot`], and
/// `Active -> GarbageCollectable` is performed only internally by
/// `activate_snapshot`, when it demotes the previously active snapshot in
/// the same transaction that promotes its successor. Both are rejected here
/// so a caller can never demote the active snapshot, or activate one at
/// all, except by going through that dedicated, transactional path.
const LEGAL_TRANSITIONS: [(SnapshotState, SnapshotState); 10] = [
    (SnapshotState::Creating, SnapshotState::Extracting),
    (SnapshotState::Extracting, SnapshotState::Normalizing),
    (SnapshotState::Normalizing, SnapshotState::Validating),
    (SnapshotState::Validating, SnapshotState::Ready),
    (SnapshotState::Creating, SnapshotState::Failed),
    (SnapshotState::Extracting, SnapshotState::Failed),
    (SnapshotState::Normalizing, SnapshotState::Failed),
    (SnapshotState::Validating, SnapshotState::Failed),
    (SnapshotState::Ready, SnapshotState::GarbageCollectable),
    (SnapshotState::Failed, SnapshotState::GarbageCollectable),
];

/// A SQLite-backed store of `codekb` snapshots.
///
/// Every public method takes `&self`; concurrent access from multiple
/// threads within the same process is serialized through an internal
/// [`Mutex`]. `Store` never exposes `rusqlite` types except through
/// [`StoreError::Sqlite`], so callers do not need the `rusqlite` crate
/// directly.
///
/// `intern` (plan/codekb.md item 7, Stage 1+2) is a second, independent
/// [`Mutex`], deliberately never nested inside `conn`'s: it caches
/// `stable_keys`/`strings` interning decisions across every
/// [`Store::ingest_batch`]/[`Store::ingest_session`] call this `Store` ever
/// makes, for as long as the process lives (see `facts.rs`'s `InternCache`
/// doc comment for the soundness argument). Every access takes `conn`'s
/// guard first and `intern`'s second, never the reverse.
#[derive(Debug)]
pub struct Store {
    conn: Mutex<Connection>,
    pub(crate) intern: Mutex<InternCache>,
}

/// Stored metadata about one snapshot: its state, schema and tool versions,
/// and lifecycle timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotMeta {
    /// The snapshot's ID.
    pub id: SnapshotId,
    /// The snapshot's current lifecycle state.
    pub state: SnapshotState,
    /// Schema version this snapshot was created with.
    pub schema_version: u32,
    /// `codekb` tool version that created this snapshot.
    pub tool_version: String,
    /// RFC 3339 UTC creation timestamp.
    pub created_at: String,
    /// RFC 3339 UTC timestamp this snapshot was last activated, if ever.
    pub activated_at: Option<String>,
}

impl Store {
    /// Open (creating if necessary) the snapshot database at `path`,
    /// applying every migration needed to bring it to the current schema.
    ///
    /// Sets `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`,
    /// `PRAGMA synchronous = NORMAL`, and `PRAGMA busy_timeout = 5000` on
    /// the connection (plan/codekb.md item 18, Phase C-1: durability
    /// pragmas). Reopening an up-to-date database runs no migration.
    ///
    /// `synchronous = NORMAL` is safe specifically *because* WAL mode is
    /// already on: under WAL, `NORMAL` still fsyncs at every checkpoint, so
    /// the database itself is never left corrupt -- only the most recent
    /// transactions committed since the last checkpoint can be lost on a
    /// power loss or OS crash, which is acceptable for a snapshot store
    /// `codekb update` can always rebuild from source. `journal_mode =
    /// MEMORY` and `synchronous = OFF` were considered and *rejected*:
    /// both can corrupt the database file itself (not just lose recent
    /// transactions) on an unclean shutdown, a guarantee WAL's own fsync
    /// discipline does not extend to.
    ///
    /// `busy_timeout = 5000` makes a connection that finds the database
    /// locked by another writer wait up to 5 seconds for the lock to clear,
    /// rather than failing immediately with `SQLITE_BUSY` -- relevant now
    /// that the resident daemon and a directly-invoked `codekb` CLI can
    /// both hold a connection to the same database at once.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the database file cannot be
    /// opened, [`StoreError::NewerSchema`] if the database's schema version
    /// is newer than this build supports, and [`StoreError::Migration`] if
    /// a migration fails partway through.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let mut conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            intern: Mutex::new(InternCache::default()),
        })
    }

    /// Lock the internal connection.
    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    /// Create a new snapshot in the `Creating` state and return its ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdOverflow`] if the newly assigned row ID does
    /// not fit in a `u64`, or [`StoreError::Sqlite`] on any other database
    /// failure.
    pub fn create_snapshot(
        &self,
        schema_version: u32,
        tool_version: &str,
    ) -> Result<SnapshotId, StoreError> {
        let guard = self.lock()?;
        guard.execute(
            "INSERT INTO snapshots (state, schema_version, tool_version, created_at) \
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                state_to_text(SnapshotState::Creating),
                schema_version,
                tool_version
            ],
        )?;
        sql_to_snapshot_id(guard.last_insert_rowid())
    }

    /// Look up the current lifecycle state of `snapshot`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if no such snapshot exists.
    pub fn snapshot_state(&self, snapshot: SnapshotId) -> Result<SnapshotState, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)
    }

    /// Advance `snapshot` from its current state to `to`.
    ///
    /// Accepts exactly the transitions in the linear
    /// `Creating -> Extracting -> Normalizing -> Validating -> Ready` path,
    /// plus `{Creating, Extracting, Normalizing, Validating} -> Failed` and
    /// `{Ready, Failed} -> GarbageCollectable`. `Ready -> Active` and
    /// `Active -> GarbageCollectable` are rejected by design (see
    /// `LEGAL_TRANSITIONS`): use [`Store::activate_snapshot`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::IllegalTransition`] if moving from its
    /// current state to `to` is not one of the transitions above.
    pub fn advance_snapshot(
        &self,
        snapshot: SnapshotId,
        to: SnapshotState,
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        let from = snapshot_state_conn(&tx, snapshot)?;
        if !LEGAL_TRANSITIONS.contains(&(from, to)) {
            return Err(StoreError::IllegalTransition { snapshot, from, to });
        }
        set_snapshot_state(&tx, snapshot, to, false)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically activate `snapshot`.
    ///
    /// `snapshot` must be `Ready`. Any snapshot currently `Active` is
    /// demoted to `GarbageCollectable` in the same transaction, `snapshot`
    /// becomes `Active`, and its `activated_at` timestamp is set.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::NotReady`] if it is not `Ready`. In either
    /// case nothing is committed, so the previously active snapshot (if
    /// any) is left unchanged.
    ///
    /// This behavior is machine-checked in `specs/tla/SnapshotLifecycle.tla`
    /// (see specs/tla/README.md); update and re-run that model when changing it.
    pub fn activate_snapshot(&self, snapshot: SnapshotId) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        let state = snapshot_state_conn(&tx, snapshot)?;
        if state != SnapshotState::Ready {
            return Err(StoreError::NotReady { snapshot, state });
        }
        if let Some(previous) = active_snapshot_conn(&tx)? {
            set_snapshot_state(&tx, previous, SnapshotState::GarbageCollectable, false)?;
        }
        set_snapshot_state(&tx, snapshot, SnapshotState::Active, true)?;
        tx.commit()?;
        Ok(())
    }

    /// The currently active snapshot, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn active_snapshot(&self) -> Result<Option<SnapshotId>, StoreError> {
        let guard = self.lock()?;
        active_snapshot_conn(&guard)
    }

    /// List every snapshot's ID and state, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored state string is not
    /// recognized.
    pub fn list_snapshots(&self) -> Result<Vec<(SnapshotId, SnapshotState)>, StoreError> {
        let guard = self.lock()?;
        let mut stmt = guard.prepare("SELECT id, state FROM snapshots ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let state: String = row.get(1)?;
            Ok((id, state))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, state) = row?;
            out.push((sql_to_snapshot_id(id)?, state_from_text(&state)?));
        }
        Ok(out)
    }

    /// Look up stored metadata for `snapshot`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if no such snapshot exists.
    pub fn snapshot_meta(&self, snapshot: SnapshotId) -> Result<SnapshotMeta, StoreError> {
        let guard = self.lock()?;
        let id = snapshot_id_to_sql(snapshot)?;
        let row: Option<(String, i64, String, String, Option<String>)> = guard
            .query_row(
                "SELECT state, schema_version, tool_version, created_at, activated_at \
                 FROM snapshots WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let (state, schema_version, tool_version, created_at, activated_at) =
            row.ok_or(StoreError::SnapshotNotFound(snapshot))?;
        Ok(SnapshotMeta {
            id: snapshot,
            state: state_from_text(&state)?,
            schema_version: i64_to_u32(schema_version)?,
            tool_version,
            created_at,
            activated_at,
        })
    }

    /// Delete every snapshot in state `GarbageCollectable`, cascading to
    /// its build contexts, files, extractor runs, and `snapshot_shards`
    /// rows, then delete every `shards` row no remaining snapshot
    /// references (`plan/codekb.md`'s O-3 shard-sharing redesign: a shard's
    /// fact rows are reclaimed -- via `ON DELETE CASCADE` from `shards` --
    /// only once every snapshot that ever registered it is itself gone).
    /// Returns the deleted snapshot IDs.
    ///
    /// After the deleting transaction commits, this also runs `PRAGMA
    /// incremental_vacuum` (plan/codekb.md item 7) to actually return the
    /// pages `DELETE`/`ON DELETE CASCADE` just freed to SQLite's free list
    /// back to the OS -- unlike a plain `VACUUM` (used at migration time,
    /// `migrations.rs`), incremental vacuuming moves only already-free pages
    /// and needs no transient ~2x-database-size copy, so it is cheap enough
    /// to run after every garbage collection rather than being reserved for
    /// a schema migration. It only does useful work on a database that has
    /// gone through migration 10 (the migration that first switches
    /// `auto_vacuum` to `INCREMENTAL`, since that setting only takes effect
    /// after the `VACUUM` immediately following it) -- on an older database
    /// this pragma is simply a harmless no-op. Exactly like migration 10's
    /// own post-migration `VACUUM`, a failure here is deliberately
    /// non-fatal: it is only ever reclaiming disk space, never touching
    /// data this method's own contract (returning the deleted snapshot IDs)
    /// depends on, so it is logged and tolerated rather than propagated.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    ///
    /// This behavior is machine-checked in `specs/tla/SnapshotLifecycle.tla`
    /// (see specs/tla/README.md); update and re-run that model when changing it.
    pub fn collect_garbage(&self) -> Result<Vec<SnapshotId>, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM snapshots WHERE state = ?1")?;
            let rows = stmt.query_map(
                params![state_to_text(SnapshotState::GarbageCollectable)],
                |row| row.get(0),
            )?;
            rows.collect::<Result<Vec<i64>, rusqlite::Error>>()?
        };
        for id in &ids {
            tx.execute("DELETE FROM snapshots WHERE id = ?1", params![id])?;
        }
        // Two-level liveness (plan/codekb.md item 52; TLA+ I3a/I3b): the
        // snapshot deletes above cascaded away dead `snapshot_registrations`
        // rows; a registration LIST now lives iff some snapshot still
        // references it, and a SHARD lives iff some (necessarily live, since
        // the list anti-join runs first) list's entries contain it. Both
        // anti-joins are index probes (`idx_snapreg_list`, `idx_rle_shard`);
        // a deleted list's entries cascade via its own foreign key.
        tx.execute(
            "DELETE FROM registration_lists WHERE NOT EXISTS \
             (SELECT 1 FROM snapshot_registrations sr \
              WHERE sr.list_id = registration_lists.id)",
            [],
        )?;
        tx.execute(
            "DELETE FROM shards WHERE NOT EXISTS \
             (SELECT 1 FROM registration_list_entries e WHERE e.shard_id = shards.id)",
            [],
        )?;
        tx.commit()?;

        if let Err(source) = guard.execute_batch("PRAGMA incremental_vacuum;") {
            eprintln!(
                "codekb: warning: incremental vacuum after garbage collection failed \
                 (tolerated, database remains usable but freed pages were not reclaimed): \
                 {source}"
            );
        }

        ids.into_iter().map(sql_to_snapshot_id).collect()
    }
}

#[cfg(test)]
impl Store {
    /// Force `snapshot` directly into `state`, bypassing lifecycle
    /// validation.
    ///
    /// Test-only: lets tests set up a snapshot in an arbitrary state so
    /// they can exercise `advance_snapshot`'s and `activate_snapshot`'s
    /// validation without legitimately walking through every prior state.
    pub(crate) fn force_state_for_test(
        &self,
        snapshot: SnapshotId,
        state: SnapshotState,
    ) -> Result<(), StoreError> {
        let guard = self.lock()?;
        set_snapshot_state(&guard, snapshot, state, false)
    }
}

pub(crate) fn snapshot_state_conn(
    conn: &Connection,
    snapshot: SnapshotId,
) -> Result<SnapshotState, StoreError> {
    let id = snapshot_id_to_sql(snapshot)?;
    let text: Option<String> = conn
        .query_row(
            "SELECT state FROM snapshots WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let text = text.ok_or(StoreError::SnapshotNotFound(snapshot))?;
    state_from_text(&text)
}

fn active_snapshot_conn(conn: &Connection) -> Result<Option<SnapshotId>, StoreError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM snapshots WHERE state = ?1 LIMIT 1",
            params![state_to_text(SnapshotState::Active)],
            |row| row.get(0),
        )
        .optional()?;
    id.map(sql_to_snapshot_id).transpose()
}

fn set_snapshot_state(
    conn: &Connection,
    snapshot: SnapshotId,
    state: SnapshotState,
    set_activated_at: bool,
) -> Result<(), StoreError> {
    let id = snapshot_id_to_sql(snapshot)?;
    if set_activated_at {
        conn.execute(
            "UPDATE snapshots SET state = ?1, \
             activated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?2",
            params![state_to_text(state), id],
        )?;
    } else {
        conn.execute(
            "UPDATE snapshots SET state = ?1 WHERE id = ?2",
            params![state_to_text(state), id],
        )?;
    }
    Ok(())
}

/// Map a [`SnapshotState`] to the `TEXT` spelling stored in `snapshots.state`.
///
/// Matches the `snake_case` names [`SnapshotState`]'s `serde` implementation
/// produces, kept as an explicit `match` (rather than going through `serde`)
/// so the on-disk vocabulary is visible at a glance and unknown text is
/// unambiguously a corruption error.
fn state_to_text(state: SnapshotState) -> &'static str {
    match state {
        SnapshotState::Creating => "creating",
        SnapshotState::Extracting => "extracting",
        SnapshotState::Normalizing => "normalizing",
        SnapshotState::Validating => "validating",
        SnapshotState::Ready => "ready",
        SnapshotState::Active => "active",
        SnapshotState::Failed => "failed",
        SnapshotState::GarbageCollectable => "garbage_collectable",
    }
}

fn state_from_text(text: &str) -> Result<SnapshotState, StoreError> {
    match text {
        "creating" => Ok(SnapshotState::Creating),
        "extracting" => Ok(SnapshotState::Extracting),
        "normalizing" => Ok(SnapshotState::Normalizing),
        "validating" => Ok(SnapshotState::Validating),
        "ready" => Ok(SnapshotState::Ready),
        "active" => Ok(SnapshotState::Active),
        "failed" => Ok(SnapshotState::Failed),
        "garbage_collectable" => Ok(SnapshotState::GarbageCollectable),
        other => Err(StoreError::Corruption(format!(
            "unrecognized snapshot state {other:?}"
        ))),
    }
}

pub(crate) fn i64_to_u32(value: i64) -> Result<u32, StoreError> {
    u32::try_from(value).map_err(|_| StoreError::IdOverflow)
}

pub(crate) fn snapshot_id_to_sql(id: SnapshotId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::IdOverflow)
}

fn sql_to_snapshot_id(value: i64) -> Result<SnapshotId, StoreError> {
    u64::try_from(value)
        .map(SnapshotId)
        .map_err(|_| StoreError::IdOverflow)
}

pub(crate) fn build_context_id_to_sql(id: BuildContextId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn sql_to_build_context_id(value: i64) -> Result<BuildContextId, StoreError> {
    i64_to_u32(value).map(BuildContextId)
}

pub(crate) fn sql_to_file_id(value: i64) -> Result<FileId, StoreError> {
    i64_to_u32(value).map(FileId)
}
