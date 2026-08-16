//! Tests for [`crate::load_call_graph_cached`]'s on-disk cache
//! (plan/codekb.md item 18, Phase C-1): a hit round-trips the exact same
//! graph [`crate::load_call_graph`] would build, and a corrupt file or a
//! header naming the wrong snapshot both fall back to a correct rebuild
//! rather than erroring.

use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, Resolution, SemanticAuthority,
    SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
    Visibility,
};
use codekb_store::Store;

use crate::{load_call_graph, load_call_graph_cached};

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-graph-cache-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    (store, path)
}

fn temp_cache_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-graph-cache-test-{tag}-{}-cache",
        std::process::id()
    ));
    if std::fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    dir
}

fn span(file: FileId, line: u32) -> SourceSpan {
    SourceSpan {
        file,
        start_line: line,
        start_col: 1,
        end_line: line,
        end_col: 2,
    }
}

fn key(path: &str, fingerprint: u128) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind: SymbolKind::Function,
        signature_fingerprint: fingerprint,
    }
}

fn evidence(id: u64, build_context: BuildContextId, file: FileId) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(span(file, 1)),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

fn symbol(
    id: u32,
    stable_key: &StableSymbolKey,
    build_context: BuildContextId,
    evidence_id: u64,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: stable_key.clone(),
        language: stable_key.language,
        kind: stable_key.kind,
        display_name: stable_key.semantic_path.clone(),
        qualified_name: stable_key.semantic_path.clone(),
        definition: None,
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence_id),
    }
}

/// Builds a tiny `main -> helper` snapshot (one build context, one exact
/// call site/target) through a real store and normalizes it, returning the
/// store and the resulting snapshot id.
fn build_snapshot(tag: &str) -> (Store, PathBuf, SnapshotId) {
    let (store, path) = temp_store(tag);
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let main_key = key("app::main", 0x1);
    let helper_key = key("app::helper", 0x2);
    let file0 = FileId(0);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol(0, &main_key, bc0, 0), symbol(1, &helper_key, bc0, 1)],
        relations: Vec::new(),
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(file0, 10),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context: bc0,
            evidence: EvidenceId(10),
        }],
        call_targets: vec![CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(1),
            modality: EdgeModality::Must,
            evidence: EvidenceId(11),
        }],
        evidence: (0..=11).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    (store, path, snapshot)
}

/// A cache miss builds the graph and writes it back; a second call with the
/// same cache dir must read back exactly the same graph (via `CallGraph`'s
/// derived `PartialEq`) without needing to touch the store again -- checked
/// indirectly by asserting the two graphs are equal to `load_call_graph`'s
/// direct result.
#[test]
fn second_call_returns_the_same_graph_from_the_cache() {
    let (store, _db_path, snapshot) = build_snapshot("hit");
    let cache_dir = temp_cache_dir("hit");

    let direct = load_call_graph(&store, snapshot).expect("direct load");

    let first = load_call_graph_cached(&store, snapshot, Some(&cache_dir)).expect("first load");
    assert_eq!(
        first, direct,
        "a cache miss must still return the right graph"
    );

    let cache_file = cache_dir.join(format!("graph-{}.rmp", snapshot.0));
    assert!(
        cache_file.is_file(),
        "a miss must write the cache file back"
    );

    let second = load_call_graph_cached(&store, snapshot, Some(&cache_dir)).expect("second load");
    assert_eq!(
        second, direct,
        "a cache hit must return the same graph as a direct load"
    );
}

/// A corrupted cache file (valid path, garbage bytes) must be treated as a
/// miss: `load_call_graph_cached` still succeeds and returns the correct
/// graph, rebuilding from the store instead of propagating the decode
/// error.
#[test]
fn corrupted_cache_file_falls_back_to_a_correct_rebuild() {
    let (store, _db_path, snapshot) = build_snapshot("corrupt");
    let cache_dir = temp_cache_dir("corrupt");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");
    let cache_file = cache_dir.join(format!("graph-{}.rmp", snapshot.0));
    std::fs::write(&cache_file, b"not a valid rmp-serde payload at all")
        .expect("write garbage cache file");

    let direct = load_call_graph(&store, snapshot).expect("direct load");
    let loaded =
        load_call_graph_cached(&store, snapshot, Some(&cache_dir)).expect("cached load falls back");
    assert_eq!(
        loaded, direct,
        "a corrupt cache must fall back to a correct rebuild"
    );
}

/// A cache file that decodes fine but names a different snapshot id must
/// also be treated as a miss -- e.g. a stale file left over after a
/// snapshot was replaced.
#[test]
fn wrong_snapshot_id_in_cache_file_falls_back_to_a_correct_rebuild() {
    let (store, _db_path, snapshot) = build_snapshot("wrong-snapshot");
    let cache_dir = temp_cache_dir("wrong-snapshot");

    // Populate the cache under a different snapshot (a second, empty one in
    // the same store -- it must exist, since the cached load reads its
    // metadata fingerprint first), then copy its bytes to the file name the
    // real snapshot expects: the file decodes fine, but its header's
    // `snapshot` field will not match.
    let other_snapshot = store
        .create_snapshot(1, "test")
        .expect("create second snapshot");
    load_call_graph_cached(&store, other_snapshot, Some(&cache_dir))
        .expect("populate cache for a different snapshot id");
    let other_cache_file = cache_dir.join(format!("graph-{}.rmp", other_snapshot.0));
    let bytes = std::fs::read(&other_cache_file).expect("read other snapshot's cache file");
    let cache_file = cache_dir.join(format!("graph-{}.rmp", snapshot.0));
    std::fs::write(&cache_file, bytes).expect("plant mismatched cache file");

    let direct = load_call_graph(&store, snapshot).expect("direct load");
    let loaded = load_call_graph_cached(&store, snapshot, Some(&cache_dir))
        .expect("cached load falls back on snapshot mismatch");
    assert_eq!(
        loaded, direct,
        "a snapshot-id mismatch must fall back to a correct rebuild"
    );
}

/// plan/codekb.md item 41: snapshot ids are plain `INTEGER PRIMARY KEY`s
/// that SQLite reissues once the highest row is deleted, so "same id" does
/// not mean "same snapshot". Observed live on the self repo: an
/// `update --full` whose garbage collection freed the previous snapshot's
/// id reissued it to the new snapshot, and the cached call graph -- keyed
/// only by that numeric id -- silently answered `query callers` from the
/// PREVIOUS snapshot's facts. The `created_at` fingerprint in the cache
/// header is what breaks the collision; this test reproduces the full
/// GC-then-reissue cycle and asserts the stale cache is rejected.
#[test]
fn a_gc_reissued_snapshot_id_does_not_serve_the_previous_snapshots_graph() {
    let (store, _db_path, first) = build_snapshot("reissued-id");
    let cache_dir = temp_cache_dir("reissued-id");

    // Populate the cache for the first snapshot: one edge, main -> helper.
    let first_graph = load_call_graph_cached(&store, first, Some(&cache_dir))
        .expect("populate cache for the first snapshot");
    assert!(
        first_graph.nodes().next().is_some(),
        "the first snapshot's graph must have the fixture's call nodes"
    );

    // Retire and garbage-collect it, freeing its id for reissue.
    store
        .advance_snapshot(first, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(first, SnapshotState::Ready)
        .expect("validating -> ready");
    store
        .advance_snapshot(first, SnapshotState::GarbageCollectable)
        .expect("ready -> garbage-collectable");
    store.collect_garbage().expect("collect garbage");

    // A new snapshot now reuses the freed numeric id (SQLite reissues the
    // highest deleted INTEGER PRIMARY KEY). The test's whole premise is
    // that collision, so assert it actually happened.
    let second = store
        .create_snapshot(1, "test")
        .expect("create the reissuing snapshot");
    assert_eq!(
        second.0, first.0,
        "the second snapshot must reuse the garbage-collected id for this \
         test to exercise the collision at all"
    );

    // Give it a DIFFERENT shape: one symbol, no calls at all.
    store
        .advance_snapshot(second, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(second, Language::Cxx, "hash-b", "{}")
        .expect("intern build context");
    let lone_key = key("app::lone", 0x9);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/lone.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol(0, &lone_key, bc0, 0)],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![evidence(0, bc0, FileId(0))],
    };
    store
        .ingest_batch(second, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(second, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, second).expect("normalize snapshot");

    let direct = load_call_graph(&store, second).expect("direct load");
    assert_ne!(
        direct, first_graph,
        "the two snapshots' graphs must differ, or this test cannot tell a \
         stale cache hit from a correct rebuild"
    );
    let loaded = load_call_graph_cached(&store, second, Some(&cache_dir))
        .expect("cached load with a reissued id");
    assert_eq!(
        loaded, direct,
        "a reissued snapshot id must not serve the previous snapshot's \
         cached graph"
    );
}

/// `cache_dir: None` must be exactly [`load_call_graph`] -- no file is
/// created, and the result matches a direct call.
#[test]
fn no_cache_dir_behaves_exactly_like_load_call_graph() {
    let (store, _db_path, snapshot) = build_snapshot("no-cache");
    let direct = load_call_graph(&store, snapshot).expect("direct load");
    let loaded = load_call_graph_cached(&store, snapshot, None).expect("cached load, no cache dir");
    assert_eq!(loaded, direct);
}
