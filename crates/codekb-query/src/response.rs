//! The shared response envelope (plan/codekb.md Phase 10 "Shared response
//! metadata"; docs/semantic-model.md section 7 "Query completeness
//! metadata").
//!
//! Every [`crate::QueryService`] method wraps its results in a [`Response`]
//! so completeness is always explicit: a response with full coverage, an
//! empty [`Response::unresolved_frontier`], and `truncated: false` is a
//! complete answer; anything else says exactly what is missing and why.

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Coverage {
    /// Number of build contexts interned in this snapshot.
    pub requested_contexts: usize,
    /// Number of those build contexts with at least one succeeded
    /// extractor run.
    pub indexed_contexts: usize,
    /// Number of those build contexts with extractor runs but none that
    /// succeeded.
    pub failed_contexts: usize,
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
