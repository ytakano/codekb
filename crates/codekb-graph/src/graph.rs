//! [`CallGraph`]: the bounded semantic call graph loaded from a snapshot's
//! normalized call sites and call targets (plan/codekb.md Phase 7).
//!
//! Nodes are dense norm ids (`u32`, from `codekb-store`'s `norm_symbol_map` --
//! see `crates/codekb-store/src/norm.rs`), not session
//! [`codekb_schema::SymbolId`]s: the same source symbol observed from several
//! build contexts is one node here. Edges are `calls`-only ([`CallEdge`],
//! built from `call_site`/`call_target` facts); `contains` and every other
//! structural relation are out of scope for this graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use codekb_schema::{CallSiteId, CallTargetFact, Resolution, SnapshotId, SymbolId};
use codekb_store::Store;

use crate::edge::{CallEdge, EmptyCandidateSite, UnresolvedSite};
use crate::error::GraphError;

/// A bounded semantic call graph over one snapshot's norm-id symbol space.
///
/// Built by [`load_call_graph`] from a [`Store`], or (in tests) directly via
/// [`CallGraph::from_parts`].
#[derive(Debug, Clone, Default)]
pub struct CallGraph {
    nodes: BTreeSet<u32>,
    forward: HashMap<u32, Vec<CallEdge>>,
    reverse: HashMap<u32, Vec<CallEdge>>,
    unresolved: HashMap<u32, Vec<UnresolvedSite>>,
    empty_candidates: HashMap<u32, Vec<EmptyCandidateSite>>,
}

impl CallGraph {
    /// Builds a [`CallGraph`] directly from its parts, without going through
    /// a [`Store`].
    ///
    /// Intended for unit tests that exercise search/SCC/neighborhood logic
    /// against small, hand-built synthetic graphs rather than a real
    /// snapshot. `nodes` seeds the node set (so isolated nodes with no edges
    /// can be represented); every edge endpoint and every unresolved site's
    /// caller is also inserted into the node set automatically. Carries no
    /// empty-candidate sites -- see [`CallGraph::from_parts_with_empty_candidates`]
    /// for tests that need them.
    #[cfg(test)]
    pub(crate) fn from_parts(
        nodes: impl IntoIterator<Item = u32>,
        edges: impl IntoIterator<Item = CallEdge>,
        unresolved: impl IntoIterator<Item = (u32, UnresolvedSite)>,
    ) -> Self {
        Self::from_parts_with_empty_candidates(nodes, edges, unresolved, [])
    }

    /// Like [`CallGraph::from_parts`], but also seeds the empty-candidate
    /// side table (keyed by caller norm id, same shape as `unresolved`).
    #[cfg(test)]
    pub(crate) fn from_parts_with_empty_candidates(
        nodes: impl IntoIterator<Item = u32>,
        edges: impl IntoIterator<Item = CallEdge>,
        unresolved: impl IntoIterator<Item = (u32, UnresolvedSite)>,
        empty_candidates: impl IntoIterator<Item = (u32, EmptyCandidateSite)>,
    ) -> Self {
        let mut graph = Self {
            nodes: nodes.into_iter().collect(),
            forward: HashMap::new(),
            reverse: HashMap::new(),
            unresolved: HashMap::new(),
            empty_candidates: HashMap::new(),
        };
        for edge in edges {
            graph.nodes.insert(edge.caller);
            graph.nodes.insert(edge.target);
            graph.forward.entry(edge.caller).or_default().push(edge);
            graph.reverse.entry(edge.target).or_default().push(edge);
        }
        for (caller, site) in unresolved {
            graph.nodes.insert(caller);
            graph.unresolved.entry(caller).or_default().push(site);
        }
        for (caller, site) in empty_candidates {
            graph.nodes.insert(caller);
            graph.empty_candidates.entry(caller).or_default().push(site);
        }
        graph
    }

    /// Every node (norm id) in the graph, in ascending order.
    pub fn nodes(&self) -> impl Iterator<Item = u32> + '_ {
        self.nodes.iter().copied()
    }

    /// Returns `true` if `node` is part of this graph (has at least one
    /// edge, or was seeded as an isolated node).
    #[must_use]
    pub fn contains_node(&self, node: u32) -> bool {
        self.nodes.contains(&node)
    }

    /// Outgoing edges of `node`, in no particular order (see
    /// [`crate::callees_of`] for a sorted, filtered view).
    pub(crate) fn outgoing(&self, node: u32) -> &[CallEdge] {
        self.forward.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Incoming edges of `node`, in no particular order (see
    /// [`crate::callers_of`] for a sorted, filtered view).
    pub(crate) fn incoming(&self, node: u32) -> &[CallEdge] {
        self.reverse.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Unresolved call sites recorded for `node` as their caller.
    pub(crate) fn unresolved_at(&self, node: u32) -> &[UnresolvedSite] {
        self.unresolved.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Empty candidate-set call sites recorded for `node` as their caller
    /// (docs/semantic-model.md section 3.1).
    pub(crate) fn empty_candidates_at(&self, node: u32) -> &[EmptyCandidateSite] {
        self.empty_candidates.get(&node).map_or(&[], Vec::as_slice)
    }
}

/// Loads the `calls`-only [`CallGraph`] for `snapshot` from `store`.
///
/// Every `call_target` fact becomes a [`CallEdge`] once its call site's
/// caller and its own target [`SymbolId`] are translated to norm ids through
/// `snapshot`'s `norm_symbol_map`. Every call site whose resolution is
/// [`Resolution::Unresolved`] contributes no edge, but is recorded in the
/// unresolved side table keyed by its caller's norm id, for frontier
/// reporting by [`crate::find_paths`]. Every call site whose resolution is
/// [`Resolution::CandidateSet`] but which has zero call targets (a
/// legitimate empty candidate set, docs/semantic-model.md section 3.1)
/// likewise contributes no edge, but is recorded in the
/// [`CallGraph::empty_candidates_at`] side table, keyed the same way, so it
/// stays visible and distinguishable from the unresolved frontier.
///
/// # Errors
///
/// Returns [`GraphError::Store`] on any store failure, and
/// [`GraphError::UnmappedSymbol`] if a call site's caller or a call target's
/// target symbol has no norm-id mapping -- `codekb-validate` guarantees a
/// validated snapshot's map is complete, so this indicates normalization has
/// not (yet, or successfully) run for `snapshot`.
pub fn load_call_graph(store: &Store, snapshot: SnapshotId) -> Result<CallGraph, GraphError> {
    let norm_symbols = store.norm_symbols(snapshot)?;
    let mut nodes: BTreeSet<u32> = norm_symbols.iter().map(|s| s.id).collect();

    let symbol_to_norm: HashMap<SymbolId, u32> =
        store.all_norm_symbol_map(snapshot)?.into_iter().collect();

    let call_sites = store.all_call_sites(snapshot)?;
    let call_targets = store.all_call_targets(snapshot)?;

    let mut targets_by_site: BTreeMap<CallSiteId, Vec<&CallTargetFact>> = BTreeMap::new();
    for target in &call_targets {
        targets_by_site
            .entry(target.call_site)
            .or_default()
            .push(target);
    }

    let mut forward: HashMap<u32, Vec<CallEdge>> = HashMap::new();
    let mut reverse: HashMap<u32, Vec<CallEdge>> = HashMap::new();
    let mut unresolved: HashMap<u32, Vec<UnresolvedSite>> = HashMap::new();
    let mut empty_candidates: HashMap<u32, Vec<EmptyCandidateSite>> = HashMap::new();

    for call_site in &call_sites {
        let caller_norm =
            *symbol_to_norm
                .get(&call_site.caller)
                .ok_or(GraphError::UnmappedSymbol {
                    call_site: call_site.id,
                    symbol: call_site.caller,
                })?;
        nodes.insert(caller_norm);

        if let Resolution::Unresolved(reason) = &call_site.resolution {
            unresolved
                .entry(caller_norm)
                .or_default()
                .push(UnresolvedSite {
                    call_site: call_site.id,
                    reason: reason.clone(),
                    build_context: call_site.build_context,
                    span: call_site.span,
                });
            continue;
        }

        let completeness = match &call_site.resolution {
            Resolution::CandidateSet(completeness) => Some(*completeness),
            Resolution::Exact | Resolution::Unresolved(_) => None,
        };

        let site_targets = targets_by_site.get(&call_site.id);
        if let Resolution::CandidateSet(completeness) = &call_site.resolution
            && site_targets.is_none_or(Vec::is_empty)
        {
            empty_candidates
                .entry(caller_norm)
                .or_default()
                .push(EmptyCandidateSite {
                    call_site: call_site.id,
                    dispatch: call_site.dispatch,
                    completeness: *completeness,
                    build_context: call_site.build_context,
                    span: call_site.span,
                });
        }

        for target in site_targets.into_iter().flatten() {
            let target_norm =
                *symbol_to_norm
                    .get(&target.target)
                    .ok_or(GraphError::UnmappedSymbol {
                        call_site: call_site.id,
                        symbol: target.target,
                    })?;
            nodes.insert(target_norm);

            let edge = CallEdge {
                caller: caller_norm,
                target: target_norm,
                modality: target.modality,
                completeness,
                call_site: call_site.id,
                evidence: target.evidence,
                build_context: call_site.build_context,
            };
            forward.entry(caller_norm).or_default().push(edge);
            reverse.entry(target_norm).or_default().push(edge);
        }
    }

    Ok(CallGraph {
        nodes,
        forward,
        reverse,
        unresolved,
        empty_candidates,
    })
}
