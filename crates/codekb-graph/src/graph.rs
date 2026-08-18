//! [`CallGraph`]: the bounded semantic call graph loaded from a snapshot's
//! normalized call sites and call targets (plan/codekb.md Phase 7).
//!
//! Nodes are dense norm ids (`u32`, from `codekb-store`'s derived
//! symbol-to-norm-id mapping -- see `crates/codekb-store/src/norm.rs`), not
//! session [`codekb_schema::SymbolId`]s: the same source symbol observed from
//! several build contexts is one node here. Edges are `calls`-only ([`CallEdge`],
//! built from `call_site`/`call_target` facts); `contains` and every other
//! structural relation are out of scope for this graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use codekb_schema::{
    CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, EdgeModality, EdgeProvenance,
    EvidenceId, FileId, Resolution, SnapshotId, SourceSpan, SymbolId,
};
use codekb_store::{ShardGroup, ShardRegistration, Store, SymbolNormResolver};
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
/// Every call site whose resolution is [`Resolution::Unresolved`] and has no
/// `widened_call_targets` row contributes no edge, but is recorded in the
/// unresolved side table keyed by its caller's norm id, for frontier
/// reporting by [`crate::find_paths`]. Every `candidate_set` call site with
/// zero targets *after* widening (a legitimate empty candidate set,
/// docs/semantic-model.md section 3.1) likewise contributes no edge, but is
/// recorded in the `CallGraph::empty_candidates_at` side table, keyed the
/// same way, so it stays visible and distinguishable from the unresolved
/// frontier -- a call site widening backfills with a cross-context target is,
/// by construction, no longer empty.
///
/// Stage FP-2 (plan/codekb.md item 43) adds a second source of
/// `widened_call_targets` rows, this time attached to an `Unresolved`
/// (rather than `candidate_set`) call site: provenance
/// [`EdgeProvenance::FunctionPointerBinding`], one `May` [`CallEdge`] per
/// concrete function some `RelationKind::BindsFunctionPointer` relation
/// binds to the field the call site's `declared_target` names. Such a site's
/// base resolution never changes -- it still contributes no *base* edge --
/// but it leaves the unresolved side table (and joins the widened-edge
/// output) exactly when it has at least one widened row, with a
/// `completeness` of `snapshot`'s `effective_completeness` row (always
/// `CandidateCompleteness::Unknown` when normalization wrote one for this
/// overlay) or `Unknown` itself as the safe default otherwise.
///
/// # Physical shards, not per-registration bulk reads (plan/codekb.md item
/// # 43 Stage 6c)
///
/// A call site's/call target's virtual id (`call_site`, `evidence`) and its
/// `build_context` are genuinely per-*registration*: a header BLOCK shard
/// shared by several build contexts in one snapshot must still contribute one
/// distinct [`CallEdge`]/[`UnresolvedSite`]/[`EmptyCandidateSite`] per
/// registration, each citing that registration's own virtual ids (unlike a
/// norm-id-keyed set, which is registration-invariant and so needs only one
/// scan per shard -- see `codekb-logic`'s `LogicInputs`/`load_inputs`).
/// What this function still avoids is the expensive, redundant part of a
/// once-per-registration scan: resolving a caller/target symbol to its norm
/// id is done exactly once per DISTINCT PHYSICAL shard (via
/// [`SymbolNormResolver`], `O(physical symbols + registrations)` memory,
/// rather than [`codekb_store::Store::all_norm_symbol_map`]'s
/// per-registration virtual-id map), and each physical call site's own base
/// targets are read and norm-resolved exactly once (via
/// [`codekb_store::Store::shard_call_sites`]/[`codekb_store::Store::shard_call_targets`])
/// and only then expanded into one output row per registration.
///
/// # Errors
///
/// Returns [`GraphError::Store`] on any store failure,
/// [`GraphError::UnmappedSymbol`] if a call site's caller or a call target's
/// target symbol has no norm-id mapping (`codekb-validate` guarantees a
/// validated snapshot's map is complete, so this indicates normalization has
/// not, yet or successfully, run for `snapshot`),
/// [`GraphError::IdOverflow`] if a virtual id computed from a shard offset
/// does not fit its storage width, and [`GraphError::Inconsistent`] if a
/// shard group has no registrations.
pub fn load_call_graph(store: &Store, snapshot: SnapshotId) -> Result<CallGraph, GraphError> {
    let norm_symbols = store.norm_symbols(snapshot)?;
    let nodes: BTreeSet<u32> = norm_symbols.iter().map(|s| s.id).collect();

    let groups = store.distinct_shard_groups(snapshot)?;
    let stable_key_to_norm = store.stable_key_norm_map(snapshot)?;
    let resolver = store.build_symbol_norm_resolver(&groups, &stable_key_to_norm)?;

    let widened_targets = store.all_widened_call_targets(snapshot)?;
    let effective_completeness: HashMap<CallSiteId, CandidateCompleteness> = store
        .all_effective_completeness(snapshot)?
        .into_iter()
        .collect();
    let widened_by_site = index_widened(&widened_targets);

    let mut accumulator = GraphAccumulator {
        nodes,
        forward: HashMap::new(),
        reverse: HashMap::new(),
        unresolved: HashMap::new(),
        empty_candidates: HashMap::new(),
    };

    for group in &groups {
        load_shard_group(
            store,
            group,
            &resolver,
            &widened_by_site,
            &effective_completeness,
            &mut accumulator,
        )?;
    }

    Ok(CallGraph {
        nodes: accumulator.nodes,
        forward: accumulator.forward,
        reverse: accumulator.reverse,
        unresolved: accumulator.unresolved,
        empty_candidates: accumulator.empty_candidates,
    })
}

/// Maps a call site to its widened targets, as `(norm id, provenance)` pairs
/// -- keyed by the widened target's already-virtual `call_site` id (Part 3 of
/// the merge-time candidate widening effort materializes one row per
/// registration itself, at normalization time), so this index is built once
/// from the flat [`codekb_store::Store::all_widened_call_targets`] read,
/// never per shard.
type WidenedBySite = BTreeMap<CallSiteId, Vec<(u32, EdgeProvenance)>>;

/// Builds [`WidenedBySite`] from a flat `widened_call_targets` read.
fn index_widened(widened_targets: &[(CallSiteId, u32, EdgeProvenance)]) -> WidenedBySite {
    let mut widened_by_site: WidenedBySite = BTreeMap::new();
    for (call_site, target_norm, provenance) in widened_targets {
        widened_by_site
            .entry(*call_site)
            .or_default()
            .push((*target_norm, *provenance));
    }
    widened_by_site
}

/// The mutable graph-under-construction state [`load_call_graph`] threads
/// through [`load_shard_group`]: the same five collections [`CallGraph`]
/// itself carries, bundled into one struct instead of five separate `&mut`
/// parameters.
struct GraphAccumulator {
    nodes: BTreeSet<u32>,
    forward: HashMap<u32, Vec<CallEdge>>,
    reverse: HashMap<u32, Vec<CallEdge>>,
    unresolved: HashMap<u32, Vec<UnresolvedSite>>,
    empty_candidates: HashMap<u32, Vec<EmptyCandidateSite>>,
}

impl GraphAccumulator {
    /// Registers `edge`'s target as a graph node and files it into both the
    /// forward (by caller) and reverse (by target) edge indexes.
    fn insert_edge(&mut self, edge: CallEdge) {
        self.nodes.insert(edge.target);
        self.forward.entry(edge.caller).or_default().push(edge);
        self.reverse.entry(edge.target).or_default().push(edge);
    }
}

/// One physical call site's resolved base targets, computed once per
/// DISTINCT physical shard and then reused for every one of that shard's
/// registrations -- see [`load_call_graph`]'s doc comment.
struct ResolvedTarget {
    target_norm: u32,
    modality: EdgeModality,
    /// This target's own (shard-local) evidence -- still needs a
    /// registration's own `evidence_offset` added before use.
    local_evidence: EvidenceId,
}

/// [`load_call_graph`]'s per-shard-group body: reads `group`'s physical
/// shard exactly once (`shard_call_sites`/`shard_call_targets`), resolves
/// every call site's caller and every base target to a norm id exactly once,
/// then expands each physical call site's contribution into one set of
/// [`CallEdge`]s/[`UnresolvedSite`]/[`EmptyCandidateSite`] per registration
/// (each citing that registration's own virtual `call_site`/`evidence` ids
/// and `build_context`).
///
/// # Errors
///
/// Returns [`GraphError::Store`] on a store read failure,
/// [`GraphError::UnmappedSymbol`] if a caller or base target symbol has no
/// norm-id mapping, [`GraphError::IdOverflow`] if a virtual id computed from
/// a shard offset does not fit its storage width, and
/// [`GraphError::Inconsistent`] if `group` has no registrations.
fn load_shard_group(
    store: &Store,
    group: &ShardGroup,
    resolver: &SymbolNormResolver,
    widened_by_site: &WidenedBySite,
    effective_completeness: &HashMap<CallSiteId, CandidateCompleteness>,
    accumulator: &mut GraphAccumulator,
) -> Result<(), GraphError> {
    let first = first_registration(group)?;
    let call_sites = store.shard_call_sites(group.shard_id, first.build_context_id)?;
    let call_targets = store.shard_call_targets(group.shard_id)?;
    let targets_by_site = index_local_targets(&call_targets);
    let ctx = CallSiteEdgeContext {
        widened_by_site,
        effective_completeness,
    };

    for call_site in &call_sites {
        let caller_virtual = to_virtual_symbol(first.symbol_offset, call_site.caller)?;
        let caller_norm = resolver
            .resolve(caller_virtual)
            .ok_or(GraphError::UnmappedSymbol {
                call_site: to_virtual_call_site(first.call_site_offset, call_site.id)?,
                symbol: caller_virtual,
            })?;
        accumulator.nodes.insert(caller_norm);

        let resolved_targets = resolve_site_targets(
            call_site,
            targets_by_site.get(&call_site.id),
            resolver,
            first.symbol_offset,
            first.call_site_offset,
        )?;

        for registration in &group.registrations {
            let virtual_call_site =
                to_virtual_call_site(registration.call_site_offset, call_site.id)?;
            let site = RegisteredCallSite {
                caller_norm,
                virtual_call_site,
                call_site,
                registration,
            };

            match &call_site.resolution {
                Resolution::Exact => {
                    // Must edges only, no completeness, never widened
                    // (widening only ever targets a `candidate_set` or
                    // `Unresolved` call site).
                    for edge in base_edges(
                        &resolved_targets,
                        caller_norm,
                        virtual_call_site,
                        registration,
                        None,
                    )? {
                        accumulator.insert_edge(edge);
                    }
                }
                Resolution::CandidateSet(base) => {
                    emit_candidate_set_edges(&site, &resolved_targets, *base, &ctx, accumulator)?;
                }
                Resolution::Unresolved(reason) => {
                    // Stage FP-2 (plan/codekb.md item 43): an `Unresolved`
                    // site (base resolution unchanged, per
                    // docs/semantic-model.md section 3.1) whose
                    // `declared_target` field has at least one recorded
                    // `RelationKind::BindsFunctionPointer` binding gets `May`
                    // edges from the `function_pointer_binding` overlay
                    // instead of landing in the unresolved frontier --
                    // mirroring the `CandidateSet` arm's own widened-target
                    // handling.
                    if emit_function_pointer_binding_edges(&site, &ctx, accumulator)? {
                        continue;
                    }
                    accumulator
                        .unresolved
                        .entry(caller_norm)
                        .or_default()
                        .push(UnresolvedSite {
                            call_site: virtual_call_site,
                            reason: reason.clone(),
                            build_context: registration.build_context_id,
                            span: to_virtual_span(call_site.span, registration.fact_file_offset)?,
                        });
                }
            }
        }
    }
    Ok(())
}

/// The two overlay indexes [`emit_candidate_set_edges`]/
/// [`emit_function_pointer_binding_edges`] both need, bundled into one
/// reference purely to keep those functions' own argument counts under
/// clippy's `too_many_arguments` threshold.
struct CallSiteEdgeContext<'a> {
    widened_by_site: &'a WidenedBySite,
    effective_completeness: &'a HashMap<CallSiteId, CandidateCompleteness>,
}

/// One physical call site's per-registration identity, bundled into one
/// reference for the same reason as [`CallSiteEdgeContext`].
struct RegisteredCallSite<'a> {
    caller_norm: u32,
    virtual_call_site: CallSiteId,
    call_site: &'a CallSiteFact,
    registration: &'a ShardRegistration,
}

/// [`load_shard_group`]'s `candidate_set` branch: emits `site`'s base
/// targets (as `Must`/`May` edges per their own modality) plus, when
/// `ctx.widened_by_site` has a row for `site`, its `cross_context` widened
/// targets -- or records `site` in the empty-candidate side table when
/// neither contributes anything (a legitimate empty candidate set,
/// docs/semantic-model.md section 3.1).
///
/// # Errors
///
/// Returns [`GraphError::IdOverflow`] if a virtual id computed from
/// `site.registration`'s offset does not fit its storage width.
fn emit_candidate_set_edges(
    site: &RegisteredCallSite<'_>,
    resolved_targets: &[ResolvedTarget],
    base: CandidateCompleteness,
    ctx: &CallSiteEdgeContext<'_>,
    accumulator: &mut GraphAccumulator,
) -> Result<(), GraphError> {
    let completeness = ctx
        .effective_completeness
        .get(&site.virtual_call_site)
        .copied()
        .unwrap_or(base);
    let site_widened = ctx.widened_by_site.get(&site.virtual_call_site);

    let has_any_target =
        !resolved_targets.is_empty() || site_widened.is_some_and(|w| !w.is_empty());
    if !has_any_target {
        accumulator
            .empty_candidates
            .entry(site.caller_norm)
            .or_default()
            .push(EmptyCandidateSite {
                call_site: site.virtual_call_site,
                dispatch: site.call_site.dispatch,
                completeness,
                build_context: site.registration.build_context_id,
                span: to_virtual_span(site.call_site.span, site.registration.fact_file_offset)?,
            });
    }

    for edge in base_edges(
        resolved_targets,
        site.caller_norm,
        site.virtual_call_site,
        site.registration,
        Some(completeness),
    )? {
        accumulator.insert_edge(edge);
    }
    for &(target_norm, provenance) in site_widened.into_iter().flatten() {
        let evidence =
            to_virtual_evidence(site.registration.evidence_offset, site.call_site.evidence)?;
        accumulator.insert_edge(CallEdge {
            caller: site.caller_norm,
            target: target_norm,
            modality: EdgeModality::May,
            completeness: Some(completeness),
            call_site: site.virtual_call_site,
            evidence,
            build_context: site.registration.build_context_id,
            provenance,
        });
    }
    Ok(())
}

/// [`load_shard_group`]'s Stage FP-2 branch: attempts to emit `May` edges
/// for `site` (a base-`Unresolved` site) from the `function_pointer_binding`
/// overlay. Returns `true` if it emitted at least one edge -- the caller
/// must then treat the site as resolved rather than recording it in the
/// unresolved side table -- or `false` if `ctx.widened_by_site` has nothing
/// for it (the field has no recorded binding anywhere, or this is not the
/// kind of call site Stage FP-2 ever widens). Completeness is `snapshot`'s
/// `effective_completeness` row when normalization wrote one for this
/// overlay, otherwise [`CandidateCompleteness::Unknown`] as the safe default
/// -- the same value this crate's `edge.rs` uses for an edge with no
/// completeness at all.
///
/// # Errors
///
/// Returns [`GraphError::IdOverflow`] if a virtual evidence id computed from
/// `site.registration`'s offset does not fit its storage width.
fn emit_function_pointer_binding_edges(
    site: &RegisteredCallSite<'_>,
    ctx: &CallSiteEdgeContext<'_>,
    accumulator: &mut GraphAccumulator,
) -> Result<bool, GraphError> {
    let Some(widened) = ctx
        .widened_by_site
        .get(&site.virtual_call_site)
        .filter(|targets| !targets.is_empty())
    else {
        return Ok(false);
    };
    let completeness = ctx
        .effective_completeness
        .get(&site.virtual_call_site)
        .copied()
        .unwrap_or(CandidateCompleteness::Unknown);
    for &(target_norm, provenance) in widened {
        let evidence =
            to_virtual_evidence(site.registration.evidence_offset, site.call_site.evidence)?;
        accumulator.insert_edge(CallEdge {
            caller: site.caller_norm,
            target: target_norm,
            modality: EdgeModality::May,
            completeness: Some(completeness),
            call_site: site.virtual_call_site,
            evidence,
            build_context: site.registration.build_context_id,
            provenance,
        });
    }
    Ok(true)
}

/// Builds one `Base`-provenance [`CallEdge`] per entry in `resolved_targets`,
/// for `registration`'s own virtual `evidence`/`build_context`.
///
/// # Errors
///
/// Returns [`GraphError::IdOverflow`] if a virtual evidence id computed from
/// `registration`'s offset does not fit its storage width.
fn base_edges(
    resolved_targets: &[ResolvedTarget],
    caller_norm: u32,
    virtual_call_site: CallSiteId,
    registration: &ShardRegistration,
    completeness: Option<CandidateCompleteness>,
) -> Result<Vec<CallEdge>, GraphError> {
    let mut edges = Vec::with_capacity(resolved_targets.len());
    for target in resolved_targets {
        let evidence = to_virtual_evidence(registration.evidence_offset, target.local_evidence)?;
        edges.push(CallEdge {
            caller: caller_norm,
            target: target.target_norm,
            modality: target.modality,
            completeness,
            call_site: virtual_call_site,
            evidence,
            build_context: registration.build_context_id,
            provenance: EdgeProvenance::Base,
        });
    }
    Ok(edges)
}

/// Maps a call site to its base `call_target` rows, both shard-local
/// (`call_site`'s own local id, from a single [`Store::shard_call_targets`]
/// read).
type LocalTargetsBySite<'a> = BTreeMap<CallSiteId, Vec<&'a CallTargetFact>>;

/// Builds [`LocalTargetsBySite`] from one physical shard's `call_targets`.
fn index_local_targets(call_targets: &[CallTargetFact]) -> LocalTargetsBySite<'_> {
    let mut targets_by_site: LocalTargetsBySite<'_> = BTreeMap::new();
    for target in call_targets {
        targets_by_site
            .entry(target.call_site)
            .or_default()
            .push(target);
    }
    targets_by_site
}

/// Resolves `call_site`'s own base targets (`site_targets`, shard-local) to
/// norm ids exactly once -- reused for every one of the physical call site's
/// registrations by [`load_shard_group`]. `first_call_site_offset` is used
/// only to name a representative virtual call site id in a returned error.
///
/// # Errors
///
/// Returns [`GraphError::UnmappedSymbol`] if a target's symbol has no norm-id
/// mapping, and [`GraphError::IdOverflow`] if a virtual id computed from a
/// shard offset does not fit its storage width.
fn resolve_site_targets(
    call_site: &CallSiteFact,
    site_targets: Option<&Vec<&CallTargetFact>>,
    resolver: &SymbolNormResolver,
    symbol_offset: i64,
    first_call_site_offset: i64,
) -> Result<Vec<ResolvedTarget>, GraphError> {
    let mut out = Vec::new();
    for target in site_targets.into_iter().flatten() {
        let target_virtual = to_virtual_symbol(symbol_offset, target.target)?;
        let target_norm = resolver
            .resolve(target_virtual)
            .ok_or(GraphError::UnmappedSymbol {
                call_site: to_virtual_call_site(first_call_site_offset, call_site.id)?,
                symbol: target_virtual,
            })?;
        out.push(ResolvedTarget {
            target_norm,
            modality: target.modality,
            local_evidence: target.evidence,
        });
    }
    Ok(out)
}

/// The first registration a [`ShardGroup`] holds, or
/// [`GraphError::Inconsistent`] if `group.registrations` is empty --
/// [`codekb_store::Store::distinct_shard_groups`]'s own contract guarantees
/// every group it returns has at least one registration (a group is only
/// ever created alongside its first registration), so an empty group here is
/// an internal invariant violation, not something this snapshot's own fact
/// content could cause.
fn first_registration(group: &ShardGroup) -> Result<&ShardRegistration, GraphError> {
    group.registrations.first().ok_or_else(|| {
        GraphError::Inconsistent(format!(
            "shard group {} (physical shard id) has no registrations",
            group.shard_id
        ))
    })
}

/// Translates a physical (shard-local) symbol id to a virtual symbol id by
/// adding `symbol_offset` (mirrors `codekb-normalize`'s own
/// `to_virtual_symbol`, duplicated here since Phase 5/7/8 crates each build
/// their own copy of this arithmetic rather than share one across the
/// pipeline's layering boundary).
fn to_virtual_symbol(symbol_offset: i64, local: SymbolId) -> Result<SymbolId, GraphError> {
    let virtual_id = symbol_offset
        .checked_add(i64::from(local.0))
        .ok_or(GraphError::IdOverflow)?;
    let virtual_id = u32::try_from(virtual_id).map_err(|_| GraphError::IdOverflow)?;
    Ok(SymbolId(virtual_id))
}

/// Translates a physical (shard-local) call-site id to a virtual call-site id
/// by adding one registration's own `call_site_offset` -- unlike
/// [`to_virtual_symbol`], every one of a shard group's registrations calls
/// this once, at output-emission time, since a virtual call site id is
/// genuinely per-registration (mirrors `codekb-normalize`'s own
/// `to_virtual_call_site`).
fn to_virtual_call_site(
    call_site_offset: i64,
    local: CallSiteId,
) -> Result<CallSiteId, GraphError> {
    let virtual_id = call_site_offset
        .checked_add(i64::from(local.0))
        .ok_or(GraphError::IdOverflow)?;
    let virtual_id = u32::try_from(virtual_id).map_err(|_| GraphError::IdOverflow)?;
    Ok(CallSiteId(virtual_id))
}

/// Translates a physical (shard-local) evidence id to a virtual evidence id
/// by adding one registration's own `evidence_offset` -- genuinely
/// per-registration, exactly like [`to_virtual_call_site`].
fn to_virtual_evidence(evidence_offset: i64, local: EvidenceId) -> Result<EvidenceId, GraphError> {
    let local_id = i64::try_from(local.0).map_err(|_| GraphError::IdOverflow)?;
    let virtual_id = evidence_offset
        .checked_add(local_id)
        .ok_or(GraphError::IdOverflow)?;
    let virtual_id = u64::try_from(virtual_id).map_err(|_| GraphError::IdOverflow)?;
    Ok(EvidenceId(virtual_id))
}

/// Translates a physical (shard-local) source span's file id to a virtual
/// one by adding one registration's own `fact_file_offset` -- genuinely
/// per-registration, exactly like [`to_virtual_call_site`].
fn to_virtual_span(span: SourceSpan, fact_file_offset: i64) -> Result<SourceSpan, GraphError> {
    let virtual_file = fact_file_offset
        .checked_add(i64::from(span.file.0))
        .ok_or(GraphError::IdOverflow)?;
    let virtual_file = u32::try_from(virtual_file).map_err(|_| GraphError::IdOverflow)?;
    Ok(SourceSpan {
        file: FileId(virtual_file),
        ..span
    })
}
