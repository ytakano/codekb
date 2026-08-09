//! [`find_paths`]/[`reachable_within`] tests.

use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

use codekb_schema::{CandidateCompleteness, DispatchKind, EdgeModality, ResolutionFailure};

use crate::{
    CallGraph, CandidateCompletenessExt, EdgeFilters, PathQuery, find_paths, reachable_within,
};

use super::helpers::{
    BC0, BC1, cross_context_edge, diamond, empty_candidate, may_edge, must_edge, must_edge_in,
    unresolved,
};

fn base_query(from: u32, to: u32) -> PathQuery {
    PathQuery {
        from,
        to,
        build_contexts: None,
        include_candidates: true,
        require_candidate_completeness: None,
        max_depth: 10,
        max_paths: 100,
        deadline: None,
    }
}

// --- Diamond: exact paths, modality fold, include_candidates ---

#[test]
fn diamond_with_candidates_finds_both_legs_and_folds_modality() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);
    let result = find_paths(&graph, &base_query(0, 3));

    assert_eq!(result.paths.len(), 2);
    assert!(!result.truncated);

    let must_leg = &result.paths[0];
    assert_eq!(
        must_leg.edges.iter().map(|e| e.target).collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert_eq!(must_leg.modality, EdgeModality::Must);

    let may_leg = &result.paths[1];
    assert_eq!(
        may_leg.edges.iter().map(|e| e.target).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(
        may_leg.modality,
        EdgeModality::May,
        "a path through one May edge is a May path"
    );
}

#[test]
fn exact_only_query_excludes_the_may_leg_entirely() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);
    let mut query = base_query(0, 3);
    query.include_candidates = false;

    let result = find_paths(&graph, &query);
    assert_eq!(result.paths.len(), 1);
    assert_eq!(result.paths[0].modality, EdgeModality::Must);
    assert_eq!(
        result.paths[0]
            .edges
            .iter()
            .map(|e| e.target)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
}

// --- Candidate completeness filter ---

#[test]
fn completeness_filter_excludes_candidate_below_the_required_floor() {
    let graph = CallGraph::from_parts(
        [],
        [may_edge(0, 1, 1, CandidateCompleteness::RepositoryLocal)],
        [],
    );
    let mut query = base_query(0, 1);
    query.require_candidate_completeness = Some(CandidateCompleteness::CompleteWithinRepository);

    let result = find_paths(&graph, &query);
    assert!(
        result.paths.is_empty(),
        "RepositoryLocal must not satisfy a CompleteWithinRepository floor"
    );
}

#[test]
fn completeness_filter_includes_candidate_meeting_the_required_floor() {
    let graph = CallGraph::from_parts(
        [],
        [may_edge(0, 1, 1, CandidateCompleteness::RepositoryLocal)],
        [],
    );

    for required in [None, Some(CandidateCompleteness::RepositoryLocal)] {
        let mut query = base_query(0, 1);
        query.require_candidate_completeness = required;
        let result = find_paths(&graph, &query);
        assert_eq!(result.paths.len(), 1, "required = {required:?}");
    }
}

#[test]
fn exact_edges_always_pass_the_completeness_floor() {
    let graph = CallGraph::from_parts([], [must_edge(0, 1, 1)], []);
    let mut query = base_query(0, 1);
    query.require_candidate_completeness = Some(CandidateCompleteness::CompleteWithinBuildContext);

    let result = find_paths(&graph, &query);
    assert_eq!(
        result.paths.len(),
        1,
        "Must edges are exempt from the floor"
    );
}

#[test]
fn completeness_filter_applies_identically_to_a_cross_context_widened_edge() {
    // A merge-time-widened edge is a `May` edge like any other: the
    // completeness floor filters it exactly the same way it filters a
    // `Base` candidate edge (docs/semantic-model.md section 3.2 -- the
    // filter operates on the edge's *effective* completeness, regardless of
    // provenance).
    let graph = CallGraph::from_parts(
        [],
        [cross_context_edge(0, 1, 1, CandidateCompleteness::Partial)],
        [],
    );
    let mut query = base_query(0, 1);
    query.require_candidate_completeness = Some(CandidateCompleteness::RepositoryLocal);

    let result = find_paths(&graph, &query);
    assert!(
        result.paths.is_empty(),
        "a Partial cross-context edge must not satisfy a RepositoryLocal floor"
    );

    query.require_candidate_completeness = Some(CandidateCompleteness::Partial);
    let result = find_paths(&graph, &query);
    assert_eq!(result.paths.len(), 1);
    assert_eq!(
        result.paths[0].edges[0].provenance,
        codekb_schema::EdgeProvenance::CrossContext
    );
}

// --- max_depth ---

#[test]
fn max_depth_prevents_paths_longer_than_the_cap() {
    // Chain A(0) -> B(1) -> C(2) -> D(3): three edges from A to D.
    let graph = CallGraph::from_parts(
        [],
        [must_edge(0, 1, 1), must_edge(1, 2, 2), must_edge(2, 3, 3)],
        [],
    );
    let mut query = base_query(0, 3);
    query.max_depth = 2;

    let result = find_paths(&graph, &query);
    assert!(result.paths.is_empty());
    assert!(result.truncated, "an expansion was pruned at max_depth");
}

#[test]
fn max_depth_high_enough_finds_the_chain() {
    let graph = CallGraph::from_parts(
        [],
        [must_edge(0, 1, 1), must_edge(1, 2, 2), must_edge(2, 3, 3)],
        [],
    );
    let mut query = base_query(0, 3);
    query.max_depth = 3;

    let result = find_paths(&graph, &query);
    assert_eq!(result.paths.len(), 1);
    assert!(!result.truncated);
}

// --- max_paths ---

#[test]
fn max_paths_caps_results_and_marks_truncated() {
    // A(0) fans out to D(4) via X1(1), X2(2), X3(3), each one hop away.
    let graph = CallGraph::from_parts(
        [],
        [
            must_edge(0, 1, 1),
            must_edge(0, 2, 2),
            must_edge(0, 3, 3),
            must_edge(1, 4, 4),
            must_edge(2, 4, 5),
            must_edge(3, 4, 6),
        ],
        [],
    );
    let mut query = base_query(0, 4);
    query.max_paths = 2;

    let result = find_paths(&graph, &query);
    assert_eq!(result.paths.len(), 2);
    assert!(result.truncated);
    // Deterministic: the two lowest-numbered branches are found first.
    assert_eq!(
        result.paths[0]
            .edges
            .iter()
            .map(|e| e.target)
            .collect::<Vec<_>>(),
        vec![1, 4]
    );
    assert_eq!(
        result.paths[1]
            .edges
            .iter()
            .map(|e| e.target)
            .collect::<Vec<_>>(),
        vec![2, 4]
    );
}

// --- deadline ---

#[test]
fn deadline_already_past_returns_immediately_with_no_panic() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);
    let mut query = base_query(0, 3);
    query.deadline = Instant::now().checked_sub(Duration::from_secs(1));
    assert!(
        query.deadline.is_some(),
        "test setup: deadline must be Some"
    );

    let result = find_paths(&graph, &query);
    assert!(result.paths.is_empty());
    assert!(result.unresolved_frontier.is_empty());
    assert!(result.truncated);
}

// --- cycles / simple-path constraint ---

#[test]
fn cycle_terminates_without_finding_an_unreachable_target() {
    // A(0) <-> B(1); C(2) is a disconnected node the search should never
    // reach.
    let graph = CallGraph::from_parts([2], [must_edge(0, 1, 1), must_edge(1, 0, 2)], []);
    let result = find_paths(&graph, &base_query(0, 2));
    assert!(result.paths.is_empty());
    assert!(!result.truncated);
}

#[test]
fn cycle_does_not_produce_infinitely_many_paths_to_a_reachable_target() {
    // A(0) <-> B(1), and A(0) -> D(2) directly: exactly one simple path to
    // D, even though the A/B cycle offers infinitely many non-simple walks.
    let graph = CallGraph::from_parts(
        [],
        [must_edge(0, 1, 1), must_edge(1, 0, 2), must_edge(0, 2, 3)],
        [],
    );
    let result = find_paths(&graph, &base_query(0, 2));
    assert_eq!(result.paths.len(), 1);
    assert!(!result.truncated);
}

// --- unresolved frontier ---

#[test]
fn unresolved_frontier_includes_visited_dead_ends_but_not_unvisited_nodes() {
    // A(0) -> B(1) (Must); B has an unresolved call site and no outgoing
    // edges (a dead end relative to target D(2), which is unreachable). Z(3)
    // is disconnected and has its own unresolved call site that must never
    // appear: the search never visits it.
    let graph = CallGraph::from_parts(
        [3],
        [must_edge(0, 1, 1)],
        [
            (1, unresolved(100, ResolutionFailure::TypeInferenceFailure)),
            (3, unresolved(200, ResolutionFailure::ParseFailure)),
        ],
    );

    let result = find_paths(&graph, &base_query(0, 2));
    assert!(result.paths.is_empty());
    assert_eq!(result.unresolved_frontier.len(), 1);
    assert_eq!(
        result.unresolved_frontier[0].reason,
        ResolutionFailure::TypeInferenceFailure
    );
}

#[test]
fn unresolved_frontier_on_a_found_path_appears_exactly_once() {
    // A(0) -> B(1) -> C(2); B has one unresolved call site unrelated to the
    // A->B->C path itself, but B is on the found path so it is part of the
    // visited frontier.
    let graph = CallGraph::from_parts(
        [],
        [must_edge(0, 1, 1), must_edge(1, 2, 2)],
        [(
            1,
            unresolved(50, ResolutionFailure::UnresolvedMacroExpansion),
        )],
    );

    let result = find_paths(&graph, &base_query(0, 2));
    assert_eq!(result.paths.len(), 1);
    assert_eq!(result.unresolved_frontier.len(), 1);
    assert_eq!(result.unresolved_frontier[0].call_site.0, 50);
}

// --- empty-candidate frontier (mirrors the unresolved frontier above) ---

#[test]
fn empty_candidate_frontier_includes_visited_dead_ends_but_not_unvisited_nodes() {
    // A(0) -> B(1) (Must); B has an empty candidate-set call site and no
    // outgoing edges (a dead end relative to target D(2), which is
    // unreachable). Z(3) is disconnected and has its own empty candidate
    // set that must never appear: the search never visits it.
    let graph = CallGraph::from_parts_with_empty_candidates(
        [3],
        [must_edge(0, 1, 1)],
        [],
        [
            (
                1,
                empty_candidate(
                    100,
                    DispatchKind::CxxVirtual,
                    CandidateCompleteness::Partial,
                ),
            ),
            (
                3,
                empty_candidate(
                    200,
                    DispatchKind::RustTraitObject,
                    CandidateCompleteness::Unknown,
                ),
            ),
        ],
    );

    let result = find_paths(&graph, &base_query(0, 2));
    assert!(result.paths.is_empty());
    assert!(
        result.unresolved_frontier.is_empty(),
        "an empty candidate set is not a resolution failure"
    );
    assert_eq!(result.empty_candidate_frontier.len(), 1);
    assert_eq!(result.empty_candidate_frontier[0].call_site.0, 100);
    assert_eq!(
        result.empty_candidate_frontier[0].completeness,
        CandidateCompleteness::Partial
    );
}

#[test]
fn empty_candidate_frontier_on_a_found_path_appears_exactly_once_and_stays_out_of_unresolved() {
    // A(0) -> B(1) -> C(2); B has one empty candidate-set call site
    // unrelated to the A->B->C path itself, but B is on the found path so
    // it is part of the visited frontier -- and it must never be folded
    // into `unresolved_frontier` (docs/semantic-model.md section 3.1).
    let graph = CallGraph::from_parts_with_empty_candidates(
        [],
        [must_edge(0, 1, 1), must_edge(1, 2, 2)],
        [],
        [(
            1,
            empty_candidate(
                50,
                DispatchKind::RustTraitObject,
                CandidateCompleteness::RepositoryLocal,
            ),
        )],
    );

    let result = find_paths(&graph, &base_query(0, 2));
    assert_eq!(result.paths.len(), 1);
    assert!(result.unresolved_frontier.is_empty());
    assert_eq!(result.empty_candidate_frontier.len(), 1);
    assert_eq!(result.empty_candidate_frontier[0].call_site.0, 50);
}

// --- determinism ---

#[test]
fn identical_queries_produce_identical_results() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);
    let query = base_query(0, 3);

    let first = find_paths(&graph, &query);
    let second = find_paths(&graph, &query);
    assert_eq!(first, second);
}

// --- build-context filter ---

#[test]
fn build_context_filter_restricts_the_search_to_selected_contexts() {
    let graph = CallGraph::from_parts(
        [],
        [must_edge_in(0, 1, 1, BC0), must_edge_in(1, 2, 2, BC1)],
        [],
    );

    let mut only_bc0 = base_query(0, 2);
    only_bc0.build_contexts = Some(BTreeSet::from([BC0]));
    assert!(find_paths(&graph, &only_bc0).paths.is_empty());

    let mut both = base_query(0, 2);
    both.build_contexts = Some(BTreeSet::from([BC0, BC1]));
    assert_eq!(find_paths(&graph, &both).paths.len(), 1);
}

// --- reachable_within ---

#[test]
fn reachable_within_unions_forward_and_reverse_neighborhoods() {
    let graph = diamond(CandidateCompleteness::RepositoryLocal);
    let filters = EdgeFilters {
        include_candidates: true,
        ..EdgeFilters::default()
    };

    let one_hop = reachable_within(&graph, 0, 1, &filters);
    assert_eq!(one_hop, HashSet::from([1, 2]));

    let two_hop = reachable_within(&graph, 0, 2, &filters);
    assert_eq!(two_hop, HashSet::from([1, 2, 3]));
}

#[test]
fn reachable_within_never_includes_the_origin_itself() {
    let graph = CallGraph::from_parts([], [must_edge(0, 1, 1), must_edge(1, 0, 2)], []);
    let filters = EdgeFilters::default();
    let reached = reachable_within(&graph, 0, 5, &filters);
    assert!(!reached.contains(&0));
    assert!(reached.contains(&1));
}

#[test]
fn candidate_completeness_ranking_used_by_the_query_filter_is_reachable_here_too() {
    // Smoke-check that the extension trait used internally by the filter is
    // part of this module's public surface via `crate::CandidateCompletenessExt`.
    assert!(
        CandidateCompleteness::CompleteWithinBuildContext
            .meets(CandidateCompleteness::RepositoryLocal)
    );
}
