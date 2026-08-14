//! Predecessor data for Phase 9's explanation engine (plan/codekb.md
//! Phase 8 acceptance criterion: "Derived relations expose enough
//! predecessor data for explanation").
//!
//! [`witness_chain`] is plain Rust, not Ascent: Ascent gives us *whether* a
//! `(root, affected)` pair is definitely/possibly affected, but not *which*
//! edges produced it (a fact can have many derivations; Ascent's relations
//! only store the resulting tuples). This module reconstructs one
//! deterministic witness chain by walking the same edge set
//! [`crate::change_impact`]'s Ascent program consumes -- `exact_calls`,
//! `uses` (plan/codekb.md item 32: `references`/`constructs`, folded in as
//! `Must` predecessors exactly like `exact_calls`, since both feed
//! `exact_reverse_dependency` identically), `possible_calls`, and the
//! override-mediated extension to `possible_reverse_dependency` -- with a
//! plain two-phase BFS from `root`.
//!
//! The two phases mirror why the Ascent program itself has two relations:
//!
//! 1. A `Must`-only BFS over `exact_calls` finds every node
//!    `definitely_affected` from `root` reaches, each via an all-`Must`
//!    chain (by construction: `definitely_affected` never uses a `May`
//!    edge, so if a node is reachable at all here, an all-`Must` chain to
//!    it exists).
//! 2. A second BFS, seeded from every node phase 1 already reached (so
//!    their established all-`Must` chains are preserved rather than
//!    overwritten), walks the combined `Must` + `May` graph. Any node this
//!    phase reaches that phase 1 did not is -- by the same construction
//!    argument, run in reverse -- only reachable via a chain crossing at
//!    least one `May` edge, matching `possibly_affected` exactly.
//!
//! Both phases break ties deterministically (exact edges before candidate
//! edges, then ascending node id), so the same inputs always reconstruct
//! the same chain.

use std::collections::{HashMap, VecDeque};

use codekb_schema::EdgeModality;

use crate::inputs::LogicInputs;

/// Reconstructs one witness chain from `root` to `affected`: a sequence of
/// `(from, to, modality)` edges such that `from` of the first edge is
/// `root`, `to` of the last edge is `affected`, and each edge's `to` is the
/// next edge's `from`.
///
/// Returns an empty `Vec` when `root == affected` (the trivial reflexive
/// pair every `changed` root seeds itself with has no edges to show) or
/// when `affected` is not reachable from `root` at all in the combined
/// `exact_calls` ∪ `uses` ∪ `possible_calls` ∪ (`overrides`-mediated) graph
/// -- the latter should not happen for a `(root, affected)` pair that
/// [`crate::change_impact`] actually derived over the same `inputs`, but
/// this function does not have a way to signal the distinction under its
/// `Vec`-only return type, so callers that need to tell "trivial" from
/// "not found" should check `root == affected` themselves first.
///
/// Folding the returned chain's modalities with [`EdgeModality::combine`]
/// (starting from [`EdgeModality::Must`], the identity for an empty chain)
/// always reproduces the pair's [`crate::change_impact`] classification:
/// `Must` for a `definitely` pair, `May` for a `possibly` pair.
#[must_use]
pub fn witness_chain(
    inputs: &LogicInputs,
    root: u32,
    affected: u32,
) -> Vec<(u32, u32, EdgeModality)> {
    let predecessors = combined_predecessors(inputs);
    chain_from_predecessors(&predecessors, root, affected)
}

/// The two-phase BFS body [`witness_chain`] runs, factored out so
/// [`crate::effects::effect_witness`] can reuse the exact same
/// reconstruction algorithm over a different predecessor map (one without
/// the `overrides`-mediated extension [`combined_predecessors`] adds --
/// see that function's docs and [`crate::effects::effect_reachability`]'s
/// for why effect propagation excludes it).
///
/// `predecessors` must map each node to its "who calls this node" list,
/// sorted `Must` before `May` (see [`modality_rank`]) then by ascending
/// caller id, exactly as [`combined_predecessors`] produces -- the tie-
/// breaking order is what makes the reconstructed chain deterministic.
pub(crate) fn chain_from_predecessors(
    predecessors: &HashMap<u32, Vec<(u32, EdgeModality)>>,
    root: u32,
    affected: u32,
) -> Vec<(u32, u32, EdgeModality)> {
    // Phase 1: `Must`-only BFS from `root`, giving every definitely-affected
    // node an all-`Must` predecessor chain.
    let mut visited: HashMap<u32, Option<(u32, EdgeModality)>> = HashMap::new();
    visited.insert(root, None);
    let mut queue: VecDeque<u32> = VecDeque::from([root]);
    while let Some(node) = queue.pop_front() {
        for &(caller, modality) in predecessors.get(&node).map_or(&[][..], Vec::as_slice) {
            if modality != EdgeModality::Must {
                continue;
            }
            if visited.contains_key(&caller) {
                continue;
            }
            visited.insert(caller, Some((node, modality)));
            queue.push_back(caller);
        }
    }

    // Phase 2: seed the combined-graph BFS with every node phase 1 already
    // reached (their chains are kept as-is, since `visited.contains_key`
    // below short-circuits before they could be overwritten), then expand
    // over the full `Must` + `May` edge set.
    let mut phase1_nodes: Vec<u32> = visited.keys().copied().collect();
    phase1_nodes.sort_unstable();
    let mut queue: VecDeque<u32> = VecDeque::from(phase1_nodes);
    while let Some(node) = queue.pop_front() {
        for &(caller, modality) in predecessors.get(&node).map_or(&[][..], Vec::as_slice) {
            if visited.contains_key(&caller) {
                continue;
            }
            visited.insert(caller, Some((node, modality)));
            queue.push_back(caller);
        }
    }

    if root == affected || !visited.contains_key(&affected) {
        return Vec::new();
    }

    let mut chain = Vec::new();
    let mut current = affected;
    while let Some(Some((predecessor, modality))) = visited.get(&current).copied() {
        chain.push((predecessor, current, modality));
        current = predecessor;
    }
    chain.reverse();
    chain
}

/// Builds the combined "who calls this node" adjacency
/// (`node -> [(caller, modality)]`) that both BFS phases in
/// [`witness_chain`] walk.
///
/// This is the same edge set [`crate::impact::change_impact`]'s Ascent
/// program folds into `exact_reverse_dependency`/
/// `possible_reverse_dependency`: direct calls, plus every call to an
/// override folded in as a `May` edge to the overridden base. Each
/// per-node list is sorted `Must` before `May`, then by ascending caller
/// id, so both BFS phases expand deterministically.
fn combined_predecessors(inputs: &LogicInputs) -> HashMap<u32, Vec<(u32, EdgeModality)>> {
    let mut callers_of: HashMap<u32, Vec<(u32, EdgeModality)>> = HashMap::new();
    for &(caller, callee) in &inputs.exact_calls {
        callers_of
            .entry(callee)
            .or_default()
            .push((caller, EdgeModality::Must));
    }
    for &(user, used) in &inputs.uses {
        callers_of
            .entry(used)
            .or_default()
            .push((user, EdgeModality::Must));
    }
    for &(caller, callee) in &inputs.possible_calls {
        callers_of
            .entry(callee)
            .or_default()
            .push((caller, EdgeModality::May));
    }

    let mut predecessors = callers_of.clone();
    for &(overriding, base) in &inputs.overrides {
        let Some(callers) = callers_of.get(&overriding) else {
            continue;
        };
        let entry = predecessors.entry(base).or_default();
        for &(caller, _modality) in callers {
            // Reaching the override at all -- exactly or possibly -- only
            // ever makes the base method's caller a *possible* dependent
            // (docs/semantic-model.md section 3.4: a derived edge cannot be
            // stronger than the weakest fact that produced it, and whether
            // an override actually reaches the base is not known
            // statically), matching `impact.rs`'s
            // `possible_reverse_dependency` rules.
            entry.push((caller, EdgeModality::May));
        }
    }

    for edges in predecessors.values_mut() {
        edges.sort_unstable_by_key(|&(caller, modality)| (modality_rank(modality), caller));
        edges.dedup();
    }
    predecessors
}

/// Sort key so `Must` edges are tried before `May` edges when a BFS phase
/// expands a node's predecessors.
pub(crate) fn modality_rank(modality: EdgeModality) -> u8 {
    match modality {
        EdgeModality::Must => 0,
        EdgeModality::May => 1,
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
    use super::{LogicInputs, witness_chain};
    use codekb_schema::EdgeModality;

    fn fold(chain: &[(u32, u32, EdgeModality)]) -> EdgeModality {
        chain
            .iter()
            .fold(EdgeModality::Must, |acc, &(_, _, m)| acc.combine(m))
    }

    #[test]
    fn root_equals_affected_yields_empty_chain() {
        let inputs = LogicInputs::default();
        assert!(witness_chain(&inputs, 0, 0).is_empty());
    }

    #[test]
    fn definite_pair_reconstructs_an_all_must_chain() {
        // 2 -> 1 -> 0, both exact.
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0), (2, 1)],
            ..Default::default()
        };
        let chain = witness_chain(&inputs, 0, 2);
        assert_eq!(
            chain,
            vec![(0, 1, EdgeModality::Must), (1, 2, EdgeModality::Must)]
        );
        assert_eq!(fold(&chain), EdgeModality::Must);
    }

    #[test]
    fn possible_pair_reconstructs_a_chain_with_at_least_one_may_edge() {
        // 1 -> 0 possible, 2 -> 1 exact.
        let inputs = LogicInputs {
            possible_calls: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            ..Default::default()
        };
        let chain = witness_chain(&inputs, 0, 2);
        assert_eq!(
            chain,
            vec![(0, 1, EdgeModality::May), (1, 2, EdgeModality::Must)]
        );
        assert_eq!(fold(&chain), EdgeModality::May);
    }

    #[test]
    fn prefers_the_must_chain_even_when_a_shorter_may_path_exists() {
        // 1 -> 0 possible (a shorter, one-hop candidate path), AND
        // 1 -> 2 -> 0 exact (a longer, but all-Must path). The witness must
        // pick the longer all-Must chain, matching `definitely_affected`.
        let inputs = LogicInputs {
            possible_calls: vec![(1, 0)],
            exact_calls: vec![(1, 2), (2, 0)],
            ..Default::default()
        };
        let chain = witness_chain(&inputs, 0, 1);
        assert_eq!(fold(&chain), EdgeModality::Must);
        assert_eq!(
            chain,
            vec![(0, 2, EdgeModality::Must), (2, 1, EdgeModality::Must)]
        );
    }

    #[test]
    fn override_mediated_chain_is_may() {
        let inputs = LogicInputs {
            overrides: vec![(1, 0)],
            exact_calls: vec![(2, 1)],
            ..Default::default()
        };
        let chain = witness_chain(&inputs, 0, 2);
        assert_eq!(chain, vec![(0, 2, EdgeModality::May)]);
        assert_eq!(fold(&chain), EdgeModality::May);
    }

    #[test]
    fn unreachable_pair_yields_empty_chain() {
        let inputs = LogicInputs {
            exact_calls: vec![(1, 0)],
            ..Default::default()
        };
        assert!(witness_chain(&inputs, 0, 99).is_empty());
    }
}
