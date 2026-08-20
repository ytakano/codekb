//! [`CodekbServer`]: the thin `rmcp` glue layer.
//!
//! Every `#[tool]` method here does exactly three things: decode its
//! `Parameters<T>` (or take none), call the matching plain `tool_*`
//! function in [`crate::tools`], and translate the
//! `Result<serde_json::Value, McpError>` it returns into a `CallToolResult`
//! through [`respond`]. No query logic lives in this file.
//!
//! # Tool-level errors, not protocol errors
//!
//! [`respond`] always turns an [`McpError`] into `Ok(CallToolResult::error(..))`
//! (a tool-level error the caller's content renders), never
//! `Err(ErrorData)` (an opaque protocol-level error most MCP clients do not
//! surface to the user) -- see [`rmcp::model::CallToolResult::error`]'s own
//! doc comment for that distinction. Every error this crate produces (an
//! unknown symbol, an ambiguous name, a missing active snapshot) is
//! something the calling agent should see and can act on, not a server
//! malfunction.

use std::sync::Arc;
use std::time::Instant;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;
use serde_json::Value;

use crate::error::McpError;
use crate::params::{
    ChangeImpactParams, ExplainEffectParams, ExplainRelationParams, FindCallsParams,
    FindEffectsParams, FindPathsParams, FindReferencesParams, FindRelationParams,
    GetContextBundleParams, GetSymbolParams, MonitorPollParams, RunUpdateParams,
    SearchSymbolsParams, UpdateJobStatusParams,
};
use crate::state::DaemonState;
use crate::tools;
use crate::version::expected_server_version;

/// Translates a plain `tool_*` function's result into `rmcp`'s tool-call
/// result type (see this module's docs for why every [`McpError`] becomes a
/// tool-level error rather than a protocol-level one).
fn respond(result: Result<Value, McpError>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::structured(value),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
    }
}

/// The codekb MCP server: one fixed [`DaemonState`] (in turn bound to one
/// [`codekb_core::RepoRoot`]), shared at construction time and never
/// overridable by a tool call (`plan/codekb.md` Phase 10 acceptance
/// criterion: "repository-root boundaries are enforced" -- no tool here
/// accepts a filesystem path, so the boundary is structural rather than a
/// runtime check). `Clone` is cheap: it clones the `Arc<DaemonState>`, so
/// every connection the daemon accepts (`crate::daemon::serve_uds`) shares
/// the same cached query model and update-job queue.
#[derive(Debug, Clone)]
pub struct CodekbServer {
    state: Arc<DaemonState>,
    connection_id: u64,
    tool_router: ToolRouter<Self>,
}

impl CodekbServer {
    /// Builds a server sharing `state`, recording every subsequent tool call
    /// (except `monitor_poll`/`monitor_status`, see `CodekbServer::record`)
    /// under `connection_id` in `state`'s live-monitoring event ring.
    /// Callers get `connection_id` from `DaemonState::next_connection_id`:
    /// `crate::daemon`'s accept loop calls it once per accepted connection,
    /// [`crate::serve_stdio`] once for its single stdio session.
    #[must_use]
    pub fn new(state: Arc<DaemonState>, connection_id: u64) -> Self {
        Self {
            state,
            connection_id,
            tool_router: Self::tool_router(),
        }
    }

    /// This crate's one shared instrumentation point (`crate::state`'s
    /// live-monitoring docs): times `f`, records a `QueryEvent` for it
    /// against this connection, and translates its `Result` into a
    /// `CallToolResult` exactly as [`respond`] would (indeed, by calling
    /// it) -- every `#[tool]` method below except `monitor_poll`/
    /// `monitor_status` routes through this instead of calling [`respond`]
    /// directly, so recording is applied uniformly rather than repeated
    /// per-tool.
    fn record<P: Serialize>(
        &self,
        tool: &str,
        params: &P,
        f: impl FnOnce() -> Result<Value, McpError>,
    ) -> CallToolResult {
        let start = Instant::now();
        let result = f();
        self.state
            .record_event(self.connection_id, tool, params, start.elapsed(), &result);
        respond(result)
    }
}

#[tool_router]
impl CodekbServer {
    /// Snapshot metadata, fact counts, and the full snapshot list for this
    /// repository.
    #[tool]
    fn knowledge_base_status(&self) -> CallToolResult {
        self.record("knowledge_base_status", &(), || {
            tools::tool_knowledge_base_status(&self.state)
        })
    }

    /// Build-context coverage (requested/indexed/failed) and every
    /// extractor run recorded against the active snapshot.
    #[tool]
    fn semantic_coverage(&self) -> CallToolResult {
        self.record("semantic_coverage", &(), || {
            tools::tool_semantic_coverage(&self.state)
        })
    }

    /// Repository root, configuration summary, and symbol/context counts
    /// for the active snapshot.
    #[tool]
    fn repository_overview(&self) -> CallToolResult {
        self.record("repository_overview", &(), || {
            tools::tool_repository_overview(&self.state)
        })
    }

    /// Every build context interned in the active snapshot: id, language,
    /// identity hash, and its opaque payload JSON.
    #[tool]
    fn list_build_contexts(&self) -> CallToolResult {
        self.record("list_build_contexts", &(), || {
            tools::tool_list_build_contexts(&self.state)
        })
    }

    /// Search for symbols by a substring of their qualified name or
    /// semantic path.
    #[tool]
    fn search_symbols(
        &self,
        Parameters(params): Parameters<SearchSymbolsParams>,
    ) -> CallToolResult {
        self.record("search_symbols", &params, || {
            tools::tool_search_symbols(&self.state, &params)
        })
    }

    /// Full detail for one symbol: its reference, stable key, and every
    /// per-build-context session.
    #[tool]
    fn get_symbol(&self, Parameters(params): Parameters<GetSymbolParams>) -> CallToolResult {
        self.record("get_symbol", &params, || {
            tools::tool_get_symbol(&self.state, &params)
        })
    }

    /// Every symbol with a direct `references` relation to a symbol.
    #[tool]
    fn find_references(
        &self,
        Parameters(params): Parameters<FindReferencesParams>,
    ) -> CallToolResult {
        self.record("find_references", &params, || {
            tools::tool_find_references(&self.state, &params)
        })
    }

    /// Every direct caller of a symbol.
    #[tool]
    fn find_callers(&self, Parameters(params): Parameters<FindCallsParams>) -> CallToolResult {
        self.record("find_callers", &params, || {
            tools::tool_find_callers(&self.state, &params)
        })
    }

    /// Every direct callee of a symbol.
    #[tool]
    fn find_callees(&self, Parameters(params): Parameters<FindCallsParams>) -> CallToolResult {
        self.record("find_callees", &params, || {
            tools::tool_find_callees(&self.state, &params)
        })
    }

    /// Every symbol implementing a trait/interface symbol.
    #[tool]
    fn find_implementations(
        &self,
        Parameters(params): Parameters<FindRelationParams>,
    ) -> CallToolResult {
        self.record("find_implementations", &params, || {
            tools::tool_find_implementations(&self.state, &params)
        })
    }

    /// `overrides` relations in both directions for a symbol.
    #[tool]
    fn find_overrides(&self, Parameters(params): Parameters<FindRelationParams>) -> CallToolResult {
        self.record("find_overrides", &params, || {
            tools::tool_find_overrides(&self.state, &params)
        })
    }

    /// Enumerate call paths between two symbols.
    #[tool]
    fn find_paths(&self, Parameters(params): Parameters<FindPathsParams>) -> CallToolResult {
        self.record("find_paths", &params, || {
            tools::tool_find_paths(&self.state, &params)
        })
    }

    /// Compute change impact for one or more changed symbols.
    #[tool]
    fn change_impact(&self, Parameters(params): Parameters<ChangeImpactParams>) -> CallToolResult {
        self.record("change_impact", &params, || {
            tools::tool_change_impact(&self.state, &params)
        })
    }

    /// Explain why a symbol is (definitely or possibly) affected by a
    /// change to another.
    #[tool]
    fn explain_relation(
        &self,
        Parameters(params): Parameters<ExplainRelationParams>,
    ) -> CallToolResult {
        self.record("explain_relation", &params, || {
            tools::tool_explain_relation(&self.state, &params)
        })
    }

    /// Every symbol that definitely/possibly has a derived transitive
    /// effect (`plan/codekb.md` Phase 13b).
    #[tool]
    fn find_effects(&self, Parameters(params): Parameters<FindEffectsParams>) -> CallToolResult {
        self.record("find_effects", &params, || {
            tools::tool_find_effects(&self.state, &params)
        })
    }

    /// Explain why a symbol (definitely or possibly) has a derived
    /// transitive effect.
    #[tool]
    fn explain_effect(
        &self,
        Parameters(params): Parameters<ExplainEffectParams>,
    ) -> CallToolResult {
        self.record("explain_effect", &params, || {
            tools::tool_explain_effect(&self.state, &params)
        })
    }

    /// Ranked, token-bounded context bundle for one symbol and purpose
    /// (`plan/codekb.md` Phase 12): the target's definition, exact callers/
    /// callees, candidate dispatch edges, trait/base declarations,
    /// implementations/overrides, and referrers, each with why it was
    /// included, plus every unresolved call site and omitted candidate.
    #[tool]
    fn get_context_bundle(
        &self,
        Parameters(params): Parameters<GetContextBundleParams>,
    ) -> CallToolResult {
        self.record("get_context_bundle", &params, || {
            tools::tool_get_context_bundle(&self.state, &params)
        })
    }

    /// Enqueues an update job and returns its id immediately (Phase B'-2,
    /// resident daemon only -- see [`crate::error::McpError::JobsUnavailable`]).
    /// Not routed through [`CodekbServer::record`] -- `run_update` is a
    /// daemon-lifecycle action, not a coding-agent *query*, so it does not
    /// appear in the live-monitoring feed (`crate::state`'s docs); its own
    /// progress is already observable through `update_job_status`.
    #[tool]
    fn run_update(&self, Parameters(params): Parameters<RunUpdateParams>) -> CallToolResult {
        respond(tools::tool_run_update(&self.state, &params))
    }

    /// Reads one update job's state, coarse progress markers, and (once
    /// terminal) its rendered summary or error message (Phase B'-2,
    /// resident daemon only). Not routed through [`CodekbServer::record`],
    /// for the same reason as `run_update`.
    #[tool]
    fn update_job_status(
        &self,
        Parameters(params): Parameters<UpdateJobStatusParams>,
    ) -> CallToolResult {
        respond(tools::tool_update_job_status(&self.state, &params))
    }

    /// Requests a graceful daemon shutdown (Phase B'-2). Not routed through
    /// [`CodekbServer::record`], for the same reason as `run_update`.
    #[tool]
    fn shutdown(&self) -> CallToolResult {
        CallToolResult::structured(tools::tool_shutdown(&self.state))
    }

    /// Long-polls the live-monitoring event ring for anything recorded at or
    /// after `cursor` (`codekb-viz`'s dashboard rewrite). Deliberately NOT
    /// routed through [`CodekbServer::record`]: recording this tool's own
    /// calls would make the dashboard observe itself.
    #[tool]
    async fn monitor_poll(
        &self,
        Parameters(params): Parameters<MonitorPollParams>,
    ) -> CallToolResult {
        respond(tools::tool_monitor_poll(&self.state, &params).await)
    }

    /// A cheap summary of the live-monitoring event ring and this daemon's
    /// own lifetime, with no event payloads. Deliberately NOT routed through
    /// [`CodekbServer::record`], for the same reason as `monitor_poll`.
    #[tool]
    fn monitor_status(&self) -> CallToolResult {
        CallToolResult::structured(tools::tool_monitor_status(&self.state))
    }

    /// The same snapshot/coverage summary as `knowledge_base_status`, for the
    /// dashboard's own periodic `/api/status` poll (`codekb-viz`).
    /// Deliberately NOT routed through [`CodekbServer::record`], for the same
    /// reason as `monitor_poll`: the dashboard polling its own status every
    /// few seconds must not flood the very event ring it displays. Agents
    /// keep calling `knowledge_base_status`, which stays recorded.
    #[tool]
    fn monitor_knowledge_base_status(&self) -> CallToolResult {
        respond(tools::tool_knowledge_base_status(&self.state))
    }
}

// `#[tool_handler]` generates `list_tools`/`get_tool` as `async fn`s with no
// internal `.await` (they just clone out of `self.tool_router` synchronously);
// this crate does not own that generated body, so the lint is suppressed at
// the narrowest available scope -- the whole `impl` block the macro expands
// into -- per the generated-code allowance (rust-hardening skill).
#[allow(
    clippy::unused_async_trait_impl,
    reason = "rmcp_macros::tool_handler-generated list_tools/get_tool need no internal .await"
)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for CodekbServer {
    fn get_info(&self) -> ServerInfo {
        // `serverInfo.version` carries the Phase B'-2 daemon version
        // handshake (`crate::version`): the thin CLI client compares this
        // against its own `expected_server_version()` to detect a stale
        // daemon left running after a rebuild. `Implementation::from_build_env`
        // (what `ServerInfo::new` would otherwise use) reads `rmcp`'s own
        // crate name/version at its compile time, not this crate's -- so the
        // server info is set explicitly here instead.
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("codekb", expected_server_version()))
            .with_instructions(
                "Read-only semantic knowledge base for one codekb repository. Every tool \
                 answers from the repository's active snapshot; if none exists, run `codekb \
                 update` in the repository first.",
            )
    }
}
