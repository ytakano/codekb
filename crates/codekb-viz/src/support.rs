//! Shared response-building helpers for every `/api/*` route
//! (`codekb-viz`'s live-monitoring dashboard rewrite).
//!
//! See [`crate::routes`]'s module docs for the HTTP status-code convention
//! these helpers implement.

use serde::Serialize;

/// Builds a `{"error": "<message>"}` JSON body with `status`.
pub(crate) fn error_json(status: u16, message: &str) -> (u16, String) {
    (status, serde_json::json!({ "error": message }).to_string())
}

/// The route does not exist at all.
pub(crate) fn not_found() -> (u16, String) {
    error_json(404, "no such route")
}

/// Serializes `value` as the `200` body, or a `500` error body if
/// serialization itself fails.
///
/// Never expected to fail in practice for this crate's response types (every
/// value here is already-valid JSON relayed from the daemon, or a plain
/// `serde_json::json!` literal); kept as an explicit fallible path rather
/// than an `unwrap`/`expect`, per the project's hardening rules.
pub(crate) fn respond<T: Serialize>(value: &T) -> (u16, String) {
    match serde_json::to_string(value) {
        Ok(body) => (200, body),
        Err(err) => error_json(
            500,
            &format!("failed to render the response as JSON: {err}"),
        ),
    }
}
