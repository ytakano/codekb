//! [`build_fixture`]: the one rich snapshot every test in this crate
//! exercises.
//!
//! Scenario (8 norm symbols, 2 build contexts, one cross-context group):
//!
//! * `app::IFace` (trait) is implemented by `app::Derived`.
//! * `app::Derived::method` overrides `app::Base::method`.
//! * `app::Caller` exactly calls `app::Derived::method` (`CS0`), and
//!   references `app::shared_util` (a `references` relation).
//! * `app::Caller` also has one unresolved call (`CS2`, an unknown function
//!   pointer target) -- the frontier fixture -- and one candidate-set call
//!   whose visible candidate set is empty (`CS5`, virtual dispatch with a
//!   declared target but zero `call_target` rows) -- the empty-candidate
//!   fixture (docs/semantic-model.md section 3.1): a legitimate answer,
//!   never folded into the unresolved frontier. `CS5`'s declared target is
//!   `app::IFace` (not `app::Base::method`) *specifically* so it carries no
//!   `overrides` chain: Part 3's merge-time widening would otherwise
//!   backfill it with `app::Derived::method` (a real, intended effect --
//!   see `CS3`/`CS4` below -- but not the one this fixture's empty-candidate
//!   scenario means to exercise).
//! * `app::PrivateHelper` exactly calls `app::Base::method` (`CS1`) *and*
//!   candidate-calls it a second time via virtual dispatch (`CS4`) -- two
//!   independent one-hop paths, for the `max_paths` truncation test.
//!   `CS4`'s declared target (`app::Base::method`) *does* carry an
//!   `overrides` chain to `app::Derived::method`, so Part 3's merge-time
//!   widening legitimately backfills it with a `cross_context` edge to
//!   `Derived::method` -- which, chained through `CS3` below, opens a real
//!   third `PrivateHelper -> Derived::method -> Base::method` path a full
//!   (uncapped) `find_paths` query must report.
//! * `app::Derived::method` also candidate-calls `app::Base::method` via
//!   virtual dispatch (`CS3`): combined with `CS0`, this gives a two-hop
//!   `Caller -> Derived::method -> Base::method` path whose modality folds
//!   `Must` + `May` = `May`. (`CS3`'s own declared target also reaches
//!   `Derived::method` through the same `overrides` chain, but `Derived::method`
//!   is already `CS3`'s caller and never one of its base targets, so
//!   widening it would only ever add a self-loop -- harmless, and excluded
//!   from every test's assertions here since a self-loop can never appear on
//!   a simple path.)
//! * Critically, `app::Caller` has *no* direct call edge to
//!   `app::Base::method` at all: the only way `Caller` is possibly
//!   affected by a change to `Base::method` is through the override on
//!   `Derived::method`, so `explain_impact` exercises the override-mediated
//!   branch precisely there.
//! * `app::shared_util` has two session symbols with the same stable key,
//!   one per build context (`bc0`, `bc1`), with different visibility and
//!   definitions -- the cross-context stable-key group.
//! * `bc0` has one succeeded extractor run; `bc1` has one failed run --
//!   the coverage fixture (requested=2, indexed=1, failed=1). Part 3's
//!   snapshot-wide degradation rule reacts to `bc1`'s failure regardless of
//!   which build context a candidate-set call site belongs to, so every
//!   non-`partial` candidate set in this fixture (`CS4`, `CS5`) has an
//!   *effective* completeness of `partial` -- `CS3` is already `partial` and
//!   so is unaffected.

use std::path::PathBuf;
use std::sync::Arc;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotId,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::{ExtractorRunStatus, Store};

/// The fixture snapshot plus every norm id a test needs to name a symbol.
pub(crate) struct Fixture {
    pub(crate) store: Arc<Store>,
    pub(crate) snapshot: SnapshotId,
    pub(crate) iface: u32,
    pub(crate) base: u32,
    pub(crate) base_method: u32,
    pub(crate) derived: u32,
    pub(crate) derived_method: u32,
    pub(crate) caller: u32,
    pub(crate) private_helper: u32,
    pub(crate) shared_util: u32,
    pub(crate) bc0: BuildContextId,
    pub(crate) bc1: BuildContextId,
}

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-query-test-{tag}-{}.sqlite3",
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

#[allow(clippy::too_many_arguments, reason = "test code: fixture builder")]
fn symbol(
    id: u32,
    stable_key: &StableSymbolKey,
    visibility: Visibility,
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
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

/// `CallSiteId`s for every call site the fixture defines, exported for
/// tests that want to name a specific call site (e.g. checking a
/// [`crate::FrontierSite`]).
pub(crate) mod call_site {
    use codekb_schema::CallSiteId;

    pub(crate) const CALLER_CALLS_DERIVED_METHOD: CallSiteId = CallSiteId(0);
    pub(crate) const PRIVATE_HELPER_CALLS_BASE_METHOD_EXACT: CallSiteId = CallSiteId(1);
    pub(crate) const CALLER_UNRESOLVED: CallSiteId = CallSiteId(2);
    pub(crate) const DERIVED_METHOD_CALLS_BASE_METHOD_CANDIDATE: CallSiteId = CallSiteId(3);
    pub(crate) const PRIVATE_HELPER_CALLS_BASE_METHOD_CANDIDATE: CallSiteId = CallSiteId(4);
    pub(crate) const CALLER_EMPTY_CANDIDATE: CallSiteId = CallSiteId(5);
}

#[allow(clippy::too_many_lines, reason = "test code: one full fixture batch")]
pub(crate) fn build_fixture(tag: &str) -> Fixture {
    let (store, _path) = temp_store(tag);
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
    let file1 = FileId(1);

    const IFACE: u32 = 0;
    const BASE: u32 = 1;
    const BASE_METHOD: u32 = 2;
    const DERIVED: u32 = 3;
    const DERIVED_METHOD: u32 = 4;
    const CALLER: u32 = 5;
    const PRIVATE_HELPER: u32 = 6;
    const SHARED_UTIL_A: u32 = 7;
    // bc1's shard has exactly one symbol, so its own dense numbering (`plan/
    // codekb.md`'s O-3 shard-sharing redesign: every shard's ids are
    // exactly `0..count`) restarts at 0, independent of `bc0`'s ids above.
    const SHARED_UTIL_B: u32 = 0;

    let iface_key = key("app::IFace", SymbolKind::Trait, 1);
    let base_key = key("app::Base", SymbolKind::Class, 2);
    let base_method_key = key("app::Base::method", SymbolKind::Method, 3);
    let derived_key = key("app::Derived", SymbolKind::Class, 4);
    let derived_method_key = key("app::Derived::method", SymbolKind::Method, 5);
    let caller_key = key("app::Caller", SymbolKind::Function, 6);
    let private_helper_key = key("app::PrivateHelper", SymbolKind::Function, 7);
    let shared_util_key = key("app::shared_util", SymbolKind::Function, 8);

    let batch = FactBatch {
        files: vec![
            FileFact {
                id: file0,
                relative_path: "src/app.cpp".to_owned(),
            },
            FileFact {
                id: file1,
                relative_path: "src/app_b.cpp".to_owned(),
            },
        ],
        types: Vec::new(),
        symbols: vec![
            symbol(IFACE, &iface_key, Visibility::Public, bc0, file0, 1, 0),
            symbol(BASE, &base_key, Visibility::Public, bc0, file0, 2, 1),
            symbol(
                BASE_METHOD,
                &base_method_key,
                Visibility::Public,
                bc0,
                file0,
                3,
                2,
            ),
            symbol(DERIVED, &derived_key, Visibility::Public, bc0, file0, 4, 3),
            symbol(
                DERIVED_METHOD,
                &derived_method_key,
                Visibility::Public,
                bc0,
                file0,
                5,
                4,
            ),
            symbol(CALLER, &caller_key, Visibility::Public, bc0, file0, 6, 5),
            symbol(
                PRIVATE_HELPER,
                &private_helper_key,
                Visibility::Private,
                bc0,
                file0,
                7,
                6,
            ),
            symbol(
                SHARED_UTIL_A,
                &shared_util_key,
                Visibility::Public,
                bc0,
                file0,
                8,
                7,
            ),
            symbol(
                SHARED_UTIL_B,
                &shared_util_key,
                Visibility::Crate,
                bc1,
                file1,
                1,
                0,
            ),
        ],
        relations: vec![
            relation(DERIVED, RelationKind::Implements, IFACE, bc0, 8),
            relation(DERIVED_METHOD, RelationKind::Overrides, BASE_METHOD, bc0, 9),
            relation(CALLER, RelationKind::References, SHARED_UTIL_A, bc0, 10),
            // `find_references` widens to `references` ∪ `constructs`
            // (docs/semantic-model.md 5.1): `Derived` is named here by both
            // a plain `references` edge (`Caller`) and a `constructs` edge
            // (`PrivateHelper`), so a test can prove the union rather than
            // either relation alone.
            relation(CALLER, RelationKind::References, DERIVED, bc0, 21),
            relation(PRIVATE_HELPER, RelationKind::Constructs, DERIVED, bc0, 22),
        ],
        call_sites: vec![
            CallSiteFact {
                id: call_site::CALLER_CALLS_DERIVED_METHOD,
                caller: SymbolId(CALLER),
                span: span(file0, 20),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(11),
            },
            CallSiteFact {
                id: call_site::PRIVATE_HELPER_CALLS_BASE_METHOD_EXACT,
                caller: SymbolId(PRIVATE_HELPER),
                span: span(file0, 21),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(13),
            },
            CallSiteFact {
                id: call_site::CALLER_UNRESOLVED,
                caller: SymbolId(CALLER),
                span: span(file0, 22),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: bc0,
                evidence: EvidenceId(15),
            },
            CallSiteFact {
                id: call_site::DERIVED_METHOD_CALLS_BASE_METHOD_CANDIDATE,
                caller: SymbolId(DERIVED_METHOD),
                span: span(file0, 23),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(BASE_METHOD)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::Partial),
                build_context: bc0,
                evidence: EvidenceId(16),
            },
            CallSiteFact {
                id: call_site::PRIVATE_HELPER_CALLS_BASE_METHOD_CANDIDATE,
                caller: SymbolId(PRIVATE_HELPER),
                span: span(file0, 24),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(BASE_METHOD)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(
                    CandidateCompleteness::CompleteWithinRepository,
                ),
                build_context: bc0,
                evidence: EvidenceId(18),
            },
            CallSiteFact {
                id: call_site::CALLER_EMPTY_CANDIDATE,
                caller: SymbolId(CALLER),
                span: span(file0, 25),
                dispatch: DispatchKind::CxxVirtual,
                // Declared target is `IFace`, not `Base::method`: see this
                // module's doc comment for why (`Base::method` carries an
                // `overrides` chain that Part 3's merge-time widening would
                // backfill, which is not what this empty-candidate scenario
                // means to exercise).
                declared_target: Some(SymbolId(IFACE)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: bc0,
                evidence: EvidenceId(20),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: call_site::CALLER_CALLS_DERIVED_METHOD,
                target: SymbolId(DERIVED_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(12),
            },
            CallTargetFact {
                call_site: call_site::PRIVATE_HELPER_CALLS_BASE_METHOD_EXACT,
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(14),
            },
            CallTargetFact {
                call_site: call_site::DERIVED_METHOD_CALLS_BASE_METHOD_CANDIDATE,
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::May,
                evidence: EvidenceId(17),
            },
            CallTargetFact {
                call_site: call_site::PRIVATE_HELPER_CALLS_BASE_METHOD_CANDIDATE,
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::May,
                evidence: EvidenceId(19),
            },
        ],
        // `bc0`'s evidence ids are dense and `0`-based (0..=22, 23 records):
        // ids 0-7 back its eight symbols (`IFACE`..`SHARED_UTIL_A`), 8-10
        // back its three relations, 11-20 back its six call sites, and
        // 12/14/17/19 (shared with the call sites' own evidence by
        // construction below) back its four call targets. `bc1` has exactly
        // one evidence record of its own (id 0, `SHARED_UTIL_B`'s), dense on
        // its own terms.
        evidence: (0..=22)
            .map(|id| evidence(id, bc0, file0))
            .chain(std::iter::once(evidence(0, bc1, file1)))
            .collect(),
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

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };

    Fixture {
        iface: norm_of(IFACE),
        base: norm_of(BASE),
        base_method: norm_of(BASE_METHOD),
        derived: norm_of(DERIVED),
        derived_method: norm_of(DERIVED_METHOD),
        caller: norm_of(CALLER),
        private_helper: norm_of(PRIVATE_HELPER),
        shared_util: norm_of(SHARED_UTIL_A),
        store: Arc::new(store),
        snapshot,
        bc0,
        bc1,
    }
}
