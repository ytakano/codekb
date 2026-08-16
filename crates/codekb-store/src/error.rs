//! Errors produced by the `codekb-store` snapshot store.

use codekb_schema::{BuildContextId, SnapshotId, SnapshotState};
use thiserror::Error;

/// Errors produced while opening, migrating, or operating on a
/// [`crate::Store`].
#[derive(Debug, Error)]
pub enum StoreError {
    /// The underlying SQLite connection reported an error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Applying the migration that takes the schema from `from` to `to`
    /// failed.
    #[error("migration from schema version {from} to {to} failed")]
    Migration {
        /// Schema version the database was at before this migration step.
        from: u32,
        /// Schema version this migration step would have produced.
        to: u32,
        /// Underlying SQLite failure.
        source: rusqlite::Error,
    },

    /// The database's `PRAGMA user_version` is newer than this build of
    /// `codekb-store` understands; opening it would risk silently
    /// downgrading its schema.
    #[error(
        "database schema version {found} is newer than the highest version \
         ({supported}) this build of codekb-store supports"
    )]
    NewerSchema {
        /// Schema version recorded in the database.
        found: u32,
        /// Highest schema version this build knows how to migrate to.
        supported: u32,
    },

    /// `snapshot` cannot move from `from` to `to`: that transition is not
    /// part of the Phase 1 snapshot lifecycle exposed through
    /// [`crate::Store::advance_snapshot`].
    #[error("snapshot {snapshot:?} cannot transition from {from:?} to {to:?}")]
    IllegalTransition {
        /// Snapshot the caller tried to advance.
        snapshot: SnapshotId,
        /// State the snapshot was actually in.
        from: SnapshotState,
        /// State the caller requested.
        to: SnapshotState,
    },

    /// No snapshot with this ID exists.
    #[error("snapshot {0:?} not found")]
    SnapshotNotFound(SnapshotId),

    /// `snapshot` was not `Ready`, so it cannot be activated.
    #[error("snapshot {snapshot:?} is not ready for activation (state: {state:?})")]
    NotReady {
        /// Snapshot the caller tried to activate.
        snapshot: SnapshotId,
        /// State the snapshot was actually in.
        state: SnapshotState,
    },

    /// `snapshot` is not in a mutable lifecycle state, so its build
    /// contexts, files, and extractor runs cannot be changed.
    #[error("snapshot {snapshot:?} is frozen in state {state:?} and cannot be mutated")]
    FrozenSnapshot {
        /// Snapshot the caller tried to mutate.
        snapshot: SnapshotId,
        /// State that makes it immutable.
        state: SnapshotState,
    },

    /// `snapshot` was not `Normalizing`, so [`crate::Store::write_normalization`]
    /// refuses to write its output.
    ///
    /// Deliberately stricter than [`StoreError::FrozenSnapshot`]:
    /// `Creating`, `Extracting`, and `Validating` are also mutable states,
    /// but normalization output belongs only to the `Normalizing` step of
    /// the pipeline (plan/codekb.md Phase 5), so writing it from any other
    /// state -- mutable or not -- is rejected.
    #[error("snapshot {snapshot:?} is not in the Normalizing state (state: {state:?})")]
    NotNormalizing {
        /// Snapshot the caller tried to write normalization output to.
        snapshot: SnapshotId,
        /// State the snapshot was actually in.
        state: SnapshotState,
    },

    /// A build context with this `identity_hash` was already interned in
    /// this snapshot with a different payload.
    #[error(
        "build context identity hash {identity_hash:?} already exists in \
         snapshot {snapshot:?} with a different payload"
    )]
    BuildContextPayloadMismatch {
        /// Snapshot the build context was interned into.
        snapshot: SnapshotId,
        /// Identity hash that collided.
        identity_hash: String,
    },

    /// No build context with this ID exists in this snapshot.
    #[error("build context {build_context:?} not found in snapshot {snapshot:?}")]
    BuildContextNotFound {
        /// Snapshot the lookup was scoped to.
        snapshot: SnapshotId,
        /// Build context ID that does not exist in it.
        build_context: BuildContextId,
    },

    /// A file at this path was already recorded in this snapshot with a
    /// different content hash.
    #[error(
        "file {path:?} already exists in snapshot {snapshot:?} with a \
         different content hash"
    )]
    FileHashMismatch {
        /// Snapshot the file was recorded into.
        snapshot: SnapshotId,
        /// Path that collided.
        path: String,
    },

    /// A dense ID (or an intermediate count used to allocate one) no longer
    /// fits its storage width.
    #[error("a dense id overflowed its storage width")]
    IdOverflow,

    /// A fact in an [`crate::Store::ingest_batch`] batch collided with an
    /// existing primary key (or other uniqueness constraint) in `table`.
    ///
    /// The whole batch's transaction is rolled back before this error is
    /// returned, so nothing from a batch that produced this error is ever
    /// committed.
    #[error(
        "fact batch conflicts with an existing row in table {table:?} of \
         snapshot {snapshot:?}; the batch was rolled back"
    )]
    DuplicateFact {
        /// Name of the fact table the conflicting row belongs to.
        table: &'static str,
        /// Snapshot the batch was being ingested into.
        snapshot: SnapshotId,
    },

    /// The database contains a value that violates an invariant this crate
    /// relies on (for example, an unrecognized state string).
    #[error("store data corruption: {0}")]
    Corruption(String),

    /// The internal connection mutex was poisoned by a panic in another
    /// thread while holding the lock.
    #[error("internal store lock was poisoned")]
    LockPoisoned,

    /// A shard being written (`plan/codekb.md`'s O-3 shard-sharing redesign)
    /// has a fact family whose ids are not exactly `0..count`: extraction
    /// output is expected to be dense and `0`-based per session
    /// (`offsets.rs`'s former module docs; every producer -- the C++
    /// driver, `codekb-ra-worker`, and SCIP import -- already emits ids this
    /// way), so a gap or duplicate here means malformed extractor output,
    /// caught once at write time rather than silently accepted and
    /// discovered later as a corrupted virtual-id translation.
    #[error(
        "shard for build context {build_context:?} in snapshot {snapshot:?} has non-dense \
         {family} ids (extraction output must be exactly 0..count)"
    )]
    NonDenseShard {
        /// Snapshot the batch was being ingested into.
        snapshot: SnapshotId,
        /// Build context the offending shard belongs to.
        build_context: BuildContextId,
        /// Name of the fact family whose ids were not dense.
        family: &'static str,
    },

    /// A shard being written references another fact by an id that does not
    /// exist within that same shard (or, for a call target attributing
    /// itself to a build-context group, an id that does not resolve
    /// unambiguously to exactly one group) -- an out-of-range or otherwise
    /// unresolvable intra-shard cross-reference, which is malformed
    /// extractor output rather than something a reader should paper over.
    #[error(
        "shard for build context {build_context:?} in snapshot {snapshot:?} has an \
         out-of-range or unresolvable {field} reference in its {family} rows"
    )]
    OutOfRangeReference {
        /// Snapshot the batch was being ingested into.
        snapshot: SnapshotId,
        /// Build context the offending shard belongs to.
        build_context: BuildContextId,
        /// Name of the fact family the bad reference was found in.
        family: &'static str,
        /// Name of the referencing field.
        field: &'static str,
    },

    /// No shard is registered for `build_context` in `snapshot`
    /// ([`crate::Store::reuse_session`]'s shard-resolution lookup found no
    /// matching `snapshot_shards` row).
    #[error("no shard registered for build context {build_context:?} in snapshot {snapshot:?}")]
    ShardNotFound {
        /// Snapshot the lookup was scoped to.
        snapshot: SnapshotId,
        /// Build context that has no registered shard.
        build_context: BuildContextId,
    },

    /// [`crate::Store::register_existing_block`] was called for a content
    /// hash no `shards` row carries (`crate::facts::block_identity_hash`'s
    /// marker form) -- a caller bug: per-header-dedup plan Stage 3
    /// (plan/codekb.md item 43) requires the hash to already be recognized
    /// (from [`crate::Store::known_block_hashes`], or from an earlier
    /// [`crate::Store::ingest_block_shard`] call in this same process)
    /// before this is ever called.
    #[error("no block shard found for content hash {content_hash:?}")]
    BlockHashNotFound {
        /// The content hash that matched no `shards` row.
        content_hash: String,
    },

    /// [`crate::Store::ingest_block_shard`]'s `batch` named more than one
    /// build context: a per-header-dedup BLOCK group's batch must always be
    /// scoped to the single translation unit extracting it for the first
    /// time (`codekb-cli`'s `ingest_cxx_extraction`), so a batch spanning
    /// more than one is malformed extractor output.
    #[error(
        "block shard batch for build context {build_context:?} in snapshot {snapshot:?} names \
         more than one build context"
    )]
    MultiContextBlock {
        /// Snapshot the batch was being ingested into.
        snapshot: SnapshotId,
        /// The build context the caller intended this block for.
        build_context: BuildContextId,
    },
}
