//! Shared synthetic-graph builders for `codekb-graph`'s unit tests: small,
//! hand-built [`CallEdge`]/[`UnresolvedSite`] values assembled into a
//! [`CallGraph`] via [`CallGraph::from_parts`], so search/SCC/neighborhood
//! logic can be exercised without a real `codekb-store` snapshot (see
//! `store_backed` for the one test that does go through a real snapshot).

use codekb_schema::{
    BuildContextId, CallSiteId, CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance,
    EvidenceId, FileId, ResolutionFailure, SourceSpan,
};

use crate::edge::{CallEdge, EmptyCandidateSite, UnresolvedSite};
use crate::graph::CallGraph;

pub(super) const BC0: BuildContextId = BuildContextId(0);
pub(super) const BC1: BuildContextId = BuildContextId(1);

/// An exact (`Must`) edge in build context `BC0`.
pub(super) fn must_edge(caller: u32, target: u32, call_site: u32) -> CallEdge {
    must_edge_in(caller, target, call_site, BC0)
}

/// An exact (`Must`) edge in an explicit build context.
pub(super) fn must_edge_in(
    caller: u32,
    target: u32,
    call_site: u32,
    build_context: BuildContextId,
) -> CallEdge {
    CallEdge {
        caller,
        target,
        modality: EdgeModality::Must,
        completeness: None,
        call_site: CallSiteId(call_site),
        evidence: EvidenceId(u64::from(call_site)),
        build_context,
        provenance: EdgeProvenance::Base,
    }
}

/// A candidate-set (`May`) edge in build context `BC0`.
pub(super) fn may_edge(
    caller: u32,
    target: u32,
    call_site: u32,
    completeness: CandidateCompleteness,
) -> CallEdge {
    CallEdge {
        caller,
        target,
        modality: EdgeModality::May,
        completeness: Some(completeness),
        call_site: CallSiteId(call_site),
        evidence: EvidenceId(u64::from(call_site)),
        build_context: BC0,
        provenance: EdgeProvenance::Base,
    }
}

/// A merge-time-widened (`May`, [`EdgeProvenance::CrossContext`]) edge in
/// build context `BC0`, mirroring [`may_edge`] -- the shape `codekb-normalize`'s
/// widening pass produces (docs/semantic-model.md section 3.2).
pub(super) fn cross_context_edge(
    caller: u32,
    target: u32,
    call_site: u32,
    completeness: CandidateCompleteness,
) -> CallEdge {
    CallEdge {
        caller,
        target,
        modality: EdgeModality::May,
        completeness: Some(completeness),
        call_site: CallSiteId(call_site),
        evidence: EvidenceId(u64::from(call_site)),
        build_context: BC0,
        provenance: EdgeProvenance::CrossContext,
    }
}

/// An unresolved call site in build context `BC0`, keyed by its own
/// synthetic `call_site` id (also reused as the span's line number, purely
/// so distinct sites are trivially distinguishable in assertions).
pub(super) fn unresolved(call_site: u32, reason: ResolutionFailure) -> UnresolvedSite {
    UnresolvedSite {
        call_site: CallSiteId(call_site),
        reason,
        build_context: BC0,
        span: SourceSpan {
            file: FileId(0),
            start_line: call_site,
            start_col: 1,
            end_line: call_site,
            end_col: 2,
        },
    }
}

/// An empty candidate-set call site in build context `BC0` (docs/semantic-model.md
/// section 3.1), keyed by its own synthetic `call_site` id (also reused as
/// the span's line number, for the same reason [`unresolved`] does).
pub(super) fn empty_candidate(
    call_site: u32,
    dispatch: DispatchKind,
    completeness: CandidateCompleteness,
) -> EmptyCandidateSite {
    EmptyCandidateSite {
        call_site: CallSiteId(call_site),
        dispatch,
        completeness,
        build_context: BC0,
        span: SourceSpan {
            file: FileId(0),
            start_line: call_site,
            start_col: 1,
            end_line: call_site,
            end_col: 2,
        },
    }
}

/// A small diamond: `A(0) -> B(1) -> D(3)` and `A(0) -> C(2) -> D(3)`.
///
/// `A -> B`, `B -> D`, and `C -> D` are `Must`; `A -> C` is `May` with
/// `completeness`, so tests can flip `include_candidates` and
/// `require_candidate_completeness` to observe exactly one of the two
/// diamond legs disappear.
pub(super) fn diamond(completeness: CandidateCompleteness) -> CallGraph {
    CallGraph::from_parts(
        [0, 1, 2, 3],
        [
            must_edge(0, 1, 1),
            may_edge(0, 2, 2, completeness),
            must_edge(1, 3, 3),
            must_edge(2, 3, 4),
        ],
        [],
    )
}
