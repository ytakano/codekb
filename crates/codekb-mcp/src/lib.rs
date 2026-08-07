//! MCP tools and resources (`plan/codekb.md` Phase 10: "CLI and MCP Query
//! Interface", MCP tools list).
//!
//! [`serve_stdio`] runs the codekb MCP server over stdio, exposing the read-
//! only tool set an agent uses to query one repository's semantic knowledge
//! base -- the exact same [`codekb_query::QueryService`] `codekb query`
//! answers from (Phase 10 acceptance criterion: "CLI and MCP use the same
//! query service").
//!
//! # Tool set (all 15 of the plan's MVP tools)
//!
//! `knowledge_base_status`, `semantic_coverage`, `repository_overview`,
//! `list_build_contexts`, `search_symbols`, `get_symbol`, `find_references`,
//! `find_callers`, `find_callees`, `find_implementations`, `find_overrides`,
//! `find_paths`, `change_impact`, `explain_relation`, `get_context_bundle`.
//!
//! `get_context_bundle` (Phase 12's context bundle planner) delegates to
//! `codekb-context`'s [`codekb_context::plan_bundle`] the same way every
//! other tool delegates to [`codekb_query::QueryService`]; see
//! [`tools::context`]'s module docs for why its answer is still wrapped in
//! a [`codekb_query::Response`] envelope even though `plan_bundle` itself
//! does not return one.
//!
//! # Every tool is read-only
//!
//! No tool in this crate writes to the repository's store, its
//! configuration, or its filesystem. Every tool answers a query already
//! implemented by [`codekb_query::QueryService`] (or reads snapshot/build-
//! context metadata directly from [`codekb_store::Store`]); none of them
//! runs extraction, normalization, validation, or `codekb update`.
//!
//! # Repository-root boundary is structural
//!
//! [`serve_stdio`] binds to exactly one [`codekb_core::RepoRoot`] for the
//! whole lifetime of the server process. No tool parameter is a filesystem
//! path -- every tool's input is a symbol name/id, a search pattern, or a
//! bound like `limit`/`max_depth` -- so there is no argument through which a
//! caller could ask this server to read anything outside that one
//! repository's snapshot database. The boundary is enforced by the tools'
//! type signatures, not by a runtime path check.
//!
//! # Snapshots are re-read on every call
//!
//! Every tool re-opens a [`codekb_query::QueryService`] against whatever
//! [`codekb_store::Store::active_snapshot`] returns *at call time* (see
//! [`tools`]'s module docs). A concurrent `codekb update` that activates a
//! new snapshot while this server is running is picked up by the very next
//! tool call; nothing here caches a snapshot handle across calls. If the
//! repository has no active snapshot at all, every tool answers with the
//! same tool-level error telling the caller to run `codekb update` first.
//!
//! # Bounded, non-configurable limits
//!
//! Every tool that accepts `limit`/`max_depth`/`max_paths` clamps it down
//! to (never up past) [`codekb_query::QueryLimits::default`]'s value (see
//! [`limits::clamp`]); the path-search timeout is always the default five
//! seconds and is not a tool parameter at all. An MCP caller can ask this
//! server for a smaller, cheaper answer than the CLI's defaults allow, never
//! a larger one.
//!
//! # Runtime
//!
//! [`serve_stdio`] is `async` but does not require a multi-threaded Tokio
//! runtime: every tool call is a synchronous SQLite read (through
//! [`codekb_store::Store`]'s internal mutex) with no concurrent I/O of its
//! own, so the `codekb` binary's `codekb serve --mcp` command (see
//! `codekb-cli`'s `commands::serve`) drives this function on a
//! `Builder::new_current_thread` runtime rather than paying for a thread
//! pool a multi-threaded runtime would spin up for no benefit.

mod error;
mod limits;
mod params;
mod server;
#[cfg(test)]
mod tests;
mod text;
mod tools;

pub use error::McpError;
pub use params::{
    ChangeImpactParams, ExplainRelationParams, FindCallsParams, FindPathsParams,
    FindReferencesParams, FindRelationParams, GetSymbolParams, SearchSymbolsParams,
};
pub use server::CodekbServer;

use codekb_core::RepoRoot;
use rmcp::ServiceExt;

/// Serves the codekb MCP tool set over stdio until the client disconnects.
///
/// Builds a [`CodekbServer`] bound to `repo` and drives the MCP `initialize`
/// handshake and every subsequent `tools/list`/`tools/call` request over
/// stdin/stdout (newline-delimited JSON-RPC, per the MCP stdio transport
/// spec). Returns once the client closes its side of the connection.
///
/// # Errors
///
/// Returns [`McpError::Initialize`] if the `initialize` handshake fails, and
/// [`McpError::Join`] if the server's background task panics.
pub async fn serve_stdio(repo: RepoRoot) -> Result<(), McpError> {
    let server = CodekbServer::new(repo);
    let running = server
        .serve(rmcp::transport::io::stdio())
        .await
        .map_err(|err| McpError::Initialize(Box::new(err)))?;
    running.waiting().await?;
    Ok(())
}
