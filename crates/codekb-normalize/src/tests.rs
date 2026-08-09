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
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, EdgeProvenance, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId,
    Language, RelationFact, RelationKind, Resolution, SemanticAuthority, SnapshotId, SnapshotState,
    SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::{ExtractorRunStatus, Store, StoreError};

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

// --- Part 3: merge-time candidate-set widening
// (`widened_call_targets`/`effective_completeness`).
//
// Scenario shared by every test below: a virtual method `app::Shape::area`
// is overridden by both `app::Circle::area` and `app::Square::area`
// (`overrides` relations), and `app::measure` has one `candidate_set` call
// site (`declared_target = Shape::area`) whose own `call_target` rows name
// only whichever of the two overriders `include_square_target` says were
// visible to the extractor -- modeling a call site whose own build context
// only ever saw one override, with the other coming from elsewhere in the
// snapshot (a different build context, in production; here, simply a
// `call_target` row this scenario chooses not to include).

const SHAPE_AREA: u32 = 0;
const CIRCLE_AREA: u32 = 1;
const SQUARE_AREA: u32 = 2;
const MEASURE: u32 = 3;
const WIDENING_CALL_SITE: CallSiteId = CallSiteId(0);

fn widening_scenario_batch(
    bc: BuildContextId,
    include_square_target: bool,
    completeness: CandidateCompleteness,
) -> FactBatch {
    let shape_area_key = sample_key("app::Shape::area", SymbolKind::Method, 0x9001);
    let circle_area_key = sample_key("app::Circle::area", SymbolKind::Method, 0x9002);
    let square_area_key = sample_key("app::Square::area", SymbolKind::Method, 0x9003);
    let measure_key = sample_key("app::measure", SymbolKind::Function, 0x9004);

    let mut call_targets = vec![CallTargetFact {
        call_site: WIDENING_CALL_SITE,
        target: SymbolId(CIRCLE_AREA),
        modality: EdgeModality::May,
        evidence: EvidenceId(20),
    }];
    if include_square_target {
        call_targets.push(CallTargetFact {
            call_site: WIDENING_CALL_SITE,
            target: SymbolId(SQUARE_AREA),
            modality: EdgeModality::May,
            evidence: EvidenceId(21),
        });
    }

    FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![
            sample_symbol(SHAPE_AREA, &shape_area_key, bc, 10, false),
            sample_symbol(CIRCLE_AREA, &circle_area_key, bc, 11, true),
            sample_symbol(SQUARE_AREA, &square_area_key, bc, 12, true),
            sample_symbol(MEASURE, &measure_key, bc, 13, true),
        ],
        relations: vec![
            RelationFact {
                subject: SymbolId(CIRCLE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(14),
            },
            RelationFact {
                subject: SymbolId(SQUARE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(15),
            },
        ],
        call_sites: vec![CallSiteFact {
            id: WIDENING_CALL_SITE,
            caller: SymbolId(MEASURE),
            span: sample_span(),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(SHAPE_AREA)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(completeness),
            build_context: bc,
            evidence: EvidenceId(16),
        }],
        call_targets,
        evidence: vec![
            sample_evidence(10, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(11, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(12, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(13, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(14, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(15, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(16, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(20, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(21, bc, SemanticAuthority::CompilerResolved),
        ],
    }
}

/// Walks a fresh snapshot through the real lifecycle and ingests
/// [`widening_scenario_batch`], optionally recording one extractor run with
/// `run_status` against the interned build context (so degradation has
/// something to react to), and advances to `Normalizing`. Returns the
/// snapshot id and the build context.
fn build_widening_snapshot(
    store: &Store,
    include_square_target: bool,
    completeness: CandidateCompleteness,
    run_status: Option<ExtractorRunStatus>,
) -> SnapshotId {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-widening", "{}")
        .expect("intern build context");

    let batch = widening_scenario_batch(bc, include_square_target, completeness);
    store.ingest_batch(snapshot, &batch).expect("ingest batch");

    if let Some(status) = run_status {
        store
            .record_extractor_run(
                snapshot,
                Some(bc),
                "test-extractor",
                "1.0.0",
                None,
                status,
                None,
            )
            .expect("record extractor run");
    }

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    snapshot
}

#[test]
fn widening_adds_a_cross_context_override_the_call_sites_own_targets_missed() {
    let (store, _path) = temp_store("widen-delta");
    let snapshot = build_widening_snapshot(
        &store,
        false,
        CandidateCompleteness::CompleteWithinBuildContext,
        None,
    );

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.widened_call_sites, 1);
    assert_eq!(stats.widened_targets, 1);
    assert_eq!(stats.widening_corrupt_declared_targets, 0);
    assert_eq!(stats.degraded_call_sites, 0);

    let square_norm = store
        .norm_id_of(snapshot, SymbolId(SQUARE_AREA))
        .expect("norm_id_of square")
        .expect("square is mapped");
    assert_eq!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets"),
        vec![(
            WIDENING_CALL_SITE,
            square_norm,
            EdgeProvenance::CrossContext
        )]
    );
    assert!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness")
            .is_empty(),
        "no extractor run failed, so nothing degrades"
    );
}

#[test]
fn widening_is_a_no_op_when_every_known_override_is_already_a_base_target() {
    let (store, _path) = temp_store("widen-noop");
    let snapshot = build_widening_snapshot(
        &store,
        true,
        CandidateCompleteness::CompleteWithinBuildContext,
        None,
    );

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.widened_call_sites, 0);
    assert_eq!(stats.widened_targets, 0);
    assert!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets")
            .is_empty()
    );
}

#[test]
fn degradation_only_fires_when_an_extractor_run_failed() {
    let (store, _path) = temp_store("degrade-only-on-failure");
    let snapshot = build_widening_snapshot(
        &store,
        true,
        CandidateCompleteness::CompleteWithinBuildContext,
        Some(ExtractorRunStatus::Succeeded),
    );

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.degraded_call_sites, 0);
    assert!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness")
            .is_empty()
    );
}

#[test]
fn degradation_demotes_a_non_partial_candidate_set_to_partial_when_a_run_failed() {
    let (store, _path) = temp_store("degrade-on-failure");
    let snapshot = build_widening_snapshot(
        &store,
        true,
        CandidateCompleteness::CompleteWithinBuildContext,
        Some(ExtractorRunStatus::Failed),
    );

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.degraded_call_sites, 1);
    assert_eq!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness"),
        vec![(WIDENING_CALL_SITE, CandidateCompleteness::Partial)]
    );
}

#[test]
fn degradation_leaves_an_already_partial_candidate_set_unrecorded() {
    let (store, _path) = temp_store("degrade-already-partial");
    let snapshot = build_widening_snapshot(
        &store,
        true,
        CandidateCompleteness::Partial,
        Some(ExtractorRunStatus::TimedOut),
    );

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    // Already `partial`: no change, so nothing is written (absence means
    // "inherit the base value", which already is `partial`).
    assert_eq!(stats.degraded_call_sites, 0);
    assert!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness")
            .is_empty()
    );
}

#[test]
fn widening_skips_and_counts_a_declared_target_with_no_norm_mapping() {
    let (store, _path) = temp_store("widen-corrupt-declared-target");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-corrupt", "{}")
        .expect("intern build context");

    // `declared_target` names `SymbolId(999)`, which is never ingested as a
    // symbol (a dangling reference `call_sites`' schema does not forbid at
    // the storage layer -- `codekb-validate`'s `call_site_caller_exists`
    // rule is what catches this in a real pipeline run). Widening must skip
    // it (count it, not panic or error) rather than treat a missing
    // mapping as "no override chain".
    let measure_key = sample_key("app::measure", SymbolKind::Function, 0x9101);
    let batch = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![sample_symbol(MEASURE, &measure_key, bc, 30, true)],
        relations: Vec::new(),
        call_sites: vec![CallSiteFact {
            id: WIDENING_CALL_SITE,
            caller: SymbolId(MEASURE),
            span: sample_span(),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(999)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: bc,
            evidence: EvidenceId(31),
        }],
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(30, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(31, bc, SemanticAuthority::CompilerResolved),
        ],
    };
    store.ingest_batch(snapshot, &batch).expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let stats = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.widening_corrupt_declared_targets, 1);
    assert_eq!(stats.widened_call_sites, 0);
    assert!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets")
            .is_empty()
    );
}

#[test]
fn widening_and_degradation_are_deterministic_across_identically_built_snapshots() {
    let (store, _path) = temp_store("widen-determinism");
    let snapshot_a = build_widening_snapshot(
        &store,
        false,
        CandidateCompleteness::CompleteWithinBuildContext,
        Some(ExtractorRunStatus::Failed),
    );
    let snapshot_b = build_widening_snapshot(
        &store,
        false,
        CandidateCompleteness::CompleteWithinBuildContext,
        Some(ExtractorRunStatus::Failed),
    );

    let stats_a = normalize_snapshot(&store, snapshot_a).expect("normalize a");
    let stats_b = normalize_snapshot(&store, snapshot_b).expect("normalize b");
    assert_eq!(stats_a, stats_b);

    let widened_a = store
        .all_widened_call_targets(snapshot_a)
        .expect("all_widened_call_targets a");
    let widened_b = store
        .all_widened_call_targets(snapshot_b)
        .expect("all_widened_call_targets b");
    assert_eq!(widened_a, widened_b);
    assert_eq!(
        widened_a.len(),
        1,
        "square must widen in via the overrides chain"
    );

    let effective_a = store
        .all_effective_completeness(snapshot_a)
        .expect("all_effective_completeness a");
    let effective_b = store
        .all_effective_completeness(snapshot_b)
        .expect("all_effective_completeness b");
    assert_eq!(effective_a, effective_b);
    assert_eq!(
        effective_a,
        vec![(WIDENING_CALL_SITE, CandidateCompleteness::Partial)]
    );
}
