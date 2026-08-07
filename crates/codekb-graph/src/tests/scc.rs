//! [`tarjan_scc`]/[`topological_order`] tests.

use crate::graph::CallGraph;
use crate::{CyclesPresent, tarjan_scc, topological_order};

use super::helpers::must_edge;

#[test]
fn two_node_cycle_forms_one_scc_and_blocks_topological_order() {
    let graph = CallGraph::from_parts([], [must_edge(0, 1, 1), must_edge(1, 0, 2)], []);

    let sccs = tarjan_scc(&graph);
    assert_eq!(sccs, vec![vec![0, 1]]);

    match topological_order(&graph) {
        Err(CyclesPresent(cycles)) => assert_eq!(cycles, vec![vec![0, 1]]),
        Ok(order) => panic!("expected CyclesPresent, got a topological order {order:?}"),
    }
}

#[test]
fn self_loop_is_a_cyclic_singleton_component() {
    let graph = CallGraph::from_parts([], [must_edge(0, 0, 1)], []);
    let sccs = tarjan_scc(&graph);
    assert_eq!(sccs, vec![vec![0]]);
    assert!(topological_order(&graph).is_err());
}

#[test]
fn two_components_plus_an_isolated_node() {
    // Component 1: A(0) <-> B(1). Component 2: C(2) <-> D(3). E(4) is
    // isolated (no edges at all).
    let graph = CallGraph::from_parts(
        [4],
        [
            must_edge(0, 1, 1),
            must_edge(1, 0, 2),
            must_edge(2, 3, 3),
            must_edge(3, 2, 4),
        ],
        [],
    );

    let mut sccs = tarjan_scc(&graph);
    sccs.sort();
    assert_eq!(sccs, vec![vec![0, 1], vec![2, 3], vec![4]]);
}

#[test]
fn acyclic_graph_yields_a_valid_topological_order() {
    // Diamond DAG: A(0) -> B(1) -> D(3), A(0) -> C(2) -> D(3).
    let graph = CallGraph::from_parts(
        [],
        [
            must_edge(0, 1, 1),
            must_edge(0, 2, 2),
            must_edge(1, 3, 3),
            must_edge(2, 3, 4),
        ],
        [],
    );

    let order = topological_order(&graph).expect("acyclic graph must produce an order");
    assert_eq!(order.len(), 4);
    let position = |node: u32| {
        order
            .iter()
            .position(|&n| n == node)
            .expect("node in order")
    };
    assert!(position(0) < position(1));
    assert!(position(0) < position(2));
    assert!(position(1) < position(3));
    assert!(position(2) < position(3));
}

#[test]
fn scc_output_order_is_deterministic() {
    let graph = CallGraph::from_parts(
        [],
        [
            must_edge(0, 1, 1),
            must_edge(1, 0, 2),
            must_edge(2, 3, 3),
            must_edge(3, 2, 4),
        ],
        [],
    );
    assert_eq!(tarjan_scc(&graph), tarjan_scc(&graph));
}

/// Iterative Tarjan must not overflow the native call stack on a long
/// chain -- this is the entire point of using an explicit heap-allocated
/// work stack instead of recursion.
#[test]
fn tarjan_scc_survives_a_long_chain() {
    const LENGTH: u32 = 10_000;
    let nodes: Vec<u32> = (0..LENGTH).collect();
    // Build 0 -> 1 -> 2 -> ... -> (LENGTH - 1) without any bare arithmetic:
    // consecutive pairs come from zipping the node list against itself
    // offset by one, and the call-site id comes from `enumerate`.
    let edges: Vec<_> = nodes
        .iter()
        .zip(nodes.iter().skip(1))
        .enumerate()
        .map(|(call_site, (&from, &to))| {
            must_edge(from, to, u32::try_from(call_site).expect("fits u32"))
        })
        .collect();
    let graph = CallGraph::from_parts([], edges, []);

    let sccs = tarjan_scc(&graph);
    assert_eq!(sccs.len(), nodes.len());
    assert!(sccs.iter().all(|component| component.len() == 1));

    let order = topological_order(&graph).expect("a chain is acyclic");
    assert_eq!(order, nodes);
}
