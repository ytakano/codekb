//! Store-backed tests for [`crate::QueryService::resolve_symbol`].

use std::sync::Arc;

use crate::limits::QueryLimits;
use crate::resolve::ResolveError;
use crate::service::QueryService;
use crate::tests::fixture::build_fixture;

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
