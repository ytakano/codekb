//! MCP tools and resources (`plan/codekb.md` Phase 10: "CLI and MCP Query
//! Interface", MCP tools list).
//!
//! [`serve_stdio`] runs the codekb MCP server over stdio, exposing the read-
//! only tool set an agent uses to query one repository's semantic knowledge
//! base -- the exact same [`codekb_query::QueryService`] `codekb query`
//! answers from (Phase 10 acceptance criterion: "CLI and MCP use the same
//! query service").
//!
//! # Tool set (the plan's 15 MVP tools, plus 3 Phase B'-2 daemon-lifecycle
//! # tools)
//!
//! `knowledge_base_status`, `semantic_coverage`, `repository_overview`,
//! `list_build_contexts`, `search_symbols`, `get_symbol`, `find_references`,
//! `find_callers`, `find_callees`, `find_implementations`, `find_overrides`,
//! `find_paths`, `change_impact`, `explain_relation`, `get_context_bundle`,
//! `run_update`, `update_job_status`, `shutdown`.
//!
//! `get_context_bundle` (Phase 12's context bundle planner) delegates to
//! `codekb-context`'s [`codekb_context::plan_bundle`] the same way every
//! other query tool delegates to [`codekb_query::QueryService`]; see
//! `tools::context`'s module docs for why its answer is still wrapped in
//! a [`codekb_query::Response`] envelope even though `plan_bundle` itself
//! does not return one. `run_update`/`update_job_status`/`shutdown` (Phase
//! B'-2, `plan/codekb.md` item 17) are the exception to the next section:
//! see `tools::daemon` and `state`.
//!
//! # Every query tool is read-only; three daemon-lifecycle tools are not
//!
//! No *query* tool in this crate writes to the repository's store, its
//! configuration, or its filesystem: each one answers a query already
//! implemented by [`codekb_query::QueryService`] (or reads snapshot/build-
//! context metadata directly from [`codekb_store::Store`]), and none of
//! them runs extraction, normalization, or validation directly. `run_update`
//! is the deliberate exception (Phase B'-2 adds a way to *trigger* `codekb
//! update` through the resident daemon, still layered so this crate itself
//! never depends on the update pipeline -- see `state`'s "The
//! `UpdateRunner` inversion of control" doc section); `update_job_status`
//! only reads that job's progress; `shutdown` only requests the daemon
//! process exit.
//!
//! # Repository-root boundary is structural
//!
//! Every [`CodekbServer`] is bound to exactly one [`codekb_core::RepoRoot`]
//! (via its [`DaemonState`]) for its whole lifetime. No tool parameter is a
//! filesystem path -- every tool's input is a symbol name/id, a search
//! pattern, a job id, or a bound like `limit`/`max_depth` -- so there is no
//! argument through which a caller could ask this server to read anything
//! outside that one repository's snapshot database. The boundary is
//! enforced by the tools' type signatures, not by a runtime path check.
//!
//! # Snapshots are cache-checked on every call (Phase B'-2)
//!
//! Every query tool reads [`codekb_store::Store::active_snapshot`] fresh on
//! every call, through `DaemonState::query_service` -- but only rebuilds
//! the (expensive) derived [`codekb_query::QueryService`] when that id
//! changed since the last call; see `state`'s module docs. A concurrent
//! `codekb update` that activates a new snapshot while this server is
//! running is still picked up by the very next tool call. If the repository
//! has no active snapshot at all, every query tool answers with the same
//! tool-level error telling the caller to run `codekb update` first.
//!
//! # Bounded, non-configurable limits
//!
//! Every tool that accepts `limit`/`max_depth`/`max_paths` clamps it down
//! to (never up past) [`codekb_query::QueryLimits::default`]'s value (see
//! `limits::clamp`); the path-search timeout is always the default five
//! seconds and is not a tool parameter at all. An MCP caller can ask this
//! server for a smaller, cheaper answer than the CLI's defaults allow, never
//! a larger one.
//!
//! # Runtime
//!
//! [`serve_stdio`] is `async` but does not require a multi-threaded Tokio
//! runtime: every query tool call is a synchronous SQLite read (through
//! [`codekb_store::Store`]'s internal mutex) with no concurrent I/O of its
//! own, so the `codekb` binary's `codekb serve --mcp` command (see
//! `codekb-cli`'s `commands::serve`) drives this function on a
//! `Builder::new_current_thread` runtime rather than paying for a thread
//! pool a multi-threaded runtime would spin up for no benefit. `run_update`
//! is the one operation this crate performs that can take minutes: it never
//! runs on the async runtime at all, only enqueues work for a dedicated
//! `std::thread` (see `state`), so it does not change this runtime
//! requirement. `crate::daemon::serve_uds` (the resident daemon, a
//! different entry point from `serve_stdio`) accepts concurrently from
//! multiple clients and so is driven from `codekb-cli`'s own runtime
//! instead -- see that module's docs.

pub mod client;
pub mod daemon;
mod error;
mod limits;
mod params;
mod server;
mod state;
#[cfg(test)]
mod tests;
mod text;
mod tools;
pub mod version;

pub use error::McpError;
pub use params::{
    ChangeImpactParams, ExplainRelationParams, FindCallsParams, FindPathsParams,
    FindReferencesParams, FindRelationParams, GetSymbolParams, RunUpdateParams,
    SearchSymbolsParams, UpdateJobStatusParams,
};
pub use server::CodekbServer;
pub use state::{DaemonState, JobId, JobState, JobStatus, UpdateRunner};

use codekb_core::RepoRoot;
use rmcp::ServiceExt;

/// Serves the codekb MCP tool set over stdio until the client disconnects.
///
/// # This is the direct fallback, not the normal path (Phase B'-2, item 23)
///
/// `codekb serve --mcp` (`codekb-cli`'s `commands::serve`) normally proxies
/// the stdio session to the resident daemon instead of calling this function
/// directly: `commands::daemon::run_stdio_proxy` auto-spawns/reconnects a
/// daemon through the same [`client::DaemonClient`] machinery
/// `codekb query`/`codekb update` use, then relays raw bytes between this
/// process's stdin/stdout and a Unix-domain-socket connection to it (rmcp's
/// stdio and UDS transports use byte-identical newline-delimited JSON-RPC
/// framing, so no message parsing is needed for the relay to be a
/// spec-correct MCP session). That path gets the daemon's shared, warm
/// [`DaemonState`] and a working `run_update`/`update_job_status`, backed by
/// the daemon's own job worker thread.
///
/// This function is the fallback `run_stdio_proxy` uses when the daemon path
/// cannot be established at all (disabled via `$CODEKB_NO_DAEMON=1` --
/// including every test/CI invocation -- or `cfg!(test)`, unreachable, spawn
/// failed, handshake failed): it builds a [`CodekbServer`] over a fresh,
/// updater-less [`DaemonState`] bound to `repo`, private to this one stdio
/// session (Phase B'-2: this session still gets the same in-process
/// `QueryService` caching the resident daemon does, for the lifetime of the
/// stdio connection -- see `state`'s module docs -- but `run_update`/
/// `update_job_status` answer [`McpError::JobsUnavailable`], since there is
/// no daemon process here to run an update-job worker thread on) and drives
/// the MCP `initialize` handshake and every subsequent `tools/list`/
/// `tools/call` request over stdin/stdout (newline-delimited JSON-RPC, per
/// the MCP stdio transport spec). Returns once the client closes its side of
/// the connection.
///
/// # Errors
///
/// Returns [`McpError::Store`] if `repo`'s snapshot database cannot be
/// opened, [`McpError::Initialize`] if the `initialize` handshake fails, and
/// [`McpError::Join`] if the server's background task panics.
pub async fn serve_stdio(repo: RepoRoot) -> Result<(), McpError> {
    let state = DaemonState::open(repo)?;
    let connection_id = state.next_connection_id();
    let server = CodekbServer::new(state, connection_id);
    let running = server
        .serve(rmcp::transport::io::stdio())
        .await
        .map_err(|err| McpError::Initialize(Box::new(err)))?;
    running.waiting().await?;
    Ok(())
}
