//! Unit tests for [`crate::validate_snapshot`], run against a real temporary
//! [`Store`] with hand-crafted batches -- mirroring
//! `codekb-normalize/src/tests.rs`'s style.
//!
//! Before `plan/codekb.md`'s O-3 shard-sharing redesign, `Store::ingest_batch`
//! only checked primary-key collisions, so every deliberately-broken scenario
//! below was happily accepted at ingest time -- that was exactly why the
//! validator existed. `ingest_batch` now enforces intra-shard reference
//! validity itself (see its own doc comment), so a dangling-reference
//! fixture has to go through `Store::ingest_batch_unchecked`
//! ([`snapshot_with_unchecked_batch`]) instead -- that method's own doc
//! comment explains why it exists at all. One rule, `fact_context_exists`,
//! no longer has a fixture that can be built through any ingestion path at
//! all: see
//! `ingesting_facts_for_an_uninterned_build_context_is_rejected_at_ingest_time`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::collections::HashSet;
use std::path::PathBuf;

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, EdgeProvenance, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId,
    Language, RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority,
    SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
    TypeFact, TypeId, Visibility,
};
use codekb_store::{NormSymbol, Store, ValidationSymbol};

use crate::validate::{
    Violation, check_fact_context_exists, dense_symbol_to_norm_map, id_in_range, lookup_norm_id,
    verify_dense_symbol_ids, verify_family_total,
};
use crate::validate_snapshot;

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-validate-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    (store, path)
}

fn empty_batch() -> FactBatch {
    FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: Vec::new(),
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: Vec::new(),
    }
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
    key: &StableSymbolKey,
    build_context: BuildContextId,
    evidence_id: u64,
    definition: Option<SourceSpan>,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: key.clone(),
        language: key.language,
        kind: key.kind,
        display_name: key.semantic_path.clone(),
        qualified_name: key.semantic_path.clone(),
        definition,
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence_id),
    }
}

/// Creates a snapshot in the `Extracting` state with one interned C++ build
/// context, ingests `batch`, and returns the snapshot id and build context.
fn snapshot_with_batch(store: &Store, batch: &FactBatch) -> (SnapshotId, BuildContextId) {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    store
        .ingest_batch(snapshot, batch, "1.0.0", Some(1))
        .expect("ingest batch");
    (snapshot, build_context)
}

/// Like [`snapshot_with_batch`], but through
/// [`Store::ingest_batch_unchecked`] instead of [`Store::ingest_batch`].
///
/// Several rules below (`evidence_exists`, `relation_endpoints_exist`,
/// `call_site_caller_exists`, `call_target_refs_exist`,
/// `span_files_declared`) exist precisely to catch a dangling intra-shard
/// reference -- exactly what `Store::ingest_batch` itself now refuses at
/// write time as of `plan/codekb.md`'s O-3 shard-sharing redesign (see that
/// method's own doc comment). Building the fixture these rules need to fire
/// against therefore has to go through the unchecked entry point, which
/// exists for exactly this purpose: it is `validate_snapshot`'s own job to
/// catch these shapes, not `codekb-store`'s.
fn snapshot_with_unchecked_batch(store: &Store, batch: &FactBatch) -> (SnapshotId, BuildContextId) {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    store
        .ingest_batch_unchecked(snapshot, batch, "1.0.0", Some(1))
        .expect("ingest batch (unchecked)");
    (snapshot, build_context)
}

fn only_rule(report: &crate::ValidationReport, rule: &str) -> bool {
    !report.violations.is_empty() && report.violations.iter().all(|v| v.rule == rule)
}

// --- A fully valid snapshot: zero violations, expected metrics ---

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one large fixture construction covering every rule's happy path"
)]
fn fully_valid_snapshot_has_zero_violations_and_expected_metrics() {
    let (store, _path) = temp_store("valid");

    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern bc0");

    let main_key = key("app::main", SymbolKind::Function, 0x1);
    let helper_key = key("app::helper", SymbolKind::Function, 0x2);
    let base_run_key = key("app::Base::run", SymbolKind::Method, 0x3);
    let derived_run_key = key("app::Derived::run", SymbolKind::Method, 0x4);

    let file0 = FileId(0);
    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/main.cpp".to_owned(),
        }],
        types: vec![TypeFact {
            id: TypeId(0),
            name: "app::Base".to_owned(),
            symbol: None,
        }],
        symbols: vec![
            symbol(0, &main_key, bc0, 0, None),
            symbol(1, &helper_key, bc0, 1, Some(span(file0, 2))),
            symbol(2, &base_run_key, bc0, 2, Some(span(file0, 3))),
            symbol(3, &derived_run_key, bc0, 3, Some(span(file0, 4))),
        ],
        relations: vec![RelationFact {
            subject: SymbolId(0),
            kind: RelationKind::Contains,
            object: SymbolId(1),
            build_context: bc0,
            evidence: EvidenceId(4),
        }],
        call_sites: vec![
            CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(file0, 5),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(5),
            },
            CallSiteFact {
                id: CallSiteId(1),
                caller: SymbolId(0),
                span: span(file0, 6),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(2)),
                receiver_type: Some(TypeId(0)),
                resolution: Resolution::CandidateSet(
                    CandidateCompleteness::CompleteWithinBuildContext,
                ),
                build_context: bc0,
                evidence: EvidenceId(6),
            },
            CallSiteFact {
                id: CallSiteId(2),
                caller: SymbolId(0),
                span: span(file0, 7),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: bc0,
                evidence: EvidenceId(7),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(1),
                modality: EdgeModality::Must,
                evidence: EvidenceId(8),
            },
            CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(2),
                modality: EdgeModality::May,
                evidence: EvidenceId(9),
            },
            CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(3),
                modality: EdgeModality::May,
                evidence: EvidenceId(10),
            },
        ],
        evidence: (0..=10).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .record_extractor_run(
            snapshot,
            Some(bc0),
            "test-extractor",
            "1.0.0",
            Some(1),
            codekb_store::ExtractorRunStatus::Succeeded,
            None,
        )
        .expect("record extractor run");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows: Vec<NormSymbol> = batch
        .symbols
        .iter()
        .enumerate()
        .map(|(i, s)| NormSymbol {
            id: u32::try_from(i).unwrap(),
            stable_key: s.stable_key.clone(),
            display_name: s.display_name.clone(),
            qualified_name: s.qualified_name.clone(),
            kind: s.kind,
            canonical_symbol_id: s.id,
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 1,
            corroborated_by_lower_authority: false,
        })
        .collect();
    store
        .write_normalization(snapshot, &norm_rows, &[(file0, None)])
        .expect("write normalization");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report.violations.is_empty(),
        "expected zero violations, got {:#?}",
        report.violations
    );

    let metrics = &report.metrics;
    assert_eq!(metrics.symbols, 4);
    assert_eq!(metrics.relations, 1);
    assert_eq!(metrics.call_sites.exact, 1);
    assert_eq!(metrics.call_sites.candidate_set, 1);
    assert_eq!(metrics.call_sites.unresolved, 1);
    assert!((metrics.unresolved_rate - (1.0 / 3.0)).abs() < 1e-9);
    assert!((metrics.facts_with_source_span - 1.0).abs() < 1e-9);
    assert_eq!(metrics.contexts.discovered, 1);
    assert_eq!(metrics.contexts.indexed, 1);
    assert_eq!(metrics.contexts.failed, 0);
    assert_eq!(metrics.norm.session_symbols, 4);
    assert_eq!(metrics.norm.norm_symbols, 4);
    assert_eq!(metrics.norm.cross_context_groups, 0);
    assert_eq!(metrics.symbols_by_language.cxx, 4);
    assert_eq!(metrics.symbols_by_language.rust, 0);
    assert_eq!(metrics.symbols_by_language.c, 0);
}

// --- One deliberately broken batch per rule ---

#[test]
fn rule_evidence_exists_flags_a_symbol_with_no_matching_evidence_row() {
    let (store, _path) = temp_store("evidence-exists");
    let batch = FactBatch {
        symbols: vec![symbol(
            0,
            &key("app::orphan", SymbolKind::Function, 0x1),
            BuildContextId(0),
            999, // no evidence row with this id is ingested
            None,
        )],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_unchecked_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "evidence_exists"), "{report:#?}");
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_relation_endpoints_exist_flags_missing_subject_and_object() {
    let (store, _path) = temp_store("relation-endpoints");
    let batch = FactBatch {
        relations: vec![RelationFact {
            subject: SymbolId(0), // never ingested
            kind: RelationKind::Contains,
            object: SymbolId(1), // never ingested
            build_context: BuildContextId(0),
            evidence: EvidenceId(0),
        }],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_unchecked_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "relation_endpoints_exist"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 2);
}

#[test]
fn rule_call_site_caller_exists_flags_a_caller_never_ingested() {
    let (store, _path) = temp_store("call-site-caller");
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0), // never ingested
            span: span(FileId(0), 1),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::ExtractorFailure),
            build_context: BuildContextId(0),
            evidence: EvidenceId(0),
        }],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_unchecked_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "call_site_caller_exists"), "{report:#?}");
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_call_target_refs_exist_flags_a_target_symbol_never_ingested() {
    let (store, _path) = temp_store("call-target-refs");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(0, &caller_key, BuildContextId(0), 0, None)],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::Unknown),
            build_context: BuildContextId(0),
            evidence: EvidenceId(1),
        }],
        call_targets: vec![CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(99), // never ingested
            modality: EdgeModality::May,
            evidence: EvidenceId(2),
        }],
        evidence: vec![
            evidence(0, BuildContextId(0), FileId(0)),
            evidence(1, BuildContextId(0), FileId(0)),
            evidence(2, BuildContextId(0), FileId(0)),
        ],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_unchecked_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "call_target_refs_exist"), "{report:#?}");
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_exact_has_one_must_target_flags_two_targets_on_an_exact_call() {
    let (store, _path) = temp_store("exact-one-target");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let callee_a = key("app::a", SymbolKind::Function, 0x2);
    let callee_b = key("app::b", SymbolKind::Function, 0x3);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![
            symbol(0, &caller_key, BuildContextId(0), 0, None),
            symbol(1, &callee_a, BuildContextId(0), 1, None),
            symbol(2, &callee_b, BuildContextId(0), 2, None),
        ],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context: BuildContextId(0),
            evidence: EvidenceId(3),
        }],
        call_targets: vec![
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(1),
                modality: EdgeModality::Must,
                evidence: EvidenceId(4),
            },
            CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(2),
                modality: EdgeModality::Must,
                evidence: EvidenceId(5),
            },
        ],
        evidence: (0..=5)
            .map(|id| evidence(id, BuildContextId(0), FileId(0)))
            .collect(),
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "exact_has_one_must_target"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_candidate_set_targets_are_may_flags_a_must_target() {
    let (store, _path) = temp_store("candidate-may");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let callee = key("app::Base::run", SymbolKind::Method, 0x2);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![
            symbol(0, &caller_key, BuildContextId(0), 0, None),
            symbol(1, &callee, BuildContextId(0), 1, None),
        ],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(1)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: BuildContextId(0),
            evidence: EvidenceId(2),
        }],
        call_targets: vec![CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(1),
            modality: EdgeModality::Must, // should be May
            evidence: EvidenceId(3),
        }],
        evidence: (0..=3)
            .map(|id| evidence(id, BuildContextId(0), FileId(0)))
            .collect(),
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "candidate_set_targets_are_may"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_candidate_set_targets_are_may_allows_zero_targets() {
    // docs/semantic-model.md section 3.1/3.2: an empty candidate set is a
    // legitimate outcome for an open completeness class -- e.g. a Rust
    // trait-object call site whose trait has no impl visible in this
    // build context (mirrors the `rust_trait_object` call site codekb's
    // own dogfooding update found in `codekb_scip::import::resolve_documents`).
    // Zero targets must not be flagged as a violation.
    let (store, _path) = temp_store("candidate-empty");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(0, &caller_key, BuildContextId(0), 0, None)],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::RustTraitObject,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: BuildContextId(0),
            evidence: EvidenceId(1),
        }],
        evidence: (0..=1)
            .map(|id| evidence(id, BuildContextId(0), FileId(0)))
            .collect(),
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report.violations.is_empty(),
        "an empty candidate set must not be a violation: {:#?}",
        report.violations
    );
    assert_eq!(report.metrics.call_sites.candidate_set, 1);
}

#[test]
fn rule_exact_has_one_must_target_flags_zero_targets_on_an_exact_call() {
    // "already covered -- verify": `check_exact_target_shape` matches on
    // `[target]` and treats every other slice length (including empty) as
    // a violation, so `Resolution::Exact` with zero targets must still be
    // rejected even though `CandidateSet` with zero targets is now legal.
    let (store, _path) = temp_store("exact-zero-targets");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(0, &caller_key, BuildContextId(0), 0, None)],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context: BuildContextId(0),
            evidence: EvidenceId(1),
        }],
        evidence: (0..=1)
            .map(|id| evidence(id, BuildContextId(0), FileId(0)))
            .collect(),
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "exact_has_one_must_target"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_unresolved_has_no_targets_flags_a_target_on_an_unresolved_call() {
    let (store, _path) = temp_store("unresolved-no-targets");
    let caller_key = key("app::main", SymbolKind::Function, 0x1);
    let callee = key("app::a", SymbolKind::Function, 0x2);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![
            symbol(0, &caller_key, BuildContextId(0), 0, None),
            symbol(1, &callee, BuildContextId(0), 1, None),
        ],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: BuildContextId(0),
            evidence: EvidenceId(2),
        }],
        call_targets: vec![CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(1),
            modality: EdgeModality::May,
            evidence: EvidenceId(3),
        }],
        evidence: (0..=3)
            .map(|id| evidence(id, BuildContextId(0), FileId(0)))
            .collect(),
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "unresolved_has_no_targets"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn rule_span_files_declared_flags_a_definition_in_an_undeclared_file() {
    let (store, _path) = temp_store("span-files");
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::main", SymbolKind::Function, 0x1),
            BuildContextId(0),
            0,
            Some(span(FileId(42), 1)), // FileId(42) was never declared in `files`
        )],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_unchecked_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "span_files_declared"), "{report:#?}");
    assert_eq!(report.violations.len(), 1);
}

/// `plan/codekb.md` item 22: before the fix, `span_files_declared`'s
/// `known_file_ids` unioned `fact_files` with the snapshot's discovery-time
/// `files` table -- an exception carved out specifically because
/// `codekb_scip::import` used to resolve spans straight to discovery-time
/// ids. Now that the importer declares its own `fact_files` table like
/// every other extractor, that union is gone: a span naming a file id that
/// exists *only* in the discovery table (never declared in `fact_files`)
/// must be flagged, not silently accepted.
#[test]
fn rule_span_files_declared_rejects_a_file_id_that_exists_only_in_discovery_files() {
    let (store, _path) = temp_store("span-files-discovery-only");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    // Recorded in the snapshot's discovery-time file table only; `batch`
    // below declares no `files` at all, so `fact_files` stays empty.
    let discovery_file = store
        .record_file(snapshot, "src/discovery_only.cpp", "hash1")
        .expect("record discovery file");

    let batch = FactBatch {
        symbols: vec![symbol(
            0,
            &key("app::main", SymbolKind::Function, 0x1),
            build_context,
            0,
            Some(span(discovery_file, 1)),
        )],
        evidence: vec![evidence(0, build_context, discovery_file)],
        ..empty_batch()
    };
    store
        .ingest_batch_unchecked(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch (unchecked)");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "span_files_declared"), "{report:#?}");
    // The symbol's definition span and the evidence's source span each
    // reference the same undeclared file id, independently: two violations.
    assert_eq!(report.violations.len(), 2);
}

#[test]
fn ingesting_facts_for_an_uninterned_build_context_is_rejected_at_ingest_time() {
    // Before `plan/codekb.md`'s O-3 shard-sharing redesign, a fact naming a
    // build context that was never interned was silently accepted at ingest
    // time (`symbols.build_context_id` carried no foreign key at all), which
    // is exactly why `validate_snapshot`'s `fact_context_exists` rule used
    // to exist as the only thing catching it. Migration 7's `snapshot_shards`
    // table declares `FOREIGN KEY (snapshot_id, build_context_id) REFERENCES
    // build_contexts(snapshot_id, id)`, so a shard can no longer be
    // registered under a build context that was never interned -- not even
    // through [`Store::ingest_batch_unchecked`] (see that method's own doc
    // comment: this is a hard database constraint, not a check ingestion can
    // choose to skip). `fact_context_exists`'s old fixture shape is now
    // impossible to construct at all; this test asserts the strictly
    // stronger guarantee that replaces it: ingestion itself refuses the
    // fact, before any row is written.
    let (store, _path) = temp_store("fact-context");
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::main", SymbolKind::Function, 0x1),
            BuildContextId(99), // never interned
            0,
            None,
        )],
        evidence: vec![evidence(0, BuildContextId(99), FileId(0))],
        ..empty_batch()
    };
    // Deliberately does not intern any build context at all, so
    // `BuildContextId(99)` cannot exist.
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let err = store
        .ingest_batch_unchecked(snapshot, &batch, "1.0.0", Some(1))
        .expect_err("a fact naming an uninterned build context must be rejected");
    assert!(matches!(
        err,
        codekb_store::StoreError::BuildContextNotFound {
            snapshot: s,
            build_context: BuildContextId(99),
        } if s == snapshot
    ));
}

#[test]
fn rule_norm_map_complete_flags_a_symbol_left_out_of_the_norm_map() {
    let (store, _path) = temp_store("norm-map-complete");
    let key0 = key("app::mapped", SymbolKind::Function, 0x1);
    let key1 = key("app::unmapped", SymbolKind::Function, 0x2);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![
            symbol(0, &key0, BuildContextId(0), 0, None),
            symbol(1, &key1, BuildContextId(0), 1, None),
        ],
        evidence: vec![
            evidence(0, BuildContextId(0), FileId(0)),
            evidence(1, BuildContextId(0), FileId(0)),
        ],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows = vec![NormSymbol {
        id: 0,
        stable_key: key0.clone(),
        display_name: "app::mapped".to_owned(),
        qualified_name: "app::mapped".to_owned(),
        kind: SymbolKind::Function,
        canonical_symbol_id: SymbolId(0),
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 1,
        corroborated_by_lower_authority: false,
    }];
    // `key1` (and therefore `SymbolId(1)`, the only session symbol carrying
    // it) is deliberately given no `norm_symbols` row at all: the derived
    // map (migration 11) has no separate symbol_map to leave an entry out
    // of any more, so "unmapped" is now constructed by omitting the whole
    // group's identity row instead.
    store
        .write_normalization(snapshot, &norm_rows, &[])
        .expect("write normalization");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "norm_map_complete"), "{report:#?}");
    assert_eq!(report.violations.len(), 1);
    assert!(report.violations[0].detail.contains('1'));
}

#[test]
fn norm_map_complete_is_skipped_when_normalization_never_ran() {
    // Other-rule tests above never populate the norm tables at all; this
    // confirms that omission is deliberate policy, not an accidental gap:
    // `norm_map_complete` must not fire against a snapshot that has not
    // reached `Normalizing` yet.
    let (store, _path) = temp_store("norm-map-skip");
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::main", SymbolKind::Function, 0x1),
            BuildContextId(0),
            0,
            None,
        )],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "norm_map_complete"),
        "{report:#?}"
    );
}

// --- Plan/codekb.md item 43 Stage 5: one physical shard registered under
// MULTIPLE build contexts within ONE snapshot (a shared header-block shard).
// `Store::reuse_session`/`reuse_sessions_batch` and `Store::collect_garbage`
// were already audited as N:M-correct; these tests pin the empirical
// coverage that audit found missing: that `validate_snapshot` reports a
// shared shard's own violation once per REGISTRATION (not once, and not
// duplicated by rule 8), and that a violation-free shared shard still
// validates cleanly under the doubled virtual-id bookkeeping.

/// Registers the shard `source_context` owns in `source` into a fresh
/// snapshot under `context_count` distinct, freshly interned build
/// contexts -- reproducing a header-block shard shared by that many
/// translation units within ONE snapshot (plan/codekb.md item 43). Returns
/// the destination snapshot id.
fn share_shard_across_contexts(
    store: &Store,
    source: SnapshotId,
    source_context: BuildContextId,
    context_count: usize,
) -> SnapshotId {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    for i in 0..context_count {
        let context = store
            .intern_build_context(snapshot, Language::Cxx, &format!("hash-{i}"), "{}")
            .expect("intern build context");
        store
            .reuse_session(source, source_context, snapshot, context)
            .expect("reuse_session into shared context");
    }
    snapshot
}

/// A minimal, violation-free one-symbol shard: a file, a symbol defined in
/// it, and that symbol's evidence.
fn clean_batch() -> FactBatch {
    let file0 = FileId(0);
    FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/shared.cpp".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::shared", SymbolKind::Function, 0x1),
            BuildContextId(0),
            0,
            Some(span(file0, 1)),
        )],
        evidence: vec![evidence(0, BuildContextId(0), file0)],
        ..empty_batch()
    }
}

#[test]
fn evidence_exists_violation_in_a_shard_shared_by_two_contexts_is_reported_twice() {
    let (store, _path) = temp_store("shared-violation-doubled");
    let batch = FactBatch {
        symbols: vec![symbol(
            0,
            &key("app::orphan", SymbolKind::Function, 0x1),
            BuildContextId(0),
            999, // no evidence row with this id is ingested
            None,
        )],
        ..empty_batch()
    };
    let (source, source_context) = snapshot_with_unchecked_batch(&store, &batch);

    let shared = share_shard_across_contexts(&store, source, source_context, 2);
    let report = validate_snapshot(&store, shared).expect("validate shared snapshot");
    assert!(only_rule(&report, "evidence_exists"), "{report:#?}");
    assert_eq!(
        report.violations.len(),
        2,
        "a shard's violation must be reported once per registration when the shard is shared \
         by two build contexts within one snapshot: {:#?}",
        report.violations
    );
    assert_ne!(
        report.violations[0].detail, report.violations[1].detail,
        "each registration's facts carry distinct virtual ids, so the two reports of one \
         physical violation must not have identical detail strings: {:#?}",
        report.violations
    );

    // The identical shard, registered under a single context in its own
    // snapshot, must report the same violation exactly once -- proving the
    // doubling above comes from the sharing, not from the rule itself.
    let solo = share_shard_across_contexts(&store, source, source_context, 1);
    let solo_report = validate_snapshot(&store, solo).expect("validate solo snapshot");
    assert!(
        only_rule(&solo_report, "evidence_exists"),
        "{solo_report:#?}"
    );
    assert_eq!(
        solo_report.violations.len(),
        1,
        "a single-registration shard must report its violation exactly once: {:#?}",
        solo_report.violations
    );
}

#[test]
fn fact_context_exists_reports_zero_violations_for_a_shard_shared_by_two_contexts() {
    let (store, _path) = temp_store("shared-clean-fact-context");
    let (source, source_context) = snapshot_with_batch(&store, &clean_batch());
    let shared = share_shard_across_contexts(&store, source, source_context, 2);

    let report = validate_snapshot(&store, shared).expect("validate shared snapshot");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "fact_context_exists"),
        "sharing a shard across two build contexts within one snapshot must never, by itself, \
         trigger fact_context_exists (rule 8 collapses to a per-shard check, so it does not \
         fire once per registration either): {:#?}",
        report.violations
    );
}

#[test]
fn clean_shard_shared_by_two_contexts_validates_with_zero_violations() {
    let (store, _path) = temp_store("shared-clean-zero-violations");
    let (source, source_context) = snapshot_with_batch(&store, &clean_batch());
    let shared = share_shard_across_contexts(&store, source, source_context, 2);

    // `validate_snapshot` runs `verify_family_total` against
    // `Store::fact_counts` (the virtual, registration-multiplied totals)
    // before any rule executes; if the virtual-id bookkeeping were
    // inconsistent under multiplicity, this call would fail with
    // `ValidateError::FactFamilyCountMismatch` instead of returning a
    // report at all, so a successful `expect` here is itself part of what
    // this test pins.
    let report = validate_snapshot(&store, shared).expect("validate shared snapshot");
    assert!(
        report.violations.is_empty(),
        "a violation-free shard shared by two contexts must validate cleanly: {:#?}",
        report.violations
    );
    assert_eq!(
        report.metrics.symbols, 2,
        "one virtual symbol per registration of the shared shard"
    );
}

// --- Part 3: merge-time candidate-set widening overlay rules ---

/// Builds a minimal snapshot with one `candidate_set` call site
/// (`CallSiteId(0)`, base completeness `base`) whose caller (`SymbolId(0)`)
/// is normalized to norm id `0`, advanced to `Normalizing` (but not past
/// it -- `validate_snapshot` does not care about lifecycle state, matching
/// this file's other overlay-table tests).
fn snapshot_with_one_candidate_set_call_site(
    store: &Store,
    base: CandidateCompleteness,
) -> SnapshotId {
    let caller_key = key("app::caller", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![symbol(0, &caller_key, BuildContextId(0), 0, None)],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::CandidateSet(base),
            build_context: BuildContextId(0),
            evidence: EvidenceId(0),
        }],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(store, &batch);

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows = vec![NormSymbol {
        id: 0,
        stable_key: caller_key,
        display_name: "app::caller".to_owned(),
        qualified_name: "app::caller".to_owned(),
        kind: SymbolKind::Function,
        canonical_symbol_id: SymbolId(0),
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 1,
        corroborated_by_lower_authority: false,
    }];
    store
        .write_normalization(snapshot, &norm_rows, &[])
        .expect("write normalization");
    snapshot
}

#[test]
fn rule_effective_completeness_never_stronger_flags_a_stronger_effective_value() {
    let (store, _path) = temp_store("effective-stronger");
    // Base is `partial`, the weakest classification; any effective value
    // above it is exactly what this rule forbids.
    let snapshot =
        snapshot_with_one_candidate_set_call_site(&store, CandidateCompleteness::Partial);
    store
        .write_effective_completeness(
            snapshot,
            &[(
                CallSiteId(0),
                CandidateCompleteness::CompleteWithinBuildContext,
            )],
        )
        .expect("write effective completeness");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "effective_completeness_never_stronger"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn effective_completeness_weaker_than_or_equal_to_base_is_not_a_violation() {
    let (store, _path) = temp_store("effective-weaker");
    let snapshot = snapshot_with_one_candidate_set_call_site(
        &store,
        CandidateCompleteness::CompleteWithinBuildContext,
    );
    // Degrading (the only direction Part 3's own widening pass ever
    // writes) and recording the exact same value are both legal.
    store
        .write_effective_completeness(snapshot, &[(CallSiteId(0), CandidateCompleteness::Partial)])
        .expect("write effective completeness");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "effective_completeness_never_stronger"),
        "{report:#?}"
    );
}

#[test]
fn rule_widened_targets_reference_valid_norm_symbols_flags_dangling_references() {
    let (store, _path) = temp_store("widened-dangling");
    let snapshot =
        snapshot_with_one_candidate_set_call_site(&store, CandidateCompleteness::RepositoryLocal);
    // References a call site that was never ingested and a norm id that
    // was never assigned.
    store
        .write_widened_call_targets(
            snapshot,
            &[(CallSiteId(99), 42, EdgeProvenance::CrossContext)],
        )
        .expect("write widened call targets");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "widened_targets_reference_valid_norm_symbols"),
        "{report:#?}"
    );
    assert_eq!(
        report.violations.len(),
        2,
        "one for the missing call site, one for the missing norm symbol: {report:#?}"
    );
}

#[test]
fn widened_targets_referencing_a_real_call_site_and_norm_symbol_is_not_a_violation() {
    let (store, _path) = temp_store("widened-valid");
    let snapshot =
        snapshot_with_one_candidate_set_call_site(&store, CandidateCompleteness::RepositoryLocal);
    store
        .write_widened_call_targets(
            snapshot,
            &[(CallSiteId(0), 0, EdgeProvenance::CrossContext)],
        )
        .expect("write widened call targets");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "widened_targets_reference_valid_norm_symbols"),
        "{report:#?}"
    );
}

// --- Stage FP-2: rule 10's function-pointer-binding carve-out ---

/// Builds a minimal snapshot with one `Unresolved(failure)` call site
/// (`CallSiteId(0)`) whose caller (`SymbolId(0)`) is normalized to norm id
/// `0` -- the Stage FP-2 counterpart of
/// [`snapshot_with_one_candidate_set_call_site`], used to exercise rule 10's
/// documented carve-out for a function-pointer-binding-derived
/// `effective_completeness` row.
fn snapshot_with_one_unresolved_call_site(store: &Store, failure: ResolutionFailure) -> SnapshotId {
    let caller_key = key("app::caller", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.c".to_owned(),
        }],
        symbols: vec![symbol(0, &caller_key, BuildContextId(0), 0, None)],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Unresolved(failure),
            build_context: BuildContextId(0),
            evidence: EvidenceId(0),
        }],
        evidence: vec![evidence(0, BuildContextId(0), FileId(0))],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(store, &batch);

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows = vec![NormSymbol {
        id: 0,
        stable_key: caller_key,
        display_name: "app::caller".to_owned(),
        qualified_name: "app::caller".to_owned(),
        kind: SymbolKind::Function,
        canonical_symbol_id: SymbolId(0),
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 1,
        corroborated_by_lower_authority: false,
    }];
    store
        .write_normalization(snapshot, &norm_rows, &[])
        .expect("write normalization");
    snapshot
}

#[test]
fn function_pointer_binding_carve_out_with_effective_unknown_is_not_a_violation() {
    let (store, _path) = temp_store("fp-binding-carve-out-legal");
    let snapshot = snapshot_with_one_unresolved_call_site(
        &store,
        ResolutionFailure::UnknownFunctionPointerTarget,
    );
    store
        .write_effective_completeness(snapshot, &[(CallSiteId(0), CandidateCompleteness::Unknown)])
        .expect("write effective completeness");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "effective_completeness_never_stronger"),
        "the documented carve-out (Unresolved(UnknownFunctionPointerTarget) + effective Unknown) \
         must not be flagged: {report:#?}"
    );
}

#[test]
fn function_pointer_binding_carve_out_rejects_a_non_unknown_effective_value() {
    let (store, _path) = temp_store("fp-binding-carve-out-wrong-value");
    let snapshot = snapshot_with_one_unresolved_call_site(
        &store,
        ResolutionFailure::UnknownFunctionPointerTarget,
    );
    // Only `Unknown` is legal for this carve-out -- `Partial` (or any other
    // value) still invents a completeness statement the base resolution
    // never carried.
    store
        .write_effective_completeness(snapshot, &[(CallSiteId(0), CandidateCompleteness::Partial)])
        .expect("write effective completeness");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "effective_completeness_never_stronger"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

#[test]
fn function_pointer_binding_carve_out_does_not_apply_to_other_unresolved_reasons() {
    let (store, _path) = temp_store("fp-binding-carve-out-wrong-reason");
    // A DIFFERENT `Unresolved` failure reason: the carve-out is exact, not a
    // general "any Unresolved site may carry effective_completeness"
    // relaxation.
    let snapshot = snapshot_with_one_unresolved_call_site(&store, ResolutionFailure::ParseFailure);
    store
        .write_effective_completeness(snapshot, &[(CallSiteId(0), CandidateCompleteness::Unknown)])
        .expect("write effective completeness");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        only_rule(&report, "effective_completeness_never_stronger"),
        "{report:#?}"
    );
    assert_eq!(report.violations.len(), 1);
}

// --- `CallSiteResolver`'s offset-tie hazard: reproduces the live kernel
// failure (8,771 rule-10 "effective completeness references missing call
// site N" violations) whose root cause was `CallSiteResolver::build`
// sorting registrations by `call_site_offset` alone. See that type's own
// doc comment for the full argument; this fixture builds the exact tie
// shape via public store APIs, mirroring
// `codekb-store::tests::setup_symbol_offset_tie_fixture`'s construction one
// family over (call sites here, symbols there).

/// Shard A: a file, one symbol (`app::caller`), one `candidate_set` call
/// site it makes (base completeness `repository_local`), and their shared
/// evidence -- nonzero counts in every family, so it can carry the widened
/// call site rule 10 checks.
fn call_site_bearing_batch() -> FactBatch {
    let file0 = FileId(0);
    FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/caller.cpp".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::caller", SymbolKind::Function, 0x1),
            BuildContextId(0),
            0,
            Some(span(file0, 1)),
        )],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(file0, 2),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: BuildContextId(0),
            evidence: EvidenceId(0),
        }],
        evidence: vec![evidence(0, BuildContextId(0), file0)],
        ..empty_batch()
    }
}

/// Shard B: a header with SOME symbols but ZERO call sites -- the real
/// shape the bug report's own module docs call out ("a header block with
/// symbols but no call sites leaves `call_site_offset` unchanged"). Unlike
/// [`call_site_bearing_batch`] (always ingested as `dest`'s first build
/// context, so `BuildContextId(0)` is correct there), this shard is
/// ingested into a `dest` that already holds an earlier context, so its own
/// build context must be passed in rather than hardcoded.
fn header_batch_without_call_sites(build_context: BuildContextId) -> FactBatch {
    let file0 = FileId(0);
    FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/header.h".to_owned(),
        }],
        symbols: vec![symbol(
            0,
            &key("app::header_decl", SymbolKind::Function, 0x2),
            build_context,
            0,
            None,
        )],
        evidence: vec![evidence(0, build_context, file0)],
        ..empty_batch()
    }
}

/// Builds the offset-tie shape [`crate::validate::CallSiteResolver`]'s doc
/// comment describes:
///
/// 1. A "source" snapshot ingests shard A ([`call_site_bearing_batch`]).
/// 2. `dest` [`Store::reuse_session`]s shard A in as its FIRST registration
///    (`context_a1`) -- shard A's group's first appearance, so
///    `distinct_shard_groups` places it at group index `0`.
/// 3. `dest` freshly ingests shard B
///    ([`header_batch_without_call_sites`]: symbols but zero call sites)
///    under `context_b` -- shard B's only registration, and its group's
///    first appearance, landing at group index `1` (strictly after shard
///    A's).
/// 4. `dest` [`Store::reuse_session`]s shard A in a SECOND time
///    (`context_a2`). Shard A's fixed, nonzero call-site count means step 2
///    already advanced the running call-site offset past shard B's zero
///    contribution in step 3, so this second registration's
///    `call_site_offset` lands exactly on the value shard B's registration
///    also recorded -- the tie.
///
/// Returns `dest` and shard A's second registration's own virtual call-site
/// id for local call site `0` -- the id `CallSiteResolver::locate` shadowed
/// with shard B's (call-site-less) registration before the fix.
fn setup_call_site_offset_tie_fixture(tag: &str) -> (Store, SnapshotId, CallSiteId) {
    let (store, _path) = temp_store(tag);

    let (source, source_context) = snapshot_with_batch(&store, &call_site_bearing_batch());

    let dest = store.create_snapshot(1, "test").expect("create dest");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let context_a1 = store
        .intern_build_context(dest, Language::Cxx, "hash-a1", "{}")
        .expect("intern context a1");
    store
        .reuse_session(source, source_context, dest, context_a1)
        .expect("reuse shard A into dest as its first registration");

    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-b", "{}")
        .expect("intern context b");
    store
        .ingest_batch(
            dest,
            &header_batch_without_call_sites(context_b),
            "1.0.0",
            Some(1),
        )
        .expect("ingest shard B (zero call sites)");

    let context_a2 = store
        .intern_build_context(dest, Language::Cxx, "hash-a2", "{}")
        .expect("intern context a2");
    store
        .reuse_session(source, source_context, dest, context_a2)
        .expect("reuse shard A into dest a second time, tying shard B's call_site_offset");

    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    let covering_group = groups.first().expect("shard A's group");
    assert_eq!(
        covering_group.registrations.len(),
        2,
        "shard A must be registered twice"
    );
    let a_second = covering_group
        .registrations
        .get(1)
        .expect("shard A's second registration");
    let tied_call_site =
        CallSiteId(u32::try_from(a_second.call_site_offset).expect("call_site_offset fits a u32"));

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing (write_effective_completeness requires it)");

    (store, dest, tied_call_site)
}

/// Confirms [`setup_call_site_offset_tie_fixture`] actually built the tie
/// shape its own doc comment claims -- see
/// `codekb-store::tests::symbol_offset_tie_fixture_actually_ties`'s twin for
/// why this is checked independently of the rule-10 check below.
#[test]
fn call_site_offset_tie_fixture_actually_ties() {
    let (store, dest, _tied_call_site) = setup_call_site_offset_tie_fixture("tie-fixture-shape");
    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    assert_eq!(
        groups.len(),
        2,
        "shard A and shard B must be two distinct physical shards"
    );
    let covering_group = groups.first().expect("shard A's group");
    let tied_group = groups.get(1).expect("shard B's group");
    assert_eq!(tied_group.registrations.len(), 1);
    let a_second = covering_group
        .registrations
        .get(1)
        .expect("shard A's second registration");
    let b_first = tied_group
        .registrations
        .first()
        .expect("shard B's only registration");
    assert_eq!(
        a_second.call_site_offset, b_first.call_site_offset,
        "shard A's second registration must tie shard B's only registration on call_site_offset"
    );
}

/// [`crate::validate::CallSiteResolver`], built over
/// [`setup_call_site_offset_tie_fixture`]'s tied shards, must resolve rule
/// 10's `effective_completeness` overlay against shard A's SECOND
/// registration's own call site, not shard B's tied, call-site-less one.
/// Before the fix, this misresolved to shard B and reported the exact
/// symptom the live kernel run hit: "effective completeness references
/// missing call site N".
#[test]
fn rule_effective_completeness_never_stronger_resolves_correctly_across_a_call_site_offset_tie() {
    let (store, dest, tied_call_site) =
        setup_call_site_offset_tie_fixture("effective-completeness-offset-tie");
    // Weaker than the base (`repository_local`): a legitimate widening, not
    // itself a rule-10 violation once resolved to the right physical row.
    store
        .write_effective_completeness(dest, &[(tied_call_site, CandidateCompleteness::Partial)])
        .expect("write effective completeness");

    let report = validate_snapshot(&store, dest).expect("validate");
    assert!(
        report
            .violations
            .iter()
            .all(|v| v.rule != "effective_completeness_never_stronger"),
        "a correctly-resolved, weaker-than-base effective completeness row on shard A's tied \
         second registration must not be a violation: {:#?}",
        report.violations
    );
}

// --- Rule 9's in-memory replacement for the per-symbol `Store::norm_id_of`
// round trip: pinned two ways -- through `validate_snapshot` end to end
// (matching this file's existing store-backed style) and directly against
// the pure functions the store round trip was replaced with (matching
// `codekb-query/src/tests/dense_ids.rs`'s style, which needs no database at
// all to exercise a precondition about the shape of already-read data).

#[test]
fn rule_norm_map_complete_flags_a_canonical_symbol_that_does_not_map_back() {
    let (store, _path) = temp_store("norm-map-complete-wrong-back-mapping");
    let key0 = key("app::a", SymbolKind::Function, 0x1);
    let key1 = key("app::b", SymbolKind::Function, 0x2);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/main.cpp".to_owned(),
        }],
        symbols: vec![
            symbol(0, &key0, BuildContextId(0), 0, None),
            symbol(1, &key1, BuildContextId(0), 1, None),
        ],
        evidence: vec![
            evidence(0, BuildContextId(0), FileId(0)),
            evidence(1, BuildContextId(0), FileId(0)),
        ],
        ..empty_batch()
    };
    let (snapshot, _bc) = snapshot_with_batch(&store, &batch);

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows = vec![
        NormSymbol {
            id: 0,
            stable_key: key0.clone(),
            display_name: "app::a".to_owned(),
            qualified_name: "app::a".to_owned(),
            kind: SymbolKind::Function,
            canonical_symbol_id: SymbolId(0),
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 1,
            corroborated_by_lower_authority: false,
        },
        NormSymbol {
            id: 1,
            stable_key: key1.clone(),
            display_name: "app::b".to_owned(),
            qualified_name: "app::b".to_owned(),
            kind: SymbolKind::Function,
            // Deliberately wrong: `SymbolId(0)`'s own genuine stable key is
            // `key0` (norm id 0's group), not `key1` -- the derived map
            // (migration 11) resolves any symbol's norm id purely from its
            // own `stable_key_id`, so a hand-written "symbol 1 mapped to the
            // wrong norm id" pairing is no longer constructable at all;
            // this instead builds a canonical-round-trip violation: norm
            // row 1 names a canonical symbol that actually belongs to a
            // different group, so it derives back to norm id 0, not 1.
            canonical_symbol_id: SymbolId(0),
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 1,
            corroborated_by_lower_authority: false,
        },
    ];
    // Both session symbols are mapped (so rule 9's "unmapped symbol" pass
    // finds nothing): symbol 0 derives to norm id 0 via `key0`, symbol 1
    // derives to norm id 1 via `key1`.
    store
        .write_normalization(snapshot, &norm_rows, &[])
        .expect("write normalization");

    let report = validate_snapshot(&store, snapshot).expect("validate");
    assert!(only_rule(&report, "norm_map_complete"), "{report:#?}");
    assert_eq!(report.violations.len(), 1, "{report:#?}");
    assert!(
        report.violations[0]
            .detail
            .contains("maps back to norm id 0 instead"),
        "{report:#?}"
    );
}

fn validation_symbol(id: u32) -> ValidationSymbol {
    ValidationSymbol {
        id: SymbolId(id),
        build_context: BuildContextId(0),
        definition: None,
        evidence: EvidenceId(0),
        language: Language::Cxx,
    }
}

#[test]
fn verify_dense_symbol_ids_accepts_a_dense_sequence() {
    let symbols = vec![
        validation_symbol(0),
        validation_symbol(1),
        validation_symbol(2),
    ];
    verify_dense_symbol_ids(&symbols).expect("dense sequence must be valid");
}

#[test]
fn verify_dense_symbol_ids_accepts_an_empty_snapshot() {
    verify_dense_symbol_ids(&[]).expect("empty snapshot is dense");
}

#[test]
fn verify_dense_symbol_ids_rejects_a_gap() {
    // id 1 is missing: 0, 2 instead of 0, 1.
    let symbols = vec![validation_symbol(0), validation_symbol(2)];
    let result = verify_dense_symbol_ids(&symbols);
    assert!(
        result.is_err(),
        "a gap in the virtual id sequence must be rejected, not silently misindexed"
    );
}

#[test]
fn verify_dense_symbol_ids_rejects_a_duplicate_id() {
    let symbols = vec![validation_symbol(0), validation_symbol(0)];
    let result = verify_dense_symbol_ids(&symbols);
    assert!(result.is_err(), "a duplicated virtual id must be rejected");
}

#[test]
fn verify_dense_symbol_ids_rejects_an_out_of_range_first_id() {
    let symbols = vec![validation_symbol(5)];
    let result = verify_dense_symbol_ids(&symbols);
    assert!(
        result.is_err(),
        "an out-of-range starting id must be rejected"
    );
}

#[test]
fn dense_symbol_to_norm_map_and_lookup_resolve_a_complete_mapping() {
    let pairs = vec![(SymbolId(0), 10), (SymbolId(1), 10), (SymbolId(2), 11)];
    let table = dense_symbol_to_norm_map(3, &pairs);
    assert_eq!(lookup_norm_id(&table, SymbolId(0)), Some(10));
    assert_eq!(lookup_norm_id(&table, SymbolId(1)), Some(10));
    assert_eq!(lookup_norm_id(&table, SymbolId(2)), Some(11));
}

#[test]
fn dense_symbol_to_norm_map_leaves_an_unmapped_symbol_as_none() {
    // Only symbols 0 and 2 are mapped; symbol 1 never receives a norm id --
    // this is exactly the "unmapped session symbol" violation direction
    // `rule_norm_map_complete_flags_a_symbol_left_out_of_the_norm_map` pins
    // end to end.
    let pairs = vec![(SymbolId(0), 10), (SymbolId(2), 11)];
    let table = dense_symbol_to_norm_map(3, &pairs);
    assert_eq!(lookup_norm_id(&table, SymbolId(0)), Some(10));
    assert_eq!(
        lookup_norm_id(&table, SymbolId(1)),
        None,
        "an unmapped symbol must resolve to None, not a default norm id"
    );
    assert_eq!(lookup_norm_id(&table, SymbolId(2)), Some(11));
}

#[test]
fn dense_symbol_to_norm_map_ignores_a_pair_outside_the_declared_symbol_count() {
    // A mapping entry naming a symbol id outside `0..symbol_count` must not
    // panic or corrupt neighboring slots -- it is simply never observed by
    // any lookup a real caller would perform (see
    // `dense_symbol_to_norm_map`'s doc comment).
    let pairs = vec![(SymbolId(0), 10), (SymbolId(99), 11)];
    let table = dense_symbol_to_norm_map(1, &pairs);
    assert_eq!(lookup_norm_id(&table, SymbolId(0)), Some(10));
}

#[test]
fn lookup_norm_id_rejects_an_out_of_range_symbol() {
    let table = dense_symbol_to_norm_map(1, &[(SymbolId(0), 10)]);
    assert_eq!(
        lookup_norm_id(&table, SymbolId(5)),
        None,
        "an out-of-range lookup must resolve to None, not panic"
    );
}

/// Plan/codekb.md's incremental-update performance work, Part B: `id_in_range`
/// is the range-check replacement for a `HashSet<Id>::contains` membership
/// test -- `id < total` and nothing else.
#[test]
fn id_in_range_accepts_every_id_below_total_and_rejects_the_rest() {
    assert!(id_in_range(0, 3));
    assert!(id_in_range(2, 3));
    assert!(!id_in_range(3, 3), "id == total is out of range");
    assert!(!id_in_range(4, 3), "id > total is out of range");
    assert!(!id_in_range(0, 0), "an empty family has no valid id at all");
}

/// `verify_family_total` is the guard that makes a range check sound: it
/// must accept when the loaded collection's length matches the
/// authoritative total, and reject -- naming both numbers -- when a
/// truncated (or otherwise inconsistent) read would make a range check
/// silently trust a smaller-than-real total.
#[test]
fn verify_family_total_accepts_a_matching_count() {
    verify_family_total("symbols", 5, 5).expect("matching counts must be accepted");
}

#[test]
fn verify_family_total_rejects_a_truncated_read() {
    let err = verify_family_total("evidence", 3, 10)
        .expect_err("a loaded count below the authoritative total must be rejected");
    match err {
        crate::ValidateError::FactFamilyCountMismatch {
            family,
            loaded,
            authoritative,
        } => {
            assert_eq!(family, "evidence");
            assert_eq!(loaded, 3);
            assert_eq!(authoritative, 10);
        }
        other => panic!("expected FactFamilyCountMismatch, got {other:?}"),
    }
}

/// Rule 8 (`fact_context_exists`), collapsed to a per-shard check (plan/
/// codekb.md's incremental-update performance work, Part B): a registered
/// shard whose build context was never interned must still be flagged --
/// exactly the corruption the old per-fact loop caught, just checked once
/// per shard instead of once per fact. No fixture can build this scenario
/// through any ingestion path any more (see this module's own doc comment
/// and `ingesting_facts_for_an_uninterned_build_context_is_rejected_at_ingest_time`),
/// so this exercises the pure function directly, the same way
/// `verify_dense_symbol_ids`'s own tests do.
#[test]
fn check_fact_context_exists_flags_a_registered_shard_with_an_undeclared_context() {
    let declared: HashSet<BuildContextId> = [BuildContextId(0)].into_iter().collect();
    let registered_shards = vec![BuildContextId(0), BuildContextId(1)];
    let mut violations = Vec::new();
    check_fact_context_exists(&registered_shards, &declared, &mut violations);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].rule, "fact_context_exists");
    assert!(violations[0].detail.contains('1'));
}

#[test]
fn check_fact_context_exists_accepts_every_registered_shard_when_all_contexts_are_declared() {
    let declared: HashSet<BuildContextId> =
        [BuildContextId(0), BuildContextId(1)].into_iter().collect();
    let registered_shards = vec![BuildContextId(0), BuildContextId(1)];
    let mut violations: Vec<Violation> = Vec::new();
    check_fact_context_exists(&registered_shards, &declared, &mut violations);
    assert!(violations.is_empty());
}

// --- Plan/codekb.md item 43 Stage 6e: equivalence test for the per-shard/
// per-registration rewrite of `validate_snapshot`, against a fixture
// exercising several DIFFERENT rules at once (`evidence_exists`,
// `exact_has_one_must_target`, `span_files_declared`) on a shard shared by
// two build contexts within one snapshot -- so the report must show each
// violation TWICE, with each registration's own virtual ids, interleaved in
// the same family-major order the pre-Stage-6e flat-`Vec` reads produced.
//
// The expected `violations`/metrics below were captured by running this
// exact fixture through the pre-Stage-6e implementation (the version of
// `validate_snapshot`/`check_evidence_exists`/`check_resolution_target_shapes`/
// `check_span_files_declared` at commit 7464acf, before this stage's
// rewrite) via a throwaway probe test that printed `report.violations` and
// every `Metrics` field, then pasted verbatim here. That probe test (and
// the temporary revert used to run it) was not committed; only this
// encoded expectation was kept, so the pre-Stage-6e code no longer needs to
// exist anywhere for this test to keep proving equivalence.
#[test]
fn stage_6e_equivalence_multi_rule_shared_shard_matches_pre_stage_6e_report() {
    let (store, _path) = temp_store("stage-6e-equivalence");
    let caller_key = key("app::probe", SymbolKind::Function, 0x1);
    let batch = FactBatch {
        symbols: vec![symbol(
            0,
            &caller_key,
            BuildContextId(0),
            999,                       // dangling evidence: rule `evidence_exists`
            Some(span(FileId(42), 1)), // undeclared file: rule `span_files_declared`
        )],
        call_sites: vec![CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(FileId(0), 1), // undeclared file (no files declared at all)
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            // zero targets on an `Exact` call site: rule `exact_has_one_must_target`
            resolution: Resolution::Exact,
            build_context: BuildContextId(0),
            evidence: EvidenceId(999), // dangling evidence: rule `evidence_exists`
        }],
        ..empty_batch()
    };
    let (source, source_context) = snapshot_with_unchecked_batch(&store, &batch);
    let shared = share_shard_across_contexts(&store, source, source_context, 2);

    let report = validate_snapshot(&store, shared).expect("validate shared snapshot");

    let expected_violations: Vec<(&str, &str)> = vec![
        (
            "evidence_exists",
            "symbol 0 references missing evidence 999",
        ),
        (
            "evidence_exists",
            "symbol 1 references missing evidence 999",
        ),
        (
            "evidence_exists",
            "call site 0 references missing evidence 999",
        ),
        (
            "evidence_exists",
            "call site 1 references missing evidence 999",
        ),
        (
            "exact_has_one_must_target",
            "call site 0 is exact but has 0 target(s), expected exactly one",
        ),
        (
            "exact_has_one_must_target",
            "call site 1 is exact but has 0 target(s), expected exactly one",
        ),
        (
            "span_files_declared",
            "symbol 0 definition references undeclared file 42",
        ),
        (
            "span_files_declared",
            "symbol 1 definition references undeclared file 42",
        ),
        (
            "span_files_declared",
            "call site 0 span references undeclared file 0",
        ),
        (
            "span_files_declared",
            "call site 1 span references undeclared file 0",
        ),
    ];
    let actual_violations: Vec<(&str, &str)> = report
        .violations
        .iter()
        .map(|v| (v.rule, v.detail.as_str()))
        .collect();
    assert_eq!(
        actual_violations, expected_violations,
        "violations (including order) must match the pre-Stage-6e report exactly: {:#?}",
        report.violations
    );

    let metrics = &report.metrics;
    assert_eq!(metrics.symbols, 2, "one virtual symbol per registration");
    assert_eq!(metrics.relations, 0);
    assert_eq!(
        metrics.call_sites.exact, 2,
        "one virtual call site per registration"
    );
    assert_eq!(metrics.call_sites.candidate_set, 0);
    assert_eq!(metrics.call_sites.unresolved, 0);
    assert!((metrics.unresolved_rate - 0.0).abs() < 1e-9);
    assert!((metrics.facts_with_source_span - 1.0).abs() < 1e-9);
    assert_eq!(metrics.contexts.discovered, 2);
    assert_eq!(metrics.contexts.indexed, 0);
    assert_eq!(metrics.contexts.failed, 0);
    assert_eq!(metrics.norm.session_symbols, 2);
    assert_eq!(metrics.norm.norm_symbols, 0);
    assert_eq!(metrics.norm.cross_context_groups, 0);
    assert_eq!(metrics.symbols_by_language.cxx, 2);
    assert_eq!(metrics.symbols_by_language.rust, 0);
    assert_eq!(metrics.symbols_by_language.c, 0);
}
