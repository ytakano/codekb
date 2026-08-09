//! `get_context_bundle`: Phase 12's context bundle planner
//! (`codekb-context`), the plan's 15th and final MVP tool.
//!
//! Unlike the other nine tools in [`super::query`], [`codekb_context::plan_bundle`]
//! does not itself return a [`codekb_query::Response`] envelope --
//! [`codekb_context::ContextBundle`] is `codekb-context`'s own output shape
//! (plan/codekb.md Phase 12 "Output"), with its own `budget`/
//! `estimated_tokens`/`omitted` fields that have no equivalent on
//! [`codekb_query::Response`]. This tool wraps it in one anyway, since doing
//! so is cheap (every field below is already available from a second,
//! effectively free [`codekb_query::QueryService::get_symbol`] call over
//! the same already-open service) and lets every MCP tool answer with the
//! same envelope shape:
//!
//! * `semantic_coverage`/`snapshot_id` come from that `get_symbol` call
//!   (identical for every query against this snapshot, `plan_bundle`'s
//!   target included).
//! * `unresolved_frontier` is [`codekb_context::ContextBundle::unresolved`].
//! * `truncated` is `true` iff [`codekb_context::ContextBundle::omitted`]
//!   contains at least one `"over budget"` entry -- the budget, not a
//!   result-count limit, is what could have cut this particular answer
//!   short.

use codekb_context::{BundleRequest, plan_bundle};
use codekb_core::RepoRoot;
use codekb_query::{QueryService, Response};
use serde_json::Value;

use super::{default_limits, open_active_store};
use crate::error::McpError;
use crate::params::GetContextBundleParams;

/// Maximum `budget` an MCP caller may request. Deliberately not the same
/// ceiling [`crate::limits::clamp`] uses for result-count limits: those cap
/// a caller-supplied value down to the query service's own *default*, but
/// [`codekb_context::DEFAULT_BUDGET_TOKENS`] (12,000) is a conservative
/// default a caller with a documented purpose (`modify`, where the blast
/// radius may be large) can reasonably want to exceed -- just not without
/// bound.
const MAX_CONTEXT_BUDGET_TOKENS: usize = 50_000;

pub(crate) fn tool_get_context_bundle(
    repo: &RepoRoot,
    params: &GetContextBundleParams,
) -> Result<Value, McpError> {
    let purpose = params.purpose.parse()?;
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = default_limits();
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let budget_tokens = params
        .budget
        .map_or(codekb_context::DEFAULT_BUDGET_TOKENS, |requested| {
            requested.min(MAX_CONTEXT_BUDGET_TOKENS)
        });

    let bundle = plan_bundle(
        &service,
        repo,
        &BundleRequest {
            target: norm_id,
            purpose,
            budget_tokens,
        },
    )?;

    // Cheap, effectively-free second lookup (this module's docs) purely to
    // borrow its `snapshot_id`/`semantic_coverage` for the envelope.
    let symbol_response = service.get_symbol(norm_id)?;
    let truncated = bundle
        .omitted
        .iter()
        .any(|candidate| candidate.reason_included_would_be == "over budget");
    let unresolved_frontier = bundle.unresolved.clone();

    let envelope = Response {
        snapshot_id: symbol_response.snapshot_id,
        semantic_coverage: symbol_response.semantic_coverage,
        unresolved_frontier,
        // `plan_bundle` has no concept of an empty candidate set distinct
        // from an unresolved site; it is not a graph traversal in the
        // `find_callers`/`find_callees`/`find_paths` sense, so there is
        // nothing to report here (see `Response::empty_candidates`'s docs).
        empty_candidates: Vec::new(),
        truncated,
        diagnostics: Vec::new(),
        results: bundle,
    };
    Ok(serde_json::to_value(envelope)?)
}
