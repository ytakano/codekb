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
//!   [`Store::record_file`], [`Store::record_extractor_run`]), plus the
//!   excluded-Rust-target-kind counts a query's coverage block surfaces
//!   (`plan/codekb.md` item 29: [`Store::record_excluded_target_kinds`],
//!   [`Store::excluded_target_kinds`]);
//! * snapshot garbage collection ([`Store::collect_garbage`]);
//! * semantic fact storage — evidence, symbols, relations, call sites, and
//!   call targets — ingested per batch as one shard per build context it
//!   names ([`Store::ingest_batch`]/[`Store::ingest_session`]; `plan/
//!   codekb.md`'s O-3 shard-sharing redesign) and read back through
//!   [`Store::fact_counts`], [`Store::symbol_by_qualified_name`],
//!   [`Store::call_sites_by_caller`], [`Store::call_targets_of`],
//!   [`Store::relations_of`], and the unfiltered `Store::all_*` readers,
//!   every one of which synthesizes each fact's snapshot-scoped *virtual*
//!   id from its shard's own stored id plus whatever offset that shard was
//!   registered under in this particular snapshot (`plan/codekb.md` Phase
//!   2; see the `facts` module docs for the full design);
//! * the Phase 5 normalization identity overlay
//!   ([`Store::write_normalization`], [`Store::norm_symbols`],
//!   [`Store::norm_id_of`], [`Store::session_symbols_of`],
//!   [`Store::all_norm_symbol_map`], [`Store::norm_files`]; see the `norm`
//!   module docs) -- the SQL side of `codekb-normalize`'s
//!   `normalize_snapshot`. As of migration 11, every symbol-to-norm-id
//!   answer above is derived at read time from `symbols.stable_key_id`
//!   joined against `norm_symbols.stable_key_id`, not read back from a
//!   materialized per-symbol map;
//! * the merge-time candidate-set widening overlay
//!   ([`Store::write_widened_call_targets`], [`Store::all_widened_call_targets`],
//!   [`Store::write_effective_completeness`], [`Store::all_effective_completeness`];
//!   see the `widen` module docs) -- also written by `codekb-normalize`'s
//!   `normalize_snapshot`, layered strictly on top of the identity overlay
//!   above and never rewriting a base `call_sites`/`call_targets` row;
//! * Phase 11 shard sharing ([`Store::reuse_session`], which registers an
//!   already-ingested shard into another snapshot without copying a single
//!   fact row; [`Store::shard_file_paths`], the lightweight file-path-only
//!   projection `codekb status`'s staleness check and the incremental
//!   update path's own invalidation decision use instead of decoding a
//!   whole shard just to read its file list; [`Store::all_shard_file_paths`],
//!   the same projection batched for every registered shard in a snapshot at
//!   once; [`Store::shard_batch`], kept as this crate's own translation-test
//!   oracle; and [`Store::file_hash`], the discovery-time file-hash lookup
//!   those same invalidation decisions compare a fresh read against -- see
//!   the `reuse` module docs);
//! * the persistent, snapshot-independent stat-based hash cache
//!   ([`Store::load_stat_cache`], [`Store::upsert_stat_cache`],
//!   [`StatCacheEntry`]) that lets `codekb update` skip re-reading and
//!   re-hashing a file whose `stat(2)` identity has not changed since the
//!   last update -- see the `stat_cache` module docs.

mod contexts;
mod error;
mod facts;
mod migrations;
mod norm;
mod reuse;
mod stat_cache;
mod store;
mod widen;

#[cfg(test)]
mod tests;

pub use contexts::{ExtractorRun, ExtractorRunRecord, ExtractorRunStatus};
pub use error::StoreError;
pub use facts::{
    FactCounts, IngestStats, SessionPlacement, ShardGroup, ShardRegistration, SymbolNormResolver,
    ValidationEvidence, ValidationSymbol,
};
pub use norm::NormSymbol;
pub use reuse::{CopyStats, ReuseStats};
pub use stat_cache::StatCacheEntry;
pub use store::{SnapshotMeta, Store};
