//! [`MonitorSource`]/[`DaemonLink`]: this crate's only path to data --
//! codekb-viz's dashboard rewrite talks to the resident daemon's MCP tools
//! over UDS (`codekb_mcp::client::DaemonClient`), never to a [`codekb_store::Store`]
//! directly (unlike this crate's previous query-UI incarnation). See the
//! crate docs for the user-directed pivot this implements.
//!
//! [`MonitorSource`] is the seam that keeps `crate::routes`'s synchronous
//! `/api/status`/`/api/backlog` handlers testable without a live daemon
//! process: [`DaemonLink`] is the only production implementation (one fresh
//! `DaemonClient` connection per call, driven on a small current-thread
//! Tokio runtime this struct owns), and `crate::tests` supplies a canned
//! fake instead.

use std::path::PathBuf;

use codekb_core::RepoRoot;
use codekb_mcp::client::{ClientError, DaemonClient};
use serde_json::{Map, Value, json};

use crate::error::VizError;

/// A [`MonitorSource`] call failed: either the daemon could not be reached
/// at all (`Connect`), or it was reached but the tool call itself failed at
/// the protocol level (`Rpc`) -- a tool-level error (e.g. no active
/// snapshot) is still `Ok(Value)` here, exactly as `codekb_mcp::client::DaemonClient::call_tool`
/// reports it (a `CallToolResult::error` renders as `structured_content`
/// too... no -- see [`DaemonLink::call`]'s doc comment: a tool-level error
/// is surfaced as [`SourceError::Rpc`] as well, since this crate has no
/// separate "the tool itself said no" shape to preserve beyond the message).
#[derive(Debug, Clone)]
pub(crate) enum SourceError {
    /// No daemon could be reached at `socket_path` at all.
    Connect(String),
    /// The daemon was reached but the call failed (protocol-level, or the
    /// tool itself reported an error).
    Rpc(String),
}

impl SourceError {
    /// The HTTP status `crate::routes` reports for this failure: `503`
    /// (service unavailable) when there is simply no daemon to ask, `502`
    /// (bad gateway) when the daemon was reached but answered with a
    /// failure.
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::Connect(_) => 503,
            Self::Rpc(_) => 502,
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Connect(message) | Self::Rpc(message) => message,
        }
    }
}

/// This crate's abstraction over "ask the daemon for a JSON answer",
/// implemented by [`DaemonLink`] in production and by a canned fake in
/// `crate::tests` -- see this module's doc comment.
pub(crate) trait MonitorSource: Send + Sync {
    /// Calls the daemon's `monitor_poll` tool.
    fn monitor_poll(&self, cursor: u64, timeout_ms: u64) -> Result<Value, SourceError>;
    /// Calls the daemon's `monitor_status` tool.
    fn monitor_status(&self) -> Result<Value, SourceError>;
    /// Fetches the daemon's snapshot/coverage summary for `/api/status`
    /// (the unrecorded `monitor_knowledge_base_status` tool -- same payload
    /// as `knowledge_base_status`, but never recorded in the event ring).
    fn knowledge_base_status(&self) -> Result<Value, SourceError>;
}

/// The production [`MonitorSource`]: one fresh [`DaemonClient`] connection
/// per call (no persistent connection to manage/invalidate), driven on a
/// small current-thread Tokio runtime this struct owns for the lifetime of
/// the viz server.
pub(crate) struct DaemonLink {
    socket_path: PathBuf,
    runtime: tokio::runtime::Runtime,
}

impl DaemonLink {
    /// # Errors
    ///
    /// Returns [`VizError::Runtime`] if the Tokio runtime cannot be built.
    pub(crate) fn new(repo: &RepoRoot) -> Result<Self, VizError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(VizError::Runtime)?;
        Ok(Self {
            socket_path: repo.daemon_socket_path(),
            runtime,
        })
    }

    /// Connects, calls `tool` with `arguments`, and closes the connection --
    /// every [`MonitorSource`] method funnels through this one call shape.
    fn call(
        &self,
        tool: &'static str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<Value, SourceError> {
        self.runtime.block_on(async {
            let client = DaemonClient::connect(&self.socket_path)
                .await
                .map_err(|err| SourceError::Connect(err.to_string()))?;
            let result = client.call_tool(tool, arguments).await;
            if let Err(_close_err) = client.close().await {
                // Best effort: the call's own result (or error) already
                // landed; a failure to close a connection about to be
                // dropped anyway is not this call's failure to report.
            }
            result.map_err(|err| rpc_error(&err))
        })
    }
}

/// Every [`ClientError`] this crate can see from a completed connection
/// (a protocol-level failure, or the daemon's own tool-level error) is
/// reported identically to an HTTP caller: there is no separate "the tool
/// itself said no" JSON shape worth preserving beyond the message.
fn rpc_error(err: &ClientError) -> SourceError {
    SourceError::Rpc(err.to_string())
}

impl MonitorSource for DaemonLink {
    fn monitor_poll(&self, cursor: u64, timeout_ms: u64) -> Result<Value, SourceError> {
        let mut arguments = Map::new();
        arguments.insert("cursor".to_owned(), json!(cursor));
        arguments.insert("timeout_ms".to_owned(), json!(timeout_ms));
        self.call("monitor_poll", Some(arguments))
    }

    fn monitor_status(&self) -> Result<Value, SourceError> {
        self.call("monitor_status", None)
    }

    fn knowledge_base_status(&self) -> Result<Value, SourceError> {
        // The unrecorded variant (`codekb-mcp`'s `monitor_knowledge_base_status`):
        // this call runs on the dashboard's own 15s status poll, and the
        // recorded `knowledge_base_status` would flood the event ring the
        // dashboard itself displays.
        self.call("monitor_knowledge_base_status", None)
    }
}
