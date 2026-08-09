//! [`CallGraph`] construction and neighborhood-query tests.

use codekb_schema::{
    CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance, ResolutionFailure,
};

use crate::{CallGraph, callees_of, callers_of};

use super::helpers::{
    cross_context_edge, diamond, empty_candidate, may_edge, must_edge, unresolved,
};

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

// --- empty-candidate side table (mirrors the unresolved side table) ---

#[test]
fn empty_candidate_sites_are_keyed_by_caller_and_isolated_from_unresolved() {
    // Node 0's empty candidate set must not leak into node 1's slot, and
    // node 1's unresolved site must not leak into `empty_candidates_at`
    // (the two side tables are kept fully separate, docs/semantic-model.md
    // section 3.1).
    let graph = CallGraph::from_parts_with_empty_candidates(
        [],
        [],
        [(1, unresolved(50, ResolutionFailure::ParseFailure))],
        [(
            0,
            empty_candidate(
                10,
                DispatchKind::RustTraitObject,
                CandidateCompleteness::RepositoryLocal,
            ),
        )],
    );

    let sites = graph.empty_candidates_at(0);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].call_site.0, 10);
    assert_eq!(sites[0].dispatch, DispatchKind::RustTraitObject);
    assert_eq!(
        sites[0].completeness,
        CandidateCompleteness::RepositoryLocal
    );

    assert!(graph.empty_candidates_at(1).is_empty());
    assert!(graph.unresolved_at(0).is_empty());
    assert_eq!(graph.unresolved_at(1).len(), 1);

    // The caller of an empty-candidate-only site is still a graph node,
    // exactly like an unresolved-only caller.
    assert!(graph.contains_node(0));
    assert!(graph.contains_node(1));
}

// --- merge-time candidate-set widening overlay: `EdgeProvenance` ---

#[test]
fn cross_context_edges_appear_in_neighborhoods_with_their_provenance() {
    let graph = CallGraph::from_parts(
        [],
        [
            must_edge(0, 1, 1),
            cross_context_edge(0, 2, 2, CandidateCompleteness::Partial),
        ],
        [],
    );

    let callees = callees_of(&graph, 0, true);
    let widened = callees
        .iter()
        .find(|edge| edge.target == 2)
        .expect("widened edge present in callees");
    assert_eq!(widened.provenance, EdgeProvenance::CrossContext);
    assert_eq!(widened.modality, EdgeModality::May);
    assert_eq!(widened.completeness, Some(CandidateCompleteness::Partial));

    let base = callees
        .iter()
        .find(|edge| edge.target == 1)
        .expect("base edge present in callees");
    assert_eq!(base.provenance, EdgeProvenance::Base);

    // A `CrossContext` edge is still a `May` edge for every existing
    // purpose: excluded from an exact-only neighborhood exactly like an
    // ordinary `Base` candidate edge.
    let exact_only = callees_of(&graph, 0, false);
    assert!(exact_only.iter().all(|edge| edge.target != 2));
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
