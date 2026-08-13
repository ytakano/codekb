//! The four informational tools that answer from the repository's
//! configuration and store directly, without going through
//! [`codekb_query::QueryService`]: `knowledge_base_status`,
//! `semantic_coverage`, `repository_overview`, `list_build_contexts`.

use std::collections::BTreeMap;

use codekb_core::Config;
use codekb_store::ExtractorRunStatus;
use serde_json::{Value, json};

use super::increment;
use crate::error::McpError;
use crate::state::DaemonState;
use crate::text::{language_text, symbol_kind_text};

/// Maximum number of `(language, kind)` rows
/// [`tool_repository_overview`] reports (OBJECTIVE A.3: "cap at 20 kinds").
const MAX_SYMBOL_KIND_ROWS: usize = 20;

/// `knowledge_base_status`: snapshot meta, fact counts, and the full
/// snapshot list.
pub(crate) fn tool_knowledge_base_status(state: &DaemonState) -> Result<Value, McpError> {
    let (store, snapshot) = state.store_and_snapshot()?;
    let meta = store.snapshot_meta(snapshot)?;
    let counts = store.fact_counts(snapshot)?;
    let snapshots: Vec<Value> = store
        .list_snapshots()?
        .into_iter()
        .map(|(id, state)| json!({ "id": id.0, "state": state }))
        .collect();

    Ok(json!({
        "active_snapshot": {
            "id": meta.id.0,
            "state": meta.state,
            "schema_version": meta.schema_version,
            "tool_version": meta.tool_version,
            "created_at": meta.created_at,
            "activated_at": meta.activated_at,
        },
        "fact_counts": {
            "files": counts.files,
            "types": counts.types,
            "symbols": counts.symbols,
            "relations": counts.relations,
            "call_sites": counts.call_sites,
            "call_targets": counts.call_targets,
            "evidence": counts.evidence,
        },
        "snapshots": snapshots,
    }))
}

/// `semantic_coverage`: the coverage struct (requested/indexed/failed
/// contexts, the same counts `codekb status --semantic` reports) plus every
/// build context's own status, every recorded extractor run, and
/// (`plan/codekb.md` item 29) the local workspace-member Rust Cargo
/// targets structurally excluded from discovery by their target kind
/// (`test`/`bench`/`example`/`custom-build`; `docs/semantic-model.md`
/// section 2.3).
pub(crate) fn tool_semantic_coverage(state: &DaemonState) -> Result<Value, McpError> {
    let (store, snapshot) = state.store_and_snapshot()?;
    let contexts = store.build_contexts(snapshot)?;
    let runs = store.extractor_runs(snapshot)?;
    let excluded_target_kinds: Vec<Value> = store
        .excluded_target_kinds(snapshot)?
        .into_iter()
        .map(|(kind, count)| json!({ "kind": kind, "count": count }))
        .collect();

    // A context counts as "indexed" once any run against it succeeded, and
    // "failed" only if it has runs and none succeeded -- the same rule
    // `codekb_query::service::compute_coverage` and `codekb status
    // --semantic` use.
    let mut status_by_context: BTreeMap<u32, &'static str> = BTreeMap::new();
    for run in &runs {
        if let Some(build_context) = run.build_context {
            let entry = status_by_context
                .entry(build_context.0)
                .or_insert("not_run");
            match run.status {
                ExtractorRunStatus::Succeeded => *entry = "indexed",
                ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut => {
                    if *entry != "indexed" {
                        *entry = "failed";
                    }
                }
            }
        }
    }

    let mut indexed_contexts = 0usize;
    let mut failed_contexts = 0usize;
    let mut context_rows = Vec::with_capacity(contexts.len());
    for (id, language, identity_hash) in &contexts {
        let status = status_by_context.get(&id.0).copied().unwrap_or("not_run");
        match status {
            "indexed" => increment(&mut indexed_contexts)?,
            "failed" => increment(&mut failed_contexts)?,
            _ => {}
        }
        context_rows.push(json!({
            "build_context": id.0,
            "language": language_text(*language),
            "identity_hash": identity_hash,
            "status": status,
        }));
    }

    let run_rows: Vec<Value> = runs
        .iter()
        .map(|run| {
            let status = match run.status {
                ExtractorRunStatus::Succeeded => "succeeded",
                ExtractorRunStatus::Failed => "failed",
                ExtractorRunStatus::TimedOut => "timed_out",
            };
            json!({
                "id": run.id,
                "build_context": run.build_context.map(|bc| bc.0),
                "extractor_name": run.extractor_name,
                "extractor_version": run.extractor_version,
                "protocol_version": run.protocol_version,
                "status": status,
                "diagnostics": run.diagnostics,
            })
        })
        .collect();

    Ok(json!({
        "requested_contexts": contexts.len(),
        "indexed_contexts": indexed_contexts,
        "failed_contexts": failed_contexts,
        "excluded_target_kinds": excluded_target_kinds,
        "contexts": context_rows,
        "extractor_runs": run_rows,
    }))
}

/// `repository_overview`: repo root, a config summary, context counts by
/// language, and top-level symbol counts by language/kind.
pub(crate) fn tool_repository_overview(state: &DaemonState) -> Result<Value, McpError> {
    let repo = state.repo();
    let config = Config::load(&repo.config_path())?;
    let (store, snapshot) = state.store_and_snapshot()?;

    let contexts = store.build_contexts(snapshot)?;
    let mut context_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (_, language, _) in &contexts {
        let counter = context_counts.entry(language_text(*language)).or_insert(0);
        increment(counter)?;
    }

    let norm_symbols = store.norm_symbols(snapshot)?;
    let mut symbol_counts: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
    for norm in &norm_symbols {
        let key = (
            language_text(norm.stable_key.language),
            symbol_kind_text(norm.kind),
        );
        let counter = symbol_counts.entry(key).or_insert(0);
        increment(counter)?;
    }

    // Highest counts first; ties broken by (language, kind) so the capped
    // output is deterministic regardless of hash-map iteration order.
    let mut symbol_count_rows: Vec<((&'static str, &'static str), usize)> =
        symbol_counts.into_iter().collect();
    symbol_count_rows.sort_by(|(a_key, a_count), (b_key, b_count)| {
        b_count.cmp(a_count).then_with(|| a_key.cmp(b_key))
    });
    symbol_count_rows.truncate(MAX_SYMBOL_KIND_ROWS);

    let symbol_count_json: Vec<Value> = symbol_count_rows
        .into_iter()
        .map(|((language, kind), count)| json!({ "language": language, "kind": kind, "count": count }))
        .collect();

    Ok(json!({
        "repo_root": repo.path().display().to_string(),
        "config": {
            "cxx_enabled": !config.cxx.compile_commands.is_empty(),
            "rust_enabled": config.rust.enabled,
            "scip_indexes": config.scip.indexes.len(),
        },
        "context_counts_by_language": context_counts,
        "symbol_counts_by_language_and_kind": symbol_count_json,
    }))
}

/// `list_build_contexts`: id, language, identity hash, and the opaque
/// payload JSON of every build context interned in the active snapshot.
pub(crate) fn tool_list_build_contexts(state: &DaemonState) -> Result<Value, McpError> {
    let (store, snapshot) = state.store_and_snapshot()?;
    let contexts = store.build_contexts(snapshot)?;

    let mut rows = Vec::with_capacity(contexts.len());
    for (id, language, identity_hash) in &contexts {
        let payload = store.build_context_payload(snapshot, *id)?;
        rows.push(json!({
            "id": id.0,
            "language": language_text(*language),
            "identity_hash": identity_hash,
            "payload": payload,
        }));
    }
    Ok(json!({ "build_contexts": rows }))
}
