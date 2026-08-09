//! Unit tests for `codekb-graph` (plan/codekb.md Phase 7), split by concern:
//!
//! * `helpers` -- shared synthetic-graph builders.
//! * `graph` -- [`crate::CallGraph`] construction and neighborhood queries
//!   ([`crate::callers_of`]/[`crate::callees_of`]).
//! * `query` -- [`crate::find_paths`]/[`crate::reachable_within`].
//! * `scc` -- [`crate::tarjan_scc`]/[`crate::topological_order`].
//! * `store_backed` -- one end-to-end test through a real `codekb-store`
//!   snapshot, normalized via `codekb-normalize`.
//! * `cache` -- [`crate::load_call_graph_cached`]'s on-disk cache (plan/codekb.md
//!   item 18, Phase C-1): hit, corrupt-file, and wrong-snapshot cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

mod cache;
mod graph;
mod helpers;
mod query;
mod scc;
mod store_backed;
