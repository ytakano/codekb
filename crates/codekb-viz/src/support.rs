//! Shared response-building helpers for every `/api/*` route
//! (`plan/codekb.md` Phase 14).
//!
//! See [`crate::routes`]'s module docs for the HTTP status-code convention
//! these helpers implement.

use std::sync::Arc;

use codekb_query::{QueryError, QueryService};
use codekb_schema::SnapshotId;
use codekb_store::{Store, StoreError};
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
/// Never expected to fail in practice for this crate's response types (they
/// hold no non-finite floats or other value `serde_json` cannot represent);
/// kept as an explicit fallible path rather than an `unwrap`/`expect`, per
/// the project's hardening rules.
pub(crate) fn respond<T: Serialize>(value: &T) -> (u16, String) {
    match serde_json::to_string(value) {
        Ok(body) => (200, body),
        Err(err) => error_json(
            500,
            &format!("failed to render the response as JSON: {err}"),
        ),
    }
}

/// Maps a [`StoreError`] to a `500` error body: every store failure this
/// crate can hit while answering a request (a corrupt snapshot, a poisoned
/// lock) is an internal condition, never something the caller's request
/// itself can fix.
pub(crate) fn store_error_response(err: &StoreError) -> (u16, String) {
    error_json(500, &err.to_string())
}

/// Maps a [`QueryError`] to its HTTP status (see [`crate::routes`]'s module
/// docs for the convention) and error body.
pub(crate) fn query_error_response(err: &QueryError) -> (u16, String) {
    let status = match err {
        QueryError::UnknownNormId(_)
        | QueryError::NotDerivable { .. }
        | QueryError::EffectNotDerivable { .. } => 404,
        QueryError::UnknownEffect { .. } => 400,
        // Every other named variant (`UnmappedSymbol`, `MissingCanonicalSymbol`,
        // `Internal`, `Store`, `Graph`, `Logic`) is an internal condition, and
        // `QueryError` is `#[non_exhaustive]` -- a variant added after this
        // module was last updated falls through here too rather than failing
        // to compile; both cases default to `500`.
        _ => 500,
    };
    error_json(status, &err.to_string())
}

/// Opens the repository's active snapshot as a [`QueryService`], or a `409`
/// body if there is none (`codekb update` has never run) -- every route
/// except `/api/diff` needs one.
pub(crate) fn active_service(
    store: &Arc<Store>,
) -> Result<(SnapshotId, QueryService), (u16, String)> {
    let snapshot = store
        .active_snapshot()
        .map_err(|err| store_error_response(&err))?
        .ok_or_else(|| error_json(409, "no active snapshot; run `codekb update` first"))?;
    let service = QueryService::open(Arc::clone(store), snapshot)
        .map_err(|err| query_error_response(&err))?;
    Ok((snapshot, service))
}
