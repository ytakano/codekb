//! Ascent program 3 (plan/codekb.md Phase 8, `impact` derived relations):
//! change-impact analysis, implementing the plan's example program
//! verbatim in spirit.
//!
//! The plan's example (`plan/codekb.md` "Phase 8: Ascent Inference Engine")
//! reads:
//!
//! ```text
//! definitely_affected(root, root) <-- changed(root);
//! definitely_affected(root, caller) <--
//!     definitely_affected(root, callee), exact_reverse_dependency(caller, callee);
//! possibly_affected(root, caller) <--
//!     definitely_affected(root, callee), possible_reverse_dependency(caller, callee);
//! possibly_affected(root, caller) <--
//!     possibly_affected(root, callee), exact_reverse_dependency(caller, callee);
//! possibly_affected(root, caller) <--
//!     possibly_affected(root, callee), possible_reverse_dependency(caller, callee);
//! ```
//!
//! `exact_reverse_dependency(caller, callee)` must hold exactly when
//! `caller` exactly calls `callee` -- i.e. it is populated with the same
//! `(caller, callee)` tuples as [`LogicInputs::exact_calls`] -- so that the
//! second rule's join (`definitely_affected(root, callee)`, matched against
//! this atom's second column) finds `callee`'s direct callers and marks
//! them affected too. The name describes how the relation is *used*
//! (walking a call edge backward, from an affected callee to its caller,
//! to propagate impact against the direction calls are made) rather than a
//! reordering of the stored tuple.
//!
//! `possible_reverse_dependency` extends `possible_calls` the same way,
//! plus one addition beyond the plan's literal example: `overrides` feeds
//! it too. A change to a base method possibly affects call sites that
//! reach it only through virtual dispatch to an override -- the override
//! may call back into the base's (changed) implementation, or dynamic
//! dispatch may resolve to the base itself depending on the runtime type --
//! and that can't be ruled out statically, hence `May` rather than `Must`:
//!
//! ```text
//! possible_reverse_dependency(caller, base) <--
//!     overrides(overriding, base), exact_calls(caller, overriding);
//! possible_reverse_dependency(caller, base) <--
//!     overrides(overriding, base), possible_calls(caller, overriding);
//! ```
//!
//! A second addition beyond the plan's literal example, fixing plan/codekb.md
//! item 32: `uses` ([`LogicInputs::uses`] -- the union of `references` and
//! `constructs`, docs/semantic-model.md 5.1/5.3) feeds
//! `exact_reverse_dependency` directly, exactly like `exact_calls`:
//!
//! ```text
//! exact_reverse_dependency(user, used) <-- uses(user, used);
//! ```
//!
//! The plan's example program only ever walks *call* edges backward, which
//! structurally cannot report anything for a changed symbol with no incoming
//! calls -- a struct, trait, or type alias. But the dogfooding incident that
//! motivated this (`codekb_viz::routes::compute_coverage` genuinely fails to
//! compile when a field is added to `Coverage`, yet `query impact --changed
//! Coverage` reported only `Coverage` itself as affected) is exactly a
//! `references`/`constructs` fact, not a call: `codekb-ra-worker`/
//! `codekb-clang-driver` resolve a type-position use or a struct-literal
//! construction with the same compiler authority they resolve an exact call
//! with, so it is `Must` for the same reason an exact call is `Must` -- a
//! change to the used symbol definitely requires re-examining the user, with
//! no ambiguity to hedge with `May`. Once `exact_reverse_dependency` carries
//! these edges, the existing `definitely_affected`/`possibly_affected`
//! transitivity rules below need no changes at all: impact already
//! propagates onward from the using function through its own callers,
//! whether those calls are exact or candidate.

use std::collections::BTreeSet;

use codekb_schema::EdgeModality;

use crate::inputs::LogicInputs;

#[allow(
    clippy::all,
    clippy::pedantic,
    reason = "ascent!-generated program: macro-generated code, not hand-written"
)]
mod program {
    use ascent::ascent;

    ascent! {
        pub struct ImpactProgram;

        relation exact_calls(u32, u32);
        relation possible_calls(u32, u32);
        relation overrides(u32, u32);
        relation uses(u32, u32);
        relation changed(u32);

        relation exact_reverse_dependency(u32, u32);
        relation possible_reverse_dependency(u32, u32);
        relation definitely_affected(u32, u32);
        relation possibly_affected(u32, u32);

        exact_reverse_dependency(caller, callee) <-- exact_calls(caller, callee);
        exact_reverse_dependency(user, used) <-- uses(user, used);

        possible_reverse_dependency(caller, callee) <-- possible_calls(caller, callee);
        possible_reverse_dependency(caller, base) <--
            overrides(overriding, base), exact_calls(caller, overriding);
        possible_reverse_dependency(caller, base) <--
            overrides(overriding, base), possible_calls(caller, overriding);

        definitely_affected(root, root) <-- changed(root);
        definitely_affected(root, caller) <--
            definitely_affected(root, callee), exact_reverse_dependency(caller, callee);
        possibly_affected(root, caller) <--
            definitely_affected(root, callee), possible_reverse_dependency(caller, callee);
        possibly_affected(root, caller) <--
            possibly_affected(root, callee), exact_reverse_dependency(caller, callee);
        possibly_affected(root, caller) <--
            possibly_affected(root, callee), possible_reverse_dependency(caller, callee);
    }
}

use program::ImpactProgram;

/// Result of [`change_impact`]: `(root, affected)` pairs, plus the
/// public-API/test subsets, all norm ids.
///
/// `definitely` and `possibly` partition the affected set: every pair in
/// `possibly` is excluded from `definitely` and vice versa (the raw Ascent
/// relations overlap by construction -- `possibly_affected` also derives
/// pairs that are independently `definitely_affected` -- and this is a
/// presentation subtract at the API boundary, not a semantic one; the
/// underlying modality-monotonicity guarantee, docs/semantic-model.md
/// section 3.4, still holds either way).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImpactResult {
    /// `(root, affected)` pairs reachable from `root` using only `Must`
    /// (exact) reverse-dependency edges, including the reflexive
    /// `(root, root)` pair for every changed root.
    pub definitely: Vec<(u32, u32)>,
    /// `(root, affected)` pairs reachable only via a walk that crosses at
    /// least one `May` (candidate-set, or override-mediated) edge.
    pub possibly: Vec<(u32, u32)>,
    /// `(root, affected, modality)` triples where `affected` is also in
    /// [`LogicInputs::public_api`]; `modality` is `Must` for a `definitely`
    /// pair and `May` for a `possibly` pair.
    pub affected_public_api: Vec<(u32, u32, EdgeModality)>,
    /// `(root, affected, modality)` triples where `affected` is also in
    /// [`LogicInputs::tests`] -- the changed symbol's blast radius
    /// restricted to test functions, non-empty whenever a `declares_test`
    /// target transitively depends on `root` (see [`LogicInputs::tests`]).
    pub affected_test: Vec<(u32, u32, EdgeModality)>,
}

/// Runs the change-impact Ascent program, seeded with `changed` as the
/// `changed(root)` facts.
///
/// Pure and total; every field is sorted and deduplicated.
#[must_use]
pub fn change_impact(inputs: &LogicInputs, changed: &[u32]) -> ImpactResult {
    let mut prog = ImpactProgram::default();
    prog.exact_calls.clone_from(&inputs.exact_calls);
    prog.possible_calls.clone_from(&inputs.possible_calls);
    prog.overrides.clone_from(&inputs.overrides);
    prog.uses.clone_from(&inputs.uses);
    prog.changed = changed.iter().map(|&root| (root,)).collect();
    prog.run();

    let definite_set: BTreeSet<(u32, u32)> = prog.definitely_affected.into_iter().collect();
    let possible_raw: BTreeSet<(u32, u32)> = prog.possibly_affected.into_iter().collect();
    let possible_set: BTreeSet<(u32, u32)> =
        possible_raw.difference(&definite_set).copied().collect();

    let definitely: Vec<(u32, u32)> = definite_set.into_iter().collect();
    let possibly: Vec<(u32, u32)> = possible_set.into_iter().collect();

    let public_api: BTreeSet<u32> = inputs.public_api.iter().copied().collect();
    let tests: BTreeSet<u32> = inputs.tests.iter().copied().collect();

    let affected_public_api = tag_intersection(&definitely, &possibly, &public_api);
    let affected_test = tag_intersection(&definitely, &possibly, &tests);

    ImpactResult {
        definitely,
        possibly,
        affected_public_api,
        affected_test,
    }
}

/// Builds the sorted `(root, affected, modality)` triples for every
/// `(root, affected)` pair in `definitely`/`possibly` whose `affected`
/// falls in `subset`, tagging `Must` for `definitely` and `May` for
/// `possibly`.
fn tag_intersection(
    definitely: &[(u32, u32)],
    possibly: &[(u32, u32)],
    subset: &BTreeSet<u32>,
) -> Vec<(u32, u32, EdgeModality)> {
    let mut tagged: Vec<(u32, u32, EdgeModality)> = definitely
        .iter()
        .filter(|(_, affected)| subset.contains(affected))
        .map(|&(root, affected)| (root, affected, EdgeModality::Must))
        .chain(
            possibly
                .iter()
                .filter(|(_, affected)| subset.contains(affected))
                .map(|&(root, affected)| (root, affected, EdgeModality::May)),
        )
        .collect();
    tagged.sort_unstable_by_key(|&(root, affected, _)| (root, affected));
    tagged
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::{LogicInputs, change_impact};
    use codekb_schema::EdgeModality;

    #[test]
    fn definite_propagates_through_exact_callers_only() {
        // 2 -> 1 -> 0, both exact; change 0.
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0), (2, 1)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1), (0, 2)]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn possible_taints_everything_past_one_candidate_edge() {
        // 1 -> 0 possible, 2 -> 1 exact; change 0.
        let inputs = LogicInputs {
            possible_calls: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0)]);
        assert_eq!(result.possibly, vec![(0, 1), (0, 2)]);
    }

    #[test]
    fn definite_and_possible_partition_when_both_paths_exist() {
        // 1 -> 0 both exactly (via a direct call) and possibly (via a
        // second, candidate-set call site to the same target): the pair
        // must land only in `definitely`.
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            possible_calls: vec![(1, 0)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1)]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn overrides_feed_possible_reverse_dependency() {
        // `overriding`(1) overrides `base`(0). `caller`(2) exactly calls
        // `overriding`(1). Changing `base`(0) must possibly affect
        // `caller`(2), even though `caller` never calls `base` directly.
        let inputs = LogicInputs {
            overrides: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0)]);
        assert_eq!(result.possibly, vec![(0, 2)]);
    }

    #[test]
    fn use_edge_alone_yields_definitely_not_possibly() {
        // plan/codekb.md item 32: `user`(1) uses (references or constructs)
        // `used`(0), with no call edge between them at all. Changing `used`
        // must definitely -- not possibly -- affect `user`: a resolved
        // `references`/`constructs` fact is compiler-exact, exactly like an
        // exact call.
        let inputs = LogicInputs {
            uses: vec![(1, 0)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1)]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn use_edge_impact_propagates_transitively_through_exact_callers() {
        // `user`(1) uses `used`(0); `caller`(2) exactly calls `user`(1).
        // Changing `used`(0) must definitely affect both `user` and, via the
        // existing exact-call transitivity rule (no new rule needed),
        // `caller` too.
        let inputs = LogicInputs {
            uses: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1), (0, 2)]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn possible_call_into_a_using_function_stays_possibly() {
        // `user`(1) uses `used`(0) (definite); `caller`(2) only *possibly*
        // calls `user`(1). Modality monotonicity (docs/semantic-model.md
        // 3.4) must still hold with a use edge as the root-adjacent step:
        // `caller` lands in `possibly`, never `definitely`, exactly as it
        // would if `user` were definitely affected via a call instead of a
        // use.
        let inputs = LogicInputs {
            uses: vec![(1, 0)],
            possible_calls: vec![(2, 1)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1)]);
        assert_eq!(result.possibly, vec![(0, 2)]);
    }

    #[test]
    fn affected_public_api_and_test_are_tagged_with_modality() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            possible_calls: vec![(2, 1)],
            public_api: vec![1, 2],
            tests: vec![2],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1)]);
        assert_eq!(result.possibly, vec![(0, 2)]);
        assert_eq!(
            result.affected_public_api,
            vec![(0, 1, EdgeModality::Must), (0, 2, EdgeModality::May)]
        );
        assert_eq!(result.affected_test, vec![(0, 2, EdgeModality::May)]);
    }

    #[test]
    fn multiple_changed_roots_are_independent() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0), (3, 2)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0, 2]);
        assert_eq!(result.definitely, vec![(0, 0), (0, 1), (2, 2), (2, 3)]);
    }

    #[test]
    fn empty_inputs_and_no_changed_roots_yield_nothing() {
        let result = change_impact(&LogicInputs::default(), &[]);
        assert!(result.definitely.is_empty());
        assert!(result.possibly.is_empty());
        assert!(result.affected_public_api.is_empty());
        assert!(result.affected_test.is_empty());
    }

    #[test]
    fn self_loop_terminates() {
        let inputs = LogicInputs {
            exact_calls: vec![(0, 0)],
            ..Default::default()
        };
        let result = change_impact(&inputs, &[0]);
        assert_eq!(result.definitely, vec![(0, 0)]);
    }
}
