//! `/api/diff?from=<snapshot_id>&to=<snapshot_id>`: the Phase 14 "snapshot
//! semantic diff" deliverable (`plan/codekb.md` Phase 14 "Snapshot diff
//! categories").
//!
//! Implements six of the plan's ten categories, computed by projecting both
//! snapshots' facts through their stable `codekb_schema::StableSymbolKey`s
//! (read back via `codekb_store::Store::norm_symbols` and friends) and
//! diffing those keys -- deliberately *not* through norm ids, which are
//! dense per-snapshot and carry no cross-snapshot meaning
//! (docs/semantic-model.md section 4.2):
//!
//! * `added_symbols` / `removed_symbols` -- a stable key present in one
//!   snapshot's `norm_symbols` but not the other's.
//! * `changed_definitions` -- a stable key present in both, whose canonical
//!   representative's definition site differs.
//! * `changed_exact_call_targets` -- a caller's stable key, seen in either
//!   snapshot's `Resolution::Exact` call sites, whose set of `Must`-modality
//!   target stable keys differs between the two.
//! * `new_unresolved_sites` -- an unresolved call site (by caller stable key
//!   and `file:line`) in `to` with no matching unresolved call site in
//!   `from`.
//! * `resolved_former_unknowns` -- a caller stable key with at least one
//!   unresolved call site in `from` and none in `to`.
//!
//! Both snapshots must already exist in the store (any lifecycle state, not
//! only `Active`: every reader this module uses is a plain snapshot-scoped
//! read, so a diff can compare two `Ready`/`Failed`/historical snapshots
//! just as well as the active one).
//!
//! **Not implemented.** The plan lists ten diff categories; the following
//! four have no representation yet in the fact/relation schema this crate
//! can read to compute them, and are left as future work:
//! `changed_candidate_sets`, `changed_override_relationships`,
//! `changed_trait_implementations`, `changed_public_api_impact`,
//! `changed_ffi_associations`.

use std::collections::{HashMap, HashSet};

use codekb_schema::{
    CallSiteId, EdgeModality, FileId, Language, Resolution, ResolutionFailure, SnapshotId,
    StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
};
use codekb_store::{NormSymbol, Store, StoreError};
use serde::Serialize;

use crate::query_string::query_param;
use crate::support::{error_json, respond, store_error_response};

/// A rendered stable-key identity, used everywhere this module names a
/// symbol without a per-snapshot norm id (which would not compare across
/// the two snapshots being diffed).
#[derive(Debug, Clone, Serialize)]
struct SymbolKeyRef {
    qualified_name: String,
    semantic_path: String,
    kind: SymbolKind,
    language: Language,
}

#[derive(Debug, Clone, Serialize)]
struct LocationRef {
    file: String,
    line: u32,
}

#[derive(Debug, Clone, Serialize)]
struct ChangedDefinition {
    symbol: SymbolKeyRef,
    from_definition: Option<LocationRef>,
    to_definition: Option<LocationRef>,
}

#[derive(Debug, Clone, Serialize)]
struct ChangedCallTargets {
    caller: SymbolKeyRef,
    from_targets: Vec<SymbolKeyRef>,
    to_targets: Vec<SymbolKeyRef>,
}

#[derive(Debug, Clone, Serialize)]
struct UnresolvedSiteRef {
    caller: SymbolKeyRef,
    file: String,
    line: u32,
    reason: ResolutionFailure,
}

#[derive(Debug, Clone, Serialize)]
struct DiffPayload {
    from_snapshot: u64,
    to_snapshot: u64,
    added_symbols: Vec<SymbolKeyRef>,
    removed_symbols: Vec<SymbolKeyRef>,
    changed_definitions: Vec<ChangedDefinition>,
    changed_exact_call_targets: Vec<ChangedCallTargets>,
    new_unresolved_sites: Vec<UnresolvedSiteRef>,
    resolved_former_unknowns: Vec<SymbolKeyRef>,
}

/// Handles `GET /api/diff?from=<id>&to=<id>`.
pub(crate) fn handle(store: &Store, pairs: &[(String, String)]) -> (u16, String) {
    let from_text = query_param(pairs, "from");
    let to_text = query_param(pairs, "to");
    let (Some(from_text), Some(to_text)) = (from_text, to_text) else {
        return error_json(400, "missing required query parameters 'from' and 'to'");
    };
    if from_text.is_empty() || to_text.is_empty() {
        return error_json(400, "missing required query parameters 'from' and 'to'");
    }
    let Ok(from_id) = from_text.parse::<u64>().map(SnapshotId) else {
        return error_json(400, &format!("invalid snapshot id '{from_text}' in 'from'"));
    };
    let Ok(to_id) = to_text.parse::<u64>().map(SnapshotId) else {
        return error_json(400, &format!("invalid snapshot id '{to_text}' in 'to'"));
    };

    if let Some(response) = check_snapshot_exists(store, from_id, "from") {
        return response;
    }
    if let Some(response) = check_snapshot_exists(store, to_id, "to") {
        return response;
    }

    match compute_diff(store, from_id, to_id) {
        Ok(payload) => respond(&payload),
        Err(err) => store_error_response(&err),
    }
}

/// `None` if `id` exists in `store`; otherwise a `400` body naming `field`
/// (or a `500` body, if the existence check itself failed for an unrelated
/// reason).
fn check_snapshot_exists(store: &Store, id: SnapshotId, field: &str) -> Option<(u16, String)> {
    match store.snapshot_meta(id) {
        Ok(_) => None,
        Err(StoreError::SnapshotNotFound(_)) => Some(error_json(
            400,
            &format!("snapshot '{}' in '{field}' does not exist", id.0),
        )),
        Err(err) => Some(store_error_response(&err)),
    }
}

/// Everything about one snapshot this module needs, projected through
/// stable keys.
struct SnapshotView {
    by_key: HashMap<StableSymbolKey, NormSymbol>,
    definition_of: HashMap<StableSymbolKey, Option<(String, u32)>>,
    /// Caller stable key -> set of stable keys it exactly (`Must`-modality)
    /// calls.
    exact_targets: HashMap<StableSymbolKey, HashSet<StableSymbolKey>>,
    /// Caller stable key -> every `(file, line, reason)` of its unresolved
    /// call sites.
    unresolved: HashMap<StableSymbolKey, Vec<(String, u32, ResolutionFailure)>>,
}

fn build_view(store: &Store, snapshot: SnapshotId) -> Result<SnapshotView, StoreError> {
    let norms = store.norm_symbols(snapshot)?;
    let mut by_key: HashMap<StableSymbolKey, NormSymbol> = HashMap::with_capacity(norms.len());
    let mut key_of_norm: HashMap<u32, StableSymbolKey> = HashMap::with_capacity(norms.len());
    for norm in norms {
        key_of_norm.insert(norm.id, norm.stable_key.clone());
        by_key.insert(norm.stable_key.clone(), norm);
    }

    let symbols: HashMap<SymbolId, SymbolFact> = store
        .all_symbols(snapshot)?
        .into_iter()
        .map(|symbol| (symbol.id, symbol))
        .collect();
    let files: HashMap<FileId, String> = store
        .fact_files(snapshot)?
        .into_iter()
        .map(|file| (file.id, file.relative_path))
        .collect();
    let file_path = |file: FileId| {
        files
            .get(&file)
            .cloned()
            .unwrap_or_else(|| format!("file#{}", file.0))
    };

    let mut definition_of: HashMap<StableSymbolKey, Option<(String, u32)>> =
        HashMap::with_capacity(by_key.len());
    for (key, norm) in &by_key {
        let definition = symbols
            .get(&norm.canonical_symbol_id)
            .and_then(|symbol| symbol.definition)
            .map(|span| (file_path(span.file), span.start_line));
        definition_of.insert(key.clone(), definition);
    }

    let key_of_symbol: HashMap<SymbolId, StableSymbolKey> = store
        .all_norm_symbol_map(snapshot)?
        .into_iter()
        .filter_map(|(symbol, norm_id)| key_of_norm.get(&norm_id).map(|key| (symbol, key.clone())))
        .collect();

    let mut must_targets_by_site: HashMap<CallSiteId, Vec<SymbolId>> = HashMap::new();
    for target in store.all_call_targets(snapshot)? {
        if target.modality == EdgeModality::Must {
            must_targets_by_site
                .entry(target.call_site)
                .or_default()
                .push(target.target);
        }
    }

    let mut exact_targets: HashMap<StableSymbolKey, HashSet<StableSymbolKey>> = HashMap::new();
    let mut unresolved: HashMap<StableSymbolKey, Vec<(String, u32, ResolutionFailure)>> =
        HashMap::new();
    for site in store.all_call_sites(snapshot)? {
        let Some(caller_key) = key_of_symbol.get(&site.caller) else {
            continue;
        };
        match &site.resolution {
            Resolution::Exact => {
                if let Some(targets) = must_targets_by_site.get(&site.id) {
                    for target in targets {
                        if let Some(target_key) = key_of_symbol.get(target) {
                            exact_targets
                                .entry(caller_key.clone())
                                .or_default()
                                .insert(target_key.clone());
                        }
                    }
                }
            }
            Resolution::Unresolved(reason) => {
                unresolved.entry(caller_key.clone()).or_default().push((
                    file_path(site.span.file),
                    site.span.start_line,
                    reason.clone(),
                ));
            }
            Resolution::CandidateSet(_) => {}
        }
    }

    Ok(SnapshotView {
        by_key,
        definition_of,
        exact_targets,
        unresolved,
    })
}

/// Renders `key` as a [`SymbolKeyRef`], preferring `norm`'s display data
/// (its canonical representative's rendered qualified name/kind) and
/// falling back to the bare stable key when no [`NormSymbol`] is available
/// (a call target whose own snapshot happens not to carry a norm entry for
/// it, which should not normally happen but must not panic if it does).
fn symbol_key_ref(key: &StableSymbolKey, norm: Option<&NormSymbol>) -> SymbolKeyRef {
    SymbolKeyRef {
        qualified_name: norm.map_or_else(
            || key.semantic_path.clone(),
            |norm| norm.qualified_name.clone(),
        ),
        semantic_path: key.semantic_path.clone(),
        kind: norm.map_or(key.kind, |norm| norm.kind),
        language: key.language,
    }
}

/// Stable keys present in `present.by_key` but absent from `absent.by_key`,
/// rendered and sorted by qualified name -- shared by `added_symbols`
/// (`present` = `to`, `absent` = `from`) and `removed_symbols` (swapped).
fn symbols_only_in(present: &SnapshotView, absent: &SnapshotView) -> Vec<SymbolKeyRef> {
    let mut only_in_present: Vec<SymbolKeyRef> = present
        .by_key
        .iter()
        .filter(|(key, _)| !absent.by_key.contains_key(*key))
        .map(|(key, norm)| symbol_key_ref(key, Some(norm)))
        .collect();
    only_in_present.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    only_in_present
}

fn changed_definitions_between(
    from_view: &SnapshotView,
    to_view: &SnapshotView,
) -> Vec<ChangedDefinition> {
    let mut changed = Vec::new();
    for (key, to_norm) in &to_view.by_key {
        if !from_view.by_key.contains_key(key) {
            continue;
        }
        let from_def = from_view.definition_of.get(key).cloned().flatten();
        let to_def = to_view.definition_of.get(key).cloned().flatten();
        if from_def != to_def {
            changed.push(ChangedDefinition {
                symbol: symbol_key_ref(key, Some(to_norm)),
                from_definition: from_def.map(|(file, line)| LocationRef { file, line }),
                to_definition: to_def.map(|(file, line)| LocationRef { file, line }),
            });
        }
    }
    changed.sort_by(|a, b| a.symbol.qualified_name.cmp(&b.symbol.qualified_name));
    changed
}

fn changed_exact_call_targets_between(
    from_view: &SnapshotView,
    to_view: &SnapshotView,
) -> Vec<ChangedCallTargets> {
    let mut caller_keys: HashSet<StableSymbolKey> =
        from_view.exact_targets.keys().cloned().collect();
    caller_keys.extend(to_view.exact_targets.keys().cloned());

    let mut changed = Vec::new();
    for key in caller_keys {
        let from_set = from_view
            .exact_targets
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let to_set = to_view.exact_targets.get(&key).cloned().unwrap_or_default();
        if from_set == to_set {
            continue;
        }
        let caller_norm = to_view
            .by_key
            .get(&key)
            .or_else(|| from_view.by_key.get(&key));
        let mut from_targets: Vec<SymbolKeyRef> = from_set
            .iter()
            .map(|target_key| symbol_key_ref(target_key, from_view.by_key.get(target_key)))
            .collect();
        from_targets.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        let mut to_targets: Vec<SymbolKeyRef> = to_set
            .iter()
            .map(|target_key| symbol_key_ref(target_key, to_view.by_key.get(target_key)))
            .collect();
        to_targets.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        changed.push(ChangedCallTargets {
            caller: symbol_key_ref(&key, caller_norm),
            from_targets,
            to_targets,
        });
    }
    changed.sort_by(|a, b| a.caller.qualified_name.cmp(&b.caller.qualified_name));
    changed
}

fn new_unresolved_sites_between(
    from_view: &SnapshotView,
    to_view: &SnapshotView,
) -> Vec<UnresolvedSiteRef> {
    let mut new_sites = Vec::new();
    for (caller_key, sites) in &to_view.unresolved {
        let from_sites = from_view.unresolved.get(caller_key);
        for (file, line, reason) in sites {
            let already_known = from_sites.is_some_and(|list| {
                list.iter()
                    .any(|(known_file, known_line, _)| known_file == file && known_line == line)
            });
            if !already_known {
                new_sites.push(UnresolvedSiteRef {
                    caller: symbol_key_ref(caller_key, to_view.by_key.get(caller_key)),
                    file: file.clone(),
                    line: *line,
                    reason: reason.clone(),
                });
            }
        }
    }
    new_sites.sort_by(|a, b| {
        (a.caller.qualified_name.as_str(), a.file.as_str(), a.line).cmp(&(
            b.caller.qualified_name.as_str(),
            b.file.as_str(),
            b.line,
        ))
    });
    new_sites
}

fn resolved_former_unknowns_between(
    from_view: &SnapshotView,
    to_view: &SnapshotView,
) -> Vec<SymbolKeyRef> {
    let mut resolved = Vec::new();
    for (caller_key, from_sites) in &from_view.unresolved {
        if from_sites.is_empty() {
            continue;
        }
        let to_count = to_view.unresolved.get(caller_key).map_or(0, Vec::len);
        if to_count == 0
            && let Some(norm) = to_view.by_key.get(caller_key)
        {
            resolved.push(symbol_key_ref(caller_key, Some(norm)));
        }
    }
    resolved.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    resolved
}

fn compute_diff(
    store: &Store,
    from: SnapshotId,
    to: SnapshotId,
) -> Result<DiffPayload, StoreError> {
    let from_view = build_view(store, from)?;
    let to_view = build_view(store, to)?;

    Ok(DiffPayload {
        from_snapshot: from.0,
        to_snapshot: to.0,
        added_symbols: symbols_only_in(&to_view, &from_view),
        removed_symbols: symbols_only_in(&from_view, &to_view),
        changed_definitions: changed_definitions_between(&from_view, &to_view),
        changed_exact_call_targets: changed_exact_call_targets_between(&from_view, &to_view),
        new_unresolved_sites: new_unresolved_sites_between(&from_view, &to_view),
        resolved_former_unknowns: resolved_former_unknowns_between(&from_view, &to_view),
    })
}
