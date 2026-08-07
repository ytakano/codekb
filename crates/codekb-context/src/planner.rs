//! [`plan_bundle`]: the Phase 12 context bundle planner (plan/codekb.md
//! Phase 12 "Context Bundle Planner").
//!
//! # Primary vs supporting
//!
//! `primary` holds the target's own definition plus every trait/base
//! declaration it overrides ([`Role::DeclaredInterface`]): the minimum an
//! agent needs to know *what the target's contract is*. Everything else
//! included -- callers, callees, implementations, dispatch candidates,
//! related symbols -- goes in `supporting`.
//!
//! # Budget: greedy-by-rank, not optimal packing
//!
//! Candidates are visited in the deterministic final order
//! ([`candidate::gather`]'s docs: score descending, norm id ascending as a
//! tie-break) and a candidate that would not fit the *remaining* budget is
//! skipped (recorded in [`ContextBundle::omitted`] as `"over budget"`)
//! without stopping the loop: a smaller, lower-ranked candidate later in
//! the order may still fit. This is a greedy 0/1-knapsack approximation,
//! not an optimal packing (an optimal solver could in principle swap out
//! one high-ranked candidate for several smaller lower-ranked ones with a
//! higher combined score) -- picked deliberately over an optimal solver's
//! extra complexity and less predictable output, since "respect the budget
//! and prefer higher-ranked candidates" is the acceptance criterion, not
//! "maximize total score subject to budget".
//!
//! # Duplicate removal
//!
//! Two different candidates can resolve to the exact same source span (the
//! same norm id reached through two roles is already collapsed in
//! [`candidate::gather`]; two *different* norm ids can still share a span,
//! for example a re-export and the symbol it re-exports). The first
//! (higher-ranked, since candidates are visited in score order) occurrence
//! of a `(file, start_line, end_line)` span is included; every later
//! candidate resolving to the same span is silently dropped -- not
//! recorded in `omitted`, since its content is already present in the
//! bundle under a different symbol's entry.
//!
//! # Definition spans
//!
//! [`codekb_query::QueryService`] does not expose a symbol's full
//! definition span (only its start line -- see the
//! [`crate::definitions`] module docs), so this function opens its own
//! [`codekb_store::Store`] handle against `repo`'s active snapshot to read
//! it. In the normal CLI/MCP call pattern this is the same snapshot
//! `service` was itself opened against (every caller in this workspace
//! opens both from the same `repo.db_path()` in one request); a
//! `codekb update` racing between the two opens could in principle see a
//! newer snapshot here than `service` queried, the same accepted,
//! documented risk `codekb-mcp`'s "every tool re-opens its snapshot at call
//! time" design already lives with.
//!
//! # Related symbols
//!
//! [`Role::RelatedSymbol`] candidates come from
//! [`codekb_query::QueryService::find_references`], which returns direct
//! *referrers* of the target (symbols with a `references` relation *to*
//! it), not symbols the target's own definition references. The public
//! query surface this planner composes from does not expose the latter
//! direction (`codekb-query`'s `references_by_object` index is
//! crate-private, keyed the other way for its own `find_references`
//! use case), so "referenced types" here means "who references the
//! target", a legitimate (if one-directional) relevance signal for
//! understanding a symbol's usage.

use codekb_core::RepoRoot;
use codekb_query::QueryService;
use codekb_store::Store;

use crate::bundle::{ContextBundle, OmittedCandidate, Snippet};
use crate::candidate::{self, Candidate};
use crate::definitions::DefinitionIndex;
use crate::error::ContextError;
use crate::request::BundleRequest;
use crate::role::{self, Role};
use crate::snippet;

/// One candidate's fate once [`place`] resolves it against the running
/// budget and the set of spans already included.
enum Placement {
    /// Included as `snippet`; the caller still decides `primary` vs
    /// `supporting` from its role.
    Included(Snippet),
    /// Left out, with why (`"no readable definition"` or `"over budget"`).
    Omitted(OmittedCandidate),
    /// Silently dropped: its span duplicates an already-included snippet
    /// (this module's "Duplicate removal" section).
    Duplicate,
}

/// Plans a token-bounded context bundle for `request` (plan/codekb.md
/// Phase 12).
///
/// Gathers every candidate source for `request.target` (target definition,
/// exact callers/callees, candidate dispatch edges, trait/base
/// declarations, implementations/overrides, and referrers -- see
/// [`candidate::gather`]), scores and deduplicates them, then greedily
/// fills `request.budget_tokens` in ranked order (see this module's
/// "Budget" section) via [`place`], reading each included candidate's
/// definition as a whole-line snippet (see the [`crate::snippet`] module).
///
/// # Errors
///
/// Returns [`ContextError::Query`] if `request.target` does not exist in
/// `service`'s snapshot, [`ContextError::Store`] if opening `repo`'s store
/// or reading its normalization tables fails, and
/// [`ContextError::NoActiveSnapshot`] if `repo` has no active snapshot (see
/// this module's "Definition spans" section for why this function opens
/// its own store handle at all).
pub fn plan_bundle(
    service: &QueryService<'_>,
    repo: &RepoRoot,
    request: &BundleRequest,
) -> Result<ContextBundle, ContextError> {
    let target_ref = service.get_symbol(request.target)?.results.symbol;
    let gathered = candidate::gather(service, request.target, request.purpose)?;

    let store = Store::open(&repo.db_path())?;
    let snapshot = store
        .active_snapshot()?
        .ok_or(ContextError::NoActiveSnapshot)?;
    let definitions = DefinitionIndex::load(&store, snapshot)?;

    let mut ordered = Vec::with_capacity(gathered.candidates.len().saturating_add(1));
    ordered.push(Candidate {
        symbol: target_ref.clone(),
        role: Role::TargetDefinition,
        score: role::score(request.purpose, Role::TargetDefinition),
    });
    ordered.extend(gathered.candidates);

    let mut primary = Vec::new();
    let mut supporting = Vec::new();
    let mut omitted = Vec::new();
    let mut included_spans: Vec<(String, u32, u32)> = Vec::new();
    let mut included_tokens: usize = 0;

    for candidate in ordered {
        let role = candidate.role;
        let placement = place(
            repo,
            &definitions,
            request,
            candidate,
            &mut included_spans,
            included_tokens,
        )?;
        match placement {
            Placement::Included(snippet_value) => {
                included_tokens = included_tokens
                    .checked_add(snippet_value.estimated_tokens)
                    .ok_or_else(|| {
                        ContextError::Internal("included token total overflowed usize".to_owned())
                    })?;
                match role {
                    Role::TargetDefinition | Role::DeclaredInterface => {
                        primary.push(snippet_value);
                    }
                    Role::ExactCaller
                    | Role::ExactCallee
                    | Role::Implementation
                    | Role::DispatchCandidate
                    | Role::RelatedSymbol => supporting.push(snippet_value),
                }
            }
            Placement::Omitted(omitted_candidate) => omitted.push(omitted_candidate),
            Placement::Duplicate => {}
        }
    }

    let selection_reasons = primary
        .iter()
        .chain(supporting.iter())
        .map(|snippet| snippet.reason.clone())
        .collect();

    Ok(ContextBundle {
        target: target_ref,
        purpose: request.purpose,
        budget: request.budget_tokens,
        estimated_tokens: included_tokens,
        primary,
        supporting,
        unresolved: gathered.unresolved,
        omitted,
        selection_reasons,
    })
}

/// Resolves one `candidate` against `included_spans` (spans already placed
/// by an earlier, higher-ranked candidate in this call's ordering) and the
/// budget remaining after `included_tokens`. Pushes `candidate`'s span onto
/// `included_spans` when it is newly included; does not itself update
/// `included_tokens` (the caller does, since it also needs the value to
/// build [`ContextBundle::estimated_tokens`]).
///
/// # Errors
///
/// Returns [`ContextError::Internal`] if reading `candidate`'s snippet
/// fails on a numeric conversion, or if `included_tokens` already exceeds
/// `request.budget_tokens` (an internal invariant: nothing before this call
/// should ever be able to push it past the requested budget).
fn place(
    repo: &RepoRoot,
    definitions: &DefinitionIndex,
    request: &BundleRequest,
    candidate: Candidate,
    included_spans: &mut Vec<(String, u32, u32)>,
    included_tokens: usize,
) -> Result<Placement, ContextError> {
    let role = candidate.role;
    let score = candidate.score;

    let Some(location) = candidate.symbol.definition.clone() else {
        return Ok(Placement::Omitted(OmittedCandidate {
            symbol: candidate.symbol,
            reason_included_would_be: "no readable definition".to_owned(),
            score,
        }));
    };
    let end_hint = definitions.end_line(candidate.symbol.norm_id);
    let Some(extracted) = snippet::extract(repo, &location.file, location.line, end_hint)? else {
        return Ok(Placement::Omitted(OmittedCandidate {
            symbol: candidate.symbol,
            reason_included_would_be: "no readable definition".to_owned(),
            score,
        }));
    };

    let span_key = (
        location.file.clone(),
        extracted.start_line,
        extracted.end_line,
    );
    if included_spans.contains(&span_key) {
        return Ok(Placement::Duplicate);
    }

    let tokens = snippet::estimate_tokens(extracted.text.len())?;
    let remaining = request
        .budget_tokens
        .checked_sub(included_tokens)
        .ok_or_else(|| {
            ContextError::Internal("included token total exceeded the budget".to_owned())
        })?;
    if tokens > remaining {
        return Ok(Placement::Omitted(OmittedCandidate {
            symbol: candidate.symbol,
            reason_included_would_be: "over budget".to_owned(),
            score,
        }));
    }

    included_spans.push(span_key);
    Ok(Placement::Included(Snippet {
        symbol: candidate.symbol,
        role: role.as_str().to_owned(),
        file: location.file,
        start_line: extracted.start_line,
        end_line: extracted.end_line,
        text: extracted.text,
        estimated_tokens: tokens,
        reason: role::reason_text(role, request.purpose),
    }))
}
