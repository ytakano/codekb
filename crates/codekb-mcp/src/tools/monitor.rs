//! `monitor_poll`/`monitor_status`: the live-monitoring dashboard's
//! (`codekb-viz`'s rewrite) daemon-side read API over the event ring
//! recorded by [`crate::server::CodekbServer::record`] (see
//! `crate::state`'s live-monitoring docs).
//!
//! Unlike every other tool in this crate, these two are deliberately **not**
//! wrapped by [`crate::server::CodekbServer::record`] -- recording their own
//! calls into the very ring they read would make the dashboard observe
//! itself, growing the ring on every poll with no useful signal.

use serde_json::{Value, json};

use crate::error::McpError;
use crate::params::MonitorPollParams;
use crate::state::{DaemonState, clamp_poll_timeout};

/// `monitor_poll`: long-polls the event ring for anything recorded at or
/// after `params.cursor`, waiting up to `params.timeout_ms` (clamped) before
/// answering with an empty batch.
///
/// # Errors
///
/// Returns [`McpError::Json`] if the polled events cannot be serialized --
/// not expected in practice, since every [`crate::state::QueryEvent`] field
/// is plain JSON-compatible data.
pub(crate) async fn tool_monitor_poll(
    state: &DaemonState,
    params: &MonitorPollParams,
) -> Result<Value, McpError> {
    let timeout = clamp_poll_timeout(params.timeout_ms);
    let result = state.monitor_poll(params.cursor, timeout).await;
    let events = serde_json::to_value(&result.events)?;
    Ok(json!({
        "events": events,
        "next_cursor": result.next_cursor,
        "dropped": result.dropped,
    }))
}

/// `monitor_status`: a cheap summary of the event ring and this daemon's own
/// lifetime, with no event payloads. Infallible (like
/// [`super::tool_shutdown`]), since it is built entirely from primitive
/// counters with no fallible serialization step.
pub(crate) fn tool_monitor_status(state: &DaemonState) -> Value {
    let status = state.monitor_status();
    json!({
        "ring_len": status.ring_len,
        "next_seq": status.next_seq,
        "connections_seen": status.connections_seen,
        "daemon_started_ms": status.daemon_started_ms,
    })
}
