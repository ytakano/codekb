//! Ascent program 2 (plan/codekb.md Phase 8, `dependencies` derived
//! relations): module/target containment closure, and seeded forward call
//! reachability.
//!
//! `transitive_contains` closes over [`LogicInputs::contains`] in full --
//! containment hierarchies (module/target trees) are small and the plan's
//! scaling policy explicitly allows a full closure for them.
//!
//! [`reaches_from`] is the opposite case: `transitive_dependency` over the
//! symbol-level call graph is all-pairs-shaped, and the scaling policy
//! forbids computing that globally ("avoid global all-pairs symbol
//! reachability"). Instead this seeds the Ascent program with an explicit
//! set of query roots, mirroring [`crate::change_impact`]'s seeded shape
//! but walking calls forward (callee reachability) instead of backward
//! (reverse-dependency impact).

use std::collections::BTreeSet;

use crate::inputs::LogicInputs;

#[allow(
    clippy::all,
    clippy::pedantic,
    reason = "ascent!-generated program: macro-generated code, not hand-written"
)]
mod contains_program {
    use ascent::ascent;

    ascent! {
        pub struct ContainsProgram;

        relation contains(u32, u32);
        relation transitive_contains(u32, u32);

        transitive_contains(a, b) <-- contains(a, b);
        transitive_contains(a, c) <-- contains(a, b), transitive_contains(b, c);
    }
}

use contains_program::ContainsProgram;

/// Runs the containment-closure Ascent program over `inputs.contains`.
///
/// Pure and total; sorted and deduplicated.
#[must_use]
pub fn transitive_contains(inputs: &LogicInputs) -> Vec<(u32, u32)> {
    let mut prog = ContainsProgram::default();
    prog.contains.clone_from(&inputs.contains);
    prog.run();

    let mut result = prog.transitive_contains;
    result.sort_unstable();
    result.dedup();
    result
}

#[allow(
    clippy::all,
    clippy::pedantic,
    reason = "ascent!-generated program: macro-generated code, not hand-written"
)]
mod reach_program {
    use ascent::ascent;

    ascent! {
        pub struct ReachProgram;

        relation seed(u32);
        relation exact_calls(u32, u32);
        relation possible_calls(u32, u32);

        relation definite_reach(u32, u32);
        relation possible_reach(u32, u32);

        definite_reach(root, root) <-- seed(root);
        definite_reach(root, callee) <--
            definite_reach(root, caller), exact_calls(caller, callee);
        possible_reach(root, callee) <--
            definite_reach(root, caller), possible_calls(caller, callee);
        possible_reach(root, callee) <--
            possible_reach(root, caller), exact_calls(caller, callee);
        possible_reach(root, callee) <--
            possible_reach(root, caller), possible_calls(caller, callee);
    }
}

use reach_program::ReachProgram;

/// Result of [`reaches_from`]: `(root, reached)` pairs, one relation per
/// modality.
///
/// Mirrors [`crate::ImpactResult`]'s definite/possible split: `possible`
/// excludes every pair already present in `definite` (the raw Ascent
/// relations overlap by construction whenever a `possible_reach` pair is
/// also independently definite-reachable; this is a presentation subtract,
/// not a semantic one).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReachResult {
    /// `(root, reached)` pairs reachable using only `Must` (exact) call
    /// edges, including the reflexive `(root, root)` pair.
    pub definite: Vec<(u32, u32)>,
    /// `(root, reached)` pairs reachable only via a walk that crosses at
    /// least one `May` (candidate-set) call edge.
    pub possible: Vec<(u32, u32)>,
}

/// Seeded forward reachability over `exact_calls`/`possible_calls`, from
/// `seeds`.
///
/// This is the bounded, query-scoped alternative to a global
/// `transitive_dependency`: the plan's scaling policy explicitly forbids
/// computing all-pairs symbol reachability, so callers must supply the
/// roots they actually need reachability for (a changed symbol, a query
/// target, ...).
///
/// Pure and total; both result vectors are sorted and deduplicated.
#[must_use]
pub fn reaches_from(
    seeds: &[u32],
    exact_calls: &[(u32, u32)],
    possible_calls: &[(u32, u32)],
) -> ReachResult {
    let mut prog = ReachProgram::default();
    prog.seed = seeds.iter().map(|&root| (root,)).collect();
    prog.exact_calls = exact_calls.to_vec();
    prog.possible_calls = possible_calls.to_vec();
    prog.run();

    let definite: BTreeSet<(u32, u32)> = prog.definite_reach.into_iter().collect();
    let possible_raw: BTreeSet<(u32, u32)> = prog.possible_reach.into_iter().collect();
    let possible: BTreeSet<(u32, u32)> = possible_raw.difference(&definite).copied().collect();

    ReachResult {
        definite: definite.into_iter().collect(),
        possible: possible.into_iter().collect(),
    }
}

/// Seeded forward reachability from every symbol [`LogicInputs::tests`]
/// names (a `declares_test` object -- codekb-ra-worker emits these for
/// `#[test]`/`#[tokio::test]`-style attributed functions, plan/codekb.md
/// dogfooding item 14), over the same exact/possible call edges
/// [`reaches_from`] walks: "what does the test suite exercise, transitively".
/// A thin instance of the same seeded-reachability primitive
/// [`crate::change_impact`]'s reverse walk and [`crate::effect_reachability`]'s
/// forward-from-effect-sources walk both build on -- there is no separate
/// Ascent program here, just [`reaches_from`] seeded at a different input.
///
/// No CLI/MCP surface consumes this yet (a deliberate Part 2 scope decision,
/// not an oversight): it exists so [`LogicInputs::tests`] -- populated now
/// that an extractor emits `declares_test` -- has a logic-layer consumer
/// proving the data is usable, ahead of a query surface being designed for
/// it.
///
/// Pure and total; both result vectors are sorted and deduplicated (see
/// [`reaches_from`]).
#[must_use]
pub fn test_reaches_symbol(inputs: &LogicInputs) -> ReachResult {
    reaches_from(&inputs.tests, &inputs.exact_calls, &inputs.possible_calls)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::{LogicInputs, reaches_from, test_reaches_symbol, transitive_contains};

    #[test]
    fn contains_closes_transitively_over_a_module_tree() {
        // crate(0) contains module(1) contains fn(2).
        let inputs = LogicInputs {
            contains: vec![(0, 1), (1, 2)],
            ..Default::default()
        };
        assert_eq!(transitive_contains(&inputs), vec![(0, 1), (0, 2), (1, 2)]);
    }

    #[test]
    fn contains_terminates_on_a_cycle() {
        let inputs = LogicInputs {
            contains: vec![(0, 1), (1, 0)],
            ..Default::default()
        };
        assert_eq!(
            transitive_contains(&inputs),
            vec![(0, 0), (0, 1), (1, 0), (1, 1)]
        );
    }

    #[test]
    fn reaches_from_seeds_reflexively_and_walks_exact_edges() {
        // 0 -> 1 -> 2, both exact.
        let result = reaches_from(&[0], &[(0, 1), (1, 2)], &[]);
        assert_eq!(result.definite, vec![(0, 0), (0, 1), (0, 2)]);
        assert!(result.possible.is_empty());
    }

    #[test]
    fn reaches_from_taints_everything_past_one_possible_edge() {
        // 0 -> 1 (exact), 1 -> 2 (possible), 2 -> 3 (exact).
        let result = reaches_from(&[0], &[(0, 1), (2, 3)], &[(1, 2)]);
        assert_eq!(result.definite, vec![(0, 0), (0, 1)]);
        assert_eq!(result.possible, vec![(0, 2), (0, 3)]);
    }

    #[test]
    fn reaches_from_supports_multiple_independent_seeds() {
        let result = reaches_from(&[0, 10], &[(0, 1), (10, 11)], &[]);
        assert_eq!(result.definite, vec![(0, 0), (0, 1), (10, 10), (10, 11)]);
    }

    #[test]
    fn reaches_from_empty_inputs_yields_no_reachability() {
        let result = reaches_from(&[], &[], &[]);
        assert!(result.definite.is_empty());
        assert!(result.possible.is_empty());
    }

    #[test]
    fn test_reaches_symbol_is_reaches_from_seeded_at_the_tests_input() {
        // test(0) exactly calls 1, 1 possibly calls 2 -- mirrors
        // `reaches_from_taints_everything_past_one_possible_edge`'s shape,
        // seeded from `LogicInputs::tests` instead of a caller-supplied
        // root list.
        let inputs = LogicInputs {
            tests: vec![0],
            exact_calls: vec![(0, 1)],
            possible_calls: vec![(1, 2)],
            ..Default::default()
        };

        let result = test_reaches_symbol(&inputs);

        // Reference check against calling `reaches_from` directly with the
        // same seed/edges: `test_reaches_symbol` must be exactly that call,
        // not an independent reimplementation.
        assert_eq!(
            result,
            reaches_from(&inputs.tests, &inputs.exact_calls, &inputs.possible_calls)
        );
        assert_eq!(result.definite, vec![(0, 0), (0, 1)]);
        assert_eq!(result.possible, vec![(0, 2)]);
    }

    #[test]
    fn test_reaches_symbol_is_empty_when_no_test_declares_a_seed() {
        let inputs = LogicInputs {
            exact_calls: vec![(0, 1)],
            ..Default::default()
        };
        let result = test_reaches_symbol(&inputs);
        assert!(result.definite.is_empty());
        assert!(result.possible.is_empty());
    }
}
