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

use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact, RelationKind,
    Resolution, SemanticAuthority, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact,
    SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

use crate::{change_impact, load_inputs};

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
    store.ingest_batch(snapshot, &batch).expect("ingest batch");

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

    let inputs = load_inputs(&store, snapshot).expect("load logic inputs");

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
