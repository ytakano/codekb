//! JSON route handlers for `/api/status` and `/api/backlog`
//! (`codekb-viz`'s live-monitoring dashboard rewrite). `/api/stream` (SSE)
//! is handled separately by `crate::stream::handle_sse`, since its response
//! shape (a long-lived streaming body) does not fit this module's
//! `(status, body)` convention.
//!
//! Both routes here answer through [`MonitorSource`], never a
//! [`codekb_store::Store`] directly (`crate::daemon_link`'s doc comment) --
//! this module never touches the network or the daemon's socket itself,
//! which is what keeps it unit-testable against a canned fake.
//!
//! # Status-code convention
//!
//! * `200` -- success.
//! * `404` -- the route does not exist.
//! * `502` -- the daemon was reached but a tool call itself failed.
//! * `503` -- no daemon could be reached at all.
//!
//! Every error body is `{"error": "<message>"}`.

use crate::daemon_link::{MonitorSource, SourceError};
use crate::query_string::query_param;
use crate::support::{error_json, not_found, respond};

/// `monitor_poll`'s `timeout_ms` for `/api/backlog`: `0` -- a non-blocking
/// snapshot of whatever the ring already holds, since the frontend calls
/// this once on initial page load, before attaching `/api/stream` (this
/// crate's docs).
const BACKLOG_TIMEOUT_MS: u64 = 0;

/// Dispatches one `/api/*` request (other than `/api/stream`, handled by
/// `crate::stream::handle_sse`). `pairs` is the request's already-decoded
/// query-string pairs.
pub(crate) fn handle(
    path: &str,
    pairs: &[(String, String)],
    source: &dyn MonitorSource,
) -> (u16, String) {
    match path {
        "/api/status" => status(source),
        "/api/backlog" => backlog(source, pairs),
        _ => not_found(),
    }
}

fn source_error_response(err: &SourceError) -> (u16, String) {
    error_json(err.status(), err.message())
}

/// `/api/status`: the daemon's own `monitor_status` plus a
/// `knowledge_base_status` snapshot/coverage summary, merged into one body.
fn status(source: &dyn MonitorSource) -> (u16, String) {
    let monitor = match source.monitor_status() {
        Ok(value) => value,
        Err(err) => return source_error_response(&err),
    };
    let knowledge_base = match source.knowledge_base_status() {
        Ok(value) => value,
        Err(err) => return source_error_response(&err),
    };
    respond(&serde_json::json!({
        "monitor": monitor,
        "knowledge_base": knowledge_base,
    }))
}

/// `/api/backlog?cursor=N`: whatever the daemon's event ring already holds
/// at or after `cursor` (a non-blocking `monitor_poll` call -- see
/// [`BACKLOG_TIMEOUT_MS`]). An absent or unparseable `cursor` defaults to
/// `0` (the whole ring): unlike a required parameter, this is a convenience
/// default for the dashboard's initial load, not an error condition.
fn backlog(source: &dyn MonitorSource, pairs: &[(String, String)]) -> (u16, String) {
    let cursor = query_param(pairs, "cursor")
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0);
    match source.monitor_poll(cursor, BACKLOG_TIMEOUT_MS) {
        Ok(value) => respond(&value),
        Err(err) => source_error_response(&err),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use serde_json::{Value, json};

    use super::handle;
    use crate::daemon_link::{MonitorSource, SourceError};

    /// A canned [`MonitorSource`] fake: every method answers whatever this
    /// struct was built with, so route-shape tests never need a live
    /// daemon (`crate::daemon_link`'s doc comment on why this seam exists).
    struct FakeSource {
        monitor_poll: Result<Value, SourceError>,
        monitor_status: Result<Value, SourceError>,
        knowledge_base_status: Result<Value, SourceError>,
    }

    impl MonitorSource for FakeSource {
        fn monitor_poll(&self, _cursor: u64, _timeout_ms: u64) -> Result<Value, SourceError> {
            self.monitor_poll.clone()
        }
        fn monitor_status(&self) -> Result<Value, SourceError> {
            self.monitor_status.clone()
        }
        fn knowledge_base_status(&self) -> Result<Value, SourceError> {
            self.knowledge_base_status.clone()
        }
    }

    fn ok_source() -> FakeSource {
        FakeSource {
            monitor_poll: Ok(json!({ "events": [], "next_cursor": 3, "dropped": 0 })),
            monitor_status: Ok(json!({
                "ring_len": 3, "next_seq": 3, "connections_seen": 1, "daemon_started_ms": 1_000
            })),
            knowledge_base_status: Ok(json!({ "active_snapshot": { "id": 2 } })),
        }
    }

    #[test]
    fn status_merges_monitor_and_knowledge_base() {
        let (status_code, body) = handle("/api/status", &[], &ok_source());
        assert_eq!(status_code, 200);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["monitor"]["ring_len"], 3);
        assert_eq!(value["knowledge_base"]["active_snapshot"]["id"], 2);
    }

    #[test]
    fn status_reports_503_when_the_daemon_is_unreachable() {
        let source = FakeSource {
            monitor_status: Err(SourceError::Connect("no daemon".to_owned())),
            ..ok_source()
        };
        let (status_code, body) = handle("/api/status", &[], &source);
        assert_eq!(status_code, 503);
        assert!(body.contains("no daemon"));
    }

    #[test]
    fn backlog_defaults_cursor_to_zero_when_absent() {
        let (status_code, body) = handle("/api/backlog", &[], &ok_source());
        assert_eq!(status_code, 200);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["next_cursor"], 3);
    }

    #[test]
    fn backlog_reports_502_on_a_tool_level_failure() {
        let source = FakeSource {
            monitor_poll: Err(SourceError::Rpc("boom".to_owned())),
            ..ok_source()
        };
        let (status_code, body) = handle(
            "/api/backlog",
            &[("cursor".to_owned(), "5".to_owned())],
            &source,
        );
        assert_eq!(status_code, 502);
        assert!(body.contains("boom"));
    }

    #[test]
    fn unknown_route_is_404() {
        let (status_code, _body) = handle("/api/nope", &[], &ok_source());
        assert_eq!(status_code, 404);
    }
}
