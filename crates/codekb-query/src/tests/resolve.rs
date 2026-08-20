//! Store-backed tests for [`crate::QueryService::resolve_symbol`].

use std::sync::Arc;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, SemanticAuthority,
    SnapshotId, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
    Visibility,
};
use codekb_store::Store;

use crate::limits::QueryLimits;
use crate::resolve::ResolveError;
use crate::service::QueryService;
use crate::tests::fixture::build_fixture;

/// Builds a minimal store with one symbol per `qualified_names` entry, all
/// in the same build context with distinct stable keys (so none of them
/// group together), normalizes it, and returns the opened store plus each
/// symbol's own norm id, in `qualified_names` order. Each symbol's
/// definition sits on its own line (`index + 1`), so two entries may share
/// a qualified name (C++-overload-style) and still be told apart by their
/// definition site.
///
/// Purpose-built for plan/codekb.md item 26's segment-subsequence ladder
/// tests below: [`build_fixture`]'s shared scenario is a single flat `app::`
/// package with no elided-module symbols to resolve through, and growing it
/// to cover this would risk perturbing every other test in this crate that
/// asserts its exact symbol set/count.
fn subsequence_fixture(tag: &str, qualified_names: &[&str]) -> (Arc<Store>, SnapshotId, Vec<u32>) {
    let path = std::env::temp_dir().join(format!(
        "codekb-query-resolve-subsequence-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
        .expect("intern build context");
    let file = FileFact {
        id: FileId(0),
        relative_path: "src/lib.rs".to_owned(),
    };

    let mut symbols = Vec::new();
    let mut evidence = Vec::new();
    for (index, qualified_name) in qualified_names.iter().enumerate() {
        let local_id = u32::try_from(index).expect("fixture symbol count fits u32");
        let span = SourceSpan {
            file: FileId(0),
            start_line: local_id + 1,
            start_col: 1,
            end_line: local_id + 1,
            end_col: 2,
        };
        let stable_key = StableSymbolKey {
            schema_version: 1,
            language: Language::Rust,
            package_or_crate: "app".to_owned(),
            semantic_path: (*qualified_name).to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: u128::from(local_id),
        };
        symbols.push(SymbolFact {
            id: SymbolId(local_id),
            stable_key,
            language: Language::Rust,
            kind: SymbolKind::Function,
            display_name: (*qualified_name).to_owned(),
            qualified_name: (*qualified_name).to_owned(),
            definition: Some(span),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(u64::from(local_id)),
        });
        evidence.push(Evidence {
            id: EvidenceId(u64::from(local_id)),
            source_span: Some(span),
            expansion_span: None,
            origin: FactOrigin::RustAnalyzer,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        });
    }

    let batch = FactBatch {
        files: vec![file],
        types: Vec::new(),
        symbols,
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence,
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");

    let norm_ids = (0..qualified_names.len())
        .map(|index| {
            let local_id = u32::try_from(index).expect("fixture symbol count fits u32");
            store
                .norm_id_of(snapshot, SymbolId(local_id))
                .expect("norm_id_of")
                .expect("symbol must be mapped")
        })
        .collect();

    (Arc::new(store), snapshot, norm_ids)
}

#[test]
fn numeric_argument_resolves_without_searching() {
    let fx = build_fixture("resolve-numeric");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    // Does not need to name an existing symbol: existence is checked by
    // the caller's subsequent query, not by `resolve_symbol` itself.
    let resolved = service
        .resolve_symbol("999999", &QueryLimits::default())
        .expect("numeric arg resolves");
    assert_eq!(resolved, 999_999);
}

#[test]
fn unique_name_match_resolves() {
    let fx = build_fixture("resolve-unique");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("app::Base::method", &QueryLimits::default())
        .expect("unique name resolves");
    assert_eq!(resolved, fx.base_method);
}

#[test]
fn exact_match_wins_over_substring_ambiguity() {
    // Dogfooding finding 2026-08-09: "app::Base" is a substring of
    // "app::Base::method", so pre-fix the resolver reported Ambiguous even
    // though an exact qualified-name match existed.
    let fx = build_fixture("resolve-exact-wins");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("app::Base", &QueryLimits::default())
        .expect("exact match must win over substring matches");
    assert_eq!(resolved, fx.base);
}

#[test]
fn no_match_is_not_found() {
    let fx = build_fixture("resolve-not-found");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let err = service
        .resolve_symbol("Zzz_no_such_symbol", &QueryLimits::default())
        .unwrap_err();
    assert!(matches!(err, ResolveError::NotFound { pattern } if pattern == "Zzz_no_such_symbol"));
}

#[test]
fn ambiguous_match_lists_every_candidate() {
    let fx = build_fixture("resolve-ambiguous");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    // "app::" matches every symbol in the fixture: more than one match.
    let err = service
        .resolve_symbol("app::", &QueryLimits::default())
        .unwrap_err();
    match err {
        ResolveError::Ambiguous { pattern, matches } => {
            assert_eq!(pattern, "app::");
            assert!(matches.len() > 1);
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

/// Two symbols sharing one qualified name exactly (C++ overloads: same
/// name, different signature fingerprints) must be reported as ambiguous
/// at the exact-match step, and each candidate must carry its definition
/// site -- the qualified name alone renders identically for both, so the
/// definition line is the only thing a user can pick an overload by
/// (dogfooding finding 2026-08-13 on Autoware's
/// `DefaultPlanner::initialize`).
#[test]
fn exact_name_overloads_are_ambiguous_with_distinguishing_definitions() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "exact-overloads",
        &["app::Widget::init", "app::Widget::init"],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let err = service
        .resolve_symbol("app::Widget::init", &QueryLimits::default())
        .expect_err("two exact-name matches must be ambiguous");
    match err {
        ResolveError::Ambiguous { pattern, matches } => {
            assert_eq!(pattern, "app::Widget::init");
            assert_eq!(matches.len(), 2);
            for (norm_id, line) in norm_ids.iter().zip([1u32, 2]) {
                let expected = format!("app::Widget::init (norm {norm_id}) at src/lib.rs:{line}");
                assert!(
                    matches.contains(&expected),
                    "matches must list {expected:?}: {matches:?}"
                );
            }
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

/// plan/codekb.md item 26: a `pub use`-style re-export path
/// (`codekb_store::Store::ingest_batch`) resolves to the fully
/// module-qualified symbol it names (`codekb_store::store::Store::
/// ingest_batch`) via the segment-subsequence ladder rung, even though it is
/// not a substring of the qualified name at all (the exact bug this crate's
/// own "Dogfooding codekb" guidance hit).
#[test]
fn segment_subsequence_resolves_a_re_export_style_path() {
    let (store, snapshot, norm_ids) =
        subsequence_fixture("reexport", &["codekb_store::store::Store::ingest_batch"]);
    let service = QueryService::open(store, snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("codekb_store::Store::ingest_batch", &QueryLimits::default())
        .expect("re-export-style path resolves via segment subsequence");
    assert_eq!(resolved, norm_ids[0]);
}

/// More than one interior module can be elided at once, at non-adjacent
/// positions: `a::x::y::z` resolves `a::p::x::q::y::r::z`, skipping `p`,
/// `q`, and `r` -- three separate gaps around the two named interior
/// segments `x` and `y`.
#[test]
fn segment_subsequence_allows_multiple_elisions() {
    let (store, snapshot, norm_ids) =
        subsequence_fixture("multi-elision", &["a::p::x::q::y::r::z"]);
    let service = QueryService::open(store, snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("a::x::y::z", &QueryLimits::default())
        .expect("multiple elisions still resolve via segment subsequence");
    assert_eq!(resolved, norm_ids[0]);
}

/// An exact qualified-name match still wins over a *different* symbol that
/// only satisfies the (lower-precedence) segment-subsequence rung: the
/// ladder must not skip a step that already found a unique answer.
#[test]
fn exact_match_wins_over_segment_subsequence() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "exact-wins",
        &["app::Base::method", "app::sub::Base::method"],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("app::Base::method", &QueryLimits::default())
        .expect("exact match must win over a subsequence-only competitor");
    assert_eq!(resolved, norm_ids[0]);
}

/// Two symbols that both satisfy the segment-subsequence rule for the same
/// argument (one crate, two modules each re-exporting a same-suffix item)
/// must resolve as ambiguous, exactly like substring ambiguity does --
/// never silently pick one candidate.
#[test]
fn segment_subsequence_ambiguity_lists_every_candidate() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "ambiguous-subsequence",
        &["pkg::store::Thing::run", "pkg::batch::Thing::run"],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let err = service
        .resolve_symbol("pkg::Thing::run", &QueryLimits::default())
        .expect_err("two same-suffix symbols under one crate must be ambiguous");
    match err {
        ResolveError::Ambiguous { pattern, matches } => {
            assert_eq!(pattern, "pkg::Thing::run");
            assert_eq!(matches.len(), 2);
            for norm_id in norm_ids {
                assert!(
                    matches
                        .iter()
                        .any(|entry| entry.contains(&format!("(norm {norm_id})"))),
                    "matches must list norm {norm_id}: {matches:?}"
                );
            }
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

/// plan/codekb.md item 47 (dogfooding 2026-08-20): a leaf name must resolve
/// to the function even though the substring search also matches the
/// function's own closure (`{closure#0}` -- every closure's qualified name
/// contains its parent's) and a sibling that merely shares the name as a
/// prefix (`broadcast_event` vs `broadcast_event_only_...`). Pre-fix, this
/// errored as ambiguous, making any function with a closure unreachable by
/// its leaf name.
#[test]
fn leaf_name_wins_over_its_own_closure_and_prefix_siblings() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "leaf-vs-closure",
        &[
            "app::Registry::broadcast_event",
            "app::Registry::broadcast_event::{closure#0}",
            "app::tests::broadcast_event_only_reaches_clients",
        ],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("broadcast_event", &QueryLimits::default())
        .expect("the leaf name must resolve to the function");
    assert_eq!(resolved, norm_ids[0]);
}

/// item 47's second rule: a partial pattern that substring-matches only a
/// function and that function's own descendants (here `handle_ss`, a strict
/// prefix of the leaf name, so the leaf-boundary step cannot fire) collapses
/// to the sole ancestor instead of erroring.
#[test]
fn partial_pattern_collapses_to_the_sole_ancestor() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "ancestor-collapse",
        &[
            "app::stream::handle_sse",
            "app::stream::handle_sse::{closure#0}",
        ],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let resolved = service
        .resolve_symbol("handle_ss", &QueryLimits::default())
        .expect("a pattern matching only a function and its closure must collapse");
    assert_eq!(resolved, norm_ids[0]);
}

/// item 47 must not weaken genuine collisions: two *different* symbols
/// sharing a leaf name stay ambiguous -- and the reported candidate list is
/// the leaf-filtered one (the substring-only `foobar_helper` match is not
/// in it), the sharpest set to choose from.
#[test]
fn genuine_leaf_collision_stays_ambiguous_with_the_leaf_filtered_list() {
    let (store, snapshot, norm_ids) = subsequence_fixture(
        "leaf-collision",
        &["app::alpha::foo", "app::beta::foo", "app::foobar_helper"],
    );
    let service = QueryService::open(store, snapshot).expect("open service");
    let err = service
        .resolve_symbol("foo", &QueryLimits::default())
        .expect_err("two distinct leaf-name owners must stay ambiguous");
    match err {
        ResolveError::Ambiguous { pattern, matches } => {
            assert_eq!(pattern, "foo");
            assert_eq!(
                matches.len(),
                2,
                "the list must be leaf-filtered, not the raw substring set: {matches:?}"
            );
            for norm_id in &norm_ids[..2] {
                assert!(
                    matches
                        .iter()
                        .any(|entry| entry.contains(&format!("(norm {norm_id})"))),
                    "matches must list norm {norm_id}: {matches:?}"
                );
            }
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

/// A subsequence match with a different tail, or one that requires a
/// different crate entirely, must not resolve at all -- the ladder falls
/// through to `NotFound` exactly like today's substring search does.
#[test]
fn segment_subsequence_does_not_match_a_different_tail_or_crate() {
    let (store, snapshot, _norm_ids) =
        subsequence_fixture("no-match", &["codekb_store::store::Store::ingest_batch"]);
    let service = QueryService::open(store, snapshot).expect("open service");
    let err = service
        .resolve_symbol("codekb_query::Store::ingest_batch", &QueryLimits::default())
        .expect_err("a different crate must not match");
    assert!(matches!(err, ResolveError::NotFound { .. }));
}
