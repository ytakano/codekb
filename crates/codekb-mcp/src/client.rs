//! [`DaemonClient`]: the thin CLI client for the resident daemon
//! (`plan/codekb.md` item 17, Phase B'-2).
//!
//! # Why `rmcp`'s own client, not a hand-rolled JSON-RPC client
//!
//! The plan left this decision open, to be made once the weight of `rmcp`'s
//! client support could be checked against the alternative of hand-writing
//! `initialize`/`tools/call`/`notifications/initialized` over
//! newline-delimited JSON. Checking the vendored `rmcp` 3.1.1 sources
//! settled it in favor of `rmcp`'s own client:
//!
//! * `rmcp::ClientHandler` is implemented for `()` with every method
//!   defaulted (`impl ClientHandler for ()`), so `().serve(transport)` is a
//!   complete, spec-correct MCP client with no boilerplate of its own --
//!   the handshake, notifications, and request/response framing this crate
//!   would otherwise have to reimplement are exactly what `()`'s blanket
//!   impl already drives.
//! * The `client` Cargo feature this needs is minimal: it adds exactly one
//!   dependency (`tokio-stream`) beyond what this crate (`codekb-mcp`)
//!   already pulls in for its server side.
//! * `rmcp`'s `transport-async-rw` feature (already added for the daemon's
//!   server side, see `crate::daemon`) gives any single type implementing
//!   both [`tokio::io::AsyncRead`] and [`tokio::io::AsyncWrite`] --
//!   including [`tokio::net::UnixStream`] -- a blanket `IntoTransport` impl,
//!   so the client side needs no custom transport code either.
//!
//! A hand-rolled client would have had to reimplement the `initialize`
//! handshake, the `notifications/initialized` follow-up, request-id
//! bookkeeping, and newline-delimited JSON framing from scratch for no
//! benefit: `rmcp`'s client is already the exact right size for what the
//! thin CLI needs (connect, read `serverInfo.version`, call one tool,
//! disconnect).

use std::path::Path;

use rmcp::model::CallToolRequestParams;
use rmcp::service::{ClientInitializeError, RunningService};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Map, Value};
use tokio::net::UnixStream;

/// Errors from [`DaemonClient`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// Connecting to the daemon's Unix domain socket failed (most commonly:
    /// nothing is listening there).
    #[error("failed to connect to the daemon socket: {0}")]
    Connect(std::io::Error),

    /// The MCP `initialize` handshake with the daemon failed.
    ///
    /// Boxed (rather than `#[from]`-derived directly, mirroring
    /// [`crate::error::McpError::Initialize`]): `ClientInitializeError` is
    /// large enough that embedding it inline would make every
    /// `Result<_, ClientError>` in this crate pay for its size, even though
    /// this variant is produced in exactly one place ([`DaemonClient::connect`]'s
    /// handshake).
    #[error(transparent)]
    Initialize(Box<ClientInitializeError>),

    /// The tool call itself failed at the protocol level (a transport error,
    /// an unexpected response shape, or a request timeout).
    ///
    /// Boxed for the same size reason as [`ClientError::Initialize`].
    #[error(transparent)]
    Rpc(Box<rmcp::ServiceError>),

    /// The daemon answered with a tool-level error (`CallToolResult::error`,
    /// e.g. [`crate::error::McpError::NoActiveSnapshot`]): `message` is the
    /// concatenation of every text content block in the response.
    #[error("tool '{tool}' reported an error: {message}")]
    ToolError {
        /// The tool that was called.
        tool: String,
        /// The concatenated error message the daemon reported.
        message: String,
    },

    /// The daemon answered a tool call successfully but with no structured
    /// content -- never expected in practice, since every tool in this
    /// crate always returns `CallToolResult::structured(..)` on success
    /// (`crate::server::respond`).
    #[error("tool '{tool}' returned no structured content")]
    MissingStructuredContent {
        /// The tool that was called.
        tool: String,
    },

    /// Closing the connection failed (the background task driving it
    /// panicked).
    #[error("failed to close the daemon connection: {0}")]
    Close(#[from] tokio::task::JoinError),
}

/// A connected client session to the resident daemon: one Unix domain
/// socket connection, one completed MCP `initialize` handshake.
pub struct DaemonClient {
    running: RunningService<RoleClient, ()>,
}

impl DaemonClient {
    /// Connects to the daemon listening at `socket_path` and completes the
    /// MCP `initialize` handshake.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Connect`] if the socket cannot be connected
    /// to, or [`ClientError::Initialize`] if the handshake itself fails.
    pub async fn connect(socket_path: &Path) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(ClientError::Connect)?;
        let running = ().serve(stream).await.map_err(|err| ClientError::Initialize(Box::new(err)))?;
        Ok(Self { running })
    }

    /// The daemon's reported `serverInfo.version` (see
    /// [`crate::version::expected_server_version`]), or `None` if the
    /// daemon's `initialize` response did not include an implementation
    /// identity at all (never expected from this crate's own server, which
    /// always sets one -- see `crate::server::CodekbServer::get_info`).
    #[must_use]
    pub fn server_version(&self) -> Option<String> {
        self.running
            .peer_info()
            .and_then(|info| info.server_info.clone())
            .map(|implementation| implementation.version)
    }

    /// Calls tool `name` with `arguments` (already-serialized tool
    /// parameters; `None` for tools that take no input) and returns its
    /// `structured_content` verbatim -- the same `serde_json::Value` the
    /// tool's plain `tool_*` function in [`crate::tools`] produced.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] on a protocol-level failure,
    /// [`ClientError::ToolError`] if the daemon answered with a tool-level
    /// error, and [`ClientError::MissingStructuredContent`] if a successful
    /// response unexpectedly carried none.
    pub async fn call_tool(
        &self,
        name: &'static str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<Value, ClientError> {
        let mut params = CallToolRequestParams::new(name);
        if let Some(arguments) = arguments {
            params = params.with_arguments(arguments);
        }
        let result = self
            .running
            .call_tool(params)
            .await
            .map_err(|err| ClientError::Rpc(Box::new(err)))?;
        if result.is_error == Some(true) {
            let message = result
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .map(|text| text.text.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ClientError::ToolError {
                tool: name.to_owned(),
                message,
            });
        }
        result
            .structured_content
            .ok_or_else(|| ClientError::MissingStructuredContent {
                tool: name.to_owned(),
            })
    }

    /// Closes the connection, sending the transport-level shutdown `rmcp`
    /// gives every client (distinct from the daemon's own `shutdown` tool,
    /// which the caller invokes separately through [`DaemonClient::call_tool`]
    /// when it wants the *daemon process* to exit).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Close`] if the background task driving this
    /// connection panicked.
    pub async fn close(self) -> Result<(), ClientError> {
        self.running.cancel().await?;
        Ok(())
    }
}
