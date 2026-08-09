//! Plain, SDK-independent `tool_*` functions -- one per MCP tool
//! (`plan/codekb.md` Phase 10 "MCP tools").
//!
//! [`crate::server`] is the only place that knows about `rmcp`: every
//! function here takes a [`codekb_core::RepoRoot`] plus (when the tool
//! takes input) a typed params struct from [`crate::params`], and returns
//! `Result<serde_json::Value, McpError>`. This keeps the SDK glue in
//! `server.rs` thin (decode `Parameters<T>`, call one of these, wrap the
//! `Result` into a `CallToolResult`) and makes every tool's logic testable
//! without spinning up a `rmcp` server at all (this crate's tests call
//! these functions directly).
//!
//! # Every tool re-opens its snapshot at call time
//!
//! Every function here opens its own [`codekb_store::Store`] handle from
//! `repo.db_path()` and looks up [`codekb_store::Store::active_snapshot`]
//! fresh, then builds a new [`codekb_query::QueryService`] over whatever
//! snapshot that returns. None of this is cached across calls: if a
//! concurrent `codekb update` activates a new snapshot between two tool
//! calls, the second call answers from the new snapshot, not a stale one
//! held in memory. If there is no active snapshot at all,
//! [`McpError::NoActiveSnapshot`] is returned uniformly by every tool
//! (including the informational ones in [`overview`], which do not
//! otherwise need a [`codekb_query::QueryService`]) -- an agent's first
//! response from a freshly initialized repository is always the same clear
//! instruction to run `codekb update`, never a tool-specific error shape.

mod context;
mod overview;
mod query;

pub(crate) use context::tool_get_context_bundle;
pub(crate) use overview::{
    tool_knowledge_base_status, tool_list_build_contexts, tool_repository_overview,
    tool_semantic_coverage,
};
pub(crate) use query::{
    tool_change_impact, tool_explain_effect, tool_explain_relation, tool_find_callees,
    tool_find_callers, tool_find_effects, tool_find_implementations, tool_find_overrides,
    tool_find_paths, tool_find_references, tool_get_symbol, tool_search_symbols,
};

use std::sync::Arc;

use codekb_core::RepoRoot;
use codekb_query::QueryLimits;
use codekb_schema::SnapshotId;
use codekb_store::Store;

use crate::error::McpError;

/// Opens `repo`'s store and looks up its active snapshot, or
/// [`McpError::NoActiveSnapshot`] if there is none.
pub(crate) fn open_active_store(repo: &RepoRoot) -> Result<(Arc<Store>, SnapshotId), McpError> {
    let store = Arc::new(Store::open(&repo.db_path())?);
    let snapshot = store.active_snapshot()?.ok_or(McpError::NoActiveSnapshot)?;
    Ok((store, snapshot))
}

/// Parses `text` as a `snake_case`
/// [`codekb_schema::CandidateCompleteness`] name (`find_paths`'s
/// `min_completeness` parameter), mirroring `codekb-cli`'s identical
/// parser for `codekb query paths --min-completeness`.
pub(crate) fn parse_candidate_completeness(
    text: &str,
) -> Result<codekb_schema::CandidateCompleteness, McpError> {
    match text {
        "complete_within_build_context" => {
            Ok(codekb_schema::CandidateCompleteness::CompleteWithinBuildContext)
        }
        "complete_within_repository" => {
            Ok(codekb_schema::CandidateCompleteness::CompleteWithinRepository)
        }
        "repository_local" => Ok(codekb_schema::CandidateCompleteness::RepositoryLocal),
        "partial" => Ok(codekb_schema::CandidateCompleteness::Partial),
        "unknown" => Ok(codekb_schema::CandidateCompleteness::Unknown),
        other => Err(McpError::InvalidCandidateCompleteness(other.to_owned())),
    }
}

/// Increments `*counter` by one, propagating [`McpError::CountOverflow`]
/// instead of wrapping.
pub(crate) fn increment(counter: &mut usize) -> Result<(), McpError> {
    *counter = counter.checked_add(1).ok_or(McpError::CountOverflow)?;
    Ok(())
}

/// This crate never lets a caller exceed [`QueryLimits::default`]'s bounds
/// (see [`crate::limits::clamp`]); re-exported here so both tool modules
/// can build one without importing `crate::limits` twice for the common
/// "no override at all" case (`find_implementations`/`find_overrides`,
/// which take no limit parameter).
pub(crate) fn default_limits() -> QueryLimits {
    QueryLimits::default()
}
