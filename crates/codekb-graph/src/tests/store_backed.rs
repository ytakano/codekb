//! One end-to-end test through a real `codekb-store` snapshot: ingest a
//! small `FactBatch` (mirroring the pattern used by
//! `codekb-validate/src/tests.rs` and `codekb-normalize/src/tests.rs`),
//! normalize it with `codekb-normalize`, load the resulting
//! [`crate::CallGraph`], and run a two-hop path query end to end, including
//! an unresolved site landing in the frontier.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, EdgeProvenance, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId,
    Language, RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority,
    SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
    Visibility,
};
use codekb_store::{ExtractorRunStatus, Store};

use crate::{CallEdge, EmptyCandidateSite, PathQuery, UnresolvedSite, find_paths, load_call_graph};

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

// --- plan/codekb.md item 43 Stage 6c: `load_call_graph` must reproduce a
// once-per-registration scan's exact output over a shared physical shard,
// including every registration's OWN virtual `call_site`/`evidence` ids and
// `build_context` -- unlike `codekb-logic`'s norm-id-keyed sets, a call
// site's contribution here is genuinely per-registration, so this is an
// equivalence proof over the full per-node edge/unresolved/empty-candidate
// multiset, not just a deduplicated set.

/// The pre-Stage-6c `load_call_graph` algorithm, spelled out directly against
/// the O(synthesized-session) bulk readers Stage 6a guarantees stay
/// byte-identical -- the oracle
/// [`shared_shard_load_call_graph_matches_a_once_per_registration_oracle`]
/// checks the Stage 6c rewrite against.
struct OracleGraph {
    nodes: BTreeSet<u32>,
    forward: HashMap<u32, Vec<CallEdge>>,
    unresolved: HashMap<u32, Vec<UnresolvedSite>>,
    empty_candidates: HashMap<u32, Vec<EmptyCandidateSite>>,
}

#[allow(
    clippy::too_many_lines,
    reason = "test code: one oracle reproducing the full pre-Stage-6c algorithm"
)]
fn oracle_load_call_graph(store: &Store, snapshot: SnapshotId) -> OracleGraph {
    let symbol_to_norm: HashMap<SymbolId, u32> = store
        .all_norm_symbol_map(snapshot)
        .expect("all_norm_symbol_map")
        .into_iter()
        .collect();
    let mut nodes: BTreeSet<u32> = store
        .norm_symbols(snapshot)
        .expect("norm_symbols")
        .iter()
        .map(|s| s.id)
        .collect();

    let call_sites = store.all_call_sites(snapshot).expect("all_call_sites");
    let call_targets = store.all_call_targets(snapshot).expect("all_call_targets");
    let widened_targets = store
        .all_widened_call_targets(snapshot)
        .expect("all_widened_call_targets");
    let effective_completeness: HashMap<CallSiteId, CandidateCompleteness> = store
        .all_effective_completeness(snapshot)
        .expect("all_effective_completeness")
        .into_iter()
        .collect();

    let mut targets_by_site: BTreeMap<CallSiteId, Vec<&CallTargetFact>> = BTreeMap::new();
    for target in &call_targets {
        targets_by_site
            .entry(target.call_site)
            .or_default()
            .push(target);
    }
    let mut widened_by_site: BTreeMap<CallSiteId, Vec<(u32, EdgeProvenance)>> = BTreeMap::new();
    for (call_site, target_norm, provenance) in &widened_targets {
        widened_by_site
            .entry(*call_site)
            .or_default()
            .push((*target_norm, *provenance));
    }

    let mut forward: HashMap<u32, Vec<CallEdge>> = HashMap::new();
    let mut unresolved: HashMap<u32, Vec<UnresolvedSite>> = HashMap::new();
    let mut empty_candidates: HashMap<u32, Vec<EmptyCandidateSite>> = HashMap::new();

    for call_site in &call_sites {
        let caller_norm = *symbol_to_norm
            .get(&call_site.caller)
            .expect("caller is mapped");
        nodes.insert(caller_norm);

        let Resolution::Unresolved(reason) = &call_site.resolution else {
            let site_targets = targets_by_site.get(&call_site.id);
            let site_widened = widened_by_site.get(&call_site.id);

            let Resolution::CandidateSet(base) = &call_site.resolution else {
                for target in site_targets.into_iter().flatten() {
                    let target_norm = *symbol_to_norm
                        .get(&target.target)
                        .expect("target is mapped");
                    nodes.insert(target_norm);
                    forward.entry(caller_norm).or_default().push(CallEdge {
                        caller: caller_norm,
                        target: target_norm,
                        modality: target.modality,
                        completeness: None,
                        call_site: call_site.id,
                        evidence: target.evidence,
                        build_context: call_site.build_context,
                        provenance: EdgeProvenance::Base,
                    });
                }
                continue;
            };
            let completeness = effective_completeness
                .get(&call_site.id)
                .copied()
                .unwrap_or(*base);
            let has_any_target = site_targets.is_some_and(|t| !t.is_empty())
                || site_widened.is_some_and(|w| !w.is_empty());
            if !has_any_target {
                empty_candidates
                    .entry(caller_norm)
                    .or_default()
                    .push(EmptyCandidateSite {
                        call_site: call_site.id,
                        dispatch: call_site.dispatch,
                        completeness,
                        build_context: call_site.build_context,
                        span: call_site.span,
                    });
            }
            for target in site_targets.into_iter().flatten() {
                let target_norm = *symbol_to_norm
                    .get(&target.target)
                    .expect("target is mapped");
                nodes.insert(target_norm);
                forward.entry(caller_norm).or_default().push(CallEdge {
                    caller: caller_norm,
                    target: target_norm,
                    modality: target.modality,
                    completeness: Some(completeness),
                    call_site: call_site.id,
                    evidence: target.evidence,
                    build_context: call_site.build_context,
                    provenance: EdgeProvenance::Base,
                });
            }
            for &(target_norm, provenance) in site_widened.into_iter().flatten() {
                nodes.insert(target_norm);
                forward.entry(caller_norm).or_default().push(CallEdge {
                    caller: caller_norm,
                    target: target_norm,
                    modality: EdgeModality::May,
                    completeness: Some(completeness),
                    call_site: call_site.id,
                    evidence: call_site.evidence,
                    build_context: call_site.build_context,
                    provenance,
                });
            }
            continue;
        };
        unresolved
            .entry(caller_norm)
            .or_default()
            .push(UnresolvedSite {
                call_site: call_site.id,
                reason: reason.clone(),
                build_context: call_site.build_context,
                span: call_site.span,
            });
    }

    OracleGraph {
        nodes,
        forward,
        unresolved,
        empty_candidates,
    }
}

/// Builds and normalizes a shared-shard snapshot exercising every branch
/// [`load_call_graph`] takes: an `Exact` call (`main` -> `helper`), an
/// `Unresolved` function-pointer call site on `helper`, a `CandidateSet` call
/// site on `measure` that widens (via `overrides`) AND degrades (a failed
/// extractor run), and a second, unrelated `CandidateSet` call site on
/// `helper` with no targets at all (a genuine empty candidate set). The one
/// physical shard is registered under TWO build contexts in `dest`
/// (`Store::reuse_session`, mirroring `codekb-store`'s Stage 6a fixture and
/// `codekb-normalize`'s Stage 6b equivalence tests), so every one of these
/// call sites contributes twice -- once per registration, each citing that
/// registration's own virtual `call_site`/`evidence` ids and `build_context`.
const SHARED_SHAPE_AREA: u32 = 0;
const SHARED_CIRCLE_AREA: u32 = 1;
const SHARED_SQUARE_AREA: u32 = 2;
const SHARED_MEASURE: u32 = 3;
const SHARED_MAIN: u32 = 4;
const SHARED_HELPER: u32 = 5;
const SHARED_CS_WIDENING: CallSiteId = CallSiteId(0);
const SHARED_CS_MAIN: CallSiteId = CallSiteId(1);
const SHARED_CS_UNRESOLVED: CallSiteId = CallSiteId(2);
const SHARED_CS_EMPTY: CallSiteId = CallSiteId(3);

#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering every load_call_graph branch"
)]
fn build_shared_shard_call_graph_snapshot(store: &Store) -> SnapshotId {
    let source = store.create_snapshot(1, "test").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-shared-source", "{}")
        .expect("intern source context");
    let file0 = FileId(0);

    let shape_area_key = key("app::Shape::area", 0x1);
    let circle_area_key = key("app::Circle::area", 0x2);
    let square_area_key = key("app::Square::area", 0x3);
    let measure_key = key("app::measure", 0x4);
    let main_key = key("app::main", 0x5);
    let helper_key = key("app::helper", 0x6);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(SHARED_SHAPE_AREA, &shape_area_key, source_context, 0),
            symbol(SHARED_CIRCLE_AREA, &circle_area_key, source_context, 1),
            symbol(SHARED_SQUARE_AREA, &square_area_key, source_context, 2),
            symbol(SHARED_MEASURE, &measure_key, source_context, 3),
            symbol(SHARED_MAIN, &main_key, source_context, 4),
            symbol(SHARED_HELPER, &helper_key, source_context, 5),
        ],
        relations: vec![
            RelationFact {
                subject: SymbolId(SHARED_CIRCLE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHARED_SHAPE_AREA),
                build_context: source_context,
                evidence: EvidenceId(6),
            },
            RelationFact {
                subject: SymbolId(SHARED_SQUARE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHARED_SHAPE_AREA),
                build_context: source_context,
                evidence: EvidenceId(7),
            },
        ],
        call_sites: vec![
            CallSiteFact {
                id: SHARED_CS_WIDENING,
                caller: SymbolId(SHARED_MEASURE),
                span: span(file0, 10),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(SHARED_SHAPE_AREA)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(
                    CandidateCompleteness::CompleteWithinBuildContext,
                ),
                build_context: source_context,
                evidence: EvidenceId(8),
            },
            CallSiteFact {
                id: SHARED_CS_MAIN,
                caller: SymbolId(SHARED_MAIN),
                span: span(file0, 11),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: source_context,
                evidence: EvidenceId(9),
            },
            CallSiteFact {
                id: SHARED_CS_UNRESOLVED,
                caller: SymbolId(SHARED_HELPER),
                span: span(file0, 12),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: source_context,
                evidence: EvidenceId(10),
            },
            CallSiteFact {
                id: SHARED_CS_EMPTY,
                caller: SymbolId(SHARED_HELPER),
                span: span(file0, 13),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: source_context,
                evidence: EvidenceId(11),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: SHARED_CS_WIDENING,
                target: SymbolId(SHARED_CIRCLE_AREA),
                modality: EdgeModality::May,
                evidence: EvidenceId(12),
            },
            CallTargetFact {
                call_site: SHARED_CS_MAIN,
                target: SymbolId(SHARED_HELPER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(13),
            },
        ],
        evidence: (0..=13)
            .map(|id| evidence(id, source_context, file0))
            .collect(),
    };
    store
        .ingest_batch(source, &batch, "1.0.0", Some(1))
        .expect("ingest shared shard into source");

    let dest = store.create_snapshot(1, "test").expect("create dest");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let context_a = store
        .intern_build_context(dest, Language::Cxx, "hash-shared-a", "{}")
        .expect("intern context a");
    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-shared-b", "{}")
        .expect("intern context b");
    store
        .reuse_session(source, source_context, dest, context_a)
        .expect("reuse into context a");
    store
        .reuse_session(source, source_context, dest, context_b)
        .expect("reuse into context b, same physical shard as context a");

    // A failed extractor run anywhere in `dest` degrades every non-partial
    // candidate set to `partial` snapshot-wide (Part 3 of the merge-time
    // candidate widening effort) -- recorded while `dest` is still mutable,
    // exactly like `merge_time_widening_and_degradation_surface_as_a_cross_context_may_edge`.
    store
        .record_extractor_run(
            dest,
            None,
            "test-extractor",
            "1.0.0",
            None,
            ExtractorRunStatus::Failed,
            Some("boom"),
        )
        .expect("record failed run");

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(store, dest).expect("normalize snapshot");
    dest
}

#[test]
fn shared_shard_load_call_graph_matches_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("shared-shard-call-graph");
    let dest = build_shared_shard_call_graph_snapshot(&store);

    let oracle = oracle_load_call_graph(&store, dest);
    let graph = load_call_graph(&store, dest).expect("load call graph");

    assert_eq!(
        graph.nodes().collect::<BTreeSet<_>>(),
        oracle.nodes,
        "node sets must match"
    );

    let mut all_nodes = oracle.nodes.clone();
    all_nodes.extend(graph.nodes());
    for node in all_nodes {
        let mut got: Vec<String> = graph
            .outgoing(node)
            .iter()
            .map(|edge| format!("{edge:?}"))
            .collect();
        got.sort_unstable();
        let mut want: Vec<String> = oracle
            .forward
            .get(&node)
            .into_iter()
            .flatten()
            .map(|edge| format!("{edge:?}"))
            .collect();
        want.sort_unstable();
        assert_eq!(got, want, "forward edges differ at node {node}");

        let mut got_unresolved: Vec<String> = graph
            .unresolved_at(node)
            .iter()
            .map(|site| format!("{site:?}"))
            .collect();
        got_unresolved.sort_unstable();
        let mut want_unresolved: Vec<String> = oracle
            .unresolved
            .get(&node)
            .into_iter()
            .flatten()
            .map(|site| format!("{site:?}"))
            .collect();
        want_unresolved.sort_unstable();
        assert_eq!(
            got_unresolved, want_unresolved,
            "unresolved sites differ at node {node}"
        );

        let mut got_empty: Vec<String> = graph
            .empty_candidates_at(node)
            .iter()
            .map(|site| format!("{site:?}"))
            .collect();
        got_empty.sort_unstable();
        let mut want_empty: Vec<String> = oracle
            .empty_candidates
            .get(&node)
            .into_iter()
            .flatten()
            .map(|site| format!("{site:?}"))
            .collect();
        want_empty.sort_unstable();
        assert_eq!(
            got_empty, want_empty,
            "empty candidate sites differ at node {node}"
        );
    }

    // Sanity check this really exercises a shared physical shard: both
    // registrations' virtual copies of `measure`'s widening call site must
    // both be present, at their own distinct virtual call site ids -- 4
    // physical call sites per registration, so `context_a`'s own copy of
    // `SHARED_CS_WIDENING` (local id 0) is virtual id 0, and `context_b`'s is
    // virtual id 4.
    let measure_norm = store
        .norm_id_of(dest, SymbolId(SHARED_MEASURE))
        .expect("norm_id_of measure")
        .expect("measure is mapped");
    let widening_call_sites: BTreeSet<CallSiteId> = graph
        .outgoing(measure_norm)
        .iter()
        .map(|edge| edge.call_site)
        .collect();
    assert_eq!(
        widening_call_sites,
        BTreeSet::from([CallSiteId(0), CallSiteId(4)]),
        "both registrations' own virtual copies of the shared widening call \
         site must be present, not collapsed into one"
    );
}
