//! Bounded semantic call-graph engine (plan/codekb.md Phase 7: "Semantic
//! Call Graph and Rust Graph Engine").
//!
//! [`load_call_graph`] builds a [`CallGraph`] -- forward and reverse call
//! indexes over one snapshot's norm-id symbol space -- from a
//! `codekb-store` [`Store`](codekb_store::Store). From there:
//!
//! * [`find_paths`] answers bounded, filtered "is there a path from A to B"
//!   queries, folding edge modality (docs/semantic-model.md section 3.4)
//!   into a path modality and collecting the unresolved frontier
//!   (docs/semantic-model.md section 5.6) touched during the search.
//! * [`reachable_within`] answers bounded "what's within N hops"
//!   neighborhood queries in both call directions.
//! * [`callers_of`]/[`callees_of`] give sorted, deterministic direct
//!   neighbor views, filterable to exact-only.
//! * [`tarjan_scc`]/[`topological_order`] expose the graph's cycle structure
//!   over its exact-plus-candidate edge set.
//!
//! Every one of these operates purely on dense norm ids (`u32`); resolving a
//! symbol name or [`codekb_schema::StableSymbolKey`] to a norm id is the
//! query layer's job (plan Phase 11), not this crate's.

mod cache;
mod completeness;
mod edge;
mod error;
mod graph;
mod neighbors;
mod query;
mod scc;

#[cfg(test)]
mod tests;

pub use cache::{GRAPH_CACHE_FORMAT_VERSION, load_call_graph_cached};
pub use completeness::CandidateCompletenessExt;
pub use edge::{CallEdge, EdgeFilters, EmptyCandidateSite, UnresolvedSite};
pub use error::GraphError;
pub use graph::{CallGraph, load_call_graph};
pub use neighbors::{callees_of, callers_of};
pub use query::{Path, PathQuery, PathResult, find_paths, reachable_within};
pub use scc::{CyclesPresent, tarjan_scc, topological_order};
