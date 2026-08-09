//! [`CallRef`]/[`Path`]: rendered call-graph edges and paths (OBJECTIVE C.4,
//! C.6).

use codekb_schema::{CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance};
use serde::Serialize;

use crate::symbol::{SourceLocation, SymbolRef};

/// One rendered call-graph edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallRef {
    /// The caller.
    pub from: SymbolRef,
    /// The callee.
    pub to: SymbolRef,
    /// Whether this edge holds on every execution reaching the call site
    /// (`Must`) or only possibly holds (`May`).
    pub modality: EdgeModality,
    /// Dispatch mechanism at the call site.
    pub dispatch: DispatchKind,
    /// Effective completeness of the candidate set this edge belongs to
    /// (docs/semantic-model.md section 3.2's merge-time widening overlay:
    /// the snapshot's `effective_completeness` when the call site has one,
    /// otherwise its base completeness), when `modality` is `May`; `None`
    /// for `Must` edges.
    pub completeness: Option<CandidateCompleteness>,
    /// Whether this edge comes directly from a stored `call_target` fact
    /// (`Base`) or was added by merge-time candidate-set widening
    /// (`CrossContext`).
    pub provenance: EdgeProvenance,
    /// Source location of the call expression.
    pub call_site: SourceLocation,
    /// Build context the call site was extracted in.
    pub build_context: u32,
}

/// One path found by [`crate::QueryService::find_paths`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Path {
    /// Edges from the query's `from` to its `to`, in order.
    pub edges: Vec<CallRef>,
    /// [`EdgeModality::combine`] folded over every edge's modality: `Must`
    /// only when every edge on the path is `Must`.
    pub modality: EdgeModality,
}
