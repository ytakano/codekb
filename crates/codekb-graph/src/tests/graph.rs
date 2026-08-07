//! [`CallGraph`] construction and neighborhood-query tests.

use codekb_schema::CandidateCompleteness;

use crate::{CallGraph, callees_of, callers_of};

use super::helpers::{diamond, may_edge, must_edge};

#[test]
fn from_parts_seeds_isolated_nodes_with_no_edges() {
    let graph = CallGraph::from_parts([0, 1, 2], [must_edge(0, 1, 1)], []);
    assert!(graph.contains_node(0));
    assert!(graph.contains_node(1));
    assert!(graph.contains_node(2));
    assert!(!graph.contains_node(3));
    assert_eq!(graph.nodes().collect::<Vec<_>>(), vec![0, 1, 2]);
}

#[test]
fn edge_endpoints_are_implicitly_nodes_even_if_not_seeded() {
    // Node 5 is only ever mentioned as an edge endpoint, never in the seed
    // list: it must still show up as a graph node.
    let graph = CallGraph::from_parts([0], [must_edge(0, 5, 1)], []);
    assert!(graph.contains_node(5));
}

#[test]
fn callers_and_callees_are_sorted_and_deterministic() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);

    let callees = callees_of(&graph, 0, true);
    let targets: Vec<u32> = callees.iter().map(|edge| edge.target).collect();
    assert_eq!(targets, vec![1, 2]);

    let caller_edges = callers_of(&graph, 3, true);
    let sources: Vec<u32> = caller_edges.iter().map(|edge| edge.caller).collect();
    assert_eq!(sources, vec![1, 2]);
}

#[test]
fn exact_only_neighborhood_excludes_may_edges() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);

    let callees = callees_of(&graph, 0, false);
    let targets: Vec<u32> = callees.iter().map(|edge| edge.target).collect();
    // Only the `Must` leg (A -> B) remains; the `May` leg (A -> C) is
    // excluded entirely.
    assert_eq!(targets, vec![1]);
}

#[test]
fn neighborhood_of_a_node_with_no_edges_is_empty() {
    let graph = CallGraph::from_parts([0, 1], [must_edge(0, 1, 1)], []);
    assert!(callers_of(&graph, 0, true).is_empty());
    assert!(callees_of(&graph, 1, true).is_empty());
}

#[test]
fn multiple_call_sites_between_the_same_pair_all_appear() {
    let graph = CallGraph::from_parts(
        [],
        [
            must_edge(0, 1, 1),
            must_edge(0, 1, 2),
            may_edge(0, 1, 3, CandidateCompleteness::Unknown),
        ],
        [],
    );
    assert_eq!(callees_of(&graph, 0, true).len(), 3);
    assert_eq!(callees_of(&graph, 0, false).len(), 2);
    assert_eq!(callers_of(&graph, 1, true).len(), 3);
}
