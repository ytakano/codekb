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
//!   snapshot ([`Store::intern_build_context`], [`Store::record_file`],
//!   [`Store::record_extractor_run`]);
//! * snapshot garbage collection ([`Store::collect_garbage`]);
//! * semantic fact storage — evidence, symbols, relations, call sites, and
//!   call targets — ingested transactionally per batch
//!   ([`Store::ingest_batch`]) and read back through
//!   [`Store::fact_counts`], [`Store::symbol_by_qualified_name`],
//!   [`Store::call_sites_by_caller`], [`Store::call_targets_of`], and
//!   [`Store::relations_of`] (`plan/codekb.md` Phase 2).

mod contexts;
mod error;
mod facts;
mod migrations;
mod store;

#[cfg(test)]
mod tests;

pub use contexts::{ExtractorRun, ExtractorRunStatus};
pub use error::StoreError;
pub use facts::{FactCounts, IngestStats};
pub use store::{SnapshotMeta, Store};
