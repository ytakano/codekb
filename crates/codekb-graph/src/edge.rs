//! Call-graph edges, unresolved-frontier records, and the shared edge-filter
//! predicate used by both [`crate::find_paths`] and [`crate::reachable_within`].

use std::collections::BTreeSet;

use codekb_schema::{
    BuildContextId, CallSiteId, CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance,
    EvidenceId, ResolutionFailure, SourceSpan,
};
use serde::{Deserialize, Serialize};

use crate::completeness::CandidateCompletenessExt;

/// One `call_target` edge, translated to norm ids (plan/codekb.md Phase 7;
/// docs/semantic-model.md section 5.3).
///
/// `caller`/`target` are [`crate::CallGraph`] node ids -- dense norm ids, not
/// session [`codekb_schema::SymbolId`]s. `completeness` mirrors the
/// candidate set's *effective* completeness (docs/semantic-model.md section
/// 3.2's merge-time widening overlay: the snapshot's
/// `effective_completeness` row when the call site has one, otherwise the
/// base [`codekb_schema::Resolution::CandidateSet`] completeness); it is
/// `None` exactly when `modality` is [`EdgeModality::Must`] (the call site
/// resolved `Exact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallEdge {
    /// Caller node (norm id).
    pub caller: u32,
    /// Target node (norm id).
    pub target: u32,
    /// Whether this edge holds on every execution reaching the call site
    /// (`Must`) or only possibly holds (`May`).
    pub modality: EdgeModality,
    /// Effective completeness of the candidate set this edge belongs to,
    /// when `modality` is `May`; `None` for `Must` edges.
    pub completeness: Option<CandidateCompleteness>,
    /// The call site this edge originates from.
    pub call_site: CallSiteId,
    /// Evidence for this specific target. For a [`EdgeProvenance::CrossContext`]
    /// edge, this is the *owning call site's own* evidence -- there is no
    /// per-target evidence for a target the call site's own build context
    /// never named; the overlay's justification is derivational (the
    /// declared target's `overrides` chain), not a source-level fact. An
    /// explain-level witness that cites that chain for a widened edge is out
    /// of scope here (future work).
    pub evidence: EvidenceId,
    /// Build context the call site was extracted in.
    pub build_context: BuildContextId,
    /// Whether this edge comes directly from a stored `call_target` fact
    /// (`Base`) or was added by merge-time candidate-set widening
    /// (`CrossContext`).
    pub provenance: EdgeProvenance,
}

/// One call site whose resolution is [`codekb_schema::Resolution::Unresolved`]
/// (docs/semantic-model.md section 3.5): it contributes no edge to the call
/// graph, but is kept so queries can report it on the unresolved frontier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedSite {
    /// The unresolved call site.
    pub call_site: CallSiteId,
    /// Why the extractor could not produce a target set.
    pub reason: ResolutionFailure,
    /// Build context the call site was extracted in.
    pub build_context: BuildContextId,
    /// Source location of the call expression.
    pub span: SourceSpan,
}

/// One call site whose resolution is
/// [`codekb_schema::Resolution::CandidateSet`] with zero targets
/// (docs/semantic-model.md section 3.1): it contributes no edge to the call
/// graph -- same as an [`UnresolvedSite`] -- but records a *legitimate*
/// empty candidate set (a dynamic-dispatch site whose visible candidates are
/// none), not a resolution failure. Kept separately so queries can report it
/// distinctly from the unresolved frontier rather than conflating the two
/// (docs/semantic-model.md section 3.1's explicit warning against that).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyCandidateSite {
    /// The candidate-set call site.
    pub call_site: CallSiteId,
    /// Dispatch mechanism at the call site.
    pub dispatch: DispatchKind,
    /// Completeness of this (empty) candidate set.
    pub completeness: CandidateCompleteness,
    /// Build context the call site was extracted in.
    pub build_context: BuildContextId,
    /// Source location of the call expression.
    pub span: SourceSpan,
}

/// Edge-acceptance filters shared by [`crate::find_paths`] and
/// [`crate::reachable_within`].
///
/// A default-constructed `EdgeFilters` (all fields default) permits every
/// `Must` edge in every build context, and excludes every `May` edge
/// (`include_candidates: false`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EdgeFilters {
    /// Build contexts an edge must belong to; `None` means all build
    /// contexts are permitted.
    pub build_contexts: Option<BTreeSet<BuildContextId>>,
    /// Whether `May` (candidate-set) edges are permitted at all.
    pub include_candidates: bool,
    /// Minimum [`CandidateCompleteness`] a `May` edge's candidate set must
    /// meet (docs/semantic-model.md section 3.2, ranked by
    /// [`CandidateCompletenessExt`]). Ignored for `Must` edges, which always
    /// pass. `None` means no completeness floor is enforced.
    pub require_candidate_completeness: Option<CandidateCompleteness>,
}

impl EdgeFilters {
    /// Returns `true` if `edge` is permitted by these filters.
    ///
    /// A `Must` edge (exact resolution) always passes the modality and
    /// completeness checks -- `include_candidates` and
    /// `require_candidate_completeness` only ever exclude `May` edges. Every
    /// edge, `Must` or `May`, is still subject to the build-context filter.
    #[must_use]
    pub fn permits(&self, edge: &CallEdge) -> bool {
        if let Some(contexts) = &self.build_contexts
            && !contexts.contains(&edge.build_context)
        {
            return false;
        }
        if edge.modality == EdgeModality::May {
            if !self.include_candidates {
                return false;
            }
            if let Some(required) = self.require_candidate_completeness {
                // A `May` edge should always carry a completeness (it is set
                // alongside `EdgeModality::May` in `load_call_graph`); a
                // missing one is treated as the weakest possible
                // classification rather than silently passing the filter.
                let completeness = edge.completeness.unwrap_or(CandidateCompleteness::Unknown);
                if !completeness.meets(required) {
                    return false;
                }
            }
        }
        true
    }
}
