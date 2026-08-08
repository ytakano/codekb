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

use codekb_core::RepoRoot;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerInfo};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::Value;

use crate::error::McpError;
use crate::params::{
    ChangeImpactParams, ExplainEffectParams, ExplainRelationParams, FindCallsParams,
    FindEffectsParams, FindPathsParams, FindReferencesParams, FindRelationParams,
    GetContextBundleParams, GetSymbolParams, SearchSymbolsParams,
};
use crate::tools;

/// Translates a plain `tool_*` function's result into `rmcp`'s tool-call
/// result type (see this module's docs for why every [`McpError`] becomes a
/// tool-level error rather than a protocol-level one).
fn respond(result: Result<Value, McpError>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::structured(value),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
    }
}

/// The codekb MCP server: one fixed [`RepoRoot`], bound at construction
/// time and never overridable by a tool call (`plan/codekb.md` Phase 10
/// acceptance criterion: "repository-root boundaries are enforced" -- no
/// tool here accepts a filesystem path, so the boundary is structural
/// rather than a runtime check).
#[derive(Debug, Clone)]
pub struct CodekbServer {
    repo: RepoRoot,
    tool_router: ToolRouter<Self>,
}

impl CodekbServer {
    /// Builds a server bound to `repo`.
    #[must_use]
    pub fn new(repo: RepoRoot) -> Self {
        Self {
            repo,
            tool_router: Self::tool_router(),
        }
    }
}

#[tool_router]
impl CodekbServer {
    /// Snapshot metadata, fact counts, and the full snapshot list for this
    /// repository.
    #[tool]
    fn knowledge_base_status(&self) -> CallToolResult {
        respond(tools::tool_knowledge_base_status(&self.repo))
    }

    /// Build-context coverage (requested/indexed/failed) and every
    /// extractor run recorded against the active snapshot.
    #[tool]
    fn semantic_coverage(&self) -> CallToolResult {
        respond(tools::tool_semantic_coverage(&self.repo))
    }

    /// Repository root, configuration summary, and symbol/context counts
    /// for the active snapshot.
    #[tool]
    fn repository_overview(&self) -> CallToolResult {
        respond(tools::tool_repository_overview(&self.repo))
    }

    /// Every build context interned in the active snapshot: id, language,
    /// identity hash, and its opaque payload JSON.
    #[tool]
    fn list_build_contexts(&self) -> CallToolResult {
        respond(tools::tool_list_build_contexts(&self.repo))
    }

    /// Search for symbols by a substring of their qualified name or
    /// semantic path.
    #[tool]
    fn search_symbols(
        &self,
        Parameters(params): Parameters<SearchSymbolsParams>,
    ) -> CallToolResult {
        respond(tools::tool_search_symbols(&self.repo, &params))
    }

    /// Full detail for one symbol: its reference, stable key, and every
    /// per-build-context session.
    #[tool]
    fn get_symbol(&self, Parameters(params): Parameters<GetSymbolParams>) -> CallToolResult {
        respond(tools::tool_get_symbol(&self.repo, &params))
    }

    /// Every symbol with a direct `references` relation to a symbol.
    #[tool]
    fn find_references(
        &self,
        Parameters(params): Parameters<FindReferencesParams>,
    ) -> CallToolResult {
        respond(tools::tool_find_references(&self.repo, &params))
    }

    /// Every direct caller of a symbol.
    #[tool]
    fn find_callers(&self, Parameters(params): Parameters<FindCallsParams>) -> CallToolResult {
        respond(tools::tool_find_callers(&self.repo, &params))
    }

    /// Every direct callee of a symbol.
    #[tool]
    fn find_callees(&self, Parameters(params): Parameters<FindCallsParams>) -> CallToolResult {
        respond(tools::tool_find_callees(&self.repo, &params))
    }

    /// Every symbol implementing a trait/interface symbol.
    #[tool]
    fn find_implementations(
        &self,
        Parameters(params): Parameters<FindRelationParams>,
    ) -> CallToolResult {
        respond(tools::tool_find_implementations(&self.repo, &params))
    }

    /// `overrides` relations in both directions for a symbol.
    #[tool]
    fn find_overrides(&self, Parameters(params): Parameters<FindRelationParams>) -> CallToolResult {
        respond(tools::tool_find_overrides(&self.repo, &params))
    }

    /// Enumerate call paths between two symbols.
    #[tool]
    fn find_paths(&self, Parameters(params): Parameters<FindPathsParams>) -> CallToolResult {
        respond(tools::tool_find_paths(&self.repo, &params))
    }

    /// Compute change impact for one or more changed symbols.
    #[tool]
    fn change_impact(&self, Parameters(params): Parameters<ChangeImpactParams>) -> CallToolResult {
        respond(tools::tool_change_impact(&self.repo, &params))
    }

    /// Explain why a symbol is (definitely or possibly) affected by a
    /// change to another.
    #[tool]
    fn explain_relation(
        &self,
        Parameters(params): Parameters<ExplainRelationParams>,
    ) -> CallToolResult {
        respond(tools::tool_explain_relation(&self.repo, &params))
    }

    /// Every symbol that definitely/possibly has a derived transitive
    /// effect (`plan/codekb.md` Phase 13b).
    #[tool]
    fn find_effects(&self, Parameters(params): Parameters<FindEffectsParams>) -> CallToolResult {
        respond(tools::tool_find_effects(&self.repo, &params))
    }

    /// Explain why a symbol (definitely or possibly) has a derived
    /// transitive effect.
    #[tool]
    fn explain_effect(
        &self,
        Parameters(params): Parameters<ExplainEffectParams>,
    ) -> CallToolResult {
        respond(tools::tool_explain_effect(&self.repo, &params))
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
        respond(tools::tool_get_context_bundle(&self.repo, &params))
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
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Read-only semantic knowledge base for one codekb repository. Every tool answers \
             from the repository's active snapshot; if none exists, run `codekb update` in the \
             repository first.",
        )
    }
}
