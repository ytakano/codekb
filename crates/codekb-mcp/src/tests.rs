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
use crate::params::{GetContextBundleParams, SearchSymbolsParams};
use crate::state::DaemonState;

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
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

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
    let state = DaemonState::open(repo).expect("open daemon state");

    let err = crate::tools::tool_knowledge_base_status(&state).unwrap_err();
    assert!(matches!(err, McpError::NoActiveSnapshot));
    assert!(err.to_string().contains("codekb update"));

    // Every tool answers the same way, not just the status one.
    let params = SearchSymbolsParams {
        pattern: "Foo".to_owned(),
        limit: None,
    };
    let err = crate::tools::tool_search_symbols(&state, &params).unwrap_err();
    assert!(matches!(err, McpError::NoActiveSnapshot));
}

#[test]
fn search_symbols_smoke_test_returns_the_full_response_envelope() {
    let repo = temp_repo("search-smoke");
    let store = Store::open(&repo.db_path()).expect("open store");
    build_active_snapshot_with_one_symbol(&store);
    // `DaemonState::open` opens its own `Store` handle from `repo`, not
    // this one, deliberately -- see `crate::state`'s module docs.
    drop(store);
    let state = DaemonState::open(repo).expect("open daemon state");

    let params = SearchSymbolsParams {
        pattern: "Foo".to_owned(),
        limit: None,
    };
    let value = crate::tools::tool_search_symbols(&state, &params).expect("tool call");

    let object = value.as_object().expect("response is a JSON object");
    for key in [
        "snapshot_id",
        "semantic_coverage",
        "results",
        "unresolved_frontier",
        "empty_candidates",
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

#[test]
fn get_context_bundle_smoke_test_returns_the_wrapped_envelope() {
    let repo = temp_repo("context-smoke");
    let store = Store::open(&repo.db_path()).expect("open store");
    build_active_snapshot_with_one_symbol(&store);
    // `plan_bundle` opens its own `Store` handle from `repo`, not this one,
    // deliberately -- see `codekb_context::plan_bundle`'s module docs.
    drop(store);

    // `build_active_snapshot_with_one_symbol` records `app::Foo`'s
    // definition at `src/app.cpp:1`; a real file has to exist there for
    // `plan_bundle`'s snippet extraction to read anything.
    fs::create_dir_all(repo.path().join("src")).unwrap();
    fs::write(
        repo.path().join("src").join("app.cpp"),
        "int Foo() { return 0; }\n",
    )
    .unwrap();
    let state = DaemonState::open(repo).expect("open daemon state");

    let params = GetContextBundleParams {
        symbol: "Foo".to_owned(),
        purpose: "understand".to_owned(),
        budget: None,
    };
    let value = crate::tools::tool_get_context_bundle(&state, &params).expect("tool call");

    let object = value.as_object().expect("response is a JSON object");
    for key in [
        "snapshot_id",
        "semantic_coverage",
        "results",
        "unresolved_frontier",
        "empty_candidates",
        "truncated",
        "diagnostics",
    ] {
        assert!(object.contains_key(key), "missing envelope key {key:?}");
    }

    let bundle = object["results"]
        .as_object()
        .expect("results is a context bundle object");
    for key in [
        "target",
        "purpose",
        "budget",
        "estimated_tokens",
        "primary",
        "supporting",
        "unresolved",
        "omitted",
        "selection_reasons",
    ] {
        assert!(bundle.contains_key(key), "missing bundle key {key:?}");
    }
    assert_eq!(bundle["purpose"], "understand");
    assert_eq!(bundle["budget"], 12_000);
    let primary = bundle["primary"].as_array().expect("primary is an array");
    assert_eq!(primary.len(), 1);
    assert_eq!(primary[0]["role"], "target_definition");
}

#[test]
fn get_context_bundle_rejects_an_unknown_purpose() {
    let repo = temp_repo("context-bad-purpose");
    let store = Store::open(&repo.db_path()).expect("open store");
    build_active_snapshot_with_one_symbol(&store);
    drop(store);
    let state = DaemonState::open(repo).expect("open daemon state");

    let params = GetContextBundleParams {
        symbol: "Foo".to_owned(),
        purpose: "bogus".to_owned(),
        budget: None,
    };
    let err = crate::tools::tool_get_context_bundle(&state, &params).unwrap_err();
    assert!(matches!(err, McpError::InvalidContextPurpose(_)));
}

/// Phase B'-2 (plan/codekb.md item 17): [`DaemonState::query_service`]
/// returns the cached service while the active snapshot is unchanged, and
/// rebuilds it after a new snapshot is activated -- the core cache-
/// invalidation contract every daemon/stdio tool call relies on.
#[test]
fn query_service_cache_is_invalidated_by_a_new_active_snapshot() {
    let repo = temp_repo("cache-invalidation");
    let store = Store::open(&repo.db_path()).expect("open store");
    build_active_snapshot_with_one_symbol(&store);
    drop(store);
    let state = DaemonState::open(repo).expect("open daemon state");

    let first = state.query_service().expect("first query_service call");
    let second = state.query_service().expect("second query_service call");
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "an unchanged active snapshot must reuse the cached QueryService"
    );

    // Activate a second snapshot the same way `codekb update` would.
    let store = Store::open(&state.repo().db_path()).expect("reopen store");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    store.activate_snapshot(snapshot).expect("activate");
    drop(store);

    let third = state.query_service().expect("third query_service call");
    assert!(
        !std::sync::Arc::ptr_eq(&first, &third),
        "a newly activated snapshot must invalidate the cached QueryService"
    );
    let (_, active) = state.store_and_snapshot().expect("active snapshot");
    assert_eq!(active.0, snapshot.0);
}

/// plan/codekb.md item 29: `tool_semantic_coverage` (the MCP `semantic_
/// coverage` tool, not a `codekb_query::QueryService` response) has its own
/// hand-rolled coverage JSON rather than reusing `codekb_query::Coverage`,
/// so it needs its own regression coverage proving `excluded_target_kinds`
/// is read back from the store and serialized, the same way the CLI's
/// coverage line does.
#[test]
fn semantic_coverage_reports_excluded_target_kinds() {
    let repo = temp_repo("semantic-coverage-excluded-targets");
    let store = Store::open(&repo.db_path()).expect("open store");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .record_excluded_target_kinds(snapshot, &[("test".to_owned(), 4)])
        .expect("record excluded target kinds");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    store.activate_snapshot(snapshot).expect("activate");
    drop(store);

    let state = DaemonState::open(repo).expect("open daemon state");
    let value = crate::tools::tool_semantic_coverage(&state).expect("tool call");

    let excluded = value["excluded_target_kinds"]
        .as_array()
        .expect("excluded_target_kinds is an array");
    assert_eq!(excluded.len(), 1, "excluded_target_kinds: {excluded:#?}");
    assert_eq!(excluded[0]["kind"], "test");
    assert_eq!(excluded[0]["count"], 4);
}
