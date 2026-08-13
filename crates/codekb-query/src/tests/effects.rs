//! Store-backed tests for [`QueryService::effects`]/
//! [`QueryService::explain_effect`] (plan/codekb.md Phase 13b), against a
//! dedicated fixture (not `tests/fixture.rs`'s shared one, which has no
//! effect facts at all).
//!
//! Scenario: `app::main` exactly calls `app::helper`, which exactly calls
//! `app::panicker` (a direct `panics` source); `app::main` also
//! candidate-calls `app::another_panicker` (a second direct `panics`
//! source) via a `May` edge. `app::helper` and `app::main` are both
//! *definitely* panicking (an all-`Must` chain to `app::panicker` exists
//! for both) -- the `May` edge from `main` to `another_panicker` adds
//! nothing stronger, since `main` is already definite.

use std::path::PathBuf;
use std::sync::Arc;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, Resolution, SemanticAuthority, SnapshotId, SnapshotState,
    SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::service::QueryService;

struct EffectsFixture {
    store: Arc<Store>,
    snapshot: SnapshotId,
    main: u32,
    helper: u32,
    panicker: u32,
    another_panicker: u32,
    maybe_panics: u32,
}

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-query-effects-test-{tag}-{}.sqlite3",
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
        language: Language::Rust,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind: SymbolKind::Function,
        signature_fingerprint: u128::try_from(path.len()).unwrap_or(0),
    }
}

fn symbol(
    id: u32,
    path: &str,
    visibility: Visibility,
    build_context: BuildContextId,
    def_line: u32,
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
        definition: Some(span(FileId(0), def_line)),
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

fn evidence(id: u64, build_context: BuildContextId, file: FileId) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(span(file, 1)),
        expansion_span: None,
        origin: FactOrigin::RustAnalyzer,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "test code: one full fixture batch covering ingest, normalize, and effect facts"
)]
fn build_effects_fixture(tag: &str) -> EffectsFixture {
    let (store, _path) = temp_store(tag);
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
    // Reachable from `panicker` only via a `May` (trait-object) call, with
    // no `Must` chain to any panics source at all -- unlike `main`, whose
    // `May` edge to `another_panicker` never surfaces the "possibly" tier
    // because `main` is already definite via `helper`. This is the only
    // symbol in this fixture that lands in `possibly` rather than
    // `definitely`, exercising `explain_effect`'s `possibly_has_effect`/
    // `May` derivation path.
    const MAYBE_PANICS: u32 = 4;

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(MAIN, "app::main", Visibility::Public, bc0, 1, 0),
            symbol(HELPER, "app::helper", Visibility::Private, bc0, 5, 1),
            symbol(PANICKER, "app::panicker", Visibility::Private, bc0, 9, 2),
            symbol(
                ANOTHER_PANICKER,
                "app::another_panicker",
                Visibility::Private,
                bc0,
                13,
                3,
            ),
            symbol(
                MAYBE_PANICS,
                "app::maybe_panics",
                Visibility::Private,
                bc0,
                17,
                6,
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
                span: span(file0, 2),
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
                span: span(file0, 6),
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
                span: span(file0, 3),
                dispatch: DispatchKind::RustTraitObject,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: bc0,
                evidence: EvidenceId(12),
            },
            // maybe_panics's only outgoing call: a candidate (`May`-only)
            // trait-object dispatch to `panicker`, with no `Must` edge
            // anywhere in `maybe_panics`'s own call sites.
            CallSiteFact {
                id: CallSiteId(3),
                caller: SymbolId(MAYBE_PANICS),
                span: span(file0, 18),
                dispatch: DispatchKind::RustTraitObject,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: bc0,
                evidence: EvidenceId(16),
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
            // maybe_panics -> panicker (may only -- no Must edge exists).
            CallTargetFact {
                call_site: CallSiteId(3),
                target: SymbolId(PANICKER),
                modality: EdgeModality::May,
                evidence: EvidenceId(17),
            },
        ],
        evidence: (0..=17).map(|id| evidence(id, bc0, file0)).collect(),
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

    EffectsFixture {
        main: norm_of(MAIN),
        helper: norm_of(HELPER),
        panicker: norm_of(PANICKER),
        another_panicker: norm_of(ANOTHER_PANICKER),
        maybe_panics: norm_of(MAYBE_PANICS),
        store: Arc::new(store),
        snapshot,
    }
}

fn limits() -> QueryLimits {
    QueryLimits::default()
}

#[test]
fn effects_reports_direct_definite_and_possible_tiers() {
    let fx = build_effects_fixture("basic");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service.effects("panics", &limits()).expect("effects");

    assert_eq!(response.results.effect, "panics");

    let mut direct: Vec<u32> = response.results.direct.iter().map(|s| s.norm_id).collect();
    direct.sort_unstable();
    let mut expected_direct = vec![fx.panicker, fx.another_panicker];
    expected_direct.sort_unstable();
    assert_eq!(direct, expected_direct);

    let mut definitely: Vec<u32> = response
        .results
        .definitely
        .iter()
        .map(|s| s.norm_id)
        .collect();
    definitely.sort_unstable();
    let mut expected_definitely = vec![fx.main, fx.helper, fx.panicker, fx.another_panicker];
    expected_definitely.sort_unstable();
    assert_eq!(definitely, expected_definitely);

    // `maybe_panics` reaches `panicker` only via a `May` edge and has no
    // `Must` chain of its own, so it lands in `possibly`, not `definitely`
    // -- unlike `main`'s `May` edge to `another_panicker`, which adds
    // nothing new since `main` is already definite via `helper`.
    let possibly: Vec<u32> = response
        .results
        .possibly
        .iter()
        .map(|s| s.norm_id)
        .collect();
    assert_eq!(possibly, vec![fx.maybe_panics]);
    assert!(
        !response
            .results
            .definitely
            .contains(&response.results.possibly[0])
    );
    assert!(!response.truncated);
}

#[test]
fn effects_unknown_name_is_an_explicit_error() {
    let fx = build_effects_fixture("unknown-name");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let err = service
        .effects("not_a_real_effect", &limits())
        .expect_err("unknown effect name");
    match err {
        QueryError::UnknownEffect { name, valid } => {
            assert_eq!(name, "not_a_real_effect");
            assert!(valid.contains("panics"), "{valid}");
        }
        other => panic!("expected UnknownEffect, got {other:?}"),
    }
}

#[test]
fn effects_caps_each_list_independently() {
    let fx = build_effects_fixture("cap");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let mut capped = limits();
    capped.max_results = 1;
    let response = service.effects("panics", &capped).expect("effects");
    assert_eq!(response.results.definitely.len(), 1);
    assert!(response.truncated);
}

#[test]
fn explain_effect_definite_symbol_returns_an_all_must_chain() {
    let fx = build_effects_fixture("explain-definite");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_effect("panics", fx.main)
        .expect("explain_effect");

    let derivation = &response.results;
    assert_eq!(derivation.relation, "definitely_has_effect");
    assert_eq!(derivation.modality, "must");
    assert_eq!(derivation.result.norm_id, fx.main);
    assert_eq!(derivation.root.norm_id, fx.panicker);
    assert_eq!(derivation.steps.len(), 2);
    for step in &derivation.steps {
        assert_eq!(step.relation, "effect_reachability");
    }
    assert!(
        response
            .diagnostics
            .iter()
            .any(|note| note.contains("app::panicker") && note.contains("panics"))
    );
    assert!(!response.truncated);
}

#[test]
fn explain_effect_direct_source_is_a_trivial_derivation() {
    let fx = build_effects_fixture("explain-trivial");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_effect("panics", fx.panicker)
        .expect("explain_effect");
    assert_eq!(response.results.relation, "definitely_has_effect");
    assert!(response.results.steps.is_empty());
    assert_eq!(response.results.root.norm_id, fx.panicker);
    assert_eq!(response.results.result.norm_id, fx.panicker);
}

#[test]
fn explain_effect_unrelated_symbol_is_not_derivable() {
    let fx = build_effects_fixture("explain-not-derivable");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    // `another_panicker` is a direct source of its own effect, but has no
    // relation to whether it "reaches" something unrelated -- use a norm id
    // known to exist but with no membership in a different, empty-sourced
    // effect instead, so this exercises `EffectNotDerivable` cleanly.
    let err = service
        .explain_effect("allocates", fx.main)
        .expect_err("main has no 'allocates' facts at all");
    assert!(matches!(
        err,
        QueryError::EffectNotDerivable { effect, symbol }
            if effect == "allocates" && symbol == fx.main
    ));
}

#[test]
fn explain_effect_unknown_name_is_an_explicit_error() {
    let fx = build_effects_fixture("explain-unknown-name");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let err = service
        .explain_effect("not_a_real_effect", fx.main)
        .expect_err("unknown effect name");
    assert!(matches!(err, QueryError::UnknownEffect { .. }));
}

/// `maybe_panics` reaches `panicker` only through a `May` (trait-object)
/// call site with no `Must` chain at all -- the `possibly_has_effect`/`may`
/// branch of `explain_effect` (and its `May`-only `render_effect_step`
/// rendering: `reason`/`candidate_completeness` populated from the
/// justifying candidate call site) had no test coverage before this one;
/// every other `explain_effect` test in this module exercises only the
/// `Must`/`definitely_has_effect` branch.
#[test]
fn explain_effect_possible_symbol_returns_a_may_step() {
    let fx = build_effects_fixture("explain-possible");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_effect("panics", fx.maybe_panics)
        .expect("explain_effect");

    let derivation = &response.results;
    assert_eq!(derivation.relation, "possibly_has_effect");
    assert_eq!(derivation.modality, "may");
    assert_eq!(derivation.result.norm_id, fx.maybe_panics);
    assert_eq!(derivation.root.norm_id, fx.panicker);
    assert_eq!(derivation.steps.len(), 1);

    let step = derivation
        .steps
        .first()
        .expect("exactly one derivation step");
    assert_eq!(step.relation, "effect_reachability");
    assert_eq!(step.from.norm_id, fx.panicker);
    assert_eq!(step.to.norm_id, fx.maybe_panics);
    assert!(
        step.source.is_some(),
        "the justifying call site's file:line must be recorded"
    );
    assert_eq!(
        step.reason.as_deref(),
        Some("rust_trait_object"),
        "a May step must render its call site's dispatch kind as the reason"
    );
    assert_eq!(
        step.candidate_completeness.as_deref(),
        Some("repository_local"),
        "a May step with a direct candidate set must render its completeness"
    );
}
