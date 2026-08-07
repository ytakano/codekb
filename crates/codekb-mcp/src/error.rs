//! [`McpError`]: the error type every plain `tool_*` function in
//! [`crate::tools`] returns.
//!
//! Kept deliberately separate from `rmcp`'s own [`rmcp::ErrorData`]: the
//! `tool_*` functions this type comes from are plain, SDK-independent
//! functions (see the crate docs), so their error type must not depend on
//! `rmcp` either. [`crate::server`] is the one place an [`McpError`] is
//! translated into a `rmcp` tool-level result (almost always
//! `Ok(CallToolResult::error(..))`, per that module's docs), and into the
//! `rmcp::ErrorData` [`serve_stdio`](crate::serve_stdio) itself can fail
//! with before the protocol handshake even begins.

/// Errors produced while opening a repository's store, querying its active
/// snapshot, or serving the MCP protocol itself.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum McpError {
    /// Opening the repository's snapshot database, or reading its snapshot
    /// or build-context tables, failed.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// A `codekb-query` operation failed (an unknown norm id, an unmapped
    /// symbol, a `NotDerivable` explain-relation pair, or a lower-level
    /// store/graph/logic failure it wraps).
    #[error(transparent)]
    Query(#[from] codekb_query::QueryError),

    /// A name-or-id symbol argument did not resolve to exactly one symbol
    /// (see [`codekb_query::QueryService::resolve_symbol`]).
    #[error(transparent)]
    Resolve(#[from] codekb_query::ResolveError),

    /// The repository has no active snapshot: every tool answers from the
    /// active snapshot, so there is nothing to query yet.
    #[error("no active snapshot; run `codekb update` in this repository first")]
    NoActiveSnapshot,

    /// `find_paths`'s `min_completeness` parameter was not one of the five
    /// documented `snake_case` [`codekb_schema::CandidateCompleteness`]
    /// names.
    #[error(
        "invalid min_completeness value '{0}'; expected one of: \
         complete_within_build_context, complete_within_repository, \
         repository_local, partial, unknown"
    )]
    InvalidCandidateCompleteness(String),

    /// `get_context_bundle`'s `purpose` parameter was not one of the six
    /// documented `snake_case` [`codekb_context::ContextPurpose`] names.
    #[error(transparent)]
    InvalidContextPurpose(#[from] codekb_context::ContextPurposeParseError),

    /// [`codekb_context::plan_bundle`] failed (an unknown norm id, a store
    /// failure reading definition spans, or no active snapshot).
    #[error(transparent)]
    Context(#[from] codekb_context::ContextError),

    /// A repository's `.codekb/config.toml` could not be loaded (needed by
    /// `repository_overview`).
    #[error(transparent)]
    Core(#[from] codekb_core::CoreError),

    /// An internal counter (`repository_overview`'s or `semantic_coverage`'s
    /// per-language/per-context tallies) would have overflowed `usize`.
    #[error("an internal counter overflowed while building the tool result")]
    CountOverflow,

    /// A tool's result could not be serialized to JSON.
    ///
    /// Not expected in practice: every value this crate serializes is
    /// composed of `Serialize`-derived `codekb-query`/`codekb-schema` types
    /// or plain `serde_json::json!` literals.
    #[error("failed to serialize the tool result as JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The MCP server failed to complete its initialize handshake with the
    /// client.
    ///
    /// Boxed (rather than `#[from]`-derived directly): `ServerInitializeError`
    /// is large enough that embedding it inline would make every
    /// `Result<_, McpError>` in this crate pay for its size, even though
    /// this variant is produced in exactly one place
    /// ([`crate::serve_stdio`]'s handshake). [`crate::serve_stdio`] maps it
    /// in with `Box::new` explicitly.
    #[error(transparent)]
    Initialize(Box<rmcp::service::ServerInitializeError>),

    /// The background task driving the MCP server panicked.
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}
