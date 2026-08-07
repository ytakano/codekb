//! Ascent program 1 (plan/codekb.md Phase 8, `hierarchy` derived
//! relations): `transitive_inheritance` and
//! `transitive_trait_implementation`.
//!
//! Seeded from [`LogicInputs::inherits`] / [`LogicInputs::implements`] --
//! this is the one family of relations the plan's scaling policy allows to
//! compute a full transitive closure for ("compute transitive closure for
//! module-, crate-, target-, and type-level graphs"), since type/trait
//! hierarchies are small relative to the symbol-level call graph.

use crate::inputs::LogicInputs;

// rust-hardening: generated code (the `ascent!` macro expansion) may relax
// the lint set freely; scoped to this module only, which contains nothing
// but the macro invocation and its generated `HierarchyProgram` type.
#[allow(
    clippy::all,
    clippy::pedantic,
    reason = "ascent!-generated program: macro-generated code, not hand-written"
)]
mod program {
    use ascent::ascent;

    ascent! {
        pub struct HierarchyProgram;

        relation inherits(u32, u32);
        relation implements(u32, u32);

        relation transitive_inheritance(u32, u32);
        relation transitive_trait_implementation(u32, u32);

        // Transitive closure of direct `inherits` edges. Deliberately NOT
        // reflexive: `transitive_inheritance(a, a)` is only derived if `a`
        // sits on an actual (illegal, but representable) inheritance cycle.
        transitive_inheritance(a, b) <-- inherits(a, b);
        transitive_inheritance(a, c) <-- inherits(a, b), transitive_inheritance(b, c);

        // A type/impl directly implementing a trait ...
        transitive_trait_implementation(subject, trait_symbol) <--
            implements(subject, trait_symbol);
        // ... or inheriting from something that (transitively) does. C++
        // base-class inheritance carries interface inheritance along with
        // it, so a derived class transitively implements every trait/
        // interface its bases implement. Rust never emits `inherits` edges
        // (traits are not base classes), so this lifting rule is a no-op
        // for Rust inputs.
        transitive_trait_implementation(derived, trait_symbol) <--
            inherits(derived, base), transitive_trait_implementation(base, trait_symbol);
    }
}

use program::HierarchyProgram;

/// Derived type/trait hierarchy closures for one seeded [`LogicInputs`]
/// (norm ids throughout).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HierarchyResult {
    /// `(derived, base)` pairs: every base reachable from `derived` through
    /// one or more direct `inherits` edges.
    pub transitive_inheritance: Vec<(u32, u32)>,
    /// `(type_or_impl, trait)` pairs: every trait `type_or_impl` implements,
    /// directly or through inheritance from a base that implements it.
    pub transitive_trait_implementation: Vec<(u32, u32)>,
}

/// Runs the hierarchy Ascent program over `inputs`.
///
/// Pure and total: given the same `inputs`, always returns the same,
/// sorted, deduplicated result (docs/semantic-model.md section 1,
/// "Determinism").
#[must_use]
pub fn compute_hierarchy(inputs: &LogicInputs) -> HierarchyResult {
    let mut prog = HierarchyProgram::default();
    prog.inherits.clone_from(&inputs.inherits);
    prog.implements.clone_from(&inputs.implements);
    prog.run();

    let mut transitive_inheritance = prog.transitive_inheritance;
    transitive_inheritance.sort_unstable();
    transitive_inheritance.dedup();

    let mut transitive_trait_implementation = prog.transitive_trait_implementation;
    transitive_trait_implementation.sort_unstable();
    transitive_trait_implementation.dedup();

    HierarchyResult {
        transitive_inheritance,
        transitive_trait_implementation,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::{LogicInputs, compute_hierarchy};

    #[test]
    fn linear_chain_closes_transitively() {
        // C -> B -> A (C inherits B, B inherits A).
        let inputs = LogicInputs {
            inherits: vec![(2, 1), (1, 0)],
            ..Default::default()
        };
        let result = compute_hierarchy(&inputs);
        assert_eq!(result.transitive_inheritance, vec![(1, 0), (2, 0), (2, 1)]);
    }

    #[test]
    fn no_reflexive_pairs_without_a_cycle() {
        let inputs = LogicInputs {
            inherits: vec![(1, 0)],
            ..Default::default()
        };
        let result = compute_hierarchy(&inputs);
        assert!(!result.transitive_inheritance.contains(&(0, 0)));
        assert!(!result.transitive_inheritance.contains(&(1, 1)));
    }

    #[test]
    fn cycle_terminates_and_is_reflexive_on_the_cycle() {
        // A cycle: 0 -> 1 -> 0. Illegal in a real type system, but the
        // Ascent program must still terminate rather than loop forever.
        let inputs = LogicInputs {
            inherits: vec![(0, 1), (1, 0)],
            ..Default::default()
        };
        let result = compute_hierarchy(&inputs);
        assert_eq!(
            result.transitive_inheritance,
            vec![(0, 0), (0, 1), (1, 0), (1, 1)]
        );
    }

    #[test]
    fn trait_implementation_lifts_through_inheritance() {
        // Base(0) implements Trait(10). Derived(1) inherits Base(0).
        // Derived2(2) inherits Derived(1) -- two hops of lifting.
        let inputs = LogicInputs {
            inherits: vec![(1, 0), (2, 1)],
            implements: vec![(0, 10)],
            ..Default::default()
        };
        let result = compute_hierarchy(&inputs);
        assert_eq!(
            result.transitive_trait_implementation,
            vec![(0, 10), (1, 10), (2, 10)]
        );
    }

    #[test]
    fn rust_style_inputs_with_no_inherits_edges_do_not_lift() {
        // Rust never emits `inherits`; `implements` stays direct-only.
        let inputs = LogicInputs {
            implements: vec![(0, 10), (1, 11)],
            ..Default::default()
        };
        let result = compute_hierarchy(&inputs);
        assert_eq!(
            result.transitive_trait_implementation,
            vec![(0, 10), (1, 11)]
        );
    }

    #[test]
    fn empty_inputs_produce_empty_results() {
        let result = compute_hierarchy(&LogicInputs::default());
        assert!(result.transitive_inheritance.is_empty());
        assert!(result.transitive_trait_implementation.is_empty());
    }
}
