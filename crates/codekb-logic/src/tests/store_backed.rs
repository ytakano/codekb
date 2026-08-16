//! One end-to-end test through a real `codekb-store` snapshot: ingest a
//! small `FactBatch` (mirroring the pattern used by `codekb-graph`'s
//! `store_backed` test and `codekb-validate`/`codekb-normalize`'s own
//! tests), normalize it, run [`crate::load_inputs`], and check
//! [`crate::change_impact`] end to end.
//!
//! Scenario: `Base::method` is overridden by `Derived::method`.
//! `PrivateHelper` calls `Base::method` directly (exact); `Caller` calls
//! `Derived::method` directly (exact). Changing `Base::method` must:
//!
//! * definitely affect `Base::method` itself (reflexive) and
//!   `PrivateHelper` (a direct exact caller);
//! * possibly affect `Caller` -- it never calls `Base::method`, but it
//!   calls an override of it, and `impact.rs`'s override-mediated
//!   `possible_reverse_dependency` rule is exactly what should catch that.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact, RelationKind,
    Resolution, SemanticAuthority, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact,
    SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

use crate::{EffectKind, change_impact, effect_reachability, load_inputs, test_reaches_symbol};

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-logic-test-{tag}-{}.sqlite3",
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

fn key(path: &str) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind: SymbolKind::Function,
        // Distinct per path so every symbol is its own norm group; the
        // fingerprint value itself carries no meaning here.
        signature_fingerprint: u128::try_from(path.len()).unwrap_or(0),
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
    path: &str,
    visibility: Visibility,
    build_context: BuildContextId,
    evidence_id: u64,
) -> SymbolFact {
    let stable_key = key(path);
    SymbolFact {
        id: SymbolId(id),
        stable_key: stable_key.clone(),
        language: stable_key.language,
        kind: stable_key.kind,
        display_name: path.to_owned(),
        qualified_name: path.to_owned(),
        definition: None,
        build_context,
        visibility,
        evidence: EvidenceId(evidence_id),
    }
}

fn relation(
    subject: u32,
    kind: RelationKind,
    object: u32,
    build_context: BuildContextId,
    evidence_id: u64,
) -> RelationFact {
    RelationFact {
        subject: SymbolId(subject),
        kind,
        object: SymbolId(object),
        build_context,
        evidence: EvidenceId(evidence_id),
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering ingest, normalize, load_inputs, and change_impact"
)]
fn end_to_end_snapshot_to_change_impact() {
    let (store, _path) = temp_store("change-impact");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let file0 = FileId(0);

    // Symbol ids (session-local, pre-normalization).
    const BASE: u32 = 0;
    const BASE_METHOD: u32 = 1;
    const DERIVED: u32 = 2;
    const DERIVED_METHOD: u32 = 3;
    const CALLER: u32 = 4;
    const PRIVATE_HELPER: u32 = 5;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(BASE, "app::Base", Visibility::Public, bc0, 0),
            symbol(BASE_METHOD, "app::Base::method", Visibility::Public, bc0, 1),
            symbol(DERIVED, "app::Derived", Visibility::Public, bc0, 2),
            symbol(
                DERIVED_METHOD,
                "app::Derived::method",
                Visibility::Public,
                bc0,
                3,
            ),
            symbol(CALLER, "app::Caller", Visibility::Public, bc0, 4),
            symbol(
                PRIVATE_HELPER,
                "app::PrivateHelper",
                Visibility::Private,
                bc0,
                5,
            ),
        ],
        relations: vec![
            relation(DERIVED, RelationKind::Inherits, BASE, bc0, 6),
            relation(BASE, RelationKind::Contains, BASE_METHOD, bc0, 7),
            relation(DERIVED, RelationKind::Contains, DERIVED_METHOD, bc0, 8),
            relation(DERIVED_METHOD, RelationKind::Overrides, BASE_METHOD, bc0, 9),
        ],
        call_sites: vec![
            CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(CALLER),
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
                caller: SymbolId(PRIVATE_HELPER),
                span: span(file0, 11),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(11),
            },
        ],
        call_targets: vec![
            // Caller -> Derived::method (exact).
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(DERIVED_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(12),
            },
            // PrivateHelper -> Base::method (exact).
            CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(13),
            },
        ],
        evidence: (0..=13).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };
    let norm_base_method = norm_of(BASE_METHOD);
    let norm_derived_method = norm_of(DERIVED_METHOD);
    let norm_caller = norm_of(CALLER);
    let norm_private_helper = norm_of(PRIVATE_HELPER);
    let norm_base = norm_of(BASE);
    let norm_derived = norm_of(DERIVED);

    let graph = codekb_graph::load_call_graph(&store, snapshot).expect("load call graph");
    let inputs = load_inputs(&store, snapshot, &graph).expect("load logic inputs");

    assert_eq!(inputs.inherits, vec![(norm_derived, norm_base)]);
    assert_eq!(
        inputs.overrides,
        vec![(norm_derived_method, norm_base_method)]
    );
    assert!(inputs.contains.contains(&(norm_base, norm_base_method)));
    assert!(
        inputs
            .contains
            .contains(&(norm_derived, norm_derived_method))
    );
    assert!(
        inputs
            .exact_calls
            .contains(&(norm_caller, norm_derived_method))
    );
    assert!(
        inputs
            .exact_calls
            .contains(&(norm_private_helper, norm_base_method))
    );
    assert!(inputs.possible_calls.is_empty());
    assert!(inputs.public_api.contains(&norm_base_method));
    assert!(!inputs.public_api.contains(&norm_private_helper));

    let result = change_impact(&inputs, &[norm_base_method]);

    let mut definitely = result.definitely.clone();
    definitely.sort_unstable();
    assert_eq!(
        definitely,
        vec![
            (norm_base_method, norm_base_method),
            (norm_base_method, norm_private_helper),
        ]
    );
    assert_eq!(result.possibly, vec![(norm_base_method, norm_caller)]);

    assert_eq!(
        result.affected_public_api,
        vec![
            (norm_base_method, norm_base_method, EdgeModality::Must),
            (norm_base_method, norm_caller, EdgeModality::May),
        ]
    );
}

/// End-to-end test for `effect_sources` (plan/codekb.md Phase 13b): a
/// `panics` self-edge relation (docs/semantic-model.md section 5.7's
/// documented shape) makes [`load_inputs`] populate
/// [`crate::LogicInputs::effect_sources`], and [`effect_reachability`]
/// propagates it through a real store-backed call graph.
///
/// Scenario: `main` exactly calls `helper`, which exactly calls `panicker`
/// (a direct `panics` source); `main` also candidate-calls
/// `another_panicker` (a second direct `panics` source) via a `May` edge.
/// `helper` and `main` must both be *definitely* panicking (an all-`Must`
/// chain to `panicker` exists for both), even though the `May` edge from
/// `main` to `another_panicker` on its own would only make `main` possibly
/// affected -- the `May` contribution is entirely subsumed once `main` is
/// already definite via the `Must` chain.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering ingest, normalize, load_inputs, and effect_reachability"
)]
fn end_to_end_snapshot_to_effect_reachability() {
    let (store, _path) = temp_store("effect-reachability");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
        .expect("intern build context");
    let file0 = FileId(0);

    const MAIN: u32 = 0;
    const HELPER: u32 = 1;
    const PANICKER: u32 = 2;
    const ANOTHER_PANICKER: u32 = 3;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(MAIN, "app::main", Visibility::Public, bc0, 0),
            symbol(HELPER, "app::helper", Visibility::Private, bc0, 1),
            symbol(PANICKER, "app::panicker", Visibility::Private, bc0, 2),
            symbol(
                ANOTHER_PANICKER,
                "app::another_panicker",
                Visibility::Private,
                bc0,
                3,
            ),
        ],
        relations: vec![
            // `panics` is a self-edge (docs/semantic-model.md section 5.7).
            relation(PANICKER, RelationKind::Panics, PANICKER, bc0, 4),
            relation(
                ANOTHER_PANICKER,
                RelationKind::Panics,
                ANOTHER_PANICKER,
                bc0,
                5,
            ),
        ],
        call_sites: vec![
            CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(MAIN),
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
                caller: SymbolId(HELPER),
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
                caller: SymbolId(MAIN),
                span: span(file0, 12),
                dispatch: DispatchKind::RustTraitObject,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::CandidateSet(
                    codekb_schema::CandidateCompleteness::RepositoryLocal,
                ),
                build_context: bc0,
                evidence: EvidenceId(12),
            },
        ],
        call_targets: vec![
            // main -> helper (must).
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(HELPER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(13),
            },
            // helper -> panicker (must).
            CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(PANICKER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(14),
            },
            // main -> another_panicker (may).
            CallTargetFact {
                call_site: CallSiteId(2),
                target: SymbolId(ANOTHER_PANICKER),
                modality: EdgeModality::May,
                evidence: EvidenceId(15),
            },
        ],
        evidence: (0..=15).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };
    let norm_main = norm_of(MAIN);
    let norm_helper = norm_of(HELPER);
    let norm_panicker = norm_of(PANICKER);
    let norm_another_panicker = norm_of(ANOTHER_PANICKER);

    let graph = codekb_graph::load_call_graph(&store, snapshot).expect("load call graph");
    let inputs = load_inputs(&store, snapshot, &graph).expect("load logic inputs");

    let mut direct_panics = inputs
        .effect_sources
        .get(&EffectKind::Panics)
        .cloned()
        .unwrap_or_default();
    direct_panics.sort_unstable();
    let mut expected_direct = vec![norm_panicker, norm_another_panicker];
    expected_direct.sort_unstable();
    assert_eq!(direct_panics, expected_direct);

    let result = effect_reachability(&inputs, EffectKind::Panics);
    let mut expected_definitely =
        vec![norm_main, norm_helper, norm_panicker, norm_another_panicker];
    expected_definitely.sort_unstable();
    assert_eq!(result.definitely, expected_definitely);
    assert!(
        result.possibly.is_empty(),
        "the May edge to another_panicker adds nothing once main is already definite: {:?}",
        result.possibly
    );
}

/// End-to-end test for `uses` (plan/codekb.md item 32, the dogfooding
/// incident: `query impact --changed codekb_query::response::Coverage`
/// reported only `Coverage` itself as affected, even though
/// `codekb-viz::routes::compute_coverage`'s struct-literal construction of
/// `Coverage { .. }` genuinely fails to compile when a field is added).
///
/// Scenario: `Coverage` is constructed by `ComputeCoverage` (`constructs`)
/// and type-position-referenced by `RenderCoverage` (`references`);
/// `CallsCompute` exactly calls `ComputeCoverage`. Changing `Coverage` must
/// definitely affect `ComputeCoverage` and `RenderCoverage` directly (a
/// resolved `constructs`/`references` fact is compiler-exact, like an exact
/// call), and `CallsCompute` transitively through the existing exact-call
/// rule, with no rule specific to `uses` needed for that last hop.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one end-to-end fixture covering ingest, normalize, load_inputs, and change_impact"
)]
fn end_to_end_snapshot_to_use_edge_impact() {
    let (store, _path) = temp_store("use-edge-impact");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
        .expect("intern build context");
    let file0 = FileId(0);

    const COVERAGE: u32 = 0;
    const COMPUTE_COVERAGE: u32 = 1;
    const RENDER_COVERAGE: u32 = 2;
    const CALLS_COMPUTE: u32 = 3;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(COVERAGE, "app::Coverage", Visibility::Public, bc0, 0),
            symbol(
                COMPUTE_COVERAGE,
                "app::compute_coverage",
                Visibility::Public,
                bc0,
                1,
            ),
            symbol(
                RENDER_COVERAGE,
                "app::render_coverage",
                Visibility::Public,
                bc0,
                2,
            ),
            symbol(
                CALLS_COMPUTE,
                "app::calls_compute",
                Visibility::Public,
                bc0,
                3,
            ),
        ],
        relations: vec![
            relation(COMPUTE_COVERAGE, RelationKind::Constructs, COVERAGE, bc0, 4),
            relation(RENDER_COVERAGE, RelationKind::References, COVERAGE, bc0, 5),
        ],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(CALLS_COMPUTE),
            span: span(file0, 10),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context: bc0,
            evidence: EvidenceId(6),
        }],
        call_targets: vec![
            // CallsCompute -> ComputeCoverage (exact).
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(COMPUTE_COVERAGE),
                modality: EdgeModality::Must,
                evidence: EvidenceId(7),
            },
        ],
        evidence: (0..=7).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };
    let norm_coverage = norm_of(COVERAGE);
    let norm_compute = norm_of(COMPUTE_COVERAGE);
    let norm_render = norm_of(RENDER_COVERAGE);
    let norm_calls_compute = norm_of(CALLS_COMPUTE);

    let graph = codekb_graph::load_call_graph(&store, snapshot).expect("load call graph");
    let inputs = load_inputs(&store, snapshot, &graph).expect("load logic inputs");

    let mut uses = inputs.uses.clone();
    uses.sort_unstable();
    let mut expected_uses = vec![(norm_compute, norm_coverage), (norm_render, norm_coverage)];
    expected_uses.sort_unstable();
    assert_eq!(
        uses, expected_uses,
        "`constructs` and `references` must both surface in LogicInputs::uses"
    );

    let result = change_impact(&inputs, &[norm_coverage]);

    let mut definitely = result.definitely.clone();
    definitely.sort_unstable();
    let mut expected_definitely = vec![
        (norm_coverage, norm_coverage),
        (norm_coverage, norm_compute),
        (norm_coverage, norm_render),
        (norm_coverage, norm_calls_compute),
    ];
    expected_definitely.sort_unstable();
    assert_eq!(
        definitely, expected_definitely,
        "the constructing/referencing functions, and the constructing \
         function's own caller, must all be definitely affected"
    );
    assert!(
        result.possibly.is_empty(),
        "every edge in this fixture is exact, so nothing should land in `possibly`: {:?}",
        result.possibly
    );
}

/// End-to-end test for `declares_test`/`affected_test` (plan Part 2 /
/// dogfooding item 14): a `declares_test` relation from a module to a test
/// function makes [`load_inputs`] populate [`crate::LogicInputs::tests`],
/// which makes [`change_impact`]'s `affected_test` non-empty whenever the
/// changed symbol is (transitively) called from that test function, and
/// makes [`test_reaches_symbol`] report the test function reaching it
/// forward.
///
/// Scenario: module `Tests` declares test function `ItCallsHelper`
/// (`declares_test`); `ItCallsHelper` exactly calls `Helper`. Changing
/// `Helper` must definitely affect `ItCallsHelper`, and `ItCallsHelper`
/// being a `declares_test` object must surface it in `affected_test`.
#[test]
fn end_to_end_snapshot_to_affected_test() {
    let (store, _path) = temp_store("affected-test");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
        .expect("intern build context");
    let file0 = FileId(0);

    const MODULE: u32 = 0;
    const HELPER: u32 = 1;
    const TEST_FN: u32 = 2;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(MODULE, "app::tests", Visibility::Private, bc0, 0),
            symbol(HELPER, "app::helper", Visibility::Public, bc0, 1),
            symbol(
                TEST_FN,
                "app::tests::it_calls_helper",
                Visibility::Private,
                bc0,
                2,
            ),
        ],
        relations: vec![
            relation(MODULE, RelationKind::Contains, TEST_FN, bc0, 3),
            relation(MODULE, RelationKind::DeclaresTest, TEST_FN, bc0, 4),
        ],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(TEST_FN),
            span: span(file0, 10),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context: bc0,
            evidence: EvidenceId(5),
        }],
        call_targets: vec![
            // ItCallsHelper -> Helper (exact).
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(HELPER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(6),
            },
        ],
        evidence: (0..=6).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };
    let norm_helper = norm_of(HELPER);
    let norm_test_fn = norm_of(TEST_FN);

    let graph = codekb_graph::load_call_graph(&store, snapshot).expect("load call graph");
    let inputs = load_inputs(&store, snapshot, &graph).expect("load logic inputs");
    assert!(
        inputs.tests.contains(&norm_test_fn),
        "declares_test's object must appear in LogicInputs::tests: {:?}",
        inputs.tests
    );

    let result = change_impact(&inputs, &[norm_helper]);
    assert!(
        result.definitely.contains(&(norm_helper, norm_test_fn)),
        "the test fn exactly calls the changed symbol, so it must be definitely affected: {:?}",
        result.definitely
    );
    assert_eq!(
        result.affected_test,
        vec![(norm_helper, norm_test_fn, EdgeModality::Must)],
        "affected_test must be non-empty once a declares_test target is \
         (transitively) affected by the changed symbol"
    );

    let reach = test_reaches_symbol(&inputs);
    assert!(
        reach.definite.contains(&(norm_test_fn, norm_helper)),
        "test_reaches_symbol must forward-reach the symbol its declared test calls: {:?}",
        reach.definite
    );
}

/// Plan/codekb.md item 43 Stage 6c equivalence proof: [`load_inputs`] must
/// produce exactly the same norm-id-keyed sets over a shared physical shard
/// (one physical shard registered under TWO build contexts in one snapshot,
/// via [`Store::reuse_session`] -- mirroring `codekb-store`'s own Stage 6a
/// fixture and `codekb-normalize`'s Stage 6b equivalence tests) as a
/// once-per-registration scan would have. The oracle here is computed
/// straight from the pre-Stage-6c bulk readers
/// ([`Store::all_relations`]/[`Store::all_symbols`]/
/// [`Store::all_norm_symbol_map`], all still byte-identical -- Stage 6a's own
/// contract), so this test would fail if the per-distinct-shard rewrite ever
/// diverged from that reference behavior.
///
/// One relation of each `load_inputs`-consumed kind (`inherits`,
/// `implements`, `contains`, `overrides`, `declares_test`, `references`, and
/// `panics` as the `effect_sources` representative) plus a public/private
/// symbol pair for `public_api`, all on the shared shard.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one equivalence fixture covering every load_inputs-consumed relation kind"
)]
fn shared_shard_load_inputs_matches_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("shared-shard-inputs");

    let source = store.create_snapshot(1, "test").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Rust, "hash-shared-source", "{}")
        .expect("intern source context");
    let file0 = FileId(0);

    const BASE: u32 = 0;
    const BASE_METHOD: u32 = 1;
    const DERIVED_METHOD: u32 = 2;
    const TESTS_MODULE: u32 = 3;
    const TEST_FN: u32 = 4;
    const PANICKER: u32 = 5;
    const USER: u32 = 6;
    const USED: u32 = 7;
    const DERIVED: u32 = 8;
    const IMPL_TYPE: u32 = 9;
    const TRAIT: u32 = 10;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(BASE, "app::Base", Visibility::Public, source_context, 0),
            symbol(
                BASE_METHOD,
                "app::Base::method",
                Visibility::Public,
                source_context,
                1,
            ),
            symbol(
                DERIVED_METHOD,
                "app::Derived::method",
                Visibility::Public,
                source_context,
                2,
            ),
            symbol(
                TESTS_MODULE,
                "app::tests",
                Visibility::Private,
                source_context,
                3,
            ),
            symbol(
                TEST_FN,
                "app::tests::it_works",
                Visibility::Private,
                source_context,
                4,
            ),
            symbol(
                PANICKER,
                "app::panicker",
                Visibility::Private,
                source_context,
                5,
            ),
            symbol(USER, "app::user", Visibility::Public, source_context, 6),
            symbol(USED, "app::Used", Visibility::Public, source_context, 7),
            symbol(
                DERIVED,
                "app::Derived",
                Visibility::Public,
                source_context,
                8,
            ),
            symbol(
                IMPL_TYPE,
                "app::ImplType",
                Visibility::Public,
                source_context,
                9,
            ),
            symbol(TRAIT, "app::Trait", Visibility::Public, source_context, 10),
        ],
        relations: vec![
            relation(
                BASE,
                RelationKind::Contains,
                BASE_METHOD,
                source_context,
                11,
            ),
            relation(
                DERIVED_METHOD,
                RelationKind::Overrides,
                BASE_METHOD,
                source_context,
                12,
            ),
            relation(
                TESTS_MODULE,
                RelationKind::DeclaresTest,
                TEST_FN,
                source_context,
                13,
            ),
            relation(USER, RelationKind::References, USED, source_context, 14),
            relation(PANICKER, RelationKind::Panics, PANICKER, source_context, 15),
            relation(DERIVED, RelationKind::Inherits, BASE, source_context, 16),
            relation(
                IMPL_TYPE,
                RelationKind::Implements,
                TRAIT,
                source_context,
                17,
            ),
        ],
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: (0..=17)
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
        .intern_build_context(dest, Language::Rust, "hash-shared-a", "{}")
        .expect("intern context a");
    let context_b = store
        .intern_build_context(dest, Language::Rust, "hash-shared-b", "{}")
        .expect("intern context b");
    store
        .reuse_session(source, source_context, dest, context_a)
        .expect("reuse into context a");
    store
        .reuse_session(source, source_context, dest, context_b)
        .expect("reuse into context b, same physical shard as context a");

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, dest).expect("normalize snapshot");

    // Oracle: the pre-Stage-6c `load_inputs` logic, spelled out directly
    // against the O(synthesized-session) bulk readers Stage 6a guarantees
    // stay byte-identical.
    let symbol_to_norm: HashMap<SymbolId, u32> = store
        .all_norm_symbol_map(dest)
        .expect("all_norm_symbol_map")
        .into_iter()
        .collect();
    let norm_of = |id: SymbolId| {
        *symbol_to_norm
            .get(&id)
            .unwrap_or_else(|| panic!("{id:?} must be mapped"))
    };

    let mut expected_inherits = BTreeSet::new();
    let mut expected_implements = BTreeSet::new();
    let mut expected_contains = BTreeSet::new();
    let mut expected_overrides = BTreeSet::new();
    let mut expected_tests = BTreeSet::new();
    let mut expected_uses = BTreeSet::new();
    let mut expected_panics = BTreeSet::new();
    for relation in store.all_relations(dest).expect("all_relations") {
        match relation.kind {
            RelationKind::Inherits => {
                expected_inherits.insert((norm_of(relation.subject), norm_of(relation.object)));
            }
            RelationKind::Implements => {
                expected_implements.insert((norm_of(relation.subject), norm_of(relation.object)));
            }
            RelationKind::Contains => {
                expected_contains.insert((norm_of(relation.subject), norm_of(relation.object)));
            }
            RelationKind::Overrides => {
                expected_overrides.insert((norm_of(relation.subject), norm_of(relation.object)));
            }
            RelationKind::DeclaresTest => {
                expected_tests.insert(norm_of(relation.object));
            }
            RelationKind::References => {
                expected_uses.insert((norm_of(relation.subject), norm_of(relation.object)));
            }
            RelationKind::Panics => {
                expected_panics.insert(norm_of(relation.subject));
            }
            _ => {}
        }
    }

    let expected_visibility: HashMap<SymbolId, Visibility> = store
        .all_symbols(dest)
        .expect("all_symbols")
        .into_iter()
        .map(|symbol| (symbol.id, symbol.visibility))
        .collect();
    let mut expected_public_api = BTreeSet::new();
    for norm in store.norm_symbols(dest).expect("norm_symbols") {
        if expected_visibility.get(&norm.canonical_symbol_id) == Some(&Visibility::Public) {
            expected_public_api.insert(norm.id);
        }
    }

    let graph = codekb_graph::load_call_graph(&store, dest).expect("load call graph");
    let inputs = load_inputs(&store, dest, &graph).expect("load logic inputs");

    assert_eq!(
        inputs.inherits.iter().copied().collect::<BTreeSet<_>>(),
        expected_inherits
    );
    assert_eq!(
        inputs.implements.iter().copied().collect::<BTreeSet<_>>(),
        expected_implements
    );
    assert_eq!(
        inputs.contains.iter().copied().collect::<BTreeSet<_>>(),
        expected_contains
    );
    assert_eq!(
        inputs.overrides.iter().copied().collect::<BTreeSet<_>>(),
        expected_overrides
    );
    assert_eq!(
        inputs.tests.iter().copied().collect::<BTreeSet<_>>(),
        expected_tests
    );
    assert_eq!(
        inputs.uses.iter().copied().collect::<BTreeSet<_>>(),
        expected_uses
    );
    assert_eq!(
        inputs.public_api.iter().copied().collect::<BTreeSet<_>>(),
        expected_public_api
    );
    assert_eq!(
        inputs
            .effect_sources
            .get(&EffectKind::Panics)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected_panics
    );

    // Sanity check the fixture is really exercising a shared physical shard,
    // not two independent copies: both registrations' virtual copies of
    // `Base` (local id 0) must unify to one norm id.
    let members = store
        .session_symbols_of(dest, norm_of(SymbolId(BASE)))
        .expect("session_symbols_of");
    assert_eq!(
        members,
        vec![SymbolId(BASE), SymbolId(11 + BASE)],
        "context_a's and context_b's virtual copies of the shared shard's \
         `Base` symbol (11 physical symbols per registration) must unify"
    );
}
