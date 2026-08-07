//! Unit tests for [`crate::normalize_snapshot`], run against a real
//! temporary [`Store`], walking the actual snapshot lifecycle
//! (`create_snapshot` -> `Extracting` -> hand-ingested batches ->
//! `Normalizing`) rather than reaching into store internals.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::PathBuf;

use codekb_schema::{
    BuildContextId, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    SemanticAuthority, SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact,
    SymbolId, SymbolKind, Visibility,
};
use codekb_store::{Store, StoreError};

use crate::{NormalizeError, normalize_snapshot};

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-normalize-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    (store, path)
}

fn sample_span() -> SourceSpan {
    SourceSpan {
        file: FileId(0),
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 2,
    }
}

fn sample_key(path: &str, kind: SymbolKind, fingerprint: u128) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind,
        signature_fingerprint: fingerprint,
    }
}

fn sample_evidence(
    id: u64,
    build_context: BuildContextId,
    authority: SemanticAuthority,
) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(sample_span()),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: authority,
    }
}

fn sample_symbol(
    id: u32,
    key: &StableSymbolKey,
    build_context: BuildContextId,
    evidence_id: u64,
    defined: bool,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: key.clone(),
        language: key.language,
        kind: key.kind,
        display_name: key.semantic_path.clone(),
        qualified_name: key.semantic_path.clone(),
        definition: defined.then(sample_span),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence_id),
    }
}

/// Builds the scenario every test in this module exercises:
///
/// * `app::Widget` (a `class`): symbol 0 (TU `bc0`, `compiler_resolved`,
///   defined) and symbol 1 (TU `bc1`, `compiler_resolved`, defined) share a
///   stable key -- a header-declared class definition converging from two
///   translation units. Canonical must be symbol 0 (both defined, both
///   `compiler_resolved`, lowest id wins).
/// * `app::Foo` (a `function`): symbol 2 (`semantic_indexer`, no
///   definition -- a SCIP-only symbol) and symbol 3 (`compiler_resolved`,
///   defined) share a stable key. Canonical must be symbol 3
///   (`compiler_resolved` outranks `semantic_indexer` regardless of id or
///   definition), and the group must be marked corroborated by a
///   lower-authority duplicate.
/// * `app::overload` (a `function`) with two distinct signature
///   fingerprints: symbols 4 and 5, both `compiler_resolved` and defined,
///   each alone in its own group -- overloads must stay separate.
///
/// Plus two extractor-local files: `src/widget.h` (recorded in the
/// snapshot's discovery-time file table, so it must reconcile) and
/// `src/missing.h` (never recorded, so it must not).
fn scenario_batch(bc0: BuildContextId, bc1: BuildContextId) -> FactBatch {
    let widget_key = sample_key("app::Widget", SymbolKind::Class, 0x1111);
    let foo_key = sample_key("app::Foo", SymbolKind::Function, 0x2222);
    let overload_1_key = sample_key("app::overload", SymbolKind::Function, 0x3001);
    let overload_2_key = sample_key("app::overload", SymbolKind::Function, 0x3002);

    FactBatch {
        files: vec![
            FileFact {
                id: FileId(0),
                relative_path: "src/widget.h".to_owned(),
            },
            FileFact {
                id: FileId(1),
                relative_path: "src/missing.h".to_owned(),
            },
        ],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(0, &widget_key, bc0, 0, true),
            sample_symbol(1, &widget_key, bc1, 1, true),
            sample_symbol(2, &foo_key, bc0, 2, false),
            sample_symbol(3, &foo_key, bc1, 3, true),
            sample_symbol(4, &overload_1_key, bc0, 4, true),
            sample_symbol(5, &overload_2_key, bc0, 5, true),
        ],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc1, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc0, SemanticAuthority::SemanticIndexer),
            sample_evidence(3, bc1, SemanticAuthority::CompilerResolved),
            sample_evidence(4, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc0, SemanticAuthority::CompilerResolved),
        ],
    }
}

/// Walks a fresh snapshot through the real lifecycle (`Creating` ->
/// `Extracting`, intern two build contexts, record one matching file,
/// ingest [`scenario_batch`], `Extracting` -> `Normalizing`) and returns
/// the snapshot id plus the [`FileId`] `src/widget.h` was recorded under in
/// the snapshot's discovery-time file table.
fn build_scenario_snapshot(store: &Store) -> (SnapshotId, FileId) {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern bc0");
    let bc1 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
        .expect("intern bc1");

    let matched_file = store
        .record_file(snapshot, "src/widget.h", "hash1")
        .expect("record matched file");

    let batch = scenario_batch(bc0, bc1);
    store.ingest_batch(snapshot, &batch).expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    (snapshot, matched_file)
}

#[test]
fn cross_tu_header_symbol_converges_with_lowest_id_canonical() {
    let (store, _path) = temp_store("cross-tu");
    let (snapshot, _matched_file) = build_scenario_snapshot(&store);

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.session_symbols, 6);
    assert_eq!(stats.norm_symbols, 4);
    assert_eq!(stats.cross_context_groups, 2);
    assert_eq!(stats.corroborated, 1);

    let norm = store.norm_symbols(snapshot).expect("norm_symbols");
    let widget = norm
        .iter()
        .find(|row| row.stable_key.semantic_path == "app::Widget")
        .expect("widget norm symbol");
    assert_eq!(widget.representative_count, 2);
    assert_eq!(widget.canonical_symbol_id, SymbolId(0));
    assert_eq!(widget.authority, SemanticAuthority::CompilerResolved);
    assert!(!widget.corroborated_by_lower_authority);

    let widget_members = store
        .session_symbols_of(snapshot, widget.id)
        .expect("session_symbols_of widget");
    assert_eq!(widget_members, vec![SymbolId(0), SymbolId(1)]);
    for member in &widget_members {
        assert_eq!(
            store.norm_id_of(snapshot, *member).expect("norm_id_of"),
            Some(widget.id)
        );
    }
}

#[test]
fn scip_and_clang_duplicate_prefers_compiler_resolved_and_marks_corroborated() {
    let (store, _path) = temp_store("scip-vs-clang");
    let (snapshot, _matched_file) = build_scenario_snapshot(&store);

    normalize_snapshot(&store, snapshot).expect("normalize");

    let norm = store.norm_symbols(snapshot).expect("norm_symbols");
    let foo = norm
        .iter()
        .find(|row| row.stable_key.semantic_path == "app::Foo")
        .expect("foo norm symbol");
    assert_eq!(foo.representative_count, 2);
    assert_eq!(foo.canonical_symbol_id, SymbolId(3));
    assert_eq!(foo.authority, SemanticAuthority::CompilerResolved);
    assert!(foo.corroborated_by_lower_authority);

    let members = store
        .session_symbols_of(snapshot, foo.id)
        .expect("session_symbols_of foo");
    assert_eq!(members, vec![SymbolId(2), SymbolId(3)]);
}

#[test]
fn distinct_fingerprints_stay_separate_norm_symbols() {
    let (store, _path) = temp_store("overloads");
    let (snapshot, _matched_file) = build_scenario_snapshot(&store);

    normalize_snapshot(&store, snapshot).expect("normalize");

    let norm = store.norm_symbols(snapshot).expect("norm_symbols");
    let overloads: Vec<_> = norm
        .iter()
        .filter(|row| row.stable_key.semantic_path == "app::overload")
        .collect();
    assert_eq!(overloads.len(), 2, "overloads must not merge: {norm:#?}");
    for row in overloads {
        assert_eq!(row.representative_count, 1);
        assert!(!row.corroborated_by_lower_authority);
    }
    assert_ne!(
        overloads_fingerprints(&norm).0,
        overloads_fingerprints(&norm).1
    );
}

/// Returns the two `app::overload` rows' signature fingerprints, in
/// whatever order `norm_symbols` returned them.
fn overloads_fingerprints(norm: &[codekb_store::NormSymbol]) -> (u128, u128) {
    let mut fingerprints = norm
        .iter()
        .filter(|row| row.stable_key.semantic_path == "app::overload")
        .map(|row| row.stable_key.signature_fingerprint);
    let first = fingerprints.next().expect("first overload");
    let second = fingerprints.next().expect("second overload");
    (first, second)
}

#[test]
fn file_reconciliation_matches_exact_path_and_leaves_others_unmatched() {
    let (store, _path) = temp_store("file-reconciliation");
    let (snapshot, matched_file) = build_scenario_snapshot(&store);

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.files_matched, 1);
    assert_eq!(stats.files_unmatched, 1);

    let files = store.norm_files(snapshot).expect("norm_files");
    assert_eq!(files.len(), 2);
    assert!(files.contains(&(FileId(0), Some(matched_file))));
    assert!(files.contains(&(FileId(1), None)));
}

#[test]
fn normalization_is_deterministic_across_identically_built_snapshots() {
    let (store, _path) = temp_store("determinism");

    let (snapshot_a, _) = build_scenario_snapshot(&store);
    let (snapshot_b, _) = build_scenario_snapshot(&store);

    let stats_a = normalize_snapshot(&store, snapshot_a).expect("normalize a");
    let stats_b = normalize_snapshot(&store, snapshot_b).expect("normalize b");
    assert_eq!(stats_a, stats_b);

    let norm_a = store.norm_symbols(snapshot_a).expect("norm_symbols a");
    let norm_b = store.norm_symbols(snapshot_b).expect("norm_symbols b");
    assert_eq!(norm_a, norm_b, "normalized identities must be identical");

    for row in &norm_a {
        let members_a = store
            .session_symbols_of(snapshot_a, row.id)
            .expect("session_symbols_of a");
        let members_b = store
            .session_symbols_of(snapshot_b, row.id)
            .expect("session_symbols_of b");
        assert_eq!(members_a, members_b);
    }

    let files_a = store.norm_files(snapshot_a).expect("norm_files a");
    let files_b = store.norm_files(snapshot_b).expect("norm_files b");
    assert_eq!(files_a, files_b);
}

#[test]
fn normalize_snapshot_rejects_a_snapshot_not_in_normalizing_state() {
    let (store, _path) = temp_store("wrong-state");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let err =
        normalize_snapshot(&store, snapshot).expect_err("must reject a non-Normalizing snapshot");
    match err {
        NormalizeError::Store(StoreError::NotNormalizing {
            snapshot: id,
            state,
        }) => {
            assert_eq!(id, snapshot);
            assert_eq!(state, SnapshotState::Extracting);
        }
        other => panic!("expected NotNormalizing, got {other:?}"),
    }
}
