//! Phase 13b derived effect relations (plan/codekb.md Phase 13 "Add derived
//! relations": `transitively_allocates`/`transitively_blocks`/
//! `transitively_panics`, `unsafe_reachable`, `public_api_effect`).
//!
//! [`EffectKind`] names the eight Phase 13a "effect" base-relation kinds
//! (docs/semantic-model.md section 5.7): a function that directly performs
//! an effect is a *direct* source of it. Every symbol that transitively
//! calls into a source also *has* that effect -- definitely, via an
//! all-`Must` reverse call chain to a source, or only possibly, via any
//! chain crossing at least one `May` edge. [`effect_reachability`] computes
//! that reverse reachability by reusing [`crate::dependency::reaches_from`]
//! over the call edges reversed (a small local helper, not a new global
//! Ascent program), the same way [`crate::change_impact`] reuses seeded
//! reachability for reverse-dependency propagation.
//!
//! `transitively_allocates`/`transitively_blocks`/`transitively_panics`
//! (plan Phase 13's named derived relations) are not separate functions:
//! they are [`effect_reachability`] called with [`EffectKind::Allocates`]/
//! `Blocks` (reserved, unemitted -- see docs/semantic-model.md section
//! 5.7, so `effect_sources` never has an entry for it and
//! `effect_reachability` for it is always empty)/[`EffectKind::Panics`]
//! respectively. [`unsafe_reachable`] is the same call fixed to
//! [`EffectKind::ContainsUnsafeOperation`].
//!
//! One of plan Phase 13's other named derived relations is out of scope
//! here: `cross_language_dependency` needs FFI-boundary linkage the current
//! fact set does not resolve to a concrete callee (`crosses_ffi_boundary`
//! is a self-edge per docs/semantic-model.md section 5.7's pre-Phase-13a
//! contract, not a link to a foreign-side symbol), so it is deferred rather
//! than approximated.
//!
//! `test_reaches_symbol` (seeded forward reachability from
//! [`LogicInputs::tests`], "what does the test suite exercise") lives in
//! [`crate::dependency`] next to [`crate::dependency::reaches_from`] instead
//! of here: it is a single always-forward walk with no per-`EffectKind`
//! variation, so this module's `EffectKind`-indexed machinery does not fit
//! it any better than calling `reaches_from` directly would.

use std::collections::{BTreeSet, HashMap};

use codekb_schema::{EdgeModality, RelationKind};

use crate::dependency::reaches_from;
use crate::inputs::LogicInputs;
use crate::witness::{chain_from_predecessors, modality_rank};

/// One Phase 13a "effect" base-relation kind (docs/semantic-model.md
/// section 5.7), named independently of [`RelationKind`] so this module's
/// derived-effect API is not coupled to `codekb-schema`'s full relation
/// vocabulary (which also includes many non-effect kinds this module never
/// touches).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectKind {
    /// `throws`.
    Throws,
    /// `allocates`.
    Allocates,
    /// `accesses_global_state`.
    AccessesGlobalState,
    /// `contains_unsafe_operation`.
    ContainsUnsafeOperation,
    /// `spawns`.
    Spawns,
    /// `panics`.
    Panics,
    /// `awaits`.
    Awaits,
    /// `crosses_ffi_boundary`.
    CrossesFfi,
}

impl EffectKind {
    /// Every effect kind, in a fixed enumeration order.
    pub const ALL: [EffectKind; 8] = [
        EffectKind::Throws,
        EffectKind::Allocates,
        EffectKind::AccessesGlobalState,
        EffectKind::ContainsUnsafeOperation,
        EffectKind::Spawns,
        EffectKind::Panics,
        EffectKind::Awaits,
        EffectKind::CrossesFfi,
    ];

    /// The [`RelationKind`] this effect's direct (base) facts are recorded
    /// under.
    #[must_use]
    pub fn relation_kind(self) -> RelationKind {
        match self {
            EffectKind::Throws => RelationKind::Throws,
            EffectKind::Allocates => RelationKind::Allocates,
            EffectKind::AccessesGlobalState => RelationKind::AccessesGlobalState,
            EffectKind::ContainsUnsafeOperation => RelationKind::ContainsUnsafeOperation,
            EffectKind::Spawns => RelationKind::Spawns,
            EffectKind::Panics => RelationKind::Panics,
            EffectKind::Awaits => RelationKind::Awaits,
            EffectKind::CrossesFfi => RelationKind::CrossesFfiBoundary,
        }
    }

    /// The inverse of [`EffectKind::relation_kind`]: `None` for any
    /// [`RelationKind`] that is not one of the eight effect kinds.
    #[must_use]
    pub fn from_relation_kind(kind: RelationKind) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|effect| effect.relation_kind() == kind)
    }

    /// This effect's `snake_case` wire name, matching its
    /// [`RelationKind`]'s own `serde` tag (docs/semantic-model.md section
    /// 5.7).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EffectKind::Throws => "throws",
            EffectKind::Allocates => "allocates",
            EffectKind::AccessesGlobalState => "accesses_global_state",
            EffectKind::ContainsUnsafeOperation => "contains_unsafe_operation",
            EffectKind::Spawns => "spawns",
            EffectKind::Panics => "panics",
            EffectKind::Awaits => "awaits",
            EffectKind::CrossesFfi => "crosses_ffi_boundary",
        }
    }

    /// Parses `name` as one of [`EffectKind::as_str`]'s eight names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effect| effect.as_str() == name)
    }
}

/// Result of [`effect_reachability`]: the direct sources of one effect, plus
/// every symbol that definitely/possibly has it transitively.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectResult {
    /// Norm ids with a direct (base-fact) instance of this effect.
    pub direct: Vec<u32>,
    /// Norm ids that have this effect, definitely: `direct` itself (a
    /// source definitely has its own effect) plus every symbol reaching a
    /// source via an all-`Must` reverse call chain.
    pub definitely: Vec<u32>,
    /// Norm ids that have this effect only possibly: reachable from a
    /// source only via a chain crossing at least one `May` call edge.
    /// Disjoint from `definitely` (a presentation subtract at this API
    /// boundary, matching [`crate::ImpactResult`]/[`crate::ReachResult`]'s
    /// own definite/possible split -- the underlying modality-monotonicity
    /// guarantee, docs/semantic-model.md section 3.4, still holds either
    /// way).
    pub possibly: Vec<u32>,
}

/// Computes [`EffectResult`] for `effect`: reverse call reachability seeded
/// from `inputs.effect_sources[effect]`, over `inputs.exact_calls`/
/// `possible_calls` reversed -- a caller transitively has the effect of any
/// symbol it calls, directly or transitively, so this walks
/// [`reaches_from`] "backward" (from a source to its callers) by reversing
/// every edge tuple before seeding it, rather than adding a second global
/// Ascent program that only differs from [`crate::dependency::reaches_from`]
/// in which direction it walks.
///
/// This deliberately does not fold in `overrides` the way
/// [`crate::change_impact`] does for its reverse-dependency propagation: an
/// effect propagates along the calls a symbol actually makes, and an
/// `overrides` relation carries no call edge of its own to propagate along.
///
/// Pure and total; every field is sorted and deduplicated.
#[must_use]
pub fn effect_reachability(inputs: &LogicInputs, effect: EffectKind) -> EffectResult {
    let direct: Vec<u32> = inputs
        .effect_sources
        .get(&effect)
        .cloned()
        .unwrap_or_default();

    let reversed_exact: Vec<(u32, u32)> = inputs
        .exact_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();
    let reversed_possible: Vec<(u32, u32)> = inputs
        .possible_calls
        .iter()
        .map(|&(caller, callee)| (callee, caller))
        .collect();

    let reach = reaches_from(&direct, &reversed_exact, &reversed_possible);

    let definitely: BTreeSet<u32> = reach.definite.iter().map(|&(_, reached)| reached).collect();
    let possible_raw: BTreeSet<u32> = reach.possible.iter().map(|&(_, reached)| reached).collect();
    let possibly: BTreeSet<u32> = possible_raw.difference(&definitely).copied().collect();

    EffectResult {
        direct,
        definitely: definitely.into_iter().collect(),
        possibly: possibly.into_iter().collect(),
    }
}

/// [`effect_reachability`] fixed to [`EffectKind::ContainsUnsafeOperation`]
/// (plan/codekb.md Phase 13 `unsafe_reachable`).
#[must_use]
pub fn unsafe_reachable(inputs: &LogicInputs) -> EffectResult {
    effect_reachability(inputs, EffectKind::ContainsUnsafeOperation)
}

/// `public_api_effect` (plan/codekb.md Phase 13): the intersection of
/// `effect`'s [`EffectResult::definitely`]/[`EffectResult::possibly`] with
/// [`LogicInputs::public_api`], each pair tagged with the modality its tier
/// implies (`Must` for `definitely`, `May` for `possibly`).
///
/// Sorted by norm id; a norm id is never tagged both ways, since
/// [`EffectResult::possibly`] already excludes every
/// [`EffectResult::definitely`] id.
#[must_use]
pub fn public_api_effect(inputs: &LogicInputs, effect: EffectKind) -> Vec<(u32, EdgeModality)> {
    let result = effect_reachability(inputs, effect);
    let public_api: BTreeSet<u32> = inputs.public_api.iter().copied().collect();

    let mut tagged: Vec<(u32, EdgeModality)> = result
        .definitely
        .iter()
        .filter(|norm_id| public_api.contains(norm_id))
        .map(|&norm_id| (norm_id, EdgeModality::Must))
        .chain(
            result
                .possibly
                .iter()
                .filter(|norm_id| public_api.contains(norm_id))
                .map(|&norm_id| (norm_id, EdgeModality::May)),
        )
        .collect();
    tagged.sort_unstable_by_key(|&(norm_id, _)| norm_id);
    tagged
}

/// Builds the plain "who calls this node" adjacency [`effect_witness`]
/// walks: unlike [`crate::witness::witness_chain`]'s predecessor map, this
/// omits the `overrides`-mediated extension, matching
/// [`effect_reachability`]'s own graph exactly (see that function's docs
/// for why overrides are excluded from effect propagation).
fn calls_only_predecessors(inputs: &LogicInputs) -> HashMap<u32, Vec<(u32, EdgeModality)>> {
    let mut callers_of: HashMap<u32, Vec<(u32, EdgeModality)>> = HashMap::new();
    for &(caller, callee) in &inputs.exact_calls {
        callers_of
            .entry(callee)
            .or_default()
            .push((caller, EdgeModality::Must));
    }
    for &(caller, callee) in &inputs.possible_calls {
        callers_of
            .entry(callee)
            .or_default()
            .push((caller, EdgeModality::May));
    }
    for edges in callers_of.values_mut() {
        edges.sort_unstable_by_key(|&(caller, modality)| (modality_rank(modality), caller));
        edges.dedup();
    }
    callers_of
}

/// Reconstructs one witness chain justifying why `symbol` has `effect`,
/// down to some direct source of it.
///
/// The returned chain uses the same `(from, to, modality)` element shape
/// and root-to-affected ordering as [`crate::witness::witness_chain`] --
/// `from` of the first edge is the chosen source, `to` of the last edge is
/// `symbol`, and each edge's `to` calls its `from` directly (a real call
/// edge, never override-mediated, since [`effect_reachability`]'s graph has
/// no override edges to begin with) -- so callers already familiar with
/// rendering a [`crate::witness::witness_chain`] result can render this one
/// exactly the same way.
///
/// Tries every direct source of `effect` (ascending norm id, for
/// determinism), Must-preferred: when `symbol` is in
/// [`EffectResult::definitely`], only a source whose reconstructed chain
/// folds to [`EdgeModality::Must`] is accepted; when `symbol` is only in
/// [`EffectResult::possibly`] (the two tiers are disjoint by construction,
/// so exactly one of these conditions is ever tested), the first source
/// with any nonempty chain is accepted. `symbol` itself being a direct
/// source yields the trivial empty chain, exactly as
/// [`crate::witness::witness_chain`] does for its own reflexive
/// `root == affected` case.
///
/// Returns `None` when `symbol` has no membership in either tier -- the
/// "explicit explanation limitation" `codekb-query` turns into a typed
/// error rather than a best-effort guess.
#[must_use]
pub fn effect_witness(
    inputs: &LogicInputs,
    effect: EffectKind,
    symbol: u32,
) -> Option<Vec<(u32, u32, EdgeModality)>> {
    let result = effect_reachability(inputs, effect);
    let is_definite = result.definitely.contains(&symbol);
    let is_possible = result.possibly.contains(&symbol);
    if !is_definite && !is_possible {
        return None;
    }

    let predecessors = calls_only_predecessors(inputs);
    for &source in &result.direct {
        if source == symbol {
            if is_definite {
                return Some(Vec::new());
            }
            continue;
        }
        let chain = chain_from_predecessors(&predecessors, source, symbol);
        if chain.is_empty() {
            continue;
        }
        if is_definite {
            let folded = chain
                .iter()
                .fold(EdgeModality::Must, |acc, &(_, _, modality)| {
                    acc.combine(modality)
                });
            if folded == EdgeModality::Must {
                return Some(chain);
            }
        } else {
            return Some(chain);
        }
    }
    None
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::collections::BTreeMap;

    use super::{EffectKind, EffectResult, effect_reachability, effect_witness, unsafe_reachable};
    use crate::inputs::LogicInputs;
    use codekb_schema::{EdgeModality, RelationKind};

    fn fold(chain: &[(u32, u32, EdgeModality)]) -> EdgeModality {
        chain
            .iter()
            .fold(EdgeModality::Must, |acc, &(_, _, m)| acc.combine(m))
    }

    #[test]
    fn every_effect_kind_round_trips_through_relation_kind_and_str() {
        for effect in EffectKind::ALL {
            assert_eq!(
                EffectKind::from_relation_kind(effect.relation_kind()),
                Some(effect)
            );
            assert_eq!(EffectKind::parse(effect.as_str()), Some(effect));
        }
        assert_eq!(EffectKind::from_relation_kind(RelationKind::Contains), None);
        assert_eq!(EffectKind::parse("not_an_effect"), None);
    }

    #[test]
    fn direct_sources_are_definitely_and_never_possibly() {
        // 0 is a direct panics source with no callers at all.
        let inputs = LogicInputs {
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        assert_eq!(result.direct, vec![0]);
        assert_eq!(result.definitely, vec![0]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn must_chain_to_a_source_is_definite() {
        // 2 -> 1 -> 0 (must calls), 0 panics.
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0), (2, 1)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        assert_eq!(result.definitely, vec![0, 1, 2]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn may_edge_taints_the_whole_rest_of_the_chain() {
        // 1 -> 0 possible call, 2 -> 1 exact call, 0 panics.
        let inputs = LogicInputs {
            possible_calls: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        assert_eq!(result.definitely, vec![0]);
        assert_eq!(result.possibly, vec![1, 2]);
    }

    #[test]
    fn overrides_do_not_propagate_effects() {
        // `overriding`(1) overrides `base`(0); `caller`(2) exactly calls
        // `overriding`. `base` panics. Unlike change-impact, this must NOT
        // make `caller` possibly affected: there is no call edge from
        // `caller` (or `overriding`) to `base` at all.
        let inputs = LogicInputs {
            overrides: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        assert_eq!(result.definitely, vec![0]);
        assert!(result.possibly.is_empty());
    }

    #[test]
    fn unsafe_reachable_is_effect_reachability_fixed_to_contains_unsafe_operation() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            effect_sources: BTreeMap::from([(EffectKind::ContainsUnsafeOperation, vec![0])]),
            ..Default::default()
        };
        assert_eq!(
            unsafe_reachable(&inputs),
            effect_reachability(&inputs, EffectKind::ContainsUnsafeOperation)
        );
    }

    #[test]
    fn empty_effect_sources_yield_empty_result() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            ..Default::default()
        };
        assert_eq!(
            effect_reachability(&inputs, EffectKind::Allocates),
            EffectResult::default()
        );
    }

    #[test]
    fn effect_witness_direct_source_is_a_trivial_empty_chain() {
        let inputs = LogicInputs {
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let chain = effect_witness(&inputs, EffectKind::Panics, 0).expect("source has a witness");
        assert!(chain.is_empty());
    }

    #[test]
    fn effect_witness_definite_symbol_yields_an_all_must_chain() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0), (2, 1)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let chain = effect_witness(&inputs, EffectKind::Panics, 2).expect("2 is definite");
        assert_eq!(fold(&chain), EdgeModality::Must);
        assert_eq!(chain.first().copied().map(|(from, _, _)| from), Some(0));
        assert_eq!(chain.last().copied().map(|(_, to, _)| to), Some(2));
    }

    #[test]
    fn effect_witness_possible_symbol_yields_a_chain_with_a_may_edge() {
        let inputs = LogicInputs {
            possible_calls: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let chain = effect_witness(&inputs, EffectKind::Panics, 2).expect("2 is possible");
        assert_eq!(fold(&chain), EdgeModality::May);
    }

    #[test]
    fn effect_witness_unrelated_symbol_is_none() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        assert_eq!(effect_witness(&inputs, EffectKind::Panics, 99), None);
    }

    #[test]
    fn effect_reachability_terminates_on_a_cycle() {
        let inputs = LogicInputs {
            exact_calls: vec![(0, 1), (1, 0)],
            effect_sources: BTreeMap::from([(EffectKind::Panics, vec![0])]),
            ..Default::default()
        };
        let result = effect_reachability(&inputs, EffectKind::Panics);
        assert_eq!(result.definitely, vec![0, 1]);
    }
}
