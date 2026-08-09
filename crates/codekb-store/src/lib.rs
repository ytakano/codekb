//! SQLite snapshot store, migrations, and snapshot lifecycle bookkeeping
//! (`plan/codekb.md` Phase 1: "Snapshot, Build Context, and Storage
//! Foundation").
//!
//! [`Store`] owns a single SQLite connection and provides:
//!
//! * embedded schema migrations tracked via `PRAGMA user_version`
//!   ([`Store::open`]);
//! * the snapshot lifecycle state machine ([`Store::create_snapshot`],
//!   [`Store::advance_snapshot`], [`Store::activate_snapshot`],
//!   [`Store::active_snapshot`], [`Store::list_snapshots`],
//!   [`Store::snapshot_meta`]);
//! * build-context, file, and extractor-run bookkeeping scoped to a
//!   snapshot ([`Store::intern_build_context`], [`Store::build_context_payload`],
//!   [`Store::record_file`], [`Store::record_extractor_run`]);
//! * snapshot garbage collection ([`Store::collect_garbage`]);
//! * semantic fact storage — evidence, symbols, relations, call sites, and
//!   call targets — ingested transactionally per batch
//!   ([`Store::ingest_batch`]) and read back through
//!   [`Store::fact_counts`], [`Store::symbol_by_qualified_name`],
//!   [`Store::call_sites_by_caller`], [`Store::call_targets_of`],
//!   [`Store::relations_of`], and the unfiltered `Store::all_*` readers
//!   (`plan/codekb.md` Phase 2); [`Store::ingest_session`] is the
//!   offset-deriving counterpart for callers that ingest more than one
//!   extractor session's batches into the same snapshot, so their
//!   independently-numbered ids never collide, without the caller tracking
//!   an offset itself (`plan/codekb.md`'s O-3 shard-sharing redesign,
//!   commit 1) -- [`FactOffsets`] is the offset type that scheme used to
//!   require callers to thread themselves, kept only for one pre-existing
//!   external test fixture (see its own doc comment);
//! * the Phase 5 normalization identity overlay
//!   ([`Store::write_normalization`], [`Store::norm_symbols`],
//!   [`Store::norm_id_of`], [`Store::session_symbols_of`],
//!   [`Store::all_norm_symbol_map`], [`Store::norm_files`]; see the `norm`
//!   module docs) -- the SQL side of `codekb-normalize`'s
//!   `normalize_snapshot`;
//! * the merge-time candidate-set widening overlay
//!   ([`Store::write_widened_call_targets`], [`Store::all_widened_call_targets`],
//!   [`Store::write_effective_completeness`], [`Store::all_effective_completeness`];
//!   see the `widen` module docs) -- also written by `codekb-normalize`'s
//!   `normalize_snapshot`, layered strictly on top of the identity overlay
//!   above and never rewriting a base `call_sites`/`call_targets` row;
//! * Phase 11 shard-level fact reconstruction
//!   ([`Store::shard_batch`]/[`retag_context`]; see the `reuse` module docs
//!   for why these are kept even though no production caller uses them
//!   anymore), [`Store::reuse_session`], the offset-deriving, in-SQLite
//!   `INSERT ... SELECT` copy `codekb-cli`'s incremental update path uses to
//!   copy an unchanged shard's facts into a new snapshot instead of
//!   re-extracting it, [`Store::shard_file_paths`], the lightweight
//!   file-path-only projection `codekb status`'s staleness check and the
//!   incremental update path's own invalidation decision use instead of
//!   decoding a whole shard just to read its file list, and
//!   [`Store::file_hash`], the discovery-time file-hash lookup those same
//!   invalidation decisions compare a fresh read against.

mod contexts;
mod error;
mod facts;
mod migrations;
mod norm;
mod offsets;
mod reuse;
mod store;
mod widen;

#[cfg(test)]
mod tests;

pub use contexts::{ExtractorRun, ExtractorRunStatus};
pub use error::StoreError;
pub use facts::{FactCounts, IngestStats};
pub use norm::NormSymbol;
pub use offsets::FactOffsets;
pub use reuse::{CopyStats, ReuseStats, retag_context};
pub use store::{SnapshotMeta, Store};
