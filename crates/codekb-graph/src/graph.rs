//! [`CallGraph`]: the bounded semantic call graph loaded from a snapshot's
//! normalized call sites and call targets (plan/codekb.md Phase 7).
//!
//! Nodes are dense norm ids (`u32`, from `codekb-store`'s derived
//! symbol-to-norm-id map -- `Store::all_norm_symbol_map`, see
//! `crates/codekb-store/src/norm.rs`), not session
//! [`codekb_schema::SymbolId`]s: the same source symbol observed from several
//! build contexts is one node here. Edges are `calls`-only ([`CallEdge`],
//! built from `call_site`/`call_target` facts); `contains` and every other
//! structural relation are out of scope for this graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use codekb_schema::{
    CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, EdgeModality, EdgeProvenance,
    Resolution, SnapshotId, SymbolId,
};
use codekb_store::Store;
use serde::{Deserialize, Serialize};

use crate::edge::{CallEdge, EmptyCandidateSite, UnresolvedSite};
use crate::error::GraphError;

/// A bounded semantic call graph over one snapshot's norm-id symbol space.
///
/// Built by [`load_call_graph`] from a [`Store`], or (in tests) directly via
/// `CallGraph::from_parts`. `Serialize`/`Deserialize` back
/// [`crate::load_call_graph_cached`]'s on-disk cache (plan/codekb.md item
/// 18, Phase C-1) -- see that function's module for the cache file format.
/// `PartialEq`/`Eq` let tests compare a rebuilt graph against a cached one
/// directly rather than through a hand-picked projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
/// Every `call_target` fact becomes a [`CallEdge`] (`provenance:
/// `[`EdgeProvenance::Base`]) once its call site's caller and its own target
/// [`SymbolId`] are translated to norm ids through `snapshot`'s derived
/// symbol-to-norm-id map. Every `widened_call_targets` row for a `candidate_set`
/// call site becomes an additional `May` [`CallEdge`] (`provenance:
/// `[`EdgeProvenance::CrossContext`], evidence copied from the *owning call
/// site* rather than a per-target fact -- see [`CallEdge::evidence`]'s doc
/// comment). A `candidate_set` call site's `completeness` is resolved
/// *effective-first*: `snapshot`'s `effective_completeness` row when one
/// exists, otherwise the base `Resolution::CandidateSet` completeness
/// (docs/semantic-model.md section 3.2) -- applied uniformly to every edge
/// (base and widened alike) the call site contributes, since effective
/// completeness is a property of the call site, not of one target.
///
/// Every call site whose resolution is [`Resolution::Unresolved`]
/// contributes no edge, but is recorded in the unresolved side table keyed
/// by its caller's norm id, for frontier reporting by [`crate::find_paths`].
/// Every `candidate_set` call site with zero targets *after* widening (a
/// legitimate empty candidate set, docs/semantic-model.md section 3.1)
/// likewise contributes no edge, but is recorded in the
/// `CallGraph::empty_candidates_at` side table, keyed the same way, so it
/// stays visible and distinguishable from the unresolved frontier -- a call
/// site widening backfills with a cross-context target is, by construction,
/// no longer empty.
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
    let widened_targets = store.all_widened_call_targets(snapshot)?;
    let effective_completeness: HashMap<CallSiteId, CandidateCompleteness> = store
        .all_effective_completeness(snapshot)?
        .into_iter()
        .collect();
    let (targets_by_site, widened_by_site) = index_targets(&call_targets, &widened_targets);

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

        let Resolution::Unresolved(reason) = &call_site.resolution else {
            let site_targets = targets_by_site.get(&call_site.id);
            let site_widened = widened_by_site.get(&call_site.id);

            let Resolution::CandidateSet(base) = &call_site.resolution else {
                // Exact: a single Must edge, no completeness, never widened
                // (widening only ever targets a `candidate_set` call site).
                for edge in candidate_set_edges(
                    call_site,
                    caller_norm,
                    None,
                    &symbol_to_norm,
                    site_targets,
                    None,
                )? {
                    insert_edge(&mut nodes, &mut forward, &mut reverse, edge);
                }
                continue;
            };
            let completeness = effective_completeness
                .get(&call_site.id)
                .copied()
                .unwrap_or(*base);

            let has_any_target = site_targets.is_some_and(|t| !t.is_empty())
                || site_widened.is_some_and(|w| !w.is_empty());
            if !has_any_target {
                empty_candidates
                    .entry(caller_norm)
                    .or_default()
                    .push(EmptyCandidateSite {
                        call_site: call_site.id,
                        dispatch: call_site.dispatch,
                        completeness,
                        build_context: call_site.build_context,
                        span: call_site.span,
                    });
            }

            for edge in candidate_set_edges(
                call_site,
                caller_norm,
                Some(completeness),
                &symbol_to_norm,
                site_targets,
                site_widened,
            )? {
                insert_edge(&mut nodes, &mut forward, &mut reverse, edge);
            }
            continue;
        };
        unresolved
            .entry(caller_norm)
            .or_default()
            .push(UnresolvedSite {
                call_site: call_site.id,
                reason: reason.clone(),
                build_context: call_site.build_context,
                span: call_site.span,
            });
    }

    Ok(CallGraph {
        nodes,
        forward,
        reverse,
        unresolved,
        empty_candidates,
    })
}

/// Maps a call site to its base `call_target` rows.
type TargetsBySite<'a> = BTreeMap<CallSiteId, Vec<&'a CallTargetFact>>;
/// Maps a call site to its widened targets, as `(norm id, provenance)` pairs.
type WidenedBySite = BTreeMap<CallSiteId, Vec<(u32, EdgeProvenance)>>;

/// The `(call_site -> base targets)` and `(call_site -> widened targets)`
/// indexes [`load_call_graph`] looks up per call site, built once from the
/// flat `call_targets`/`widened_call_targets` reads.
fn index_targets<'a>(
    call_targets: &'a [CallTargetFact],
    widened_targets: &'a [(CallSiteId, u32, EdgeProvenance)],
) -> (TargetsBySite<'a>, WidenedBySite) {
    let mut targets_by_site: BTreeMap<CallSiteId, Vec<&CallTargetFact>> = BTreeMap::new();
    for target in call_targets {
        targets_by_site
            .entry(target.call_site)
            .or_default()
            .push(target);
    }
    let mut widened_by_site: BTreeMap<CallSiteId, Vec<(u32, EdgeProvenance)>> = BTreeMap::new();
    for (call_site, target_norm, provenance) in widened_targets {
        widened_by_site
            .entry(*call_site)
            .or_default()
            .push((*target_norm, *provenance));
    }
    (targets_by_site, widened_by_site)
}

/// Builds the [`CallEdge`]s one call site contributes: one `Base` edge per
/// entry in `site_targets` (its own `call_target` rows, `Must` when
/// `completeness` is `None` -- an `Exact` call site -- and `May` otherwise),
/// followed by one `CrossContext` `May` edge per entry in `site_widened`
/// (citing `call_site`'s own evidence -- see [`CallEdge::evidence`]'s doc
/// comment). `completeness` is applied uniformly to every edge produced.
///
/// # Errors
///
/// Returns [`GraphError::UnmappedSymbol`] if a base target's symbol has no
/// norm-id mapping.
fn candidate_set_edges(
    call_site: &CallSiteFact,
    caller_norm: u32,
    completeness: Option<CandidateCompleteness>,
    symbol_to_norm: &HashMap<SymbolId, u32>,
    site_targets: Option<&Vec<&CallTargetFact>>,
    site_widened: Option<&Vec<(u32, EdgeProvenance)>>,
) -> Result<Vec<CallEdge>, GraphError> {
    let mut edges = Vec::new();
    for target in site_targets.into_iter().flatten() {
        let target_norm =
            *symbol_to_norm
                .get(&target.target)
                .ok_or(GraphError::UnmappedSymbol {
                    call_site: call_site.id,
                    symbol: target.target,
                })?;
        edges.push(CallEdge {
            caller: caller_norm,
            target: target_norm,
            modality: target.modality,
            completeness,
            call_site: call_site.id,
            evidence: target.evidence,
            build_context: call_site.build_context,
            provenance: EdgeProvenance::Base,
        });
    }
    for &(target_norm, provenance) in site_widened.into_iter().flatten() {
        edges.push(CallEdge {
            caller: caller_norm,
            target: target_norm,
            modality: EdgeModality::May,
            completeness,
            call_site: call_site.id,
            evidence: call_site.evidence,
            build_context: call_site.build_context,
            provenance,
        });
    }
    Ok(edges)
}

/// Registers `edge`'s target as a graph node and files it into both the
/// forward (by caller) and reverse (by target) edge indexes.
fn insert_edge(
    nodes: &mut BTreeSet<u32>,
    forward: &mut HashMap<u32, Vec<CallEdge>>,
    reverse: &mut HashMap<u32, Vec<CallEdge>>,
    edge: CallEdge,
) {
    nodes.insert(edge.target);
    forward.entry(edge.caller).or_default().push(edge);
    reverse.entry(edge.target).or_default().push(edge);
}
