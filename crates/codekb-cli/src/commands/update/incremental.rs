//! Phase 11 incremental-update decision logic (plan/codekb.md Phase 11:
//! "Incremental Semantic Updates"): which build-context shards from the
//! previous active snapshot can be reused unmodified in a new snapshot, and
//! copying a reused shard's facts across.
//!
//! A child module of `update.rs` (Rust's file-plus-directory module
//! convention: `update.rs` declares `mod incremental;`, and this file lives
//! at `update/incremental.rs`), kept separate purely to keep the already-long
//! extraction orchestration in `update.rs` readable. Every item here is
//! `pub(super)` and reaches back into `update.rs` (`IngestSink`, `increment`,
//! `hash_repo_relative_file`) as an ordinary parent-module privacy
//! relationship, not a public API of this crate.

use codekb_core::RepoRoot;
use codekb_schema::{BuildContextId, Language, SnapshotId};
use codekb_store::{ExtractorRunStatus, Store};

use super::{IngestSink, hash_repo_relative_file, increment};
use crate::error::CliError;

/// The outcome of planning one discovered build context against the
/// previous active snapshot (if any): reuse its previous shard's facts
/// verbatim, or extract it fresh, with a human-readable reason recorded
/// either way. `plan/codekb.md` Phase 11 asks only that *failed* shard
/// extraction stay visible in coverage metadata; this goes a little further
/// and records a reason for every fresh extraction, reused or not, so
/// `codekb update`'s own summary explains itself.
pub(super) enum ShardDecision {
    /// Reuse the facts already ingested for `prev_context` in
    /// `prev_snapshot`. `extractor_version`/`protocol_version` are copied
    /// from the `Succeeded` run that made this shard eligible for reuse, so
    /// [`reuse_shard`] can record a matching extractor run without a second,
    /// separately-racing lookup.
    Reuse {
        prev_snapshot: SnapshotId,
        prev_context: BuildContextId,
        extractor_version: String,
        protocol_version: Option<u32>,
    },
    /// Extract this context fresh, for `reason`.
    Extract { reason: String },
}

/// The running tally of shard-level decisions across one `codekb update`
/// run, folded into [`super::UpdateSummary`] once extraction finishes.
#[derive(Debug, Default)]
pub(super) struct ShardPlan {
    /// New-snapshot [`BuildContextId`]s whose facts were reused verbatim
    /// from the previous active snapshot.
    pub(super) reused: Vec<BuildContextId>,
    /// New-snapshot [`BuildContextId`]s that were extracted fresh.
    pub(super) extracted: Vec<BuildContextId>,
    /// Every `extracted` entry's reason, keyed by its
    /// [`BuildContextId`]'s `.0` (a plain `u32`, so the map's key type does
    /// not need `BuildContextId` to grow an `Ord`/`Display` impl of its own
    /// just for this).
    pub(super) invalidation_reasons: std::collections::BTreeMap<u32, String>,
}

/// Decides whether the build context identified by `(language,
/// identity_hash)` -- already interned into the snapshot currently being
/// extracted -- can reuse `prev_snapshot`'s matching shard, per the plan's
/// three reuse conditions: a previous context with the same identity hash
/// exists, its shard's last extractor run succeeded, and every file that
/// shard's facts referenced still hashes the same on disk.
///
/// `full` forces [`ShardDecision::Extract`] unconditionally (`codekb update
/// --full`): the plan's Phase 6 equivalence gate needs both an incremental
/// and a from-scratch path available on demand, not merely as an emergent
/// property of an empty repository.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads can produce.
pub(super) fn decide_shard(
    store: &Store,
    repo: &RepoRoot,
    prev_snapshot: Option<SnapshotId>,
    language: Language,
    identity_hash: &str,
    full: bool,
) -> Result<ShardDecision, CliError> {
    if full {
        return Ok(ShardDecision::Extract {
            reason: "full update requested".to_owned(),
        });
    }
    let Some(prev_snapshot) = prev_snapshot else {
        return Ok(ShardDecision::Extract {
            reason: "new context".to_owned(),
        });
    };

    let prev_context = store
        .build_contexts(prev_snapshot)?
        .into_iter()
        .find(|(_, prev_language, prev_hash)| {
            *prev_language == language && prev_hash == identity_hash
        })
        .map(|(id, _, _)| id);
    let Some(prev_context) = prev_context else {
        return Ok(ShardDecision::Extract {
            reason: "new context".to_owned(),
        });
    };

    let prev_run = store
        .extractor_runs(prev_snapshot)?
        .into_iter()
        .find(|run| {
            run.build_context == Some(prev_context) && run.status == ExtractorRunStatus::Succeeded
        });
    let Some(prev_run) = prev_run else {
        return Ok(ShardDecision::Extract {
            reason: "previous shard failed".to_owned(),
        });
    };

    let prev_batch = store.shard_batch(prev_snapshot, prev_context)?;
    for file in &prev_batch.files {
        let Some(prev_hash) = store.file_hash(prev_snapshot, &file.relative_path)? else {
            // Never recorded (or recorded outside `prev_snapshot`, which
            // cannot happen): treat exactly like an unreadable file, since
            // there is nothing to compare against.
            return Ok(ShardDecision::Extract {
                reason: format!("unreadable file {}", file.relative_path),
            });
        };
        match hash_repo_relative_file(repo, &file.relative_path) {
            Some(current_hash) if current_hash == prev_hash => {}
            Some(_) => {
                return Ok(ShardDecision::Extract {
                    reason: format!("changed file {}", file.relative_path),
                });
            }
            None => {
                return Ok(ShardDecision::Extract {
                    reason: format!("unreadable file {}", file.relative_path),
                });
            }
        }
    }

    Ok(ShardDecision::Reuse {
        prev_snapshot,
        prev_context,
        extractor_version: prev_run.extractor_version,
        protocol_version: prev_run.protocol_version,
    })
}

/// Copies `prev_context`'s shard from `prev_snapshot` into `sink.snapshot`
/// under `new_context`, returning the number of symbols/relations/call
/// sites it carried (for [`super::UpdateSummary::cxx_facts`]/
/// [`super::UpdateSummary::rust_facts`]).
///
/// Steps: copy the shard entirely inside SQLite
/// ([`codekb_store::Store::copy_shard`], id-shifting through `sink.offsets`
/// as it goes), record every file it referenced, and record a
/// `"shard-reuse"` extractor run. This used to reconstruct the shard as a
/// [`codekb_schema::FactBatch`] ([`Store::shard_batch`]), retag its build
/// context, shift it, and re-`ingest_batch` it -- a full decode/re-encode of
/// every fact row through Rust, and `shard_batch` alone rescans the whole
/// snapshot every time it is called (dogfooding on this repository found
/// this was the dominant cost of a no-op `codekb update`: dozens of shards,
/// each rescanning every fact already in the previous snapshot).
/// `copy_shard` does the same copy as one `INSERT ... SELECT` per fact
/// family, so no fact from this shard ever crosses into Rust here.
///
/// [`Store::fact_files`] (not [`Store::shard_batch`]) supplies the file list
/// to record: `copy_shard` advances `sink.offsets.files` past exactly the
/// file ids this shard copied, so the files whose id falls in
/// `[old_file_offset, new_file_offset)` in `sink.snapshot`'s `fact_files`
/// table are exactly (and only) this shard's -- no other call ever writes
/// into that range, since offsets only ever advance. `fact_files` reads
/// `sink.snapshot`'s session-wide file table (bounded by the repository's
/// file count), not the whole fact set, so this stays cheap.
///
/// Each file's hash is recorded using the value [`decide_shard`] already
/// read from `prev_snapshot` -- *not* re-read and re-hashed from disk here.
/// That is deliberate, not a shortcut: [`decide_shard`] already proved this
/// exact path currently hashes the same as `prev_snapshot`'s record;
/// re-reading it a second time within the same single-threaded,
/// single-process update would not catch anything that check did not
/// already catch (any change between the two reads is the same TOCTOU
/// window that exists between any other two lines of this pipeline), so it
/// would only cost an extra read per file for no additional safety.
///
/// `codekb status --semantic`'s coverage logic already counts any
/// `Succeeded` run as indexed regardless of `extractor_name`, so recording
/// this reused shard's run as `"shard-reuse"` / `Succeeded` (rather than
/// inventing a status [`codekb_store::ExtractorRunStatus`] has no variant
/// for) makes a fully-reused update report the same coverage as a freshly
/// extracted one.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads/writes can
/// produce.
pub(super) fn reuse_shard(
    prev_snapshot: SnapshotId,
    prev_context: BuildContextId,
    new_context: BuildContextId,
    extractor_version: &str,
    protocol_version: Option<u32>,
    sink: &mut IngestSink<'_>,
) -> Result<usize, CliError> {
    let old_file_offset = sink.offsets.files;
    let stats = sink.store.copy_shard(
        prev_snapshot,
        prev_context,
        sink.snapshot,
        new_context,
        sink.offsets,
    )?;
    let new_file_offset = sink.offsets.files;
    let facts = stats
        .symbols
        .checked_add(stats.relations)
        .and_then(|total| total.checked_add(stats.call_sites))
        .ok_or(CliError::CountOverflow)?;

    for file in sink.store.fact_files(sink.snapshot)? {
        if file.id.0 < old_file_offset || file.id.0 >= new_file_offset {
            continue;
        }
        if let Some(hash) = sink.store.file_hash(prev_snapshot, &file.relative_path)? {
            sink.store
                .record_file(sink.snapshot, &file.relative_path, &hash)?;
            increment(&mut sink.summary.files_recorded)?;
        }
    }

    sink.store.record_extractor_run(
        sink.snapshot,
        Some(new_context),
        "shard-reuse",
        extractor_version,
        protocol_version,
        ExtractorRunStatus::Succeeded,
        Some(&format!("reused from snapshot {}", prev_snapshot.0)),
    )?;

    Ok(facts)
}
