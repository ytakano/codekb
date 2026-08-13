//! The shared response envelope (plan/codekb.md Phase 10 "Shared response
//! metadata"; docs/semantic-model.md section 7 "Query completeness
//! metadata").
//!
//! Every [`crate::QueryService`] method wraps its results in a [`Response`]
//! so completeness is always explicit: a response with full coverage, an
//! empty [`Response::unresolved_frontier`], and `truncated: false` is a
//! complete answer; anything else says exactly what is missing and why.

use codekb_schema::{CandidateCompleteness, DispatchKind};
use serde::Serialize;

/// The envelope every `codekb-query` operation returns.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Response<T> {
    /// The snapshot this answer was computed against.
    pub snapshot_id: u64,
    /// Build-context coverage of the semantic facts this answer draws on.
    pub semantic_coverage: Coverage,
    /// The query's typed results.
    pub results: T,
    /// Unresolved call sites the query touched (docs/semantic-model.md
    /// section 5.6). Only [`crate::QueryService::find_callers`],
    /// [`crate::QueryService::find_callees`], and
    /// [`crate::QueryService::find_paths`] populate this: every other
    /// query answers from an index lookup or a derived-relation check
    /// rather than a graph traversal, so it is always empty for them,
    /// which is itself an honest answer (there was no traversal to report
    /// unresolved sites from), not a silently dropped one.
    pub unresolved_frontier: Vec<FrontierSite>,
    /// Candidate-set call sites the query touched whose visible candidate
    /// set is empty (docs/semantic-model.md section 3.1): a legitimate
    /// dynamic-dispatch site with zero visible candidates, not a resolution
    /// failure -- never merged into `unresolved_frontier`. Populated by the
    /// same three queries as `unresolved_frontier`
    /// ([`crate::QueryService::find_callers`],
    /// [`crate::QueryService::find_callees`], and
    /// [`crate::QueryService::find_paths`]) under the same attachment rule;
    /// every other query leaves it empty. `#[serde(default)]` keeps older
    /// serialized responses (and any consumer that has not been updated
    /// for this field) deserializable.
    #[serde(default)]
    pub empty_candidates: Vec<EmptyCandidateSite>,
    /// `true` when any bound -- `max_results`, `max_paths`, `max_depth`,
    /// the path-search timeout, or the explanation step cap -- cut the
    /// answer short.
    pub truncated: bool,
    /// Free-form notes about what was cut or assumed (for example, the
    /// explanation-engine step cap in
    /// [`crate::QueryService::explain_impact`]). Most queries leave this
    /// empty and communicate truncation through `truncated` alone.
    pub diagnostics: Vec<String>,
}

/// Build-context coverage counts (docs/semantic-model.md section 7),
/// derived from the snapshot's recorded extractor runs the same way
/// `codekb status --semantic` reports them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Coverage {
    /// Number of build contexts interned in this snapshot.
    pub requested_contexts: usize,
    /// Number of those build contexts with at least one succeeded
    /// extractor run.
    pub indexed_contexts: usize,
    /// Number of those build contexts with extractor runs but none that
    /// succeeded.
    pub failed_contexts: usize,
    /// Local workspace-member Cargo targets structurally excluded from
    /// Rust build-context discovery by their target kind (`test`/`bench`/
    /// `example`/`custom-build`; `docs/semantic-model.md` section 2.3;
    /// `plan/codekb.md` item 29), so a caller reading a caller/impact
    /// count that looks complete (`requested_contexts == indexed_contexts`)
    /// still learns that an entire class of build targets -- most notably
    /// Rust integration tests under `tests/` -- is out of scope for this
    /// answer, rather than silently absent from it. Empty when nothing was
    /// excluded, when this snapshot has no Rust build contexts at all, or
    /// for a language with no analogous blind spot (C++ discovery today).
    ///
    /// `#[serde(default, skip_serializing_if = "Vec::is_empty")]` keeps a
    /// snapshot with nothing excluded's JSON identical to what it was
    /// before this field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_target_kinds: Vec<ExcludedTargetKind>,
}

/// One excluded-target-kind count within [`Coverage::excluded_target_kinds`]
/// (`plan/codekb.md` item 29): a local workspace-member Cargo target
/// `codekb_build_rust::context::discover_contexts` never turned into a
/// build context, purely because of its target kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExcludedTargetKind {
    /// The excluded Cargo target kind: `"test"`, `"bench"`, `"example"`,
    /// `"custom-build"`, or `"other"` (see `codekb_build_rust::context`'s
    /// `excluded_kind_label`).
    pub kind: String,
    /// How many local workspace-member targets of this kind were excluded.
    pub count: u32,
}

/// One unresolved call site rendered for [`Response::unresolved_frontier`]
/// (docs/semantic-model.md section 5.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FrontierSite {
    /// Repository-relative path of the call expression's file, or
    /// `"file#N"` when the file id has no entry in this snapshot's fact
    /// file table.
    pub file: String,
    /// 1-based source line of the call expression.
    pub line: u32,
    /// Why the extractor could not resolve this call site
    /// (docs/semantic-model.md section 3.3), rendered as its `snake_case`
    /// tag (`ResolutionFailure::Other` renders as `"other: <message>"`).
    pub reason: String,
    /// Qualified name of the call site's caller.
    pub caller: String,
}

/// One candidate-set call site with zero visible candidates, rendered for
/// [`Response::empty_candidates`] (docs/semantic-model.md section 3.1).
///
/// Unlike [`FrontierSite`], this does not carry a failure reason: an empty
/// candidate set is not a resolution failure, it is a dynamic-dispatch site
/// whose visible candidate set happens to be empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmptyCandidateSite {
    /// Repository-relative path of the call expression's file, or
    /// `"file#N"` when the file id has no entry in this snapshot's fact
    /// file table.
    pub file: String,
    /// 1-based source line of the call expression.
    pub line: u32,
    /// Qualified name of the call site's caller.
    pub caller: String,
    /// Dispatch mechanism at the call site.
    pub dispatch: DispatchKind,
    /// Completeness of this (empty) candidate set (docs/semantic-model.md
    /// section 3.2).
    pub completeness: CandidateCompleteness,
}
