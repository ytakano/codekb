//! Migration 6 tables (Part 3 of the merge-time candidate widening effort):
//! `widened_call_targets` and `effective_completeness`, the merge-time
//! candidate-set widening overlay `codekb-normalize`'s widening pass writes
//! on top of the identity overlay in `norm.rs`.
//!
//! Both tables are a *derived overlay only*, exactly like `norm.rs`'s
//! `norm_*` tables: normalization never deletes or rewrites a
//! `call_sites`/`call_targets` row, so a call site with no row in either
//! table here simply inherits its base fact -- no widened targets, and its
//! own `Resolution::CandidateSet` completeness unchanged. Both writers are
//! guarded to the `Normalizing` lifecycle state via
//! [`crate::norm::ensure_normalizing`], the same guard
//! [`Store::write_normalization`] uses, for the same reason (this overlay
//! belongs to one specific pipeline step, not "some mutable state").
//!
//! * `widened_call_targets(snapshot, call_site_id, target_norm_id,
//!   provenance)`: `provenance` is a [`codekb_schema::EdgeProvenance`] (see
//!   that enum's doc comment for the two sources today). Either: every norm
//!   symbol `codekb-normalize` found reachable from a `candidate_set` call
//!   site's `declared_target` through the snapshot-wide `overrides` chain
//!   that the call site's own build context did not already name as a
//!   `call_target` (`cross_context`); or every concrete function a
//!   `RelationKind::BindsFunctionPointer` relation anywhere in the snapshot
//!   binds to the function-pointer field named by an
//!   `Unresolved(UnknownFunctionPointerTarget)` call site's `declared_target`
//!   (`function_pointer_binding`, plan/codekb.md item 43 Stage FP-2).
//! * `effective_completeness(snapshot, call_site_id, completeness)`: the
//!   coarse partial-degradation overlay applied snapshot-wide once at least
//!   one extractor run failed (docs/semantic-model.md section 3.2):
//!   present only for a `candidate_set` call site whose effective
//!   completeness differs from its base `Resolution::CandidateSet`
//!   completeness. Stage FP-2 reuses this same table for a call site that
//!   has NO base `CandidateCompleteness` at all (its resolution is
//!   `Unresolved`): a row here is what makes such a site's derived
//!   `function_pointer_binding` candidates carry a completeness at all, and
//!   it is always [`CandidateCompleteness::Unknown`] -- "no completeness
//!   statement can be made" -- since an unindexed translation unit could
//!   always bind another function to the field and, unlike the
//!   `candidate_set` case, there is no per-context "as extracted" value to
//!   weaken from.

use codekb_schema::{CallSiteId, CandidateCompleteness, EdgeProvenance, SnapshotId};
use rusqlite::{Connection, params};

use crate::error::StoreError;
use crate::facts::{
    call_site_id_to_sql, enum_from_text, enum_to_text, map_duplicate, sql_to_call_site_id,
};
use crate::norm::ensure_normalizing;
use crate::store::{Store, i64_to_u32, snapshot_id_to_sql};

impl Store {
    /// Atomically writes `rows` (one row per `(call_site, widened target)`
    /// pair) to `widened_call_targets` for `snapshot`.
    ///
    /// An empty `rows` is a legal no-op call: `codekb-normalize` calls this
    /// once per `normalize_snapshot` run regardless of whether any call site
    /// actually widened, so absence of any row correctly means "nothing
    /// widened" rather than "widening never ran".
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotNormalizing`] if `snapshot` is not currently
    /// `Normalizing`, [`StoreError::DuplicateFact`] if any row collides with
    /// an existing primary key (nothing is committed in that case), and
    /// [`StoreError::IdOverflow`] if an id does not fit its storage width.
    pub fn write_widened_call_targets(
        &self,
        snapshot: SnapshotId,
        rows: &[(CallSiteId, u32, EdgeProvenance)],
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_normalizing(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        for (call_site, target_norm_id, provenance) in rows {
            insert_widened_call_target(
                &tx,
                snapshot_sql,
                snapshot,
                *call_site,
                *target_norm_id,
                *provenance,
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Every `widened_call_targets` row stored in `snapshot`, ordered by
    /// `(call_site_id, target_norm_id)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn all_widened_call_targets(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(CallSiteId, u32, EdgeProvenance)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT call_site_id, target_norm_id, provenance FROM widened_call_targets \
             WHERE snapshot_id = ?1 ORDER BY call_site_id, target_norm_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (call_site_id, target_norm_id, provenance) = row?;
            out.push((
                sql_to_call_site_id(call_site_id)?,
                i64_to_u32(target_norm_id)?,
                enum_from_text(&provenance)?,
            ));
        }
        Ok(out)
    }

    /// Atomically writes `rows` (one row per call site whose effective
    /// completeness differs from its base completeness) to
    /// `effective_completeness` for `snapshot`.
    ///
    /// An empty `rows` is a legal no-op call, exactly like
    /// [`Store::write_widened_call_targets`]: absence of a row means "no
    /// degradation", not "degradation never ran".
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotNormalizing`] if `snapshot` is not currently
    /// `Normalizing`, [`StoreError::DuplicateFact`] if any row collides with
    /// an existing primary key (nothing is committed in that case), and
    /// [`StoreError::IdOverflow`] if an id does not fit its storage width.
    pub fn write_effective_completeness(
        &self,
        snapshot: SnapshotId,
        rows: &[(CallSiteId, CandidateCompleteness)],
    ) -> Result<(), StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_normalizing(&tx, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        for (call_site, completeness) in rows {
            insert_effective_completeness(&tx, snapshot_sql, snapshot, *call_site, *completeness)?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Every `effective_completeness` row stored in `snapshot`, ordered by
    /// `call_site_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn all_effective_completeness(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(CallSiteId, CandidateCompleteness)>, StoreError> {
        let guard = self.lock()?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT call_site_id, completeness FROM effective_completeness \
             WHERE snapshot_id = ?1 ORDER BY call_site_id",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (call_site_id, completeness) = row?;
            out.push((
                sql_to_call_site_id(call_site_id)?,
                enum_from_text(&completeness)?,
            ));
        }
        Ok(out)
    }
}

fn insert_widened_call_target(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    call_site: CallSiteId,
    target_norm_id: u32,
    provenance: EdgeProvenance,
) -> Result<(), StoreError> {
    let call_site_sql = call_site_id_to_sql(call_site);
    let provenance_text = enum_to_text(&provenance)?;
    map_duplicate(
        tx.execute(
            "INSERT INTO widened_call_targets \
             (snapshot_id, call_site_id, target_norm_id, provenance) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                snapshot_sql,
                call_site_sql,
                i64::from(target_norm_id),
                provenance_text
            ],
        ),
        "widened_call_targets",
        snapshot,
    )
}

fn insert_effective_completeness(
    tx: &Connection,
    snapshot_sql: i64,
    snapshot: SnapshotId,
    call_site: CallSiteId,
    completeness: CandidateCompleteness,
) -> Result<(), StoreError> {
    let call_site_sql = call_site_id_to_sql(call_site);
    let completeness_text = enum_to_text(&completeness)?;
    map_duplicate(
        tx.execute(
            "INSERT INTO effective_completeness (snapshot_id, call_site_id, completeness) \
             VALUES (?1, ?2, ?3)",
            params![snapshot_sql, call_site_sql, completeness_text],
        ),
        "effective_completeness",
        snapshot,
    )
}
