//! `/api/neighborhood/<norm_id>?candidates=bool`: callers-and-callees
//! combined into one graph payload (`plan/codekb.md` Phase 14 initial view
//! "Exact and possible call neighborhood").
//!
//! Renders the plan's visual-semantics table directly into the JSON shape:
//! every edge carries its [`codekb_schema::EdgeModality`] (solid `must` /
//! dashed `may` in the frontend), its [`codekb_schema::CandidateCompleteness`]
//! when it has one ("partial candidate set = warning badge"), and an
//! `evidence_id` so the frontend can open it ("every visible edge can open
//! its evidence" -- Phase 14 acceptance criterion). Every node carries
//! `has_unresolved` so the frontend can mark it a warning node.

use std::collections::HashSet;
use std::sync::Arc;

use codekb_query::{CallRef, EmptyCandidateSite, FrontierSite, QueryLimits, Response, SymbolRef};
use codekb_schema::{CandidateCompleteness, DispatchKind, EdgeModality};
use codekb_store::Store;
use serde::Serialize;

use crate::evidence::EvidenceIndex;
use crate::query_string::query_param;
use crate::support::{
    active_service, error_json, query_error_response, respond, store_error_response,
};

/// One node in a rendered neighborhood.
#[derive(Debug, Clone, Serialize)]
struct NeighborhoodNode {
    #[serde(flatten)]
    symbol: SymbolRef,
    /// `"center"`, `"caller"`, or `"callee"` -- the role this node plays
    /// relative to the queried symbol (a node that is both a caller and a
    /// callee, or that is the center and also calls itself, keeps its
    /// first-assigned role).
    role: &'static str,
    /// Whether this symbol is the caller of at least one unresolved call
    /// site in this snapshot (plan/codekb.md Phase 14: "Unresolved call
    /// site = Warning node").
    has_unresolved: bool,
}

/// One rendered call-graph edge.
#[derive(Debug, Clone, Serialize)]
struct NeighborhoodEdge {
    /// `norm_id` of the caller, referencing an entry in `nodes`.
    from: u32,
    /// `norm_id` of the callee, referencing an entry in `nodes`.
    to: u32,
    modality: EdgeModality,
    dispatch: DispatchKind,
    completeness: Option<CandidateCompleteness>,
    file: String,
    line: u32,
    /// Build context the call site was extracted in (the evidence panel's
    /// "context id").
    build_context: u32,
    /// This edge's call site's evidence id, when this snapshot's call sites
    /// could be matched back to it (see [`EvidenceIndex`]).
    evidence_id: Option<u64>,
}

/// The combined graph payload wrapped in the query envelope.
#[derive(Debug, Clone, Serialize)]
struct NeighborhoodPayload {
    center: u32,
    nodes: Vec<NeighborhoodNode>,
    edges: Vec<NeighborhoodEdge>,
    /// Every unresolved call site touched by this neighborhood, merged from
    /// `find_callers`/`find_callees`'s two frontiers and deduplicated.
    /// Duplicated into the envelope's `unresolved_frontier` field too, so a
    /// frontend that only reads the generic envelope (as it does for every
    /// other route) still sees it, while a view that renders this specific
    /// graph can read it from `results` without reaching into the envelope.
    unresolved: Vec<FrontierSite>,
}

/// Adds `symbol` to `nodes` under `role`, unless a node with the same
/// `norm_id` was already added (in which case its role is left alone).
fn push_node(
    nodes: &mut Vec<NeighborhoodNode>,
    seen: &mut HashSet<u32>,
    evidence: &EvidenceIndex,
    symbol: SymbolRef,
    role: &'static str,
) {
    if seen.insert(symbol.norm_id) {
        let has_unresolved = evidence.contains_unresolved(symbol.norm_id);
        nodes.push(NeighborhoodNode {
            symbol,
            role,
            has_unresolved,
        });
    }
}

/// Builds `results.nodes`: the queried symbol (`"center"`), plus every
/// distinct caller (`"caller"`) and callee (`"callee"`), each flagged with
/// [`EvidenceIndex::contains_unresolved`].
fn build_nodes(
    center: SymbolRef,
    incoming: &[CallRef],
    outgoing: &[CallRef],
    evidence: &EvidenceIndex,
) -> Vec<NeighborhoodNode> {
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    push_node(&mut nodes, &mut seen, evidence, center, "center");
    for edge in incoming {
        push_node(&mut nodes, &mut seen, evidence, edge.from.clone(), "caller");
    }
    for edge in outgoing {
        push_node(&mut nodes, &mut seen, evidence, edge.to.clone(), "callee");
    }
    nodes
}

/// Builds `results.edges`: `incoming` and `outgoing` combined, deduplicated
/// (a self-call at the queried symbol is returned identically by both
/// `find_callers` and `find_callees`), each with its evidence id looked up
/// through `evidence`.
fn build_edges(
    incoming: &[CallRef],
    outgoing: &[CallRef],
    evidence: &EvidenceIndex,
) -> Vec<NeighborhoodEdge> {
    let mut edge_keys: HashSet<(u32, u32, String, u32, u32)> = HashSet::new();
    let mut edges = Vec::new();
    for call in incoming.iter().chain(outgoing.iter()) {
        let key = (
            call.from.norm_id,
            call.to.norm_id,
            call.call_site.file.clone(),
            call.call_site.line,
            call.build_context,
        );
        if !edge_keys.insert(key) {
            continue;
        }
        let evidence_id = evidence.lookup(
            call.from.norm_id,
            call.build_context,
            &call.call_site.file,
            call.call_site.line,
        );
        edges.push(NeighborhoodEdge {
            from: call.from.norm_id,
            to: call.to.norm_id,
            modality: call.modality,
            dispatch: call.dispatch,
            completeness: call.completeness,
            file: call.call_site.file.clone(),
            line: call.call_site.line,
            build_context: call.build_context,
            evidence_id,
        });
    }
    edges
}

/// Merges `incoming`'s and `outgoing`'s unresolved frontiers, deduplicated.
fn merge_unresolved(incoming: Vec<FrontierSite>, outgoing: Vec<FrontierSite>) -> Vec<FrontierSite> {
    let mut unresolved = incoming;
    for site in outgoing {
        if !unresolved.contains(&site) {
            unresolved.push(site);
        }
    }
    unresolved
}

/// Merges and deduplicates `find_callers`/`find_callees`'s two
/// `empty_candidates` lists, mirroring [`merge_unresolved`] (empty
/// candidate-set call sites are a distinct, non-failure signal --
/// docs/semantic-model.md section 3.1 -- so they get the same
/// merge-and-dedup treatment, not folded into `unresolved`).
fn merge_empty_candidates(
    incoming: Vec<EmptyCandidateSite>,
    outgoing: Vec<EmptyCandidateSite>,
) -> Vec<EmptyCandidateSite> {
    let mut empty_candidates = incoming;
    for site in outgoing {
        if !empty_candidates.contains(&site) {
            empty_candidates.push(site);
        }
    }
    empty_candidates
}

/// Handles `GET /api/neighborhood/<id_text>?candidates=bool`.
pub(crate) fn handle(
    store: &Arc<Store>,
    id_text: &str,
    pairs: &[(String, String)],
) -> (u16, String) {
    let Ok(norm_id) = id_text.parse::<u32>() else {
        return error_json(400, &format!("invalid symbol id '{id_text}'"));
    };
    let include_candidates = match query_param(pairs, "candidates") {
        Some("true") => true,
        None | Some("false") => false,
        Some(other) => {
            return error_json(
                400,
                &format!("invalid 'candidates' value '{other}'; expected 'true' or 'false'"),
            );
        }
    };

    let (snapshot, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let limits = QueryLimits::default();
    let center = match service.get_symbol(norm_id) {
        Ok(response) => response.results.symbol,
        Err(err) => return query_error_response(&err),
    };
    let incoming = match service.find_callers(norm_id, include_candidates, &limits) {
        Ok(response) => response,
        Err(err) => return query_error_response(&err),
    };
    let outgoing = match service.find_callees(norm_id, include_candidates, &limits) {
        Ok(response) => response,
        Err(err) => return query_error_response(&err),
    };

    let evidence = match EvidenceIndex::build(store, snapshot) {
        Ok(index) => index,
        Err(err) => return store_error_response(&err),
    };

    let nodes = build_nodes(center, &incoming.results, &outgoing.results, &evidence);
    let edges = build_edges(&incoming.results, &outgoing.results, &evidence);
    let unresolved = merge_unresolved(incoming.unresolved_frontier, outgoing.unresolved_frontier);
    let empty_candidates =
        merge_empty_candidates(incoming.empty_candidates, outgoing.empty_candidates);
    let truncated = incoming.truncated || outgoing.truncated;

    let response = Response {
        snapshot_id: incoming.snapshot_id,
        semantic_coverage: incoming.semantic_coverage,
        results: NeighborhoodPayload {
            center: norm_id,
            nodes,
            edges,
            unresolved: unresolved.clone(),
        },
        unresolved_frontier: unresolved,
        empty_candidates,
        truncated,
        diagnostics: Vec::new(),
    };
    respond(&response)
}
