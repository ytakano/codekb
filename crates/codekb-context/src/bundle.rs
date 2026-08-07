//! [`ContextBundle`], [`Snippet`], and [`OmittedCandidate`]:
//! [`crate::plan_bundle`]'s output shape (plan/codekb.md Phase 12 "Output").

use codekb_query::{FrontierSite, SymbolRef};
use serde::Serialize;

use crate::purpose::ContextPurpose;

/// One included source fragment, always the whole lines spanning a
/// candidate symbol's definition (capped -- see the crate docs' "Snippet
/// extraction" section).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snippet {
    /// The symbol this snippet is the definition of.
    pub symbol: SymbolRef,
    /// Why this symbol was gathered as a candidate at all: one of
    /// `"target_definition"`, `"declared_interface"`, `"exact_caller"`,
    /// `"exact_callee"`, `"implementation"`, `"dispatch_candidate"`, or
    /// `"related_symbol"` (the crate docs' "Candidate roles and scoring"
    /// section).
    pub role: String,
    /// Repository-relative path of the file this snippet was read from.
    pub file: String,
    /// 1-based first line included (inclusive).
    pub start_line: u32,
    /// 1-based last line included (inclusive).
    pub end_line: u32,
    /// The snippet's source text, `start_line..=end_line` joined with `\n`.
    pub text: String,
    /// `ceil(text.len() / 4)` (the crate docs' "Token estimation" section).
    pub estimated_tokens: usize,
    /// Human-readable inclusion reason: why this candidate was gathered,
    /// and, when applicable, why [`ContextBundle::purpose`] ranked it
    /// higher than its base score.
    pub reason: String,
}

/// One candidate the budget could not afford, or whose definition could not
/// be read (plan/codekb.md Phase 12 acceptance criterion: "the output
/// identifies omitted high-value candidates").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OmittedCandidate {
    /// The candidate symbol that was left out.
    pub symbol: SymbolRef,
    /// Why it was left out: `"over budget"` (it was ranked and would have
    /// been included, but no remaining budget fit its snippet) or
    /// `"no readable definition"` (it has no definition, its file escapes
    /// the repository root, or the file could not be read).
    pub reason_included_would_be: String,
    /// This candidate's final integer rank (the crate docs' "Candidate
    /// roles and scoring" section) -- higher means it would have been
    /// preferred over other omitted candidates.
    pub score: i64,
}

/// [`crate::plan_bundle`]'s result: the token-bounded, ranked, reasoned
/// context for one `(target, purpose)` pair (plan/codekb.md Phase 12
/// "Output").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextBundle {
    /// The requested target symbol.
    pub target: SymbolRef,
    /// Why context was requested.
    pub purpose: ContextPurpose,
    /// The requested token budget ([`crate::BundleRequest::budget_tokens`]).
    pub budget: usize,
    /// Sum of `estimated_tokens` across every snippet in `primary` and
    /// `supporting`. Always `<= budget`.
    pub estimated_tokens: usize,
    /// The target's own definition, plus every trait/base declaration it
    /// overrides (`role == "declared_interface"`) -- the crate docs'
    /// "Primary vs supporting" section.
    pub primary: Vec<Snippet>,
    /// Every other included snippet (callers, callees, implementations,
    /// dispatch candidates, related symbols).
    pub supporting: Vec<Snippet>,
    /// Unresolved call sites in the target's caller/callee neighborhood
    /// (docs/semantic-model.md section 5.6), never rendered as snippets.
    pub unresolved: Vec<FrontierSite>,
    /// Candidates that were ranked but not included, with why.
    pub omitted: Vec<OmittedCandidate>,
    /// `primary` and `supporting`'s `reason` fields, in the same order, as
    /// a flat convenience list. The reason each snippet was included is
    /// authoritative on [`Snippet::reason`]; this field is a derived
    /// mirror of it (plan/codekb.md Phase 12's example output shape keeps
    /// a top-level `selection_reasons` key), not a second source of truth.
    pub selection_reasons: Vec<String>,
}
