//! [`build_fixture`]: a store- and filesystem-backed fixture for
//! `codekb-context`'s unit tests.
//!
//! Unlike `codekb-query`'s fixture (which never reads a real file --
//! `codekb-query` only renders locations, never source text), every symbol
//! here is defined at a real line range inside a real file written to a
//! temp repository directory, so [`crate::snippet::extract`] reads actual
//! text. The store lives at that repository's own `.codekb/codekb.sqlite3`
//! (`repo.db_path()`), not an arbitrary temp path: [`crate::plan_bundle`]
//! opens its own store handle from the repository root alone (see
//! `crate::planner`'s "Definition spans" section), so the fixture's store
//! and the planner's independently-opened one must be the same file.
//!
//! # Scenario
//!
//! `app::Base::run` (norm id [`Fixture::target`]) is the query target:
//!
//! * `app::CallerA::invoke` and `app::CallerB::invoke` each have an exact
//!   (`Must`) call to it -- two exact callers.
//! * `app::MaybeCaller::maybe_invoke` calls it through virtual dispatch
//!   with a `CandidateSet` resolution -- one `May` (candidate dispatch)
//!   edge.
//! * `app::Base::run` itself has an exact call to `app::Base::helper` --
//!   one exact callee, used by the purpose-ranking test (`Modify` boosts
//!   exact callers, `Debug` boosts exact callees, so the two can trade
//!   places in rank order).
//! * `app::Derived::run` overrides it -- one override (`implementation`
//!   role).
//! * `app::Base::run` also has a second, unresolved call site (an unknown
//!   function pointer target) -- the frontier fixture, attached to the
//!   target itself so it appears in both `find_callers`' and
//!   `find_callees`' unresolved frontier.
//! * `app::CallerAAlias` has a `references` relation to the target and is
//!   defined at the *exact same span* as `app::CallerA::invoke` -- the
//!   duplicate-source-fragment fixture.
//! * `app::NoDefHelper` has a `references` relation to the target but no
//!   recorded definition at all -- the "no readable definition" fixture.

use std::path::PathBuf;
use std::sync::Arc;

use codekb_core::RepoRoot;
use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotId,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

/// Repository-relative path of the fixture's one source file.
pub(crate) const FILE_REL_PATH: &str = "src/app.cpp";

/// The fixture source file's lines, 0-indexed; a symbol defined across
/// `FILE_LINES[a..=b]` has `start_line = a + 1`, `end_line = b + 1`
/// (1-based, inclusive).
const FILE_LINES: &[&str] = &[
    "namespace app {",                 // 1
    "",                                // 2
    "struct Base {",                   // 3
    "    int run() {",                 // 4  <- Base::run start
    "        return helper();",        // 5
    "    }",                           // 6  <- Base::run end
    "    int helper() {",              // 7  <- Base::helper start
    "        return 42;",              // 8
    "    }",                           // 9  <- Base::helper end
    "};",                              // 10
    "",                                // 11
    "struct Derived : Base {",         // 12
    "    int run() {",                 // 13 <- Derived::run start
    "        return 1;",               // 14
    "    }",                           // 15 <- Derived::run end
    "};",                              // 16
    "",                                // 17
    "struct CallerA {",                // 18
    "    int invoke(Base& b) {",       // 19 <- CallerA::invoke start
    "        return b.run();",         // 20
    "    }",                           // 21 <- CallerA::invoke end
    "};",                              // 22
    "",                                // 23
    "struct CallerB {",                // 24
    "    int invoke(Base& b) {",       // 25 <- CallerB::invoke start
    "        return b.run();",         // 26
    "    }",                           // 27 <- CallerB::invoke end
    "};",                              // 28
    "",                                // 29
    "struct MaybeCaller {",            // 30
    "    int maybe_invoke(Base& b) {", // 31 <- MaybeCaller::maybe_invoke start
    "        return b.run();",         // 32
    "    }",                           // 33 <- MaybeCaller::maybe_invoke end
    "};",                              // 34
    "",                                // 35
    "}  // namespace app",             // 36
];

/// The fixture's snapshot, its temp repository root (with the real source
/// file already written), and every norm id a test needs to name a symbol.
pub(crate) struct Fixture {
    pub(crate) store: Arc<Store>,
    pub(crate) snapshot: SnapshotId,
    pub(crate) repo: RepoRoot,
    pub(crate) target: u32,
    pub(crate) caller_a: u32,
    pub(crate) caller_b: u32,
    pub(crate) maybe_caller: u32,
    pub(crate) derived_run: u32,
    pub(crate) base_helper: u32,
    pub(crate) alias: u32,
    pub(crate) no_def: u32,
}

/// Creates a fresh temp repository directory (with `.codekb/` already
/// present) at `<tmp>/codekb-context-test-<tag>-<pid>`, writes the fixture
/// source file into it, and returns a [`Store`] opened at that repository's
/// own `db_path()`.
fn temp_repo_with_store(tag: &str) -> (RepoRoot, Store) {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("codekb-context-test-{tag}-{}", std::process::id()));
    if std::fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
    std::fs::create_dir_all(dir.join(".codekb")).expect("mkdir .codekb");

    let mut content = FILE_LINES.join("\n");
    content.push('\n');
    std::fs::write(dir.join(FILE_REL_PATH), content).expect("write fixture source");

    let repo = RepoRoot::new_unchecked(dir);
    let store = Store::open(&repo.db_path()).expect("open store");
    (repo, store)
}

fn span(file: FileId, start_line: u32, end_line: u32) -> SourceSpan {
    SourceSpan {
        file,
        start_line,
        start_col: 1,
        end_line,
        end_col: 1,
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
    definition: Option<SourceSpan>,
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
        definition,
        build_context,
        visibility: Visibility::Public,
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
        source_span: Some(span(file, 1, 1)),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

/// [`CallSiteId`]s for every call site the fixture defines.
pub(crate) mod call_site {
    use codekb_schema::CallSiteId;

    pub(crate) const CALLER_A_CALLS_TARGET: CallSiteId = CallSiteId(0);
    pub(crate) const CALLER_B_CALLS_TARGET: CallSiteId = CallSiteId(1);
    pub(crate) const MAYBE_CALLER_CALLS_TARGET: CallSiteId = CallSiteId(2);
    pub(crate) const TARGET_CALLS_HELPER: CallSiteId = CallSiteId(3);
    pub(crate) const TARGET_UNRESOLVED: CallSiteId = CallSiteId(4);
}

#[allow(clippy::too_many_lines, reason = "test code: one full fixture batch")]
pub(crate) fn build_fixture(tag: &str) -> Fixture {
    let (repo, store) = temp_repo_with_store(tag);
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern bc0");

    let file0 = FileId(0);

    const TARGET: u32 = 0;
    const BASE_HELPER: u32 = 1;
    const DERIVED_RUN: u32 = 2;
    const CALLER_A: u32 = 3;
    const CALLER_B: u32 = 4;
    const MAYBE_CALLER: u32 = 5;
    const ALIAS: u32 = 6;
    const NO_DEF: u32 = 7;

    let target_key = key("app::Base::run", SymbolKind::Method, 1);
    let base_helper_key = key("app::Base::helper", SymbolKind::Method, 2);
    let derived_run_key = key("app::Derived::run", SymbolKind::Method, 3);
    let caller_a_key = key("app::CallerA::invoke", SymbolKind::Method, 4);
    let caller_b_key = key("app::CallerB::invoke", SymbolKind::Method, 5);
    let maybe_caller_key = key("app::MaybeCaller::maybe_invoke", SymbolKind::Method, 6);
    let alias_key = key("app::CallerAAlias::invoke", SymbolKind::Method, 7);
    let no_def_key = key("app::NoDefHelper", SymbolKind::Function, 8);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: FILE_REL_PATH.to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(TARGET, &target_key, Some(span(file0, 4, 6)), bc0, 0),
            symbol(
                BASE_HELPER,
                &base_helper_key,
                Some(span(file0, 7, 9)),
                bc0,
                1,
            ),
            symbol(
                DERIVED_RUN,
                &derived_run_key,
                Some(span(file0, 13, 15)),
                bc0,
                2,
            ),
            symbol(CALLER_A, &caller_a_key, Some(span(file0, 19, 21)), bc0, 3),
            symbol(CALLER_B, &caller_b_key, Some(span(file0, 25, 27)), bc0, 4),
            symbol(
                MAYBE_CALLER,
                &maybe_caller_key,
                Some(span(file0, 31, 33)),
                bc0,
                5,
            ),
            // Same span as `CALLER_A`: the duplicate-source-fragment
            // fixture.
            symbol(ALIAS, &alias_key, Some(span(file0, 19, 21)), bc0, 6),
            // No recorded definition at all: the "no readable definition"
            // fixture.
            symbol(NO_DEF, &no_def_key, None, bc0, 7),
        ],
        relations: vec![
            relation(DERIVED_RUN, RelationKind::Overrides, TARGET, bc0, 8),
            relation(ALIAS, RelationKind::References, TARGET, bc0, 9),
            relation(NO_DEF, RelationKind::References, TARGET, bc0, 10),
        ],
        call_sites: vec![
            CallSiteFact {
                id: call_site::CALLER_A_CALLS_TARGET,
                caller: SymbolId(CALLER_A),
                span: span(file0, 20, 20),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(11),
            },
            CallSiteFact {
                id: call_site::CALLER_B_CALLS_TARGET,
                caller: SymbolId(CALLER_B),
                span: span(file0, 26, 26),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(12),
            },
            CallSiteFact {
                id: call_site::MAYBE_CALLER_CALLS_TARGET,
                caller: SymbolId(MAYBE_CALLER),
                span: span(file0, 32, 32),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(TARGET)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: bc0,
                evidence: EvidenceId(13),
            },
            CallSiteFact {
                id: call_site::TARGET_CALLS_HELPER,
                caller: SymbolId(TARGET),
                span: span(file0, 5, 5),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(14),
            },
            CallSiteFact {
                id: call_site::TARGET_UNRESOLVED,
                caller: SymbolId(TARGET),
                span: span(file0, 5, 5),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: bc0,
                evidence: EvidenceId(15),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: call_site::CALLER_A_CALLS_TARGET,
                target: SymbolId(TARGET),
                modality: EdgeModality::Must,
                evidence: EvidenceId(16),
            },
            CallTargetFact {
                call_site: call_site::CALLER_B_CALLS_TARGET,
                target: SymbolId(TARGET),
                modality: EdgeModality::Must,
                evidence: EvidenceId(17),
            },
            CallTargetFact {
                call_site: call_site::MAYBE_CALLER_CALLS_TARGET,
                target: SymbolId(TARGET),
                modality: EdgeModality::May,
                evidence: EvidenceId(18),
            },
            CallTargetFact {
                call_site: call_site::TARGET_CALLS_HELPER,
                target: SymbolId(BASE_HELPER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(19),
            },
        ],
        evidence: (0..=19).map(|id| evidence(id, bc0, file0)).collect(),
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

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
    store.activate_snapshot(snapshot).expect("ready -> active");

    let norm_of = |id: u32| {
        store
            .norm_id_of(snapshot, SymbolId(id))
            .expect("norm_id_of")
            .unwrap_or_else(|| panic!("symbol {id} must be mapped"))
    };

    Fixture {
        target: norm_of(TARGET),
        caller_a: norm_of(CALLER_A),
        caller_b: norm_of(CALLER_B),
        maybe_caller: norm_of(MAYBE_CALLER),
        derived_run: norm_of(DERIVED_RUN),
        base_helper: norm_of(BASE_HELPER),
        alias: norm_of(ALIAS),
        no_def: norm_of(NO_DEF),
        store: Arc::new(store),
        snapshot,
        repo,
    }
}
