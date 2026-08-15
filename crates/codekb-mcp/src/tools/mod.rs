//! Plain, SDK-independent `tool_*` functions -- one per MCP tool
//! (`plan/codekb.md` Phase 10 "MCP tools"; Phase B'-2 adds `run_update`/
//! `update_job_status`/`shutdown`, see [`daemon`]).
//!
//! [`crate::server`] is the only place that knows about `rmcp`: every
//! function here takes a [`crate::state::DaemonState`] plus (when the tool
//! takes input) a typed params struct from [`crate::params`], and returns
//! `Result<serde_json::Value, McpError>`. This keeps the SDK glue in
//! `server.rs` thin (decode `Parameters<T>`, call one of these, wrap the
//! `Result` into a `CallToolResult`) and makes every tool's logic testable
//! without spinning up a `rmcp` server at all (this crate's tests call
//! these functions directly).
//!
//! # Every tool answers from `DaemonState`'s cache (Phase B'-2)
//!
//! Every function here reads its snapshot/`QueryService` through
//! [`crate::state::DaemonState`] (see that module's docs): a cheap read of
//! the active snapshot id, then either the cached [`codekb_query::QueryService`]
//! (if that id is unchanged since it was built) or a freshly rebuilt one. A
//! concurrent `codekb update` that activates a new snapshot is still picked
//! up by the very next tool call -- only the *rebuild* is now conditional,
//! not the snapshot-id check. If there is no active snapshot at all,
//! [`McpError::NoActiveSnapshot`] is returned uniformly by every tool
//! (including the informational ones in [`overview`], which do not
//! otherwise need a [`codekb_query::QueryService`]) -- an agent's first
//! response from a freshly initialized repository is always the same clear
//! instruction to run `codekb update`, never a tool-specific error shape.

mod context;
mod daemon;
mod monitor;
mod overview;
mod query;

pub(crate) use context::tool_get_context_bundle;
pub(crate) use daemon::{tool_run_update, tool_shutdown, tool_update_job_status};
pub(crate) use monitor::{tool_monitor_poll, tool_monitor_status};
pub(crate) use overview::{
    tool_knowledge_base_status, tool_list_build_contexts, tool_repository_overview,
    tool_semantic_coverage,
};
pub(crate) use query::{
    tool_change_impact, tool_explain_effect, tool_explain_relation, tool_find_callees,
    tool_find_callers, tool_find_effects, tool_find_implementations, tool_find_overrides,
    tool_find_paths, tool_find_references, tool_get_symbol, tool_search_symbols,
};

use codekb_query::QueryLimits;

use crate::error::McpError;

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
