//! Fixtures shared by this crate's route- and diff-level tests, built the
//! same way `codekb-query`'s tests build a snapshot: a
//! [`codekb_store::Store`] plus a hand-built [`FactBatch`], ingested and
//! then normalized through [`normalize_snapshot`].

use std::sync::Arc;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    Resolution, ResolutionFailure, SemanticAuthority, SnapshotId, SnapshotState, SourceSpan,
    StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::{ExtractorRunStatus, Store};

fn temp_store(tag: &str) -> Store {
    let path = std::env::temp_dir().join(format!(
        "codekb-viz-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    Store::open(&path).expect("open store")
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

fn key(path: &str, kind: SymbolKind, fingerprint: u128) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind,
        signature_fingerprint: fingerprint,
    }
}

fn symbol(
    id: u32,
    stable_key: &StableSymbolKey,
    build_context: BuildContextId,
    def_file: FileId,
    def_line: u32,
    evidence_id: u64,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: stable_key.clone(),
        language: stable_key.language,
        kind: stable_key.kind,
        display_name: stable_key.semantic_path.clone(),
        qualified_name: stable_key.semantic_path.clone(),
        definition: Some(span(def_file, def_line)),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence_id),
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

/// A single, activated snapshot for the route-level tests
/// (`plan/codekb.md` Phase 14): `app::Caller` exactly calls
/// `app::Derived::method` (a `Must` edge), which candidate-calls
/// `app::Base::method` via virtual dispatch (a `May` edge, completeness
/// `partial`); `app::PrivateHelper` has one unresolved call (an unknown
/// function-pointer target, the frontier fixture). Two build contexts:
/// `bc0` succeeded, `bc1` failed, so `/api/status` has a partial-coverage
/// story to report.
pub(crate) struct RouteFixture {
    pub(crate) store: Arc<Store>,
    pub(crate) snapshot: SnapshotId,
    pub(crate) caller: u32,
    pub(crate) derived_method: u32,
    pub(crate) base_method: u32,
    pub(crate) private_helper: u32,
}

pub(crate) fn build_route_fixture(tag: &str) -> RouteFixture {
    let store = temp_store(tag);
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
    let file0 = FileId(0);

    const BASE_METHOD: u32 = 0;
    const DERIVED_METHOD: u32 = 1;
    const CALLER: u32 = 2;
    const PRIVATE_HELPER: u32 = 3;

    let base_method_key = key("app::Base::method", SymbolKind::Method, 1);
    let derived_method_key = key("app::Derived::method", SymbolKind::Method, 2);
    let caller_key = key("app::Caller", SymbolKind::Function, 3);
    let private_helper_key = key("app::PrivateHelper", SymbolKind::Function, 4);

    let cs_caller_calls_derived = CallSiteId(0);
    let cs_derived_calls_base = CallSiteId(1);
    let cs_private_helper_unresolved = CallSiteId(2);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(BASE_METHOD, &base_method_key, bc0, file0, 1, 0),
            symbol(DERIVED_METHOD, &derived_method_key, bc0, file0, 2, 1),
            symbol(CALLER, &caller_key, bc0, file0, 3, 2),
            symbol(PRIVATE_HELPER, &private_helper_key, bc0, file0, 4, 3),
        ],
        relations: Vec::new(),
        call_sites: vec![
            CallSiteFact {
                id: cs_caller_calls_derived,
                caller: SymbolId(CALLER),
                span: span(file0, 10),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(4),
            },
            CallSiteFact {
                id: cs_derived_calls_base,
                caller: SymbolId(DERIVED_METHOD),
                span: span(file0, 11),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(BASE_METHOD)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::Partial),
                build_context: bc0,
                evidence: EvidenceId(6),
            },
            CallSiteFact {
                id: cs_private_helper_unresolved,
                caller: SymbolId(PRIVATE_HELPER),
                span: span(file0, 12),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: bc0,
                evidence: EvidenceId(8),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: cs_caller_calls_derived,
                target: SymbolId(DERIVED_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(5),
            },
            CallTargetFact {
                call_site: cs_derived_calls_base,
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::May,
                evidence: EvidenceId(7),
            },
        ],
        evidence: (0..=8).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .record_extractor_run(
            snapshot,
            Some(bc0),
            "clang-driver",
            "1.0.0",
            None,
            ExtractorRunStatus::Succeeded,
            None,
        )
        .expect("record bc0 run");
    store
        .record_extractor_run(
            snapshot,
            Some(bc1),
            "clang-driver",
            "1.0.0",
            None,
            ExtractorRunStatus::Failed,
            Some("boom"),
        )
        .expect("record bc1 run");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    store.activate_snapshot(snapshot).expect("activate");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };

    RouteFixture {
        caller: norm_of(CALLER),
        derived_method: norm_of(DERIVED_METHOD),
        base_method: norm_of(BASE_METHOD),
        private_helper: norm_of(PRIVATE_HELPER),
        store: Arc::new(store),
        snapshot,
    }
}

/// Two related, non-activated snapshots for the `/api/diff` tests
/// (`plan/codekb.md` Phase 14 "Snapshot diff categories"), sharing one
/// [`Store`]:
///
/// * `app::Old` exists only in `from`; `app::New` exists only in `to`
///   (added/removed symbols).
/// * `app::Bravo` is defined at line 10 in `from`, line 20 in `to`
///   (changed definition).
/// * `app::Alpha` exactly calls `app::Bravo` in `from`, and
///   `app::Charlie` in `to` (changed exact call targets).
/// * `app::Flaky` has one unresolved call site in `from` and none in `to`
///   (a resolved former unknown).
/// * `app::Fresh` has no unresolved call sites in `from` and one in `to`
///   (a new unresolved site).
pub(crate) struct DiffFixtures {
    pub(crate) store: Store,
    pub(crate) from: SnapshotId,
    pub(crate) to: SnapshotId,
}

pub(crate) fn build_diff_fixtures(tag: &str) -> DiffFixtures {
    let store = temp_store(tag);
    let from = build_diff_snapshot(&store, true);
    let to = build_diff_snapshot(&store, false);
    DiffFixtures { store, from, to }
}

fn build_diff_snapshot(store: &Store, is_from: bool) -> SnapshotId {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash", "{}")
        .expect("intern bc0");
    let file0 = FileId(0);

    const ALPHA: u32 = 0;
    const BRAVO: u32 = 1;
    const CHARLIE: u32 = 2;
    const FLAKY: u32 = 3;
    const FRESH: u32 = 4;
    const ONLY_IN_THIS_SNAPSHOT: u32 = 5;

    let alpha_key = key("app::Alpha", SymbolKind::Function, 1);
    let bravo_key = key("app::Bravo", SymbolKind::Function, 2);
    let charlie_key = key("app::Charlie", SymbolKind::Function, 3);
    let flaky_key = key("app::Flaky", SymbolKind::Function, 4);
    let fresh_key = key("app::Fresh", SymbolKind::Function, 5);
    let only_key = if is_from {
        key("app::Old", SymbolKind::Function, 6)
    } else {
        key("app::New", SymbolKind::Function, 7)
    };
    let bravo_line = if is_from { 10 } else { 20 };
    let alpha_target = if is_from { BRAVO } else { CHARLIE };

    let cs_alpha_calls = CallSiteId(0);
    // `cs_flaky_unresolved` and `cs_fresh_unresolved` are mutually exclusive
    // within one generation's batch (`is_from` picks exactly one below), so
    // they safely share id 1 -- each generation's own `call_sites` shard
    // must still be dense (`plan/codekb.md`'s O-3 shard-sharing redesign),
    // and only one of the two is ever actually pushed.
    let cs_flaky_unresolved = CallSiteId(1);
    let cs_fresh_unresolved = CallSiteId(1);

    let symbols = vec![
        symbol(ALPHA, &alpha_key, bc0, file0, 1, 0),
        symbol(BRAVO, &bravo_key, bc0, file0, bravo_line, 1),
        symbol(CHARLIE, &charlie_key, bc0, file0, 3, 2),
        symbol(FLAKY, &flaky_key, bc0, file0, 4, 3),
        symbol(FRESH, &fresh_key, bc0, file0, 5, 4),
        symbol(ONLY_IN_THIS_SNAPSHOT, &only_key, bc0, file0, 6, 5),
    ];

    let mut call_sites = vec![CallSiteFact {
        id: cs_alpha_calls,
        caller: SymbolId(ALPHA),
        span: span(file0, 30),
        dispatch: DispatchKind::Direct,
        declared_target: None,
        receiver_type: None,
        resolution: Resolution::Exact,
        build_context: bc0,
        evidence: EvidenceId(10),
    }];
    let call_targets = vec![CallTargetFact {
        call_site: cs_alpha_calls,
        target: SymbolId(alpha_target),
        modality: EdgeModality::Must,
        evidence: EvidenceId(11),
    }];

    if is_from {
        call_sites.push(CallSiteFact {
            id: cs_flaky_unresolved,
            caller: SymbolId(FLAKY),
            span: span(file0, 40),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: bc0,
            evidence: EvidenceId(12),
        });
    } else {
        call_sites.push(CallSiteFact {
            id: cs_fresh_unresolved,
            caller: SymbolId(FRESH),
            span: span(file0, 50),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: bc0,
            evidence: EvidenceId(13),
        });
    }

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols,
        relations: Vec::new(),
        call_sites,
        call_targets,
        evidence: (0..=13).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .record_extractor_run(
            snapshot,
            Some(bc0),
            "clang-driver",
            "1.0.0",
            None,
            ExtractorRunStatus::Succeeded,
            None,
        )
        .expect("record bc0 run");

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
    // Deliberately left `Ready`, not activated: `/api/diff` must work on
    // non-active snapshots (plan/codekb.md Phase 14 design note).

    snapshot
}
