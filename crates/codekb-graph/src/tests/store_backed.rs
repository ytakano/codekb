//! One end-to-end test through a real `codekb-store` snapshot: ingest a
//! small `FactBatch` (mirroring the pattern used by
//! `codekb-validate/src/tests.rs` and `codekb-normalize/src/tests.rs`),
//! normalize it with `codekb-normalize`, load the resulting
//! [`crate::CallGraph`], and run a two-hop path query end to end, including
//! an unresolved site landing in the frontier.

use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, EdgeProvenance, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId,
    Language, RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::{ExtractorRunStatus, Store};

use crate::{PathQuery, find_paths, load_call_graph};

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-graph-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    (store, path)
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

/// Builds and loads a two-hop call graph (`main -> helper1 -> helper2`, both
/// `Exact`) through a real store, with an unresolved call site
/// (`UnknownFunctionPointerTarget`) also attributed to `helper1`, and runs a
/// `main -> helper2` path query against it end to end.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering ingest, normalize, load, and query"
)]
fn end_to_end_snapshot_to_call_graph_to_path_query() {
    let (store, _path) = temp_store("end-to-end");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let main_key = key("app::main", 0x1);
    let helper1_key = key("app::helper1", 0x2);
    let helper2_key = key("app::helper2", 0x3);
    let file0 = FileId(0);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(0, &main_key, bc0, 0),
            symbol(1, &helper1_key, bc0, 1),
            symbol(2, &helper2_key, bc0, 2),
        ],
        relations: Vec::new(),
        call_sites: vec![
            CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(file0, 10),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(10),
            },
            CallSiteFact {
                id: CallSiteId(1),
                caller: SymbolId(1),
                span: span(file0, 11),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(11),
            },
            CallSiteFact {
                id: CallSiteId(2),
                caller: SymbolId(1),
                span: span(file0, 12),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: bc0,
                evidence: EvidenceId(12),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(1),
                modality: EdgeModality::Must,
                evidence: EvidenceId(13),
            },
            CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(2),
                modality: EdgeModality::Must,
                evidence: EvidenceId(14),
            },
        ],
        evidence: (0..=14).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_main = store
        .norm_id_of(snapshot, SymbolId(0))
        .expect("norm_id_of main")
        .expect("main is mapped");
    let norm_helper1 = store
        .norm_id_of(snapshot, SymbolId(1))
        .expect("norm_id_of helper1")
        .expect("helper1 is mapped");
    let norm_helper2 = store
        .norm_id_of(snapshot, SymbolId(2))
        .expect("norm_id_of helper2")
        .expect("helper2 is mapped");

    let graph = load_call_graph(&store, snapshot).expect("load call graph");

    let query = PathQuery {
        from: norm_main,
        to: norm_helper2,
        build_contexts: None,
        include_candidates: true,
        require_candidate_completeness: None,
        max_depth: 2,
        max_paths: 10,
        deadline: None,
    };
    let result = find_paths(&graph, &query);

    assert!(!result.truncated);
    assert_eq!(result.paths.len(), 1, "{:?}", result.paths);
    let path = &result.paths[0];
    assert_eq!(path.modality, EdgeModality::Must);
    assert_eq!(
        path.edges.iter().map(|e| e.target).collect::<Vec<_>>(),
        vec![norm_helper1, norm_helper2]
    );

    // `helper1` sits on the found path and carries the unresolved
    // function-pointer call site, so it must appear on the frontier exactly
    // once.
    assert_eq!(result.unresolved_frontier.len(), 1);
    let frontier_site = &result.unresolved_frontier[0];
    assert_eq!(frontier_site.call_site, CallSiteId(2));
    assert_eq!(
        frontier_site.reason,
        ResolutionFailure::UnknownFunctionPointerTarget
    );
    assert_eq!(frontier_site.build_context, bc0);
}

/// Builds and loads a two-node call graph (`main -> helper1`, `Must`)
/// through a real store, with `helper1` also carrying a `CandidateSet` call
/// site whose declared target has zero `call_target` rows -- a legitimate
/// empty candidate set (docs/semantic-model.md section 3.1), not an
/// unresolved call site. Asserts `load_call_graph` files it in the
/// empty-candidate side table, not the unresolved one, and that
/// [`find_paths`] surfaces it via `empty_candidate_frontier` while leaving
/// `unresolved_frontier` empty.
#[test]
fn empty_candidate_set_call_site_is_recorded_separately_from_unresolved() {
    let (store, _path) = temp_store("empty-candidate");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let main_key = key("app::main", 0x1);
    let helper1_key = key("app::helper1", 0x2);
    let base_method_key = key("app::Base::method", 0x3);
    let file0 = FileId(0);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(0, &main_key, bc0, 0),
            symbol(1, &helper1_key, bc0, 1),
            symbol(2, &base_method_key, bc0, 2),
        ],
        relations: Vec::new(),
        call_sites: vec![
            CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(file0, 10),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(10),
            },
            CallSiteFact {
                id: CallSiteId(1),
                caller: SymbolId(1),
                span: span(file0, 11),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(2)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: bc0,
                evidence: EvidenceId(11),
            },
        ],
        call_targets: vec![CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(1),
            modality: EdgeModality::Must,
            evidence: EvidenceId(12),
        }],
        evidence: (0..=12).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_main = store
        .norm_id_of(snapshot, SymbolId(0))
        .expect("norm_id_of main")
        .expect("main is mapped");
    let norm_helper1 = store
        .norm_id_of(snapshot, SymbolId(1))
        .expect("norm_id_of helper1")
        .expect("helper1 is mapped");

    let graph = load_call_graph(&store, snapshot).expect("load call graph");

    let query = PathQuery {
        from: norm_main,
        to: norm_helper1,
        build_contexts: None,
        include_candidates: true,
        require_candidate_completeness: None,
        max_depth: 2,
        max_paths: 10,
        deadline: None,
    };
    let result = find_paths(&graph, &query);

    assert!(!result.truncated);
    assert_eq!(result.paths.len(), 1, "{:?}", result.paths);
    assert!(
        result.unresolved_frontier.is_empty(),
        "an empty candidate set is not a resolution failure: {:?}",
        result.unresolved_frontier
    );
    assert_eq!(result.empty_candidate_frontier.len(), 1);
    let site = &result.empty_candidate_frontier[0];
    assert_eq!(site.call_site, CallSiteId(1));
    assert_eq!(site.dispatch, DispatchKind::CxxVirtual);
    assert_eq!(site.completeness, CandidateCompleteness::RepositoryLocal);
    assert_eq!(site.build_context, bc0);
}

/// End-to-end Part 3 test: a virtual call site (`app::measure`, declared
/// target `app::Shape::area`) whose own `call_target` rows name only
/// `app::Circle::area`, while `app::Square::area` also overrides
/// `app::Shape::area` (an `overrides` relation the same build context
/// already carries -- standing in for "a different build context knows
/// about `Square`", the scenario merge-time widening backfills). A failed
/// extractor run is also recorded, so the base `CompleteWithinBuildContext`
/// completeness must degrade to `partial` throughout. Asserts
/// [`load_call_graph`] surfaces both effects together: a `CrossContext` may
/// edge to `Square::area` with effective (`partial`) completeness, citing
/// the call site's own evidence -- and that the pre-existing `Base` edge to
/// `Circle::area` picks up the same effective completeness.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering ingest, normalize, load, and query"
)]
fn merge_time_widening_and_degradation_surface_as_a_cross_context_may_edge() {
    const SHAPE_AREA: u32 = 0;
    const CIRCLE_AREA: u32 = 1;
    const SQUARE_AREA: u32 = 2;
    const MEASURE: u32 = 3;
    const CS0: CallSiteId = CallSiteId(0);

    let (store, _path) = temp_store("widening-load-call-graph");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let shape_area_key = key("app::Shape::area", 0x1);
    let circle_area_key = key("app::Circle::area", 0x2);
    let square_area_key = key("app::Square::area", 0x3);
    let measure_key = key("app::measure", 0x4);
    let file0 = FileId(0);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(SHAPE_AREA, &shape_area_key, bc0, 0),
            symbol(CIRCLE_AREA, &circle_area_key, bc0, 1),
            symbol(SQUARE_AREA, &square_area_key, bc0, 2),
            symbol(MEASURE, &measure_key, bc0, 3),
        ],
        relations: vec![
            RelationFact {
                subject: SymbolId(CIRCLE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc0,
                evidence: EvidenceId(4),
            },
            RelationFact {
                subject: SymbolId(SQUARE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc0,
                evidence: EvidenceId(5),
            },
        ],
        call_sites: vec![CallSiteFact {
            id: CS0,
            caller: SymbolId(MEASURE),
            span: span(file0, 10),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(SHAPE_AREA)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::CompleteWithinBuildContext),
            build_context: bc0,
            evidence: EvidenceId(6),
        }],
        call_targets: vec![CallTargetFact {
            call_site: CS0,
            target: SymbolId(CIRCLE_AREA),
            modality: EdgeModality::May,
            evidence: EvidenceId(7),
        }],
        evidence: (0..=7).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    // A failed extractor run anywhere in the snapshot degrades every
    // non-partial candidate set to `partial` (coarse, snapshot-wide; Part 3
    // of the merge-time candidate widening effort).
    store
        .record_extractor_run(
            snapshot,
            Some(bc0),
            "test-extractor",
            "1.0.0",
            None,
            ExtractorRunStatus::Failed,
            Some("boom"),
        )
        .expect("record failed run");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .expect("mapped")
    };
    let measure_norm = norm_of(MEASURE);
    let square_norm = norm_of(SQUARE_AREA);
    let circle_norm = norm_of(CIRCLE_AREA);

    let graph = load_call_graph(&store, snapshot).expect("load call graph");

    let callees = crate::callees_of(&graph, measure_norm, true);
    let widened = callees
        .iter()
        .find(|edge| edge.target == square_norm)
        .expect("widened edge to Square::area");
    assert_eq!(widened.provenance, EdgeProvenance::CrossContext);
    assert_eq!(widened.modality, EdgeModality::May);
    assert_eq!(
        widened.completeness,
        Some(CandidateCompleteness::Partial),
        "the failed run degrades the base completeness"
    );
    assert_eq!(widened.call_site, CS0);
    assert_eq!(
        widened.evidence,
        EvidenceId(6),
        "a widened edge cites the owning call site's own evidence"
    );

    let base = callees
        .iter()
        .find(|edge| edge.target == circle_norm)
        .expect("base edge to Circle::area");
    assert_eq!(base.provenance, EdgeProvenance::Base);
    assert_eq!(
        base.completeness,
        Some(CandidateCompleteness::Partial),
        "effective completeness applies to base edges too"
    );
}
