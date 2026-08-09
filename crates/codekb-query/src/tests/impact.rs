//! Store-backed tests for [`QueryService::change_impact`] and
//! [`QueryService::explain_impact`] (plan/codekb.md Phase 8/9), against the
//! fixture documented in `tests/fixture.rs`.
//!
//! Changing `app::Base::method` definitely affects itself and
//! `app::PrivateHelper` (a direct exact caller), and possibly affects
//! `app::Derived::method` (a direct candidate caller) and `app::Caller`
//! (which never calls `Base::method` directly, only an override of it --
//! this is the fixture's dedicated override-mediated explanation case).

use std::sync::Arc;

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::service::QueryService;
use crate::tests::fixture::build_fixture;

fn limits() -> QueryLimits {
    QueryLimits::default()
}

#[test]
fn change_impact_finds_definite_and_possible_pairs() {
    let fx = build_fixture("impact-basic");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .change_impact(&[fx.base_method], &limits())
        .expect("change_impact");

    let definitely: Vec<u32> = response
        .results
        .definitely
        .iter()
        .map(|pair| pair.affected.norm_id)
        .collect();
    assert_eq!(definitely.len(), 2, "{definitely:?}");
    assert!(definitely.contains(&fx.base_method));
    assert!(definitely.contains(&fx.private_helper));

    let possibly: Vec<u32> = response
        .results
        .possibly
        .iter()
        .map(|pair| pair.affected.norm_id)
        .collect();
    assert_eq!(possibly.len(), 2, "{possibly:?}");
    assert!(possibly.contains(&fx.derived_method));
    assert!(possibly.contains(&fx.caller));

    assert_eq!(response.results.affected_public_api.len(), 3);
    assert!(response.results.affected_tests.is_empty());
    assert!(!response.truncated);
}

#[test]
fn change_impact_caps_each_list_independently() {
    let fx = build_fixture("impact-cap");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let mut capped = limits();
    capped.max_results = 1;
    let response = service
        .change_impact(&[fx.base_method], &capped)
        .expect("change_impact");
    assert_eq!(response.results.definitely.len(), 1);
    assert_eq!(response.results.possibly.len(), 1);
    assert!(response.truncated);
}

#[test]
fn explain_impact_definite_pair_is_an_all_must_chain() {
    let fx = build_fixture("explain-definite");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_impact(fx.base_method, fx.private_helper)
        .expect("explain_impact");

    let derivation = &response.results;
    assert_eq!(derivation.relation, "definitely_affected");
    assert_eq!(derivation.modality, "must");
    assert_eq!(derivation.root.norm_id, fx.base_method);
    assert_eq!(derivation.result.norm_id, fx.private_helper);
    assert_eq!(derivation.steps.len(), 1);

    let step = &derivation.steps[0];
    assert_eq!(step.relation, "exact_reverse_dependency");
    assert_eq!(step.from.norm_id, fx.base_method);
    assert_eq!(step.to.norm_id, fx.private_helper);
    assert_eq!(step.source.as_deref(), Some("src/app.cpp:21"));
    assert_eq!(step.reason, None);
    assert_eq!(step.candidate_completeness, None);
    assert_eq!(step.build_context, Some(fx.bc0.0));
    assert!(!response.truncated);
}

#[test]
fn explain_impact_possible_pair_direct_edge_carries_completeness() {
    let fx = build_fixture("explain-possible-direct");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_impact(fx.base_method, fx.derived_method)
        .expect("explain_impact");

    let derivation = &response.results;
    assert_eq!(derivation.relation, "possibly_affected");
    assert_eq!(derivation.modality, "may");
    assert_eq!(derivation.steps.len(), 1);

    let step = &derivation.steps[0];
    assert_eq!(step.relation, "possible_reverse_dependency");
    assert_eq!(step.from.norm_id, fx.base_method);
    assert_eq!(step.to.norm_id, fx.derived_method);
    assert_eq!(step.source.as_deref(), Some("src/app.cpp:23"));
    assert_eq!(step.reason.as_deref(), Some("cxx_virtual"));
    assert_eq!(step.candidate_completeness.as_deref(), Some("partial"));
    assert_eq!(step.build_context, Some(fx.bc0.0));
}

#[test]
fn explain_impact_possible_pair_via_override_says_so_in_reason() {
    let fx = build_fixture("explain-possible-override");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_impact(fx.base_method, fx.caller)
        .expect("explain_impact");

    let derivation = &response.results;
    assert_eq!(derivation.relation, "possibly_affected");
    assert_eq!(derivation.modality, "may");
    assert_eq!(derivation.steps.len(), 1);

    let step = &derivation.steps[0];
    // `Caller` never calls `Base::method` directly: this step is only
    // justified through `Derived::method` overriding `Base::method`, and
    // `Caller` exactly calling `Derived::method`.
    assert_eq!(step.relation, "possible_reverse_dependency");
    assert_eq!(step.from.norm_id, fx.base_method);
    assert_eq!(step.to.norm_id, fx.caller);
    assert_eq!(step.source.as_deref(), Some("src/app.cpp:20"));
    assert_eq!(step.reason.as_deref(), Some("overrides"));
    assert_eq!(step.candidate_completeness, None);
    assert_eq!(step.build_context, Some(fx.bc0.0));
}

#[test]
fn explain_impact_not_derivable_pair_is_an_explicit_error() {
    let fx = build_fixture("explain-not-derivable");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let err = service
        .explain_impact(fx.base_method, fx.iface)
        .expect_err("iface is unrelated to base_method's change impact");
    assert!(matches!(
        err,
        QueryError::NotDerivable { root, affected }
            if root == fx.base_method && affected == fx.iface
    ));
}
