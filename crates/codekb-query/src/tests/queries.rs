//! Store-backed tests for every `codekb-query` operation except
//! `change_impact`/`explain_impact` (covered in `tests/impact.rs`) and the
//! full-`Response` JSON snapshot (covered in `tests/snapshot_json.rs`).

use std::sync::Arc;

use codekb_schema::{CandidateCompleteness, EdgeModality, SymbolKind, Visibility};
use codekb_store::Store;

use crate::limits::QueryLimits;
use crate::service::QueryService;
use crate::tests::fixture::build_fixture;

fn limits() -> QueryLimits {
    QueryLimits::default()
}

#[test]
fn search_symbols_matches_by_qualified_name_substring() {
    let fx = build_fixture("search-match");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .search_symbols("Base", &limits())
        .expect("search_symbols");
    assert!(!response.truncated);
    let names: Vec<_> = response
        .results
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(names.contains(&"app::Base"));
    assert!(names.contains(&"app::Base::method"));
    assert!(!names.contains(&"app::Derived"));

    let base = response
        .results
        .iter()
        .find(|s| s.qualified_name == "app::Base")
        .expect("app::Base in results");
    assert_eq!(base.norm_id, fx.base);
}

#[test]
fn search_symbols_no_match_is_empty_and_not_truncated() {
    let fx = build_fixture("search-no-match");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .search_symbols("Zzz_no_such_symbol", &limits())
        .expect("search_symbols");
    assert!(response.results.is_empty());
    assert!(!response.truncated);
}

#[test]
fn search_symbols_caps_and_reports_truncated() {
    let fx = build_fixture("search-cap");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let mut small_limits = limits();
    small_limits.max_results = 1;
    // "app::" matches every symbol in the fixture.
    let response = service
        .search_symbols("app::", &small_limits)
        .expect("search_symbols");
    assert_eq!(response.results.len(), 1);
    assert!(response.truncated);
}

#[test]
fn get_symbol_reports_cross_context_sessions() {
    let fx = build_fixture("get-symbol");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service.get_symbol(fx.shared_util).expect("get_symbol");
    assert_eq!(response.results.symbol.qualified_name, "app::shared_util");
    assert_eq!(response.results.symbol.kind, SymbolKind::Function);

    let sessions = &response.results.sessions;
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert_eq!(sessions[0].build_context, fx.bc0.0);
    assert_eq!(sessions[0].visibility, Visibility::Public);
    let def0 = sessions[0].definition.as_ref().expect("bc0 definition");
    assert_eq!(def0.file, "src/app.cpp");
    assert_eq!(def0.line, 8);

    assert_eq!(sessions[1].build_context, fx.bc1.0);
    assert_eq!(sessions[1].visibility, Visibility::Crate);
    let def1 = sessions[1].definition.as_ref().expect("bc1 definition");
    assert_eq!(def1.file, "src/app_b.cpp");
    assert_eq!(def1.line, 1);
}

#[test]
fn get_symbol_unknown_norm_id_is_an_error() {
    let fx = build_fixture("get-symbol-unknown");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    assert!(service.get_symbol(u32::MAX).is_err());
}

#[test]
fn find_references_groups_and_dedups_by_subject() {
    let fx = build_fixture("references");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_references(fx.shared_util, &limits())
        .expect("find_references");
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].norm_id, fx.caller);
}

#[test]
fn find_references_unions_references_and_constructs_subjects() {
    // docs/semantic-model.md 5.1: `find_references` is `references` ∪
    // `constructs`. The fixture names `Derived` from both a `references`
    // edge (`Caller`) and a `constructs` edge (`PrivateHelper`); both
    // subjects must come back from one `find_references(Derived)` call.
    let fx = build_fixture("references-union-constructs");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_references(fx.derived, &limits())
        .expect("find_references");
    let subjects: std::collections::BTreeSet<u32> =
        response.results.iter().map(|r| r.norm_id).collect();
    assert_eq!(
        subjects,
        std::collections::BTreeSet::from([fx.caller, fx.private_helper])
    );
}

#[test]
fn find_implementations_returns_implementing_types() {
    let fx = build_fixture("implementations");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_implementations(fx.iface, &limits())
        .expect("find_implementations");
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].norm_id, fx.derived);
}

#[test]
fn find_overrides_reports_both_directions() {
    let fx = build_fixture("overrides");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");

    let base_side = service
        .find_overrides(fx.base_method, &limits())
        .expect("find_overrides base");
    assert_eq!(base_side.results.overriders.len(), 1);
    assert_eq!(base_side.results.overriders[0].norm_id, fx.derived_method);
    assert!(base_side.results.overridden.is_empty());

    let derived_side = service
        .find_overrides(fx.derived_method, &limits())
        .expect("find_overrides derived");
    assert!(derived_side.results.overriders.is_empty());
    assert_eq!(derived_side.results.overridden.len(), 1);
    assert_eq!(derived_side.results.overridden[0].norm_id, fx.base_method);
}

#[test]
fn find_callers_without_candidates_excludes_may_edges() {
    let fx = build_fixture("callers-exact-only");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callers(fx.base_method, false, &limits())
        .expect("find_callers");
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].from.norm_id, fx.private_helper);
    assert_eq!(response.results[0].modality, EdgeModality::Must);
}

#[test]
fn find_callers_with_candidates_includes_may_edges_and_dispatch() {
    let fx = build_fixture("callers-with-candidates");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callers(fx.base_method, true, &limits())
        .expect("find_callers");
    // `Derived::method` calls it once (candidate), and `PrivateHelper`
    // calls it twice (once exact, once candidate, at two distinct call
    // sites) -- three edges total.
    assert_eq!(response.results.len(), 3, "{:?}", response.results);
    assert!(
        response.results.iter().any(
            |edge| edge.from.norm_id == fx.derived_method && edge.modality == EdgeModality::May
        )
    );
    assert!(
        response
            .results
            .iter()
            .any(|edge| edge.from.norm_id == fx.private_helper
                && edge.modality == EdgeModality::Must)
    );
    assert!(
        response.results.iter().any(
            |edge| edge.from.norm_id == fx.private_helper && edge.modality == EdgeModality::May
        )
    );
    // Neither `Base::method` nor its callers here has an unresolved call
    // site attached; the frontier is legitimately empty.
    assert!(response.unresolved_frontier.is_empty());
    // `app::Caller`'s empty candidate set (`CS5`) is not attached to
    // `Base::method` or to any of its callers, so it must not leak in here
    // either -- the attachment rule scopes it to the queried/visited nodes.
    assert!(response.empty_candidates.is_empty());
}

#[test]
fn find_callees_frontier_reports_unresolved_site_on_caller() {
    let fx = build_fixture("callees-frontier");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callees(fx.caller, true, &limits())
        .expect("find_callees");
    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].to.norm_id, fx.derived_method);
    assert_eq!(response.results[0].modality, EdgeModality::Must);

    assert_eq!(response.unresolved_frontier.len(), 1);
    let site = &response.unresolved_frontier[0];
    assert_eq!(site.file, "src/app.cpp");
    assert_eq!(site.line, 22);
    assert_eq!(site.reason, "unknown_function_pointer_target");
    assert_eq!(site.caller, "app::Caller");
}

#[test]
fn find_callees_reports_empty_candidate_site_on_caller_separately_from_unresolved() {
    // `app::Caller` carries both an unresolved call site (`CS2`) and an
    // empty candidate-set call site (`CS5`, docs/semantic-model.md section
    // 3.1); querying its callees must attach both to the response, but
    // keep them in their own lists -- an empty candidate set is not a
    // resolution failure.
    let fx = build_fixture("callees-empty-candidates");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callees(fx.caller, true, &limits())
        .expect("find_callees");

    assert_eq!(response.unresolved_frontier.len(), 1);
    assert_eq!(response.empty_candidates.len(), 1);
    let site = &response.empty_candidates[0];
    assert_eq!(site.file, "src/app.cpp");
    assert_eq!(site.line, 25);
    assert_eq!(site.caller, "app::Caller");
    assert_eq!(site.dispatch, codekb_schema::DispatchKind::CxxVirtual);
    // Base completeness is `repository_local`, but `bc1`'s failed extractor
    // run degrades every non-`partial` candidate set snapshot-wide (Part 3
    // of the merge-time candidate widening effort) -- this reports the
    // *effective* value, matching what `codekb-graph` resolves for the same
    // call site's graph edges.
    assert_eq!(site.completeness, CandidateCompleteness::Partial);

    // Never merged into the unresolved frontier: no frontier entry names
    // line 25 (`CS5`), and no empty-candidate entry names line 22 (`CS2`).
    assert!(
        response
            .unresolved_frontier
            .iter()
            .all(|frontier_site| frontier_site.line != 25)
    );
    assert!(
        response
            .empty_candidates
            .iter()
            .all(|candidate_site| candidate_site.line != 22)
    );
}

#[test]
fn find_paths_folds_modality_across_a_two_hop_candidate_edge() {
    let fx = build_fixture("paths-fold");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_paths(fx.caller, fx.base_method, true, None, &limits())
        .expect("find_paths");

    assert_eq!(response.results.len(), 1, "{:?}", response.results);
    let path = &response.results[0];
    assert_eq!(path.modality, EdgeModality::May);
    assert_eq!(path.edges.len(), 2);
    assert_eq!(path.edges[0].to.norm_id, fx.derived_method);
    assert_eq!(path.edges[1].to.norm_id, fx.base_method);
    assert_eq!(
        path.edges[1].dispatch,
        codekb_schema::DispatchKind::CxxVirtual
    );
    assert_eq!(
        path.edges[1].completeness,
        Some(CandidateCompleteness::Partial)
    );

    // `Caller` sits on the found path and carries the unresolved
    // function-pointer call site.
    assert_eq!(response.unresolved_frontier.len(), 1);
    assert_eq!(response.unresolved_frontier[0].caller, "app::Caller");

    // `Caller` also carries an empty candidate-set call site (`CS5`); it
    // must be reported separately from the unresolved frontier above. Base
    // completeness is `repository_local`, but the snapshot-wide degradation
    // rule (Part 3) reports its effective value instead.
    assert_eq!(response.empty_candidates.len(), 1);
    assert_eq!(response.empty_candidates[0].caller, "app::Caller");
    assert_eq!(
        response.empty_candidates[0].completeness,
        CandidateCompleteness::Partial
    );
}

#[test]
fn find_paths_truncates_at_max_paths() {
    let fx = build_fixture("paths-truncate");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");

    let full = service
        .find_paths(fx.private_helper, fx.base_method, true, None, &limits())
        .expect("find_paths full");
    // Three, not two: `CS1` (exact) and `CS4` (candidate) are the two direct
    // one-hop paths this test originally exercised, plus a third that
    // Part 3's merge-time widening legitimately opens -- `CS4`'s declared
    // target (`Base::method`) carries an `overrides` chain to
    // `Derived::method`, so widening backfills a `cross_context` edge
    // `PrivateHelper -> Derived::method`, which chains through `CS3`'s
    // existing `Derived::method -> Base::method` edge into a real second
    // two-hop path (see this fixture's module doc comment).
    assert_eq!(full.results.len(), 3, "{:?}", full.results);
    assert!(!full.truncated);

    let mut capped = limits();
    capped.max_paths = 1;
    let response = service
        .find_paths(fx.private_helper, fx.base_method, true, None, &capped)
        .expect("find_paths capped");
    assert_eq!(response.results.len(), 1);
    assert!(response.truncated);
    // The lower call-site id (the exact call) sorts first.
    assert_eq!(response.results[0].modality, EdgeModality::Must);
}

#[test]
fn find_callers_reports_a_merge_time_widened_edges_provenance() {
    // `PrivateHelper`'s candidate call to `Base::method` (`CS4`) widens to
    // `Derived::method` (Part 3 of the merge-time candidate widening
    // effort, see the fixture's module doc comment): `find_callers` on
    // `Derived::method` must show it as a `CrossContext` edge, alongside
    // `Caller`'s pre-existing `Base` exact edge to the same target.
    let fx = build_fixture("callers-cross-context-provenance");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callers(fx.derived_method, true, &limits())
        .expect("find_callers");

    let widened = response
        .results
        .iter()
        .find(|edge| edge.from.norm_id == fx.private_helper)
        .expect("PrivateHelper -> Derived::method must appear");
    assert_eq!(widened.modality, EdgeModality::May);
    assert_eq!(
        widened.provenance,
        codekb_schema::EdgeProvenance::CrossContext
    );
    assert_eq!(widened.completeness, Some(CandidateCompleteness::Partial));

    let base = response
        .results
        .iter()
        .find(|edge| edge.from.norm_id == fx.caller)
        .expect("Caller -> Derived::method must appear");
    assert_eq!(base.modality, EdgeModality::Must);
    assert_eq!(base.provenance, codekb_schema::EdgeProvenance::Base);
}

#[test]
fn non_traversal_queries_never_populate_empty_candidates() {
    // The fixture's `app::Caller` carries an empty candidate-set call site
    // (`CS5`), but `search_symbols`, `get_symbol`, and `find_references`
    // answer from an index lookup or a derived-relation check, not a graph
    // traversal, so `empty_candidates` (like `unresolved_frontier`) must
    // stay empty for all three -- mirrors [`Response::unresolved_frontier`]'s
    // documented "every other query" guarantee.
    let fx = build_fixture("non-traversal-empty-candidates");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");

    let search = service
        .search_symbols("app::Caller", &limits())
        .expect("search_symbols");
    assert!(search.empty_candidates.is_empty());

    let symbol = service.get_symbol(fx.caller).expect("get_symbol");
    assert!(symbol.empty_candidates.is_empty());

    let references = service
        .find_references(fx.shared_util, &limits())
        .expect("find_references");
    assert!(references.empty_candidates.is_empty());
}

#[test]
fn coverage_reports_requested_indexed_and_failed_contexts() {
    let fx = build_fixture("coverage");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .search_symbols("app::Caller", &limits())
        .expect("search_symbols");
    assert_eq!(response.semantic_coverage.requested_contexts, 2);
    assert_eq!(response.semantic_coverage.indexed_contexts, 1);
    assert_eq!(response.semantic_coverage.failed_contexts, 1);
    assert!(response.semantic_coverage.excluded_target_kinds.is_empty());
}

/// plan/codekb.md item 29: a snapshot [`codekb_store::Store::record_excluded_target_kinds`]
/// recorded excluded-target counts for must surface them through
/// [`Response::semantic_coverage`] -- sorted by kind, exactly what the
/// store returns. Uses its own minimal store (rather than
/// [`build_fixture`]) so it does not perturb `tests::snapshot_json`'s
/// exact-JSON-shape assertions on the shared fixture.
#[test]
fn coverage_reports_excluded_target_kinds() {
    let path = std::env::temp_dir().join(format!(
        "codekb-query-coverage-excluded-target-kinds-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .record_excluded_target_kinds(
            snapshot,
            &[("test".to_string(), 5), ("bench".to_string(), 1)],
        )
        .expect("record excluded target kinds");

    let store = Arc::new(store);
    let service = QueryService::open(Arc::clone(&store), snapshot).expect("open service");
    let response = service
        .search_symbols("anything", &limits())
        .expect("search_symbols");

    let excluded = &response.semantic_coverage.excluded_target_kinds;
    assert_eq!(excluded.len(), 2, "excluded_target_kinds: {excluded:#?}");
    assert_eq!(excluded[0].kind, "bench");
    assert_eq!(excluded[0].count, 1);
    assert_eq!(excluded[1].kind, "test");
    assert_eq!(excluded[1].count, 5);
}
