//! Plain-Rust BFS/DFS reference implementations, cross-checked against the
//! real Ascent programs (plan/codekb.md Phase 8 acceptance criterion:
//! "Results match Rust reference implementations on fixtures").
//!
//! Every `reference_*` function recomputes its relation with a naive
//! fixed-point loop over plain `BTreeSet`s -- deliberately not sharing any
//! code with `hierarchy.rs`/`dependency.rs`/`impact.rs`/`witness.rs`, so a
//! bug in one implementation is unlikely to be mirrored in the other.

use std::collections::{BTreeMap, BTreeSet};

use codekb_schema::EdgeModality;

use crate::{
    EffectKind, LogicInputs, change_impact, compute_hierarchy, effect_reachability, effect_witness,
    reaches_from, transitive_contains, witness_chain,
};

use super::lcg::Lcg;

/// Naive transitive closure of `edges`, by repeated one-step extension to a
/// fixed point. Not reflexive unless a cycle makes it so.
fn reference_transitive_closure(edges: &[(u32, u32)]) -> BTreeSet<(u32, u32)> {
    let mut result: BTreeSet<(u32, u32)> = edges.iter().copied().collect();
    loop {
        let snapshot: Vec<(u32, u32)> = result.iter().copied().collect();
        let mut added = false;
        for &(a, b) in &snapshot {
            for &(c, d) in &snapshot {
                if b == c && result.insert((a, d)) {
                    added = true;
                }
            }
        }
        if !added {
            break;
        }
    }
    result
}

/// Naive definite/possible reachability from every node in `roots`, walking
/// edges `(from, to)` forward: `from` in the reached set adds `to`.
/// `must_edges` alone gives the definite frontier; `must_edges ∪ may_edges`
/// (seeded from the definite set) gives the possible frontier, so
/// "possible" always means "only reachable by crossing at least one `may`
/// edge".
///
/// Used directly by `reference_reaches` (`exact_calls`/`possible_calls` are
/// already the right, forward, direction). `reference_change_impact` needs
/// the opposite walk -- from an affected callee to its caller -- so it
/// flips every edge tuple before calling this helper, rather than reusing
/// it with a different membership test.
fn reference_seeded_reachability(
    roots: &[u32],
    must_edges: &[(u32, u32)],
    may_edges: &[(u32, u32)],
) -> (BTreeSet<(u32, u32)>, BTreeSet<(u32, u32)>) {
    let mut definite = BTreeSet::new();
    let mut possible = BTreeSet::new();

    for &root in roots {
        let mut definite_reach: BTreeSet<u32> = BTreeSet::from([root]);
        loop {
            let mut added = false;
            for &(from, to) in must_edges {
                if definite_reach.contains(&from) && definite_reach.insert(to) {
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        for &node in &definite_reach {
            definite.insert((root, node));
        }

        let mut possible_reach = definite_reach.clone();
        loop {
            let mut added = false;
            for &(from, to) in must_edges.iter().chain(may_edges) {
                if possible_reach.contains(&from) && possible_reach.insert(to) {
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        for &node in &possible_reach {
            if !definite_reach.contains(&node) {
                possible.insert((root, node));
            }
        }
    }

    (definite, possible)
}

fn reference_reaches(
    seeds: &[u32],
    exact_calls: &[(u32, u32)],
    possible_calls: &[(u32, u32)],
) -> (BTreeSet<(u32, u32)>, BTreeSet<(u32, u32)>) {
    reference_seeded_reachability(seeds, exact_calls, possible_calls)
}

fn reference_change_impact(
    exact_calls: &[(u32, u32)],
    possible_calls: &[(u32, u32)],
    overrides: &[(u32, u32)],
    changed: &[u32],
) -> (BTreeSet<(u32, u32)>, BTreeSet<(u32, u32)>) {
    // Impact propagates *against* the call direction: from an affected
    // callee back to its caller. `reference_seeded_reachability` walks
    // `(from, to)` tuples forward (`from` in the reached set adds `to`), so
    // every edge here is flipped to `(callee, caller)` before the walk,
    // rather than reusing `exact_calls`/`possible_calls` as-is with a
    // different membership test (that would just be the same bug the real
    // implementation must not have, restated).
    let exact_reverse: Vec<(u32, u32)> = exact_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();

    // `possible_reverse_dependency` is `possible_calls` flipped, plus one
    // flipped edge per (caller of an override, its base).
    let mut possible_reverse: Vec<(u32, u32)> = possible_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();
    for &(overriding, base) in overrides {
        for &(caller, callee) in exact_calls.iter().chain(possible_calls) {
            if callee == overriding {
                possible_reverse.push((base, caller));
            }
        }
    }

    reference_seeded_reachability(changed, &exact_reverse, &possible_reverse)
}

/// Naive reference for [`effect_reachability`]: reverse reachability from
/// `sources` (a caller transitively has the effect of any callee it calls,
/// directly or transitively), by flipping every call edge to `(callee,
/// caller)` before reusing [`reference_seeded_reachability`] -- the same
/// "flip, then reuse the forward-walk helper" technique
/// `reference_change_impact` uses, deliberately independent of
/// `effects.rs`'s own reversal.
///
/// `reference_seeded_reachability` only subtracts each root's *own* definite
/// reach from its possible reach (matching `reaches_from`'s per-`(root,
/// reached)` subtraction); flattening multiple sources into one node-level
/// tier needs a second, global subtraction on top of that -- a node possibly
/// reached from source A but *definitely* reached from source B must end up
/// only in the merged `definite` set, exactly what `effect_reachability`
/// itself does by flattening [`reaches_from`]'s per-root pairs and
/// subtracting again.
fn reference_effect_reachability(
    sources: &[u32],
    exact_calls: &[(u32, u32)],
    possible_calls: &[(u32, u32)],
) -> (BTreeSet<u32>, BTreeSet<u32>) {
    let reversed_exact: Vec<(u32, u32)> = exact_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();
    let reversed_possible: Vec<(u32, u32)> = possible_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();
    let (definite_pairs, possible_pairs) =
        reference_seeded_reachability(sources, &reversed_exact, &reversed_possible);
    let definite: BTreeSet<u32> = definite_pairs
        .into_iter()
        .map(|(_, reached)| reached)
        .collect();
    let possible_flat: BTreeSet<u32> = possible_pairs
        .into_iter()
        .map(|(_, reached)| reached)
        .collect();
    let possible: BTreeSet<u32> = possible_flat.difference(&definite).copied().collect();
    (definite, possible)
}

#[test]
fn effect_reachability_matches_reference_on_random_graphs() {
    for case in 0..CASE_COUNT {
        let mut rng = Lcg::new(0x5000 + case);
        let (exact_calls, possible_calls) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT);
        let source_count = rng.next_below(5) + 1;
        let sources: Vec<u32> = (0..source_count)
            .map(|_| rng.next_below(NODE_COUNT))
            .collect();

        let inputs = LogicInputs {
            exact_calls: exact_calls.clone(),
            possible_calls: possible_calls.clone(),
            effect_sources: BTreeMap::from([(EffectKind::Panics, sources.clone())]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        let actual_definite: BTreeSet<u32> = result.definitely.iter().copied().collect();
        let actual_possible: BTreeSet<u32> = result.possibly.iter().copied().collect();

        let (expected_definite, expected_possible) =
            reference_effect_reachability(&sources, &exact_calls, &possible_calls);
        assert_eq!(actual_definite, expected_definite, "definite, case {case}");
        assert_eq!(actual_possible, expected_possible, "possible, case {case}");
        assert!(
            actual_definite.is_disjoint(&actual_possible),
            "definite/possible must partition, case {case}"
        );
        for &source in &sources {
            assert!(
                actual_definite.contains(&source),
                "direct source {source} must always be definite, case {case}"
            );
        }

        // Every derived symbol must yield a witness chain whose folded
        // modality matches its own tier exactly (mirrors
        // `change_impact_matches_reference_on_random_graphs`'s witness
        // check for the reverse-dependency case).
        for &symbol in &result.definitely {
            let chain = effect_witness(&inputs, EffectKind::Panics, symbol)
                .unwrap_or_else(|| panic!("definite symbol {symbol} needs a witness, case {case}"));
            // An empty chain (symbol is itself a direct source) folds to
            // `Must` trivially (the identity element), so this assertion
            // covers both the reflexive and the multi-hop case uniformly.
            assert_eq!(
                fold_modality(&chain),
                EdgeModality::Must,
                "definite symbol {symbol} must fold to Must, case {case}"
            );
        }
        for &symbol in &result.possibly {
            let chain = effect_witness(&inputs, EffectKind::Panics, symbol)
                .unwrap_or_else(|| panic!("possible symbol {symbol} needs a witness, case {case}"));
            assert_eq!(
                fold_modality(&chain),
                EdgeModality::May,
                "possible symbol {symbol} must fold to May, case {case}"
            );
        }
    }
}

#[test]
fn effect_reachability_terminates_on_a_self_loop_and_a_two_cycle() {
    let inputs = LogicInputs {
        exact_calls: vec![(0, 0), (1, 2), (2, 1)],
        effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0, 1])]),
        ..Default::default()
    };
    let result = effect_reachability(&inputs, EffectKind::Panics);
    assert_eq!(result.definitely, vec![0, 1, 2]);
}

#[test]
fn effect_reachability_empty_effect_sources_produce_empty_results() {
    let inputs = LogicInputs {
        exact_calls: vec![(1, 0)],
        ..Default::default()
    };
    let result = effect_reachability(&inputs, EffectKind::Throws);
    assert!(result.direct.is_empty());
    assert!(result.definitely.is_empty());
    assert!(result.possibly.is_empty());
    assert_eq!(effect_witness(&inputs, EffectKind::Throws, 0), None);
}

/// Builds a random graph of `edge_count` edges over `node_count` nodes,
/// each edge independently `Must` or `May` (roughly evenly split).
fn random_edges(
    rng: &mut Lcg,
    node_count: u32,
    edge_count: u32,
) -> (Vec<(u32, u32)>, Vec<(u32, u32)>) {
    let mut must = Vec::new();
    let mut may = Vec::new();
    for _ in 0..edge_count {
        let from = rng.next_below(node_count);
        let to = rng.next_below(node_count);
        if rng.next_below(2) == 0 {
            must.push((from, to));
        } else {
            may.push((from, to));
        }
    }
    (must, may)
}

const NODE_COUNT: u32 = 50;
const EDGE_COUNT: u32 = 200;
const CASE_COUNT: u64 = 20;

#[test]
fn transitive_inheritance_matches_reference_on_random_graphs() {
    for case in 0..CASE_COUNT {
        let mut rng = Lcg::new(0x1000 + case);
        let (inherits, _) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT);
        let inputs = LogicInputs {
            inherits: inherits.clone(),
            ..Default::default()
        };

        let actual: BTreeSet<(u32, u32)> = compute_hierarchy(&inputs)
            .transitive_inheritance
            .into_iter()
            .collect();
        let expected = reference_transitive_closure(&inherits);
        assert_eq!(actual, expected, "case {case}");
    }
}

#[test]
fn reaches_from_matches_reference_on_random_graphs() {
    for case in 0..CASE_COUNT {
        let mut rng = Lcg::new(0x2000 + case);
        let (exact, possible) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT);
        let seed_count = rng.next_below(5) + 1;
        let seeds: Vec<u32> = (0..seed_count)
            .map(|_| rng.next_below(NODE_COUNT))
            .collect();

        let result = reaches_from(&seeds, &exact, &possible);
        let actual_definite: BTreeSet<(u32, u32)> = result.definite.into_iter().collect();
        let actual_possible: BTreeSet<(u32, u32)> = result.possible.into_iter().collect();

        let (expected_definite, expected_possible) = reference_reaches(&seeds, &exact, &possible);
        assert_eq!(actual_definite, expected_definite, "definite, case {case}");
        assert_eq!(actual_possible, expected_possible, "possible, case {case}");
        assert!(
            actual_definite.is_disjoint(&actual_possible),
            "definite/possible must partition, case {case}"
        );
    }
}

#[test]
fn change_impact_matches_reference_on_random_graphs() {
    for case in 0..CASE_COUNT {
        let mut rng = Lcg::new(0x3000 + case);
        let (exact_calls, possible_calls) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT);
        let (overrides, _) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT / 4);
        let changed_count = rng.next_below(5) + 1;
        let changed: Vec<u32> = (0..changed_count)
            .map(|_| rng.next_below(NODE_COUNT))
            .collect();

        let inputs = LogicInputs {
            exact_calls: exact_calls.clone(),
            possible_calls: possible_calls.clone(),
            overrides: overrides.clone(),
            ..Default::default()
        };
        let result = change_impact(&inputs, &changed);
        let actual_definite: BTreeSet<(u32, u32)> = result.definitely.iter().copied().collect();
        let actual_possible: BTreeSet<(u32, u32)> = result.possibly.iter().copied().collect();

        let (expected_definite, expected_possible) =
            reference_change_impact(&exact_calls, &possible_calls, &overrides, &changed);
        assert_eq!(actual_definite, expected_definite, "definite, case {case}");
        assert_eq!(actual_possible, expected_possible, "possible, case {case}");
        assert!(
            actual_definite.is_disjoint(&actual_possible),
            "modality monotonicity: a definite pair must never also be possible, case {case}"
        );

        // Every derived pair must yield a witness chain whose folded
        // modality matches its own classification exactly (plan
        // acceptance: "expose enough predecessor data for explanation").
        for &(root, affected) in &result.definitely {
            if root == affected {
                continue;
            }
            let chain = witness_chain(&inputs, root, affected);
            assert!(
                !chain.is_empty(),
                "definite pair ({root}, {affected}) needs a chain"
            );
            assert_eq!(
                fold_modality(&chain),
                EdgeModality::Must,
                "definite pair ({root}, {affected}) must fold to Must, case {case}"
            );
        }
        for &(root, affected) in &result.possibly {
            let chain = witness_chain(&inputs, root, affected);
            assert!(
                !chain.is_empty(),
                "possible pair ({root}, {affected}) needs a chain"
            );
            assert_eq!(
                fold_modality(&chain),
                EdgeModality::May,
                "possible pair ({root}, {affected}) must fold to May, case {case}"
            );
        }
    }
}

fn fold_modality(chain: &[(u32, u32, EdgeModality)]) -> EdgeModality {
    chain
        .iter()
        .fold(EdgeModality::Must, |acc, &(_, _, modality)| {
            acc.combine(modality)
        })
}

#[test]
fn change_impact_terminates_on_a_self_loop_and_a_two_cycle() {
    let inputs = LogicInputs {
        exact_calls: vec![(0, 0), (1, 2), (2, 1)],
        ..Default::default()
    };
    let result = change_impact(&inputs, &[0, 1]);
    assert_eq!(result.definitely, vec![(0, 0), (1, 1), (1, 2)]);
}

#[test]
fn empty_inputs_produce_empty_results_across_every_program() {
    let inputs = LogicInputs::default();
    assert!(compute_hierarchy(&inputs).transitive_inheritance.is_empty());
    assert!(transitive_contains(&inputs).is_empty());
    let reach = reaches_from(&[], &[], &[]);
    assert!(reach.definite.is_empty() && reach.possible.is_empty());
    let impact = change_impact(&inputs, &[]);
    assert!(impact.definitely.is_empty() && impact.possibly.is_empty());
}

#[test]
fn change_impact_is_deterministic_across_repeated_runs() {
    let mut rng = Lcg::new(0x4242);
    let (exact_calls, possible_calls) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT);
    let (overrides, _) = random_edges(&mut rng, NODE_COUNT, EDGE_COUNT / 4);
    let inputs = LogicInputs {
        exact_calls,
        possible_calls,
        overrides,
        ..Default::default()
    };
    let changed = [0, 1, 2];

    let first = change_impact(&inputs, &changed);
    let second = change_impact(&inputs, &changed);
    assert_eq!(first, second);
}
