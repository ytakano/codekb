//! The ten tools backed directly by [`codekb_query::QueryService`]:
//! `search_symbols` through `explain_relation`. Each one opens a fresh
//! [`codekb_query::QueryService`] (see [`super::open_active_store`]),
//! resolves any name-or-id symbol arguments through
//! [`codekb_query::QueryService::resolve_symbol`] (the same helper
//! `codekb-cli` uses), and serializes the resulting
//! [`codekb_query::Response`] verbatim -- coverage, unresolved frontier,
//! and truncation are exactly what the CLI's `--json` output would show for
//! the same query (`plan/codekb.md` Phase 10 acceptance criterion: "CLI and
//! MCP use the same query service").

use codekb_core::RepoRoot;
use codekb_query::QueryService;
use serde_json::Value;

use super::{default_limits, open_active_store, parse_candidate_completeness};
use crate::error::McpError;
use crate::limits::clamp;
use crate::params::{
    ChangeImpactParams, ExplainEffectParams, ExplainRelationParams, FindCallsParams,
    FindEffectsParams, FindPathsParams, FindReferencesParams, FindRelationParams, GetSymbolParams,
    SearchSymbolsParams,
};

pub(crate) fn tool_search_symbols(
    repo: &RepoRoot,
    params: &SearchSymbolsParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let response = service.search_symbols(&params.pattern, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_get_symbol(
    repo: &RepoRoot,
    params: &GetSymbolParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let norm_id = service.resolve_symbol(&params.symbol, &default_limits())?;
    let response = service.get_symbol(norm_id)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_references(
    repo: &RepoRoot,
    params: &FindReferencesParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.find_references(norm_id, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_callers(
    repo: &RepoRoot,
    params: &FindCallsParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.find_callers(norm_id, params.include_candidates, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_callees(
    repo: &RepoRoot,
    params: &FindCallsParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.find_callees(norm_id, params.include_candidates, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_implementations(
    repo: &RepoRoot,
    params: &FindRelationParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = default_limits();
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.find_implementations(norm_id, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_overrides(
    repo: &RepoRoot,
    params: &FindRelationParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = default_limits();
    let norm_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.find_overrides(norm_id, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_paths(
    repo: &RepoRoot,
    params: &FindPathsParams,
) -> Result<Value, McpError> {
    let min_completeness = params
        .min_completeness
        .as_deref()
        .map(parse_candidate_completeness)
        .transpose()?;
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(None, params.max_depth, params.max_paths);
    let from_id = service.resolve_symbol(&params.from, &limits)?;
    let to_id = service.resolve_symbol(&params.to, &limits)?;
    let response = service.find_paths(
        from_id,
        to_id,
        params.include_candidates,
        min_completeness,
        &limits,
    )?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_change_impact(
    repo: &RepoRoot,
    params: &ChangeImpactParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let mut changed_ids = Vec::with_capacity(params.changed.len());
    for arg in &params.changed {
        changed_ids.push(service.resolve_symbol(arg, &limits)?);
    }
    let response = service.change_impact(&changed_ids, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_explain_relation(
    repo: &RepoRoot,
    params: &ExplainRelationParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = default_limits();
    let root_id = service.resolve_symbol(&params.root, &limits)?;
    let affected_id = service.resolve_symbol(&params.affected, &limits)?;
    let response = service.explain_impact(root_id, affected_id)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_find_effects(
    repo: &RepoRoot,
    params: &FindEffectsParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = clamp(params.limit, None, None);
    let response = service.effects(&params.effect, &limits)?;
    Ok(serde_json::to_value(response)?)
}

pub(crate) fn tool_explain_effect(
    repo: &RepoRoot,
    params: &ExplainEffectParams,
) -> Result<Value, McpError> {
    let (store, snapshot) = open_active_store(repo)?;
    let service = QueryService::open(&store, snapshot)?;
    let limits = default_limits();
    let symbol_id = service.resolve_symbol(&params.symbol, &limits)?;
    let response = service.explain_effect(&params.effect, symbol_id)?;
    Ok(serde_json::to_value(response)?)
}
