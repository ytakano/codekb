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
    Language, RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority,
    SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
    Visibility,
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

/// Builds the scenario every test in this module exercises. `bc0`'s facts
/// and `bc1`'s facts each carry their own dense, `0`-based raw ids
/// (`plan/codekb.md`'s O-3 shard-sharing redesign: every shard's ids are
/// exactly `0..count`, since each build context becomes its own shard) --
/// `bc0` is interned first and so is registered (and its ids offset) first,
/// giving `bc0`'s four symbols virtual ids `0..4` and `bc1`'s two virtual
/// ids `4..6`; every test below that names a symbol by virtual id relies on
/// exactly that layout.
///
/// * `app::Widget` (a `class`): `bc0`'s symbol (`compiler_resolved`,
///   defined) and `bc1`'s symbol (`compiler_resolved`, defined) share a
///   stable key -- a header-declared class definition converging from two
///   translation units. Canonical must be `bc0`'s (both defined, both
///   `compiler_resolved`, lowest virtual id wins -- and `bc0` is always
///   registered first).
/// * `app::Foo` (a `function`): `bc0`'s symbol (`semantic_indexer`, no
///   definition -- a SCIP-only symbol) and `bc1`'s symbol
///   (`compiler_resolved`, defined) share a stable key. Canonical must be
///   `bc1`'s (`compiler_resolved` outranks `semantic_indexer` regardless of
///   id or definition), and the group must be marked corroborated by a
///   lower-authority duplicate.
/// * `app::overload` (a `function`) with two distinct signature
///   fingerprints, both in `bc0`, both `compiler_resolved` and defined,
///   each alone in its own group -- overloads must stay separate.
///
/// Every defined symbol's span (and every evidence record's source span)
/// points at `"src/widget.h"` (recorded in the snapshot's discovery-time
/// file table, so it must reconcile) -- both `bc0` and `bc1` reference it,
/// so each shard ends up with its own copy of that one file. `bc0` also
/// carries one extra, otherwise-unreferenced evidence record whose source
/// span points at `"src/missing.h"` (never recorded, so it must not
/// reconcile) purely so that file is attributed to a shard at all -- a
/// shard's own `fact_files` slice is derived from which files its facts
/// actually reference (`facts.rs`'s module docs), so an utterly unreferenced
/// file needs a reference from *something* to travel with a shard.
fn scenario_batch(bc0: BuildContextId, bc1: BuildContextId) -> FactBatch {
    let widget_key = sample_key("app::Widget", SymbolKind::Class, 0x1111);
    let foo_key = sample_key("app::Foo", SymbolKind::Function, 0x2222);
    let overload_1_key = sample_key("app::overload", SymbolKind::Function, 0x3001);
    let overload_2_key = sample_key("app::overload", SymbolKind::Function, 0x3002);

    let orphan_missing_file_evidence = Evidence {
        id: EvidenceId(4),
        source_span: Some(SourceSpan {
            file: FileId(1),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 2,
        }),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context: bc0,
        semantic_authority: SemanticAuthority::CompilerResolved,
    };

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
            sample_symbol(1, &foo_key, bc0, 1, false),
            sample_symbol(2, &overload_1_key, bc0, 2, true),
            sample_symbol(3, &overload_2_key, bc0, 3, true),
            sample_symbol(0, &widget_key, bc1, 0, true),
            sample_symbol(1, &foo_key, bc1, 1, true),
        ],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc0, SemanticAuthority::SemanticIndexer),
            sample_evidence(2, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc0, SemanticAuthority::CompilerResolved),
            orphan_missing_file_evidence,
            sample_evidence(0, bc1, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc1, SemanticAuthority::CompilerResolved),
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
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    (snapshot, matched_file)
}

#[test]
fn cross_tu_header_symbol_converges_with_lowest_id_canonical() {
    let (store, _path) = temp_store("cross-tu");
    let (snapshot, _matched_file) = build_scenario_snapshot(&store);

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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
    // `bc0`'s widget is virtual id 0 (registered first, local id 0); `bc1`'s
    // is virtual id 4 (registered second, at offset 4 -- `bc0`'s own symbol
    // count).
    assert_eq!(widget_members, vec![SymbolId(0), SymbolId(4)]);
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
    // `bc1`'s foo (virtual id 5: offset 4 + local id 1) is `compiler_resolved`
    // and outranks `bc0`'s foo (virtual id 1, `semantic_indexer`) regardless
    // of id.
    assert_eq!(foo.canonical_symbol_id, SymbolId(5));
    assert_eq!(foo.authority, SemanticAuthority::CompilerResolved);
    assert!(foo.corroborated_by_lower_authority);

    let members = store
        .session_symbols_of(snapshot, foo.id)
        .expect("session_symbols_of foo");
    assert_eq!(members, vec![SymbolId(1), SymbolId(5)]);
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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    // `bc0` and `bc1` each carry their own `fact_files` copy of
    // `"src/widget.h"` (a shard's file table is no longer snapshot-wide, so
    // a file referenced by two shards is stored -- and reconciled -- twice);
    // `bc0` also carries the one, otherwise-unreferenced `"src/missing.h"`.
    assert_eq!(stats.files_matched, 2);
    assert_eq!(stats.files_unmatched, 1);

    // The per-row `norm_files` table these counts used to be written
    // alongside was dropped by migration 15 (plan/codekb.md item 53): it had
    // no production reader and cost 4.78M row inserts per kernel update.
    // The counters above ARE the surviving contract -- `codekb update`
    // reports them -- and they still distinguish the three reconciled
    // entries: `bc0`'s `"src/widget.h"` and `"src/missing.h"`, plus `bc1`'s
    // own second copy of `"src/widget.h"`.
    let _ = matched_file;
}

/// A SCIP-shaped batch (`plan/codekb.md` item 22): before the fix,
/// `codekb_scip::import` left `batch.files` empty and pointed its spans at
/// discovery-time file ids directly, so a SCIP shard's file table never had
/// anything for [`crate::normalize_snapshot`]'s reconciliation pass to
/// match against. The importer now declares its own batch-local `FileFact`
/// table exactly like every other extractor (`FactOrigin::Scip`,
/// `SemanticAuthority::SemanticIndexer`), so it must reconcile against the
/// snapshot's discovery-time file table the same way [`scenario_batch`]'s
/// Clang-shaped one does.
#[test]
fn scip_shaped_batch_with_declared_files_reconciles_by_exact_path() {
    let (store, _path) = temp_store("scip-shaped-files");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc = store
        .intern_build_context(snapshot, Language::Rust, "scip-hash", "{}")
        .expect("intern bc");
    let matched_file = store
        .record_file(snapshot, "src/lib.rs", "hash1")
        .expect("record discovery file");

    let key = sample_key("file:src/lib.rs", SymbolKind::File, 0xABCD);
    let symbol = SymbolFact {
        id: SymbolId(0),
        stable_key: key.clone(),
        language: key.language,
        kind: key.kind,
        display_name: "src/lib.rs".to_owned(),
        qualified_name: "src/lib.rs".to_owned(),
        definition: None,
        build_context: bc,
        visibility: Visibility::Public,
        evidence: EvidenceId(0),
    };
    let evidence = Evidence {
        id: EvidenceId(0),
        source_span: None,
        expansion_span: None,
        origin: FactOrigin::Scip,
        extractor_version: "scip-indexer 1.0".to_owned(),
        build_context: bc,
        semantic_authority: SemanticAuthority::SemanticIndexer,
    };
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![evidence],
    };
    store
        .ingest_batch(snapshot, &batch, "scip-indexer 1.0", None)
        .expect("ingest scip-shaped batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.files_matched, 1);
    assert_eq!(stats.files_unmatched, 0);

    let _ = matched_file;
}

/// Equivalence test for the migration-11 rewrite (deriving symbol -> norm
/// mappings from `symbols.stable_key_id` instead of materializing them):
/// builds a snapshot with multi-authority, multi-context, shared-key
/// symbols exercising every rule the new aggregation-based
/// `normalize_snapshot` relies on --
///
/// * the canonical tiebreak's full `(rank, no_def, virtual_id)` order, not
///   just `(rank, virtual_id)`: `app::tie`'s two members share one
///   authority, so the member *with* a definition must win even though it
///   carries the higher virtual id;
/// * `corroborated_by_lower_authority` both ways (`app::corrob` mixes
///   authorities and must end up `true`; `app::multi` and `app::single`
///   share one authority and must end up `false`);
/// * `representative_count` (2 for every multi-member group, 1 for the
///   lone `app::single` group);
/// * `cross_context_groups` (exactly the three groups with more than one
///   member, out of four groups total).
///
/// All four symbols live in one shard (a build-context-local duplicate
/// stable key needs no special handling per the migration's own design
/// note), so this also exercises the "intra-shard duplicate keys" case
/// directly instead of only through cross-shard scenarios like
/// [`build_scenario_snapshot`]'s.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one large fixture construction plus hand-computed expectations \
              covering every aggregation rule (tiebreak, corroboration, counts, sort order)"
)]
fn equivalence_hand_computed_expectation_across_tiebreaks_and_corroboration() {
    let (store, _path) = temp_store("equivalence-hand-computed");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern bc0");
    store
        .record_file(snapshot, "src/app.h", "hash1")
        .expect("record file");

    let tie_key = sample_key("app::tie", SymbolKind::Function, 0x10);
    let corrob_key = sample_key("app::corrob", SymbolKind::Function, 0x20);
    let multi_key = sample_key("app::multi", SymbolKind::Function, 0x30);
    let single_key = sample_key("app::single", SymbolKind::Function, 0x40);

    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/app.h".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            // tie group: id 0 has no definition, id 1 does -- same
            // authority, so the `(rank, no_def, id)` tiebreak's second
            // coordinate must pick id 1 despite its higher virtual id.
            sample_symbol(0, &tie_key, bc0, 0, false),
            sample_symbol(1, &tie_key, bc0, 1, true),
            // corroborated group: id 2 compiler_resolved, id 3
            // syntax_fallback -- canonical is id 2, and the group must be
            // marked corroborated by the lower-authority duplicate.
            sample_symbol(2, &corrob_key, bc0, 2, true),
            sample_symbol(3, &corrob_key, bc0, 3, true),
            // multi group: id 4, id 5, both compiler_resolved and defined --
            // no tiebreak beyond id; canonical is the lower id (4), and the
            // group is not corroborated (one shared authority).
            sample_symbol(4, &multi_key, bc0, 4, true),
            sample_symbol(5, &multi_key, bc0, 5, true),
            // single group: id 6 alone.
            sample_symbol(6, &single_key, bc0, 6, true),
        ],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc0, SemanticAuthority::SyntaxFallback),
            sample_evidence(4, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(6, bc0, SemanticAuthority::CompilerResolved),
        ],
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.session_symbols, 7);
    assert_eq!(stats.norm_symbols, 4);
    assert_eq!(
        stats.cross_context_groups, 3,
        "tie/corrob/multi each have more than one member; single does not"
    );
    assert_eq!(
        stats.corroborated, 1,
        "only the corrob group mixes authorities"
    );

    let norm = store.norm_symbols(snapshot).expect("norm_symbols");
    // `group_sort_key` orders alphabetically by `semantic_path` here (every
    // key shares language/package/kind/schema_version): corrob, multi,
    // single, tie -- identical order to before this rewrite, hence
    // byte-identical `norm_symbols` output.
    let expected_order = ["app::corrob", "app::multi", "app::single", "app::tie"];
    let actual_order: Vec<&str> = norm
        .iter()
        .map(|row| row.stable_key.semantic_path.as_str())
        .collect();
    assert_eq!(
        actual_order, expected_order,
        "norm id assignment order must follow group_sort_key"
    );

    let by_path = |path: &str| {
        norm.iter()
            .find(|row| row.stable_key.semantic_path == path)
            .unwrap_or_else(|| panic!("missing norm row for {path}"))
    };

    let tie = by_path("app::tie");
    assert_eq!(
        tie.canonical_symbol_id,
        SymbolId(1),
        "the no_def tiebreak must beat a lower id lacking a definition"
    );
    assert_eq!(tie.representative_count, 2);
    assert!(!tie.corroborated_by_lower_authority);
    assert_eq!(tie.authority, SemanticAuthority::CompilerResolved);

    let corrob = by_path("app::corrob");
    assert_eq!(corrob.canonical_symbol_id, SymbolId(2));
    assert_eq!(corrob.representative_count, 2);
    assert!(corrob.corroborated_by_lower_authority);
    assert_eq!(corrob.authority, SemanticAuthority::CompilerResolved);

    let multi = by_path("app::multi");
    assert_eq!(multi.canonical_symbol_id, SymbolId(4));
    assert_eq!(multi.representative_count, 2);
    assert!(!multi.corroborated_by_lower_authority);

    let single = by_path("app::single");
    assert_eq!(single.canonical_symbol_id, SymbolId(6));
    assert_eq!(single.representative_count, 1);
    assert!(!single.corroborated_by_lower_authority);

    // Derived map: every session symbol must round-trip to its own group's
    // norm id via both `norm_id_of` and `all_norm_symbol_map`.
    let expected_pairs = vec![
        (SymbolId(0), tie.id),
        (SymbolId(1), tie.id),
        (SymbolId(2), corrob.id),
        (SymbolId(3), corrob.id),
        (SymbolId(4), multi.id),
        (SymbolId(5), multi.id),
        (SymbolId(6), single.id),
    ];
    let mut expected_sorted = expected_pairs.clone();
    expected_sorted.sort_by_key(|(symbol, _)| symbol.0);
    assert_eq!(
        store
            .all_norm_symbol_map(snapshot)
            .expect("all_norm_symbol_map"),
        expected_sorted
    );
    for (symbol, norm_id) in &expected_pairs {
        assert_eq!(
            store.norm_id_of(snapshot, *symbol).expect("norm_id_of"),
            Some(*norm_id)
        );
    }
}

#[test]
fn normalization_is_deterministic_across_identically_built_snapshots() {
    let (store, _path) = temp_store("determinism");

    let (snapshot_a, _) = build_scenario_snapshot(&store);
    let (snapshot_b, _) = build_scenario_snapshot(&store);

    let (stats_a, _) = normalize_snapshot(&store, snapshot_a).expect("normalize a");
    let (stats_b, _) = normalize_snapshot(&store, snapshot_b).expect("normalize b");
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

    // File reconciliation's determinism now shows up in `NormalizeStats`'
    // counters (asserted by `stats_a == stats_b` above) rather than in a
    // `norm_files` table -- see migration 15 (plan/codekb.md item 53).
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

    // Evidence ids are dense and `0`-based (`plan/codekb.md`'s O-3
    // shard-sharing redesign requires this per shard): 0-3 back the four
    // symbols, 4-5 the two `overrides` relations, 6 the call site, and 7-8
    // the (up to two) call targets.
    let mut call_targets = vec![CallTargetFact {
        call_site: WIDENING_CALL_SITE,
        target: SymbolId(CIRCLE_AREA),
        modality: EdgeModality::May,
        evidence: EvidenceId(7),
    }];
    if include_square_target {
        call_targets.push(CallTargetFact {
            call_site: WIDENING_CALL_SITE,
            target: SymbolId(SQUARE_AREA),
            modality: EdgeModality::May,
            evidence: EvidenceId(8),
        });
    }

    FactBatch {
        // Every defined symbol's span and every evidence record's source
        // span point at `sample_span()`'s fixed `FileId(0)`.
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/shapes.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(SHAPE_AREA, &shape_area_key, bc, 0, false),
            sample_symbol(CIRCLE_AREA, &circle_area_key, bc, 1, true),
            sample_symbol(SQUARE_AREA, &square_area_key, bc, 2, true),
            sample_symbol(MEASURE, &measure_key, bc, 3, true),
        ],
        relations: vec![
            RelationFact {
                subject: SymbolId(CIRCLE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(4),
            },
            RelationFact {
                subject: SymbolId(SQUARE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(5),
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
            evidence: EvidenceId(6),
        }],
        call_targets,
        evidence: vec![
            sample_evidence(0, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(4, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(6, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(7, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(8, bc, SemanticAuthority::CompilerResolved),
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
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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
fn degradation_never_promotes_an_unknown_candidate_set_to_partial() {
    // Regression (found on the first real C++ repository, Autoware, plan
    // item 24): `Unknown` is WEAKER than `Partial` in the completeness
    // ordering, so a failed extractor run must leave an
    // `Unknown`-completeness candidate set untouched -- writing `Partial`
    // over it would promote the claim, which the validator's
    // `effective_completeness_never_stronger` rule rejects.
    let (store, _path) = temp_store("degrade-unknown-base");
    let snapshot = build_widening_snapshot(
        &store,
        true,
        CandidateCompleteness::Unknown,
        Some(ExtractorRunStatus::Failed),
    );

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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
    // `Store::ingest_batch` itself now refuses a call site whose
    // `declared_target` does not resolve within its own shard (`plan/
    // codekb.md`'s O-3 shard-sharing redesign): building this fixture goes
    // through `ingest_batch_unchecked` instead (see that method's own doc
    // comment), which also means this batch's otherwise-non-dense ids
    // (`MEASURE == 3`, evidence `30`/`31`) need no renumbering.
    store
        .ingest_batch_unchecked(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch (unchecked)");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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

    let (stats_a, _) = normalize_snapshot(&store, snapshot_a).expect("normalize a");
    let (stats_b, _) = normalize_snapshot(&store, snapshot_b).expect("normalize b");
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

// --- Stage FP-2 (plan/codekb.md item 43): the function-pointer-binding
// overlay over an `Unresolved(UnknownFunctionPointerTarget)` call site.
//
// Scenario shared by every test below: a function-pointer field
// `app::ops::read` is bound to two concrete functions,
// `app::read_fast`/`app::read_slow` (`binds_function_pointer` relations,
// mirroring the C driver's Stage FP-1 output for a designated-initializer
// table plus a runtime-conditional assignment), and `app::invoke` has one
// `Unresolved(UnknownFunctionPointerTarget)` call site whose
// `declared_target` is the field -- modeling `o->read(x)` in
// `fixtures/cxx/c_function_pointers`.

const FP_OPS_READ: u32 = 0;
const FP_READ_FAST: u32 = 1;
const FP_READ_SLOW: u32 = 2;
const FP_INVOKE: u32 = 3;
const FP_CALL_SITE: CallSiteId = CallSiteId(0);

fn fp_widening_scenario_batch(bc: BuildContextId, bind_both: bool) -> FactBatch {
    let ops_read_key = sample_key("app::ops::read", SymbolKind::Field, 0xA001);
    let read_fast_key = sample_key("app::read_fast", SymbolKind::Function, 0xA002);
    let read_slow_key = sample_key("app::read_slow", SymbolKind::Function, 0xA003);
    let invoke_key = sample_key("app::invoke", SymbolKind::Function, 0xA004);

    let mut relations = vec![RelationFact {
        subject: SymbolId(FP_OPS_READ),
        kind: RelationKind::BindsFunctionPointer,
        object: SymbolId(FP_READ_FAST),
        build_context: bc,
        evidence: EvidenceId(4),
    }];
    if bind_both {
        relations.push(RelationFact {
            subject: SymbolId(FP_OPS_READ),
            kind: RelationKind::BindsFunctionPointer,
            object: SymbolId(FP_READ_SLOW),
            build_context: bc,
            evidence: EvidenceId(5),
        });
    }

    FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/ops.c".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(FP_OPS_READ, &ops_read_key, bc, 0, true),
            sample_symbol(FP_READ_FAST, &read_fast_key, bc, 1, true),
            sample_symbol(FP_READ_SLOW, &read_slow_key, bc, 2, true),
            sample_symbol(FP_INVOKE, &invoke_key, bc, 3, true),
        ],
        relations,
        call_sites: vec![CallSiteFact {
            id: FP_CALL_SITE,
            caller: SymbolId(FP_INVOKE),
            span: sample_span(),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: Some(SymbolId(FP_OPS_READ)),
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: bc,
            evidence: EvidenceId(6),
        }],
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(4, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(6, bc, SemanticAuthority::CompilerResolved),
        ],
    }
}

/// Walks a fresh snapshot through the real lifecycle and ingests
/// [`fp_widening_scenario_batch`], advancing to `Normalizing`. Returns the
/// snapshot id.
fn build_fp_widening_snapshot(store: &Store, bind_both: bool) -> SnapshotId {
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-fp-widening", "{}")
        .expect("intern build context");

    let batch = fp_widening_scenario_batch(bc, bind_both);
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    snapshot
}

#[test]
fn fp_widening_adds_every_bound_function_as_a_may_candidate() {
    let (store, _path) = temp_store("fp-widen-both");
    let snapshot = build_fp_widening_snapshot(&store, true);

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.widened_call_sites, 1);
    assert_eq!(stats.widened_targets, 2);
    assert_eq!(stats.widening_corrupt_declared_targets, 0);
    assert_eq!(stats.degraded_call_sites, 0);

    let read_fast_norm = store
        .norm_id_of(snapshot, SymbolId(FP_READ_FAST))
        .expect("norm_id_of read_fast")
        .expect("read_fast is mapped");
    let read_slow_norm = store
        .norm_id_of(snapshot, SymbolId(FP_READ_SLOW))
        .expect("norm_id_of read_slow")
        .expect("read_slow is mapped");

    let widened = store
        .all_widened_call_targets(snapshot)
        .expect("all_widened_call_targets");
    assert_eq!(widened.len(), 2, "{widened:#?}");
    for (call_site, _target_norm, provenance) in &widened {
        assert_eq!(*call_site, FP_CALL_SITE);
        assert_eq!(*provenance, EdgeProvenance::FunctionPointerBinding);
    }
    let widened_norms: std::collections::BTreeSet<u32> = widened
        .iter()
        .map(|(_, target_norm, _)| *target_norm)
        .collect();
    assert_eq!(
        widened_norms,
        std::collections::BTreeSet::from([read_fast_norm, read_slow_norm])
    );

    // The base resolution never changes: an `Unresolved` call site still
    // produces no BASE target edges (rule 6), only overlay rows.
    assert!(
        store
            .all_call_targets(snapshot)
            .expect("all_call_targets")
            .is_empty()
    );

    assert_eq!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness"),
        vec![(FP_CALL_SITE, CandidateCompleteness::Unknown)],
        "Stage FP-2's derived completeness is always Unknown -- open world, no base value to \
         weaken from"
    );
}

#[test]
fn fp_widening_is_a_no_op_for_a_field_with_no_bindings_anywhere() {
    let (store, _path) = temp_store("fp-widen-unbound");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-fp-unbound", "{}")
        .expect("intern build context");

    // No `binds_function_pointer` relation at all: the field is declared
    // and dereferenced, but nothing anywhere in the snapshot ever binds a
    // function to it (the `close` field / `call_close` shape in
    // `c_ops_struct_cross_tu`'s update-level test).
    let ops_close_key = sample_key("app::ops::close", SymbolKind::Field, 0xA011);
    let invoke_key = sample_key("app::invoke", SymbolKind::Function, 0xA012);
    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/ops.c".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(0, &ops_close_key, bc, 0, true),
            sample_symbol(1, &invoke_key, bc, 1, true),
        ],
        relations: Vec::new(),
        call_sites: vec![CallSiteFact {
            id: FP_CALL_SITE,
            caller: SymbolId(1),
            span: sample_span(),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: Some(SymbolId(0)),
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: bc,
            evidence: EvidenceId(2),
        }],
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc, SemanticAuthority::CompilerResolved),
        ],
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(stats.widened_call_sites, 0);
    assert_eq!(stats.widened_targets, 0);
    assert!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets")
            .is_empty()
    );
    assert!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness")
            .is_empty(),
        "an untouched field must stay a pure Unresolved frontier site, no overlay row at all"
    );
}

#[test]
fn fp_widening_skips_and_counts_a_declared_target_with_no_norm_mapping() {
    let (store, _path) = temp_store("fp-widen-corrupt-declared-target");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-fp-corrupt", "{}")
        .expect("intern build context");

    // `declared_target` names `SymbolId(999)`, never ingested as a symbol --
    // mirrors `widening_skips_and_counts_a_declared_target_with_no_norm_mapping`'s
    // CandidateSet-side counterpart.
    let invoke_key = sample_key("app::invoke", SymbolKind::Function, 0xA021);
    let batch = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![sample_symbol(FP_INVOKE, &invoke_key, bc, 30, true)],
        relations: Vec::new(),
        call_sites: vec![CallSiteFact {
            id: FP_CALL_SITE,
            caller: SymbolId(FP_INVOKE),
            span: sample_span(),
            dispatch: DispatchKind::FunctionPointer,
            declared_target: Some(SymbolId(999)),
            receiver_type: None,
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            build_context: bc,
            evidence: EvidenceId(31),
        }],
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(30, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(31, bc, SemanticAuthority::CompilerResolved),
        ],
    };
    store
        .ingest_batch_unchecked(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch (unchecked)");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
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
fn fp_widening_is_deterministic_across_identically_built_snapshots() {
    let (store, _path) = temp_store("fp-widen-determinism");
    let snapshot_a = build_fp_widening_snapshot(&store, true);
    let snapshot_b = build_fp_widening_snapshot(&store, true);

    let (stats_a, _) = normalize_snapshot(&store, snapshot_a).expect("normalize a");
    let (stats_b, _) = normalize_snapshot(&store, snapshot_b).expect("normalize b");
    assert_eq!(stats_a, stats_b);

    let widened_a = store
        .all_widened_call_targets(snapshot_a)
        .expect("all_widened_call_targets a");
    let widened_b = store
        .all_widened_call_targets(snapshot_b)
        .expect("all_widened_call_targets b");
    assert_eq!(widened_a, widened_b);
    assert_eq!(widened_a.len(), 2);

    let effective_a = store
        .all_effective_completeness(snapshot_a)
        .expect("all_effective_completeness a");
    let effective_b = store
        .all_effective_completeness(snapshot_b)
        .expect("all_effective_completeness b");
    assert_eq!(effective_a, effective_b);
}

// --- Part 3 continued: plan/codekb.md item 28's `test_gated` exclusion.
//
// Reuses the `Shape::area`/`Circle::area`/`Square::area`/`measure` shape
// from the scenario above: `Square::area` overrides `Shape::area` but is
// never one of `measure`'s own `call_target` rows, so it is only ever a
// widening candidate, never a base target -- exactly the shape a
// `#[cfg(test)]`-only Rust impl (a `PanicRunner`-style test double
// overriding a real trait method) takes once `codekb-ra-worker` emits its
// `test_gated` relation for it.

/// Single build context: `Square::area` overrides `Shape::area`, and is
/// marked `test_gated` in this, its only originating session. Mirrors
/// `widening_scenario_batch(bc, false, completeness)` with one added
/// relation.
fn test_gated_widening_batch(bc: BuildContextId) -> FactBatch {
    let shape_area_key = sample_key("app::Shape::area", SymbolKind::Method, 0x9001);
    let circle_area_key = sample_key("app::Circle::area", SymbolKind::Method, 0x9002);
    let square_area_key = sample_key("app::Square::area", SymbolKind::Method, 0x9003);
    let measure_key = sample_key("app::measure", SymbolKind::Function, 0x9004);

    FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/shapes.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(SHAPE_AREA, &shape_area_key, bc, 0, false),
            sample_symbol(CIRCLE_AREA, &circle_area_key, bc, 1, true),
            sample_symbol(SQUARE_AREA, &square_area_key, bc, 2, true),
            sample_symbol(MEASURE, &measure_key, bc, 3, true),
        ],
        relations: vec![
            RelationFact {
                subject: SymbolId(CIRCLE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(4),
            },
            RelationFact {
                subject: SymbolId(SQUARE_AREA),
                kind: RelationKind::Overrides,
                object: SymbolId(SHAPE_AREA),
                build_context: bc,
                evidence: EvidenceId(5),
            },
            RelationFact {
                subject: SymbolId(MEASURE),
                kind: RelationKind::TestGated,
                object: SymbolId(SQUARE_AREA),
                build_context: bc,
                evidence: EvidenceId(6),
            },
        ],
        call_sites: vec![CallSiteFact {
            id: WIDENING_CALL_SITE,
            caller: SymbolId(MEASURE),
            span: sample_span(),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(SHAPE_AREA)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::CompleteWithinBuildContext),
            build_context: bc,
            evidence: EvidenceId(7),
        }],
        call_targets: vec![CallTargetFact {
            call_site: WIDENING_CALL_SITE,
            target: SymbolId(CIRCLE_AREA),
            modality: EdgeModality::May,
            evidence: EvidenceId(8),
        }],
        evidence: vec![
            sample_evidence(0, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(4, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(6, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(7, bc, SemanticAuthority::CompilerResolved),
            sample_evidence(8, bc, SemanticAuthority::CompilerResolved),
        ],
    }
}

#[test]
fn widening_excludes_a_target_test_gated_in_its_only_originating_session() {
    let (store, _path) = temp_store("widen-test-gated-excluded");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-test-gated", "{}")
        .expect("intern build context");

    let batch = test_gated_widening_batch(bc);
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(
        stats.widened_call_sites, 0,
        "Square::area is test_gated in its only session and must not widen in"
    );
    assert_eq!(stats.widened_targets, 0);
    assert!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets")
            .is_empty()
    );
}

/// Two build contexts, one batch (mirroring `scenario_batch`'s mixed-`bc`
/// shape): `bc0` has a normal, non-test `Square::area` overriding
/// `Shape::area`; `bc1` has a *different* session symbol with the exact
/// same stable key (`"app::Square::area"`, same kind/fingerprint), carrying
/// `test_gated`. Normalization unifies both into one norm id -- since only
/// ONE of its two originating sessions is `test_gated`, it must still widen
/// in, exactly like `widening_adds_a_cross_context_override_the_call_sites_own_targets_missed`
/// without any `test_gated` relation at all.
fn mixed_test_gated_widening_batch(bc0: BuildContextId, bc1: BuildContextId) -> FactBatch {
    let shape_area_key = sample_key("app::Shape::area", SymbolKind::Method, 0x9001);
    let circle_area_key = sample_key("app::Circle::area", SymbolKind::Method, 0x9002);
    let square_area_key = sample_key("app::Square::area", SymbolKind::Method, 0x9003);
    let measure_key = sample_key("app::measure", SymbolKind::Function, 0x9004);

    FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/shapes.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(SHAPE_AREA, &shape_area_key, bc0, 0, false),
            sample_symbol(CIRCLE_AREA, &circle_area_key, bc0, 1, true),
            sample_symbol(SQUARE_AREA, &square_area_key, bc0, 2, true),
            sample_symbol(MEASURE, &measure_key, bc0, 3, true),
            // `bc1`'s own shard, one session symbol: another
            // `Square::area`, same stable key as `bc0`'s, local id 0
            // within this shard.
            sample_symbol(0, &square_area_key, bc1, 0, true),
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
            // `bc1`'s own shard, one relation: its own `Square::area`
            // session symbol marked `test_gated` (local ids 0/0, shard-
            // scoped independently of `bc0`'s numbering).
            RelationFact {
                subject: SymbolId(0),
                kind: RelationKind::TestGated,
                object: SymbolId(0),
                build_context: bc1,
                evidence: EvidenceId(1),
            },
        ],
        call_sites: vec![CallSiteFact {
            id: WIDENING_CALL_SITE,
            caller: SymbolId(MEASURE),
            span: sample_span(),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(SHAPE_AREA)),
            receiver_type: None,
            resolution: Resolution::CandidateSet(CandidateCompleteness::CompleteWithinBuildContext),
            build_context: bc0,
            evidence: EvidenceId(6),
        }],
        call_targets: vec![CallTargetFact {
            call_site: WIDENING_CALL_SITE,
            target: SymbolId(CIRCLE_AREA),
            modality: EdgeModality::May,
            evidence: EvidenceId(7),
        }],
        evidence: vec![
            sample_evidence(0, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(2, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(3, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(4, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(5, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(6, bc0, SemanticAuthority::CompilerResolved),
            sample_evidence(7, bc0, SemanticAuthority::CompilerResolved),
            // `bc1`'s own shard, dense evidence ids 0/1 for its one symbol
            // and one relation.
            sample_evidence(0, bc1, SemanticAuthority::CompilerResolved),
            sample_evidence(1, bc1, SemanticAuthority::CompilerResolved),
        ],
    }
}

#[test]
fn widening_still_includes_a_target_test_gated_in_only_one_of_two_unified_sessions() {
    let (store, _path) = temp_store("widen-test-gated-survives");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-mixed-a", "{}")
        .expect("intern bc0");
    let bc1 = store
        .intern_build_context(snapshot, Language::Cxx, "hash-mixed-b", "{}")
        .expect("intern bc1");

    let batch = mixed_test_gated_widening_batch(bc0, bc1);
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    assert_eq!(
        stats.widened_call_sites, 1,
        "Square::area's norm id unifies a non-test-gated bc0 session with a \
         test_gated bc1 session, so it must still widen in"
    );
    assert_eq!(stats.widened_targets, 1);

    // `bc0` registers first (offset 0): its `Square::area` is virtual id 2.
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

    // Both session symbols really did unify into the one norm id widening
    // consulted -- otherwise this test would not be exercising the mixed
    // (one test-gated, one not) case it claims to.
    let members = store
        .session_symbols_of(snapshot, square_norm)
        .expect("session_symbols_of square");
    assert_eq!(
        members,
        vec![SymbolId(SQUARE_AREA), SymbolId(4)],
        "bc0's Square::area (virtual id 2) and bc1's (virtual id 4, offset \
         by bc0's 4-symbol shard) must unify into one norm id"
    );
}

// --- plan/codekb.md item 43 Stage 6b: a header-BLOCK-style shared physical
// shard (one physical shard registered under TWO build contexts in one
// snapshot, via `Store::reuse_session` -- mirroring `codekb-store`'s own
// Stage 6a `setup_shared_and_unshared_shard_fixture`) must still produce
// EXACTLY the counts and rows a once-per-registration (pre-Stage-6b) scan
// would have: this is the equivalence proof for `GroupAggregate::observe_n`'s
// multiplicity folding, `SymbolNormResolver`'s virtual-id resolution, and
// `widen_shard_group`'s per-registration row/counter expansion.

/// Ingests [`widening_scenario_batch`] once into a `source` snapshot under
/// `source_context`, then registers that SAME physical shard under two
/// build contexts (`context_a`, `context_b`) in a fresh `dest` snapshot via
/// [`Store::reuse_session`] -- one physical shard, two registrations, in one
/// snapshot. Advances `dest` to `Normalizing` and returns it.
fn build_shared_shard_widening_snapshot(store: &Store) -> SnapshotId {
    let source = store.create_snapshot(1, "test").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-shared-source", "{}")
        .expect("intern source context");
    let batch = widening_scenario_batch(
        source_context,
        false,
        CandidateCompleteness::CompleteWithinBuildContext,
    );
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

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    dest
}

#[test]
fn shared_shard_aggregation_multiplies_counts_without_rereading_the_shard_per_registration() {
    let (store, _path) = temp_store("shared-shard-aggregation");
    let snapshot = build_shared_shard_widening_snapshot(&store);

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    // 4 physical symbols, read ONCE, each folded in with multiplicity 2 (two
    // registrations sharing the one physical shard) -- exactly the total a
    // once-per-registration scan of 4 symbols x 2 registrations would have
    // produced.
    assert_eq!(stats.session_symbols, 8);
    // 4 distinct stable keys (Shape::area, Circle::area, Square::area,
    // measure): sharing a shard across two build contexts must not merge or
    // split any of them.
    assert_eq!(stats.norm_symbols, 4);
    assert_eq!(
        stats.cross_context_groups, 4,
        "every group has two members (one per registration of the shared shard)"
    );
    assert_eq!(
        stats.corroborated, 0,
        "every member shares one authority (compiler_resolved)"
    );

    let norm = store.norm_symbols(snapshot).expect("norm_symbols");
    assert_eq!(norm.len(), 4);
    for row in &norm {
        assert_eq!(
            row.representative_count, 2,
            "row {row:?} must count both registrations of the shared shard, \
             not just the one physical row"
        );
        assert!(!row.corroborated_by_lower_authority);
        // The canonical member is always `context_a`'s own virtual copy: its
        // offset (0) is lower than `context_b`'s (4), and every member of a
        // shared physical row carries an identical `(rank, no_def)`, so the
        // tiebreak's third coordinate (virtual id) decides -- see
        // `GroupAggregate::observe_n`'s doc comment for the proof.
        assert!(
            row.canonical_symbol_id.0 < 4,
            "canonical for {row:?} must be context_a's virtual copy (id < 4), got {}",
            row.canonical_symbol_id.0
        );
    }

    // Every one of the shared shard's 4 symbols must resolve, under BOTH
    // registrations' own virtual ids, to the same norm id --
    // `SymbolNormResolver` must treat `context_a`'s and `context_b`'s
    // virtual copies of one physical row as interchangeable.
    for local in 0..4u32 {
        let first_copy = SymbolId(local);
        let second_copy = SymbolId(local.checked_add(4).expect("no overflow"));
        let norm_first = store
            .norm_id_of(snapshot, first_copy)
            .expect("norm_id_of context_a copy")
            .unwrap_or_else(|| panic!("context_a's virtual id {local} must be mapped"));
        let norm_second = store
            .norm_id_of(snapshot, second_copy)
            .expect("norm_id_of context_b copy")
            .unwrap_or_else(|| panic!("context_b's virtual id {} must be mapped", second_copy.0));
        assert_eq!(
            norm_first, norm_second,
            "both registrations' copies of physical symbol {local} must share one norm id"
        );
        let members = store
            .session_symbols_of(snapshot, norm_first)
            .expect("session_symbols_of");
        assert_eq!(
            members,
            vec![first_copy, second_copy],
            "norm id {norm_first}'s members must be exactly the two registrations' virtual copies"
        );
    }
}

#[test]
fn shared_shard_widening_expands_one_physical_decision_into_one_row_per_registration() {
    let (store, _path) = temp_store("shared-shard-widening");
    let snapshot = build_shared_shard_widening_snapshot(&store);

    let (stats, _) = normalize_snapshot(&store, snapshot).expect("normalize");
    // One physical call site widens (Square::area reachable through the
    // overrides chain but absent from the call site's own base targets);
    // folded in with multiplicity 2, matching what a once-per-registration
    // scan of 2 virtual call sites would have counted.
    assert_eq!(stats.widened_call_sites, 2);
    assert_eq!(stats.widened_targets, 2);
    assert_eq!(stats.degraded_call_sites, 0);
    assert_eq!(stats.widening_corrupt_declared_targets, 0);

    let square_norm = store
        .norm_id_of(snapshot, SymbolId(SQUARE_AREA))
        .expect("norm_id_of square")
        .expect("square is mapped");

    // `context_a` registers first (call_site_offset 0): its own virtual copy
    // of `WIDENING_CALL_SITE` is `CallSiteId(0)`. `context_b` registers
    // second, immediately past `context_a`'s one call site, at
    // `call_site_offset` 1: its own copy is `CallSiteId(1)`. Both rows must
    // be present -- the widening decision, computed once for the shared
    // shard's one physical call site, must be expanded into one row per
    // registration, not collapsed into one.
    assert_eq!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets"),
        vec![
            (CallSiteId(0), square_norm, EdgeProvenance::CrossContext),
            (CallSiteId(1), square_norm, EdgeProvenance::CrossContext),
        ]
    );
}
