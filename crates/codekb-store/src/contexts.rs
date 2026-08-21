//! Build-context, file, and extractor-run bookkeeping scoped to a snapshot
//! (plan/codekb.md Phase 1).
//!
//! Every mutation here is rejected once its snapshot leaves the mutable
//! part of the lifecycle (`Creating`, `Extracting`, `Normalizing`,
//! `Validating`); see [`ensure_mutable`].

use std::collections::HashMap;

use codekb_schema::{BuildContextId, FileId, Language, SnapshotId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::StoreError;
use crate::store::{
    MUTABLE_STATES, Store, build_context_id_to_sql, i64_to_u32, snapshot_id_to_sql,
    snapshot_state_conn, sql_to_build_context_id, sql_to_file_id,
};

/// `pub(crate)` so [`crate::facts`]'s [`Store::ingest_batch`] can reuse the
/// same mutability guard fact ingestion is subject to.
pub(crate) fn ensure_mutable(conn: &Connection, snapshot: SnapshotId) -> Result<(), StoreError> {
    let state = snapshot_state_conn(conn, snapshot)?;
    if MUTABLE_STATES.contains(&state) {
        Ok(())
    } else {
        Err(StoreError::FrozenSnapshot { snapshot, state })
    }
}

/// Map a [`Language`] to the `TEXT` spelling stored in the `language`
/// column, matching the `snake_case` name `Language`'s `serde`
/// implementation produces.
///
/// `pub(crate)` so `facts.rs` can reuse it for the `symbols` table's
/// `language` and `stable_language` columns instead of duplicating the match.
pub(crate) fn language_to_text(language: Language) -> &'static str {
    match language {
        Language::Cxx => "cxx",
        Language::Rust => "rust",
        Language::C => "c",
    }
}

pub(crate) fn language_from_text(text: &str) -> Result<Language, StoreError> {
    match text {
        "cxx" => Ok(Language::Cxx),
        "rust" => Ok(Language::Rust),
        "c" => Ok(Language::C),
        other => Err(StoreError::Corruption(format!(
            "unrecognized language {other:?}"
        ))),
    }
}

/// The outcome of one extractor invocation, recorded by
/// [`Store::record_extractor_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtractorRunStatus {
    /// The extractor completed and produced output.
    Succeeded,
    /// The extractor exited with a failure.
    Failed,
    /// The extractor was killed after exceeding its time budget.
    TimedOut,
}

fn extractor_run_status_to_text(status: ExtractorRunStatus) -> &'static str {
    match status {
        ExtractorRunStatus::Succeeded => "succeeded",
        ExtractorRunStatus::Failed => "failed",
        ExtractorRunStatus::TimedOut => "timed_out",
    }
}

fn extractor_run_status_from_text(text: &str) -> Result<ExtractorRunStatus, StoreError> {
    match text {
        "succeeded" => Ok(ExtractorRunStatus::Succeeded),
        "failed" => Ok(ExtractorRunStatus::Failed),
        "timed_out" => Ok(ExtractorRunStatus::TimedOut),
        other => Err(StoreError::Corruption(format!(
            "unrecognized extractor run status {other:?}"
        ))),
    }
}

/// One recorded extractor invocation, as returned by
/// [`Store::extractor_runs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractorRun {
    /// Dense ID of this run within its snapshot.
    pub id: u32,
    /// Build context this run targeted, if any.
    pub build_context: Option<BuildContextId>,
    /// Name of the extractor that ran (for example `"clang-driver"`).
    pub extractor_name: String,
    /// Version string of the extractor that ran.
    pub extractor_version: String,
    /// Extractor protocol version used, if the extractor speaks the
    /// versioned protocol (plan/codekb.md Phase 2).
    pub protocol_version: Option<u32>,
    /// Outcome of the run.
    pub status: ExtractorRunStatus,
    /// Free-form diagnostics text, if any.
    pub diagnostics: Option<String>,
}

/// One extractor-run row to record, as passed to
/// [`Store::record_extractor_runs_batch`] -- the same fields
/// [`Store::record_extractor_run`] takes per call, bundled into a struct so
/// a batch of them can be passed as one slice instead of growing that
/// method's already-`#[expect(clippy::too_many_arguments)]` arity further.
#[derive(Debug, Clone, Copy)]
pub struct ExtractorRunRecord<'a> {
    /// Build context this run targeted, if any.
    pub build_context: Option<BuildContextId>,
    /// Name of the extractor that ran (for example `"shard-reuse"`).
    pub extractor_name: &'a str,
    /// Version string of the extractor that ran.
    pub extractor_version: &'a str,
    /// Extractor protocol version used, if any.
    pub protocol_version: Option<u32>,
    /// Outcome of the run.
    pub status: ExtractorRunStatus,
    /// Free-form diagnostics text, if any.
    pub diagnostics: Option<&'a str>,
}

impl Store {
    /// Intern a build context identified by `identity_hash` within
    /// `snapshot`, returning its dense [`BuildContextId`].
    ///
    /// If a build context with this `identity_hash` was already interned
    /// in `snapshot`, its existing ID is returned as long as
    /// `payload_json` matches what was stored; a different payload for the
    /// same identity hash is an error. Otherwise a new dense ID is
    /// allocated: IDs are dense per snapshot, starting at `0`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::BuildContextPayloadMismatch`] if
    /// `identity_hash` already exists in `snapshot` with a different
    /// payload, and [`StoreError::IdOverflow`] if the next dense ID would
    /// not fit a `u32`.
    pub fn intern_build_context(
        &self,
        snapshot: SnapshotId,
        language: Language,
        identity_hash: &str,
        payload_json: &str,
    ) -> Result<BuildContextId, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let existing: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, payload FROM build_contexts \
                 WHERE snapshot_id = ?1 AND identity_hash = ?2",
                params![snapshot_sql, identity_hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((existing_id, existing_payload)) = existing {
            return if existing_payload == payload_json {
                sql_to_build_context_id(existing_id)
            } else {
                Err(StoreError::BuildContextPayloadMismatch {
                    snapshot,
                    identity_hash: identity_hash.to_owned(),
                })
            };
        }

        let next_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), -1) + 1 FROM build_contexts WHERE snapshot_id = ?1",
            params![snapshot_sql],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO build_contexts (snapshot_id, id, language, identity_hash, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                snapshot_sql,
                next_id,
                language_to_text(language),
                identity_hash,
                payload_json,
            ],
        )?;
        tx.commit()?;
        sql_to_build_context_id(next_id)
    }

    /// Record `path` with `content_hash` within `snapshot`, returning its
    /// dense [`FileId`].
    ///
    /// If `path` was already recorded in `snapshot`, its existing ID is
    /// returned as long as `content_hash` matches; a different hash for
    /// the same path is an error. Otherwise a new dense ID is allocated:
    /// IDs are dense per snapshot, starting at `0`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::FileHashMismatch`] if `path` already
    /// exists in `snapshot` with a different content hash, and
    /// [`StoreError::IdOverflow`] if the next dense ID would not fit a
    /// `u32`.
    pub fn record_file(
        &self,
        snapshot: SnapshotId,
        path: &str,
        content_hash: &str,
    ) -> Result<FileId, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let existing: Option<(i64, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT id, content_hash FROM files WHERE snapshot_id = ?1 AND path = ?2",
            )?;
            stmt.query_row(params![snapshot_sql, path], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?
        };

        if let Some((existing_id, existing_hash)) = existing {
            return if existing_hash == content_hash {
                sql_to_file_id(existing_id)
            } else {
                Err(StoreError::FileHashMismatch {
                    snapshot,
                    path: path.to_owned(),
                })
            };
        }

        let next_id: i64 = {
            let mut stmt = tx.prepare_cached(
                "SELECT COALESCE(MAX(id), -1) + 1 FROM files WHERE snapshot_id = ?1",
            )?;
            stmt.query_row(params![snapshot_sql], |row| row.get(0))?
        };
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO files (snapshot_id, id, path, content_hash) VALUES (?1, ?2, ?3, ?4)",
            )?;
            stmt.execute(params![snapshot_sql, next_id, path, content_hash])?;
        }
        tx.commit()?;
        sql_to_file_id(next_id)
    }

    /// Record every `(path, content_hash)` pair in `entries` within
    /// `snapshot`, atomically: unlike calling [`Store::record_file`] once
    /// per entry, this acquires the connection's internal mutex and opens a
    /// transaction exactly once for the whole batch, rather than once per
    /// entry.
    ///
    /// Measured on Autoware (plan/codekb.md item 25): a single-file
    /// incremental update reuses ~2,590 shards, each of which used to call
    /// [`Store::record_file`] once per tracked file (~30 files/shard,
    /// ~80k calls total) -- each call taking the connection's mutex and
    /// opening and committing its own implicit transaction. Batching every
    /// shard's files into one [`Store::record_files`] call collapses that
    /// per-call lock/transaction overhead by roughly the shard's file
    /// count.
    ///
    /// Semantically this is exactly [`Store::record_file`] applied to each
    /// entry in order, within one transaction: an entry whose `path` was
    /// already recorded in `snapshot` with the same `content_hash` resolves
    /// to its existing [`FileId`] (a no-op verification, not a second
    /// insert); a `path` not yet recorded gets a fresh dense ID, allocated
    /// in entry order exactly as consecutive [`Store::record_file`] calls
    /// would allocate one; and duplicate entries for the same `path` within
    /// one `entries` slice compose the same way two consecutive
    /// [`Store::record_file`] calls would (the second sees the first's
    /// write, uncommitted or not, because both run on the same connection).
    ///
    /// # All-or-nothing
    ///
    /// The whole batch commits as a single transaction: if any entry (in
    /// iteration order) fails -- most notably [`StoreError::FileHashMismatch`]
    /// for a `path` already recorded with a *different* hash -- every
    /// earlier entry's insert in this same call is rolled back along with
    /// it, and `snapshot` ends up exactly as if this call had never been
    /// made. This differs from calling [`Store::record_file`] in a loop,
    /// where an error on entry `k` leaves entries `0..k` already committed.
    /// Callers that need "record what succeeded, then report the failure"
    /// semantics must still call [`Store::record_file`] per entry; every
    /// current caller of this method wants the stronger atomic guarantee
    /// instead (an update that recorded only half of a shard's files would
    /// leave that shard permanently unable to prove itself unchanged on a
    /// later `codekb update`).
    ///
    /// An empty `entries` slice is a no-op: it does not even acquire the
    /// lock or open a transaction, and returns an empty `Vec`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::FileHashMismatch`] for the first entry
    /// (in iteration order) whose `path` is already recorded in `snapshot`
    /// with a different content hash, and [`StoreError::IdOverflow`] if the
    /// next dense ID would not fit a `u32`.
    pub fn record_files(
        &self,
        snapshot: SnapshotId,
        entries: &[(String, String)],
    ) -> Result<Vec<FileId>, StoreError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let mut next_id: i64 = {
            let mut stmt = tx.prepare_cached(
                "SELECT COALESCE(MAX(id), -1) + 1 FROM files WHERE snapshot_id = ?1",
            )?;
            stmt.query_row(params![snapshot_sql], |row| row.get(0))?
        };

        let mut ids = Vec::with_capacity(entries.len());
        for (path, content_hash) in entries {
            let existing: Option<(i64, String)> = {
                let mut stmt = tx.prepare_cached(
                    "SELECT id, content_hash FROM files WHERE snapshot_id = ?1 AND path = ?2",
                )?;
                stmt.query_row(params![snapshot_sql, path], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?
            };

            if let Some((existing_id, existing_hash)) = existing {
                if existing_hash == *content_hash {
                    ids.push(sql_to_file_id(existing_id)?);
                    continue;
                }
                return Err(StoreError::FileHashMismatch {
                    snapshot,
                    path: path.clone(),
                });
            }

            let this_id = next_id;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO files (snapshot_id, id, path, content_hash) \
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                stmt.execute(params![snapshot_sql, this_id, path, content_hash])?;
            }
            ids.push(sql_to_file_id(this_id)?);
            next_id = next_id.checked_add(1).ok_or(StoreError::IdOverflow)?;
        }

        tx.commit()?;
        Ok(ids)
    }

    /// Look up the content hash recorded for `path` in `snapshot`'s
    /// discovery-time `files` table (populated by [`Store::record_file`]),
    /// if any.
    ///
    /// Distinct from [`Store::files`] (lists every recorded `(id, path)`
    /// pair but not its hash): Phase 11 incremental updates
    /// (`plan/codekb.md` Phase 11) compare a shard's previously recorded
    /// hash for a path against a fresh read of that same path, one path at
    /// a time, which this targets directly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn file_hash(
        &self,
        snapshot: SnapshotId,
        path: &str,
    ) -> Result<Option<String>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let hash: Option<String> = guard
            .query_row(
                "SELECT content_hash FROM files WHERE snapshot_id = ?1 AND path = ?2",
                params![snapshot_sql, path],
                |row| row.get(0),
            )
            .optional()?;
        Ok(hash)
    }

    /// Bulk sibling of [`Store::file_hash`]: every `(path, content_hash)`
    /// pair recorded in `snapshot`'s discovery-time `files` table, in one
    /// query.
    ///
    /// Plan/codekb.md's incremental-update performance work, Part A:
    /// `codekb-cli`'s shard-reuse path used to call [`Store::file_hash`]
    /// once per tracked file across every reused shard -- roughly 78,000
    /// point queries on a single-file Autoware incremental update (2,591
    /// reused shards, ~30 files apiece). Every one of those calls reads the
    /// same `snapshot`, so preloading the whole table once and looking paths
    /// up in the returned map replaces all of them with one query.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn file_hashes(&self, snapshot: SnapshotId) -> Result<HashMap<String, String>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt =
            guard.prepare("SELECT path, content_hash FROM files WHERE snapshot_id = ?1")?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            let path: String = row.get(0)?;
            let content_hash: String = row.get(1)?;
            Ok((path, content_hash))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, content_hash) = row?;
            out.insert(path, content_hash);
        }
        Ok(out)
    }

    /// Record the outcome of one extractor invocation within `snapshot`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, or [`StoreError::IdOverflow`] if the next dense run
    /// ID would not fit a `u32`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the extractor_runs table's columns 1:1; the plan's Phase 1 design fixes this signature"
    )]
    pub fn record_extractor_run(
        &self,
        snapshot: SnapshotId,
        build_context: Option<BuildContextId>,
        extractor_name: &str,
        extractor_version: &str,
        protocol_version: Option<u32>,
        status: ExtractorRunStatus,
        diagnostics: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let build_context_sql = build_context.map(build_context_id_to_sql);
        let protocol_version_sql = protocol_version.map(i64::from);

        let next_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), -1) + 1 FROM extractor_runs WHERE snapshot_id = ?1",
            params![snapshot_sql],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO extractor_runs \
             (snapshot_id, id, build_context_id, extractor_name, extractor_version, \
              protocol_version, status, diagnostics) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                snapshot_sql,
                next_id,
                build_context_sql,
                extractor_name,
                extractor_version,
                protocol_version_sql,
                extractor_run_status_to_text(status),
                diagnostics,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Batched form of [`Store::record_extractor_run`]: records every entry
    /// in `runs` within `snapshot`, in one transaction, in `runs`' iteration
    /// order (dense run IDs are assigned in that same order, exactly as
    /// calling [`Store::record_extractor_run`] once per entry, in order,
    /// would have assigned them).
    ///
    /// Plan/codekb.md's incremental-update performance work, Part A:
    /// `codekb-cli`'s shard-reuse path used to call
    /// [`Store::record_extractor_run`] once per reused shard (one
    /// transaction plus two round trips apiece); this collapses every
    /// reused shard's run into one transaction.
    ///
    /// An empty `runs` is a no-op that still validates `snapshot`'s
    /// mutability, returning immediately without inserting anything.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, or [`StoreError::IdOverflow`] if a dense run ID would
    /// not fit a `u32`.
    pub fn record_extractor_runs_batch(
        &self,
        snapshot: SnapshotId,
        runs: &[ExtractorRunRecord<'_>],
    ) -> Result<(), StoreError> {
        if runs.is_empty() {
            return Ok(());
        }

        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let mut next_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), -1) + 1 FROM extractor_runs WHERE snapshot_id = ?1",
            params![snapshot_sql],
            |row| row.get(0),
        )?;

        {
            let mut stmt = tx.prepare(
                "INSERT INTO extractor_runs \
                 (snapshot_id, id, build_context_id, extractor_name, extractor_version, \
                  protocol_version, status, diagnostics) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for run in runs {
                let build_context_sql = run.build_context.map(build_context_id_to_sql);
                let protocol_version_sql = run.protocol_version.map(i64::from);
                stmt.execute(params![
                    snapshot_sql,
                    next_id,
                    build_context_sql,
                    run.extractor_name,
                    run.extractor_version,
                    protocol_version_sql,
                    extractor_run_status_to_text(run.status),
                    run.diagnostics,
                ])?;
                next_id = next_id.checked_add(1).ok_or(StoreError::IdOverflow)?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// List every build context interned in `snapshot`, as
    /// `(id, language, identity_hash)` triples ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored language string is not
    /// recognized.
    pub fn build_contexts(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(BuildContextId, Language, String)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, language, identity_hash FROM build_contexts \
             WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            let id: i64 = row.get(0)?;
            let language: String = row.get(1)?;
            let identity_hash: String = row.get(2)?;
            Ok((id, language, identity_hash))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, language, identity_hash) = row?;
            out.push((
                sql_to_build_context_id(id)?,
                language_from_text(&language)?,
                identity_hash,
            ));
        }
        Ok(out)
    }

    /// Every build context that has a registered shard in `snapshot` --
    /// i.e. every `snapshot_shards.build_context_id`, one per row (that
    /// column is already `UNIQUE (snapshot_id, build_context_id)`, so no
    /// context can appear twice) -- as opposed to [`Store::build_contexts`],
    /// which lists every INTERNED context regardless of whether extraction
    /// produced a shard for it.
    ///
    /// `codekb-validate`'s `fact_context_exists` rule (rule 8) uses this
    /// instead of scanning every `symbol`/`relation`/`call_site`/`evidence`
    /// row:
    /// since migration 7, a shard's facts are read back with their build
    /// context injected as one constant per shard (not stored per fact row
    /// at all -- see `facts.rs`'s translation readers), so checking every
    /// registered shard's own build context once is equivalent to checking
    /// every fact's, at a cost proportional to the number of SHARDS rather
    /// than the number of FACTS.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`]/[`StoreError::IdOverflow`] on database
    /// failure.
    pub fn registered_shard_build_contexts(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<BuildContextId>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT DISTINCT build_context_id FROM snapshot_registrations \
                 WHERE snapshot_id = ?1",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| row.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(sql_to_build_context_id(row?)?);
        }
        Ok(out)
    }

    /// Look up the JSON payload interned for `build_context` within
    /// `snapshot` (the same string [`Store::intern_build_context`] was
    /// given, opaque to this crate).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::BuildContextNotFound`] if no such build
    /// context exists in `snapshot`, or [`StoreError::Sqlite`] on any other
    /// database failure.
    pub fn build_context_payload(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
    ) -> Result<String, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let bc_sql = build_context_id_to_sql(build_context);
        let payload: Option<String> = guard
            .query_row(
                "SELECT payload FROM build_contexts WHERE snapshot_id = ?1 AND id = ?2",
                params![snapshot_sql, bc_sql],
                |row| row.get(0),
            )
            .optional()?;
        payload.ok_or(StoreError::BuildContextNotFound {
            snapshot,
            build_context,
        })
    }

    /// List every file recorded in `snapshot`'s discovery-time `files`
    /// table (populated by [`Store::record_file`]), as `(id, path)` pairs
    /// ordered by ID.
    ///
    /// Distinct from [`crate::Store::fact_files`], which reads the
    /// *extractor* session's own file table (`fact_files`) instead: Phase 5
    /// normalization (`codekb-normalize`) reconciles the two by path.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored file ID does not fit its
    /// storage width.
    pub fn files(&self, snapshot: SnapshotId) -> Result<Vec<(FileId, String)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt =
            guard.prepare("SELECT id, path FROM files WHERE snapshot_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, path) = row?;
            out.push((sql_to_file_id(id)?, path));
        }
        Ok(out)
    }

    /// Records `counts` -- `(kind, count)` pairs of local workspace-member
    /// Cargo targets `codekb_build_rust::context::discover_contexts`
    /// excluded purely because of their target kind (`test`/`bench`/
    /// `example`/`custom-build`; `docs/semantic-model.md` section 2.3;
    /// `plan/codekb.md` item 29) -- within `snapshot`, so a query's
    /// coverage block can later name the excluded classes instead of
    /// leaving them structurally invisible.
    ///
    /// Idempotent per `(snapshot, kind)`: recording the same kind again
    /// (for example a `codekb update` that re-runs discovery for an
    /// existing, still-`Creating` snapshot) replaces its stored count
    /// rather than accumulating alongside it. An empty `counts` slice is a
    /// documented no-op -- exactly what a language with no analogous blind
    /// spot (C++ discovery today) records: nothing is written, so
    /// [`Store::excluded_target_kinds`] returns an empty list for this
    /// snapshot unless a later call records something.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state.
    pub fn record_excluded_target_kinds(
        &self,
        snapshot: SnapshotId,
        counts: &[(String, u32)],
    ) -> Result<(), StoreError> {
        if counts.is_empty() {
            return Ok(());
        }

        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        for (kind, count) in counts {
            tx.execute(
                "INSERT INTO excluded_target_kinds (snapshot_id, kind, count) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT (snapshot_id, kind) DO UPDATE SET count = excluded.count",
                params![snapshot_sql, kind, i64::from(*count)],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Lists the excluded-target-kind counts [`Store::record_excluded_target_kinds`]
    /// recorded for `snapshot`, as `(kind, count)` pairs ordered by kind
    /// name. Empty when nothing was ever recorded for this snapshot
    /// (`docs/semantic-model.md` section 2.3; `plan/codekb.md` item 29): a
    /// C++-only snapshot, or a Rust discovery run that excluded nothing,
    /// both report no blind spot rather than an absent one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::IdOverflow`] if a stored count does not fit a `u32`.
    pub fn excluded_target_kinds(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(String, u32)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT kind, count FROM excluded_target_kinds \
             WHERE snapshot_id = ?1 ORDER BY kind",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            let kind: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((kind, count))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (kind, count) = row?;
            out.push((kind, i64_to_u32(count)?));
        }
        Ok(out)
    }

    /// List every extractor run recorded in `snapshot`, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored status string is not
    /// recognized.
    pub fn extractor_runs(&self, snapshot: SnapshotId) -> Result<Vec<ExtractorRun>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT id, build_context_id, extractor_name, extractor_version, \
             protocol_version, status, diagnostics \
             FROM extractor_runs WHERE snapshot_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            let id: i64 = row.get(0)?;
            let build_context_id: Option<i64> = row.get(1)?;
            let extractor_name: String = row.get(2)?;
            let extractor_version: String = row.get(3)?;
            let protocol_version: Option<i64> = row.get(4)?;
            let status: String = row.get(5)?;
            let diagnostics: Option<String> = row.get(6)?;
            Ok((
                id,
                build_context_id,
                extractor_name,
                extractor_version,
                protocol_version,
                status,
                diagnostics,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                build_context_id,
                extractor_name,
                extractor_version,
                protocol_version,
                status,
                diagnostics,
            ) = row?;
            out.push(ExtractorRun {
                id: i64_to_u32(id)?,
                build_context: build_context_id.map(sql_to_build_context_id).transpose()?,
                extractor_name,
                extractor_version,
                protocol_version: protocol_version.map(i64_to_u32).transpose()?,
                status: extractor_run_status_from_text(&status)?,
                diagnostics,
            });
        }
        Ok(out)
    }
}
