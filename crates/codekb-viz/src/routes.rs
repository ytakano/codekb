//! JSON route handlers for `/api/*` (`plan/codekb.md` Phase 14).
//!
//! [`handle`] is this crate's one testable entry point for everything under
//! `/api/`: it never touches the network -- [`crate::BoundServer`] is the
//! only place that does -- so every route below is exercised in this
//! crate's tests directly against a [`Store`] built the same way
//! `codekb-query`'s own tests build one, with no HTTP server involved.
//!
//! # Status-code convention
//!
//! * `200` -- success.
//! * `400` -- the request itself is malformed: a missing/unparseable query
//!   parameter, an unrecognized `candidates` value, or (for `/api/diff`) a
//!   `from`/`to` snapshot id that does not exist.
//! * `404` -- the route does not exist, or a route matched but named a
//!   symbol/relationship this snapshot does not have
//!   (`codekb_query::QueryError::UnknownNormId`, `NotDerivable`,
//!   `EffectNotDerivable`).
//! * `409` -- the repository has no active snapshot yet (`codekb update`
//!   has never run); every route except `/api/diff` needs one.
//! * `500` -- an internal failure unrelated to the request's own validity
//!   (a store/graph/logic error, a JSON-render failure, or a
//!   `codekb-query` internal-invariant violation).
//!
//! Every error body is `{"error": "<message>"}`.

use std::collections::BTreeSet;
use std::sync::Arc;

use codekb_query::{Coverage, ExcludedTargetKind, QueryLimits};
use codekb_schema::{SnapshotId, SnapshotState};
use codekb_store::{ExtractorRunStatus, Store, StoreError};
use serde::Serialize;

use crate::diff;
use crate::neighborhood;
use crate::query_string::{parse_query, query_param};
use crate::support::{
    active_service, error_json, not_found, query_error_response, respond, store_error_response,
};

/// Dispatches one `/api/*` request. `query` is the request's raw (not yet
/// decoded) query string, e.g. `"q=foo%20bar"`, or `""` when it had none.
pub(crate) fn handle(path: &str, query: &str, store: &Arc<Store>) -> (u16, String) {
    let pairs = parse_query(query);
    match path {
        "/api/status" => status(store),
        "/api/search" => search(store, &pairs),
        "/api/impact" => impact(store, &pairs),
        "/api/effects" => effects(store, &pairs),
        "/api/explain" => explain(store, &pairs),
        "/api/diff" => diff::handle(store, &pairs),
        _ => {
            if let Some(id_text) = path.strip_prefix("/api/symbol/") {
                symbol(store, id_text)
            } else if let Some(id_text) = path.strip_prefix("/api/neighborhood/") {
                neighborhood::handle(store, id_text, &pairs)
            } else {
                not_found()
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct SnapshotSummary {
    id: u64,
    state: SnapshotState,
}

#[derive(Debug, Serialize)]
struct StatusPayload {
    active_snapshot: Option<u64>,
    snapshots: Vec<SnapshotSummary>,
    /// `None` when there is no active snapshot at all. Reuses
    /// [`codekb_query::Coverage`] (rather than a parallel local type) so
    /// `/api/status`'s coverage shape is identical to every other route's
    /// `semantic_coverage` envelope field.
    coverage: Option<Coverage>,
}

/// Mirrors `codekb status --semantic`'s and `codekb_query::QueryService`'s
/// (private) coverage computation: a build context counts as indexed when
/// at least one extractor run against it succeeded, and as failed when it
/// has runs and none succeeded. `excluded_target_kinds` is read back
/// verbatim from [`Store::excluded_target_kinds`] (`plan/codekb.md` item
/// 29), exactly as `codekb_query::QueryService`'s own `compute_coverage`
/// does.
fn compute_coverage(store: &Store, snapshot: SnapshotId) -> Result<Coverage, StoreError> {
    let contexts = store.build_contexts(snapshot)?;
    let mut indexed = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for run in store.extractor_runs(snapshot)? {
        if let Some(context) = run.build_context {
            match run.status {
                ExtractorRunStatus::Succeeded => {
                    indexed.insert(context);
                }
                ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut => {
                    failed.insert(context);
                }
            }
        }
    }
    let failed_only = failed.difference(&indexed).count();
    let excluded_target_kinds = store
        .excluded_target_kinds(snapshot)?
        .into_iter()
        .map(|(kind, count)| ExcludedTargetKind { kind, count })
        .collect();
    Ok(Coverage {
        requested_contexts: contexts.len(),
        indexed_contexts: indexed.len(),
        failed_contexts: failed_only,
        excluded_target_kinds,
    })
}

fn status(store: &Store) -> (u16, String) {
    let active = match store.active_snapshot() {
        Ok(value) => value,
        Err(err) => return store_error_response(&err),
    };
    let snapshots = match store.list_snapshots() {
        Ok(value) => value,
        Err(err) => return store_error_response(&err),
    };
    let coverage = match active {
        Some(id) => match compute_coverage(store, id) {
            Ok(coverage) => Some(coverage),
            Err(err) => return store_error_response(&err),
        },
        None => None,
    };
    let payload = StatusPayload {
        active_snapshot: active.map(|id| id.0),
        snapshots: snapshots
            .into_iter()
            .map(|(id, state)| SnapshotSummary { id: id.0, state })
            .collect(),
        coverage,
    };
    respond(&payload)
}

fn search(store: &Arc<Store>, pairs: &[(String, String)]) -> (u16, String) {
    let Some(pattern) = query_param(pairs, "q").filter(|pattern| !pattern.is_empty()) else {
        return error_json(400, "missing required query parameter 'q'");
    };
    let (_, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match service.search_symbols(pattern, &QueryLimits::default()) {
        Ok(response) => respond(&response),
        Err(err) => query_error_response(&err),
    }
}

fn symbol(store: &Arc<Store>, id_text: &str) -> (u16, String) {
    let Ok(norm_id) = id_text.parse::<u32>() else {
        return error_json(400, &format!("invalid symbol id '{id_text}'"));
    };
    let (_, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match service.get_symbol(norm_id) {
        Ok(response) => respond(&response),
        Err(err) => query_error_response(&err),
    }
}

fn impact(store: &Arc<Store>, pairs: &[(String, String)]) -> (u16, String) {
    let Some(raw) = query_param(pairs, "changed").filter(|raw| !raw.is_empty()) else {
        return error_json(400, "missing required query parameter 'changed'");
    };
    let mut changed = Vec::new();
    for part in raw.split(',') {
        match part.trim().parse::<u32>() {
            Ok(id) => changed.push(id),
            Err(_) => {
                return error_json(400, &format!("invalid symbol id '{part}' in 'changed'"));
            }
        }
    }
    let (_, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match service.change_impact(&changed, &QueryLimits::default()) {
        Ok(response) => respond(&response),
        Err(err) => query_error_response(&err),
    }
}

fn effects(store: &Arc<Store>, pairs: &[(String, String)]) -> (u16, String) {
    let Some(effect) = query_param(pairs, "effect").filter(|effect| !effect.is_empty()) else {
        return error_json(400, "missing required query parameter 'effect'");
    };
    let (_, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match service.effects(effect, &QueryLimits::default()) {
        Ok(response) => respond(&response),
        Err(err) => query_error_response(&err),
    }
}

fn explain(store: &Arc<Store>, pairs: &[(String, String)]) -> (u16, String) {
    let root_text = query_param(pairs, "root");
    let affected_text = query_param(pairs, "affected");
    let (Some(root_text), Some(affected_text)) = (root_text, affected_text) else {
        return error_json(
            400,
            "missing required query parameters 'root' and 'affected'",
        );
    };
    if root_text.is_empty() || affected_text.is_empty() {
        return error_json(
            400,
            "missing required query parameters 'root' and 'affected'",
        );
    }
    let Ok(root) = root_text.parse::<u32>() else {
        return error_json(400, &format!("invalid symbol id '{root_text}' in 'root'"));
    };
    let Ok(affected) = affected_text.parse::<u32>() else {
        return error_json(
            400,
            &format!("invalid symbol id '{affected_text}' in 'affected'"),
        );
    };
    let (_, service) = match active_service(store) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match service.explain_impact(root, affected) {
        Ok(response) => respond(&response),
        Err(err) => query_error_response(&err),
    }
}
