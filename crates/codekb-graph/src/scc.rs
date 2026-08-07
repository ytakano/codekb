//! Tarjan strongly-connected-components and topological ordering
//! (plan/codekb.md Phase 7).
//!
//! Both operate on the **exact-plus-candidate** edge set: every [`CallEdge`]
//! in the graph is considered regardless of modality, build context, or
//! candidate completeness. A cycle that exists only through a `May` edge is
//! still a cycle for these purposes -- narrowing to `Must`-only reachability
//! is [`crate::find_paths`]'s and [`crate::reachable_within`]'s job, via
//! their filters.
//!
//! [`tarjan_scc`] is iterative (an explicit heap-allocated work stack, no
//! native recursion), so it does not overflow the call stack on a large or
//! deeply-chained graph -- see the `tarjan_scc_survives_a_long_chain` test.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::graph::CallGraph;

/// [`topological_order`] failed because `graph` contains at least one cycle.
///
/// Carries every cyclic strongly-connected component (each with more than
/// one member, or a single member with a self-loop) as found by
/// [`tarjan_scc`]. Producing a partial order over the acyclic remainder via
/// the SCC condensation is not implemented: a caller that hits this error
/// gets the cycles themselves, not a best-effort ordering.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("graph contains cyclic strongly-connected component(s): {0:?}")]
pub struct CyclesPresent(pub Vec<Vec<u32>>);

/// One node's position in [`tarjan_scc`]'s iterative work stack: its
/// (sorted, deduplicated) successors, and how many have been tried so far.
struct Work {
    node: u32,
    neighbors: Vec<u32>,
    next: usize,
}

/// Computes every strongly-connected component of `graph`'s exact-plus-
/// candidate edge set via Tarjan's algorithm, iteratively.
///
/// Returns components in Tarjan's natural discovery-closing order (reverse
/// topological order of the condensation: a component with no edges to any
/// later component in this list is closed, and therefore appears, first),
/// each component's members sorted ascending. Both orderings are fully
/// determined by `graph`'s node and edge sets, so two calls on the same
/// graph produce identical output.
#[must_use]
pub fn tarjan_scc(graph: &CallGraph) -> Vec<Vec<u32>> {
    let mut index_of: HashMap<u32, usize> = HashMap::new();
    let mut lowlink_of: HashMap<u32, usize> = HashMap::new();
    let mut on_stack: HashSet<u32> = HashSet::new();
    let mut path_stack: Vec<u32> = Vec::new();
    let mut next_index: usize = 0;
    let mut sccs: Vec<Vec<u32>> = Vec::new();

    for start in graph.nodes() {
        if index_of.contains_key(&start) {
            continue;
        }

        let mut work: Vec<Work> = vec![Work {
            node: start,
            neighbors: sorted_successors(graph, start),
            next: 0,
        }];
        index_of.insert(start, next_index);
        lowlink_of.insert(start, next_index);
        next_index = next_index.saturating_add(1);
        path_stack.push(start);
        on_stack.insert(start);

        while let Some(frame) = work.last_mut() {
            let node = frame.node;
            let Some(&neighbor) = frame.neighbors.get(frame.next) else {
                // Every neighbor has been tried: close `node` out, folding
                // its finished lowlink into its DFS-tree parent (if any),
                // and emit an SCC when `node` is its component's root.
                work.pop();
                let node_low = get_or_zero(&lowlink_of, node);
                if let Some(parent) = work.last() {
                    let parent_low = get_or_zero(&lowlink_of, parent.node);
                    lowlink_of.insert(parent.node, parent_low.min(node_low));
                }
                if node_low == get_or_zero(&index_of, node) {
                    let mut component = Vec::new();
                    while let Some(member) = path_stack.pop() {
                        on_stack.remove(&member);
                        component.push(member);
                        if member == node {
                            break;
                        }
                    }
                    component.sort_unstable();
                    sccs.push(component);
                }
                continue;
            };
            frame.next = frame.next.saturating_add(1);

            if let Entry::Vacant(entry) = index_of.entry(neighbor) {
                entry.insert(next_index);
                lowlink_of.insert(neighbor, next_index);
                next_index = next_index.saturating_add(1);
                path_stack.push(neighbor);
                on_stack.insert(neighbor);
                work.push(Work {
                    node: neighbor,
                    neighbors: sorted_successors(graph, neighbor),
                    next: 0,
                });
            } else if on_stack.contains(&neighbor) {
                // Back edge to a node still on the path stack: its *index*
                // (not lowlink) is a valid bound because it is an ancestor
                // in the current DFS tree.
                let neighbor_index = get_or_zero(&index_of, neighbor);
                let node_low = get_or_zero(&lowlink_of, node);
                lowlink_of.insert(node, node_low.min(neighbor_index));
            }
        }
    }

    sccs
}

/// Computes a topological order over `graph`'s exact-plus-candidate edge
/// set.
///
/// # Errors
///
/// Returns [`CyclesPresent`] carrying every cyclic strongly-connected
/// component if `graph` is not a DAG -- computing a partial order over the
/// acyclic remainder is deliberately not attempted (see [`CyclesPresent`]'s
/// docs).
pub fn topological_order(graph: &CallGraph) -> Result<Vec<u32>, CyclesPresent> {
    let sccs = tarjan_scc(graph);
    let cycles: Vec<Vec<u32>> = sccs
        .iter()
        .filter(|component| is_cyclic_component(graph, component))
        .cloned()
        .collect();
    if !cycles.is_empty() {
        return Err(CyclesPresent(cycles));
    }

    // Every component is a single, self-loop-free node. Tarjan closes
    // (and therefore emits) a component only after every component it can
    // reach has already been emitted, so this list is already in reverse
    // topological order; reversing it puts sources first.
    let mut order: Vec<u32> = sccs.into_iter().flatten().collect();
    order.reverse();
    Ok(order)
}

/// A component is cyclic if it has more than one member, or its single
/// member has an edge to itself.
fn is_cyclic_component(graph: &CallGraph, component: &[u32]) -> bool {
    if component.len() > 1 {
        return true;
    }
    let Some(&node) = component.first() else {
        return false;
    };
    graph.outgoing(node).iter().any(|edge| edge.target == node)
}

/// Sorted, deduplicated successor list of `node` over every edge (exact and
/// candidate alike).
fn sorted_successors(graph: &CallGraph, node: u32) -> Vec<u32> {
    let mut targets: Vec<u32> = graph
        .outgoing(node)
        .iter()
        .map(|edge| edge.target)
        .collect();
    targets.sort_unstable();
    targets.dedup();
    targets
}

/// Reads `key` out of `map`, which [`tarjan_scc`] always populates before
/// this is ever called (every node it reads here is one it inserted into
/// both `index_of` and `lowlink_of` at push time, and neither map entry is
/// ever removed) -- this is an internal loop invariant of this module, not
/// a property of caller-supplied data, so a missing key here would be a bug
/// in this function rather than a malformed graph. `debug_assert!` catches
/// that bug in tests/debug builds; the `0` fallback keeps this function
/// total (never panics) in release builds instead of corrupting behavior
/// via an unwrap.
fn get_or_zero(map: &HashMap<u32, usize>, key: u32) -> usize {
    debug_assert!(
        map.contains_key(&key),
        "tarjan_scc: internal invariant violated, missing index/lowlink for a visited node"
    );
    map.get(&key).copied().unwrap_or(0)
}
