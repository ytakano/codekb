//! Sorted, deterministic caller/callee neighborhood queries (plan/codekb.md
//! Phase 7 "Forward and reverse call indexes").

use codekb_schema::EdgeModality;

use crate::edge::CallEdge;
use crate::graph::CallGraph;

/// Every edge whose target is `node`, i.e. every direct caller of `node`.
///
/// When `include_candidates` is `false`, only `Must` edges (exact
/// resolution) are returned. Results are sorted by `(caller, call_site)` so
/// two calls with the same arguments return identically-ordered results.
#[must_use]
pub fn callers_of(graph: &CallGraph, node: u32, include_candidates: bool) -> Vec<&CallEdge> {
    let mut edges: Vec<&CallEdge> = graph
        .incoming(node)
        .iter()
        .filter(|edge| include_candidates || edge.modality == EdgeModality::Must)
        .collect();
    edges.sort_by_key(|edge| (edge.caller, edge.call_site));
    edges
}

/// Every edge whose caller is `node`, i.e. every direct callee of `node`.
///
/// When `include_candidates` is `false`, only `Must` edges (exact
/// resolution) are returned. Results are sorted by `(target, call_site)` so
/// two calls with the same arguments return identically-ordered results.
#[must_use]
pub fn callees_of(graph: &CallGraph, node: u32, include_candidates: bool) -> Vec<&CallEdge> {
    let mut edges: Vec<&CallEdge> = graph
        .outgoing(node)
        .iter()
        .filter(|edge| include_candidates || edge.modality == EdgeModality::Must)
        .collect();
    edges.sort_by_key(|edge| (edge.target, edge.call_site));
    edges
}
