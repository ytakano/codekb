//! Crate-level integration-style unit tests (OBJECTIVE C):
//!
//! * the no-active-snapshot tool error path, against a freshly initialized
//!   repository with no snapshots at all;
//! * a smoke test calling [`crate::tools::tool_search_symbols`] directly
//!   against a store built with the same ingest/normalize pattern
//!   `codekb-query`'s own fixtures use (`codekb-normalize` is a dev-dep for
//!   exactly this), asserting the full [`codekb_query::Response`] envelope's
//!   JSON keys survive serialization.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;

use codekb_core::{Config, RepoRoot, init_repository};
use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, SemanticAuthority,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

use crate::McpError;
use crate::params::SearchSymbolsParams;

fn temp_repo(tag: &str) -> RepoRoot {
    let root = std::env::temp_dir().join(format!("codekb-mcp-test-{tag}-{}", std::process::id()));
    if fs::remove_dir_all(&root).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&root).unwrap();
    init_repository(&root, &Config::default_for(tag)).unwrap();
    RepoRoot::discover(&root).unwrap()
}

/// Builds and activates a snapshot containing exactly one symbol,
/// `app::Foo`, through the same create -> extract -> ingest -> normalize ->
/// validate(-skip) -> ready -> activate lifecycle `codekb update` itself
/// drives.
fn build_active_snapshot_with_one_symbol(store: &Store) {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let file = FileId(0);
    let stable_key = StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: "app::Foo".to_owned(),
        kind: SymbolKind::Function,
        signature_fingerprint: 1,
    };
    let batch = FactBatch {
        files: vec![FileFact {
            id: file,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![SymbolFact {
            id: SymbolId(0),
            stable_key: stable_key.clone(),
            language: stable_key.language,
            kind: stable_key.kind,
            display_name: "Foo".to_owned(),
            qualified_name: "app::Foo".to_owned(),
            definition: Some(SourceSpan {
                file,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            }),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(0),
        }],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![Evidence {
            id: EvidenceId(0),
            source_span: Some(SourceSpan {
                file,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            }),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        }],
    };
    store.ingest_batch(snapshot, &batch).expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(store, snapshot).expect("normalize snapshot");

    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    store.activate_snapshot(snapshot).expect("activate");
}

#[test]
fn no_active_snapshot_is_a_clear_tool_error() {
    let repo = temp_repo("no-snapshot");

    let err = crate::tools::tool_knowledge_base_status(&repo).unwrap_err();
    assert!(matches!(err, McpError::NoActiveSnapshot));
    assert!(err.to_string().contains("codekb update"));

    // Every tool answers the same way, not just the status one.
    let params = SearchSymbolsParams {
        pattern: "Foo".to_owned(),
        limit: None,
    };
    let err = crate::tools::tool_search_symbols(&repo, &params).unwrap_err();
    assert!(matches!(err, McpError::NoActiveSnapshot));
}

#[test]
fn search_symbols_smoke_test_returns_the_full_response_envelope() {
    let repo = temp_repo("search-smoke");
    let store = Store::open(&repo.db_path()).expect("open store");
    build_active_snapshot_with_one_symbol(&store);
    // `tool_search_symbols` opens its own `Store` handle from `repo`, not
    // this one, deliberately -- see `crate::tools`'s module docs.
    drop(store);

    let params = SearchSymbolsParams {
        pattern: "Foo".to_owned(),
        limit: None,
    };
    let value = crate::tools::tool_search_symbols(&repo, &params).expect("tool call");

    let object = value.as_object().expect("response is a JSON object");
    for key in [
        "snapshot_id",
        "semantic_coverage",
        "results",
        "unresolved_frontier",
        "truncated",
        "diagnostics",
    ] {
        assert!(object.contains_key(key), "missing envelope key {key:?}");
    }

    let results = object["results"].as_array().expect("results is an array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["qualified_name"], "app::Foo");
    assert_eq!(object["truncated"], false);
    assert_eq!(object["unresolved_frontier"].as_array().unwrap().len(), 0);
}
