//! [`crate::plan_bundle`] behavior tests against [`super::fixture`]'s
//! store- and filesystem-backed scenario.

use std::sync::Arc;

use codekb_query::QueryService;

use super::fixture::{FILE_REL_PATH, build_fixture};
use crate::{BundleRequest, ContextPurpose, plan_bundle};

/// A budget generous enough that nothing but the always-unreadable
/// `no_def` candidate is left out.
const AMPLE_BUDGET: usize = 1_000_000;

#[test]
fn target_is_first_and_primary_and_every_snippet_has_a_reason() {
    let fixture = build_fixture("target-first");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();
    let request = BundleRequest::new(fixture.target, ContextPurpose::Understand)
        .with_budget_tokens(AMPLE_BUDGET);

    let bundle = plan_bundle(&service, &fixture.repo, &request).unwrap();

    assert_eq!(
        bundle.primary.len(),
        1,
        "only the target has no declared interface in this fixture"
    );
    let target_snippet = &bundle.primary[0];
    assert_eq!(target_snippet.role, "target_definition");
    assert_eq!(target_snippet.symbol.norm_id, fixture.target);
    assert!(!target_snippet.reason.is_empty());

    for snippet in bundle.primary.iter().chain(bundle.supporting.iter()) {
        assert!(
            !snippet.reason.is_empty(),
            "snippet for {} has no reason",
            snippet.symbol.qualified_name
        );
    }

    // Every expected candidate is present among the supporting snippets,
    // under the expected role.
    let role_of = |norm_id: u32| {
        bundle
            .supporting
            .iter()
            .find(|snippet| snippet.symbol.norm_id == norm_id)
            .unwrap_or_else(|| panic!("norm id {norm_id} missing from supporting snippets"))
            .role
            .as_str()
    };
    assert_eq!(role_of(fixture.caller_a), "exact_caller");
    assert_eq!(role_of(fixture.caller_b), "exact_caller");
    assert_eq!(role_of(fixture.base_helper), "exact_callee");
    assert_eq!(role_of(fixture.derived_run), "implementation");
    assert_eq!(role_of(fixture.maybe_caller), "dispatch_candidate");

    // `no_def` has no readable definition and is always omitted; `alias`
    // duplicates `caller_a`'s span and is silently dropped (never
    // omitted).
    assert_eq!(bundle.omitted.len(), 1);
    assert_eq!(bundle.omitted[0].symbol.norm_id, fixture.no_def);
    assert_eq!(
        bundle.omitted[0].reason_included_would_be,
        "no readable definition"
    );

    // The target's own unresolved call site is visible in the frontier.
    assert_eq!(bundle.unresolved.len(), 1);
    let site = &bundle.unresolved[0];
    assert_eq!(site.file, FILE_REL_PATH);
    assert_eq!(site.line, 5);
    assert_eq!(site.reason, "unknown_function_pointer_target");
    assert_eq!(site.caller, "app::Base::run");

    // `selection_reasons` mirrors every included snippet's reason, in
    // order.
    let expected_reasons: Vec<String> = bundle
        .primary
        .iter()
        .chain(bundle.supporting.iter())
        .map(|snippet| snippet.reason.clone())
        .collect();
    assert_eq!(bundle.selection_reasons, expected_reasons);
}

#[test]
fn budget_forces_the_lowest_ranked_candidate_out_with_an_over_budget_reason() {
    let fixture = build_fixture("budget");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();
    let baseline_request = BundleRequest::new(fixture.target, ContextPurpose::Understand)
        .with_budget_tokens(AMPLE_BUDGET);
    let baseline = plan_bundle(&service, &fixture.repo, &baseline_request).unwrap();

    let mut included: Vec<_> = baseline
        .primary
        .iter()
        .chain(baseline.supporting.iter())
        .cloned()
        .collect();
    assert!(
        included.len() >= 2,
        "fixture must include more than just the target for this test to mean anything"
    );
    let lowest_ranked = included.pop().unwrap();
    let constrained_budget: usize = included
        .iter()
        .map(|snippet| snippet.estimated_tokens)
        .sum();

    let constrained_request = BundleRequest::new(fixture.target, ContextPurpose::Understand)
        .with_budget_tokens(constrained_budget);
    let constrained = plan_bundle(&service, &fixture.repo, &constrained_request).unwrap();

    assert_eq!(constrained.estimated_tokens, constrained_budget);
    assert!(constrained.estimated_tokens <= constrained.budget);

    let omitted = constrained
        .omitted
        .iter()
        .find(|candidate| candidate.symbol.norm_id == lowest_ranked.symbol.norm_id)
        .unwrap_or_else(|| {
            panic!(
                "{} should have been omitted",
                lowest_ranked.symbol.qualified_name
            )
        });
    assert_eq!(omitted.reason_included_would_be, "over budget");

    let constrained_included: Vec<_> = constrained
        .primary
        .iter()
        .chain(constrained.supporting.iter())
        .collect();
    assert_eq!(constrained_included.len(), included.len());
    for expected in &included {
        assert!(
            constrained_included
                .iter()
                .any(|snippet| snippet.symbol.norm_id == expected.symbol.norm_id),
            "{} should still be included at the constrained budget",
            expected.symbol.qualified_name
        );
    }
}

#[test]
fn duplicate_span_is_silently_removed_not_omitted() {
    let fixture = build_fixture("duplicate");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();
    let request = BundleRequest::new(fixture.target, ContextPurpose::Understand)
        .with_budget_tokens(AMPLE_BUDGET);
    let bundle = plan_bundle(&service, &fixture.repo, &request).unwrap();

    let all_norm_ids: Vec<u32> = bundle
        .primary
        .iter()
        .chain(bundle.supporting.iter())
        .map(|snippet| snippet.symbol.norm_id)
        .chain(
            bundle
                .omitted
                .iter()
                .map(|candidate| candidate.symbol.norm_id),
        )
        .collect();
    assert!(
        !all_norm_ids.contains(&fixture.alias),
        "the duplicate-span alias must not appear anywhere in the bundle"
    );
    assert!(
        all_norm_ids.contains(&fixture.caller_a),
        "the original (higher-ranked) occupant of the shared span must still be included"
    );

    let mut spans: Vec<(String, u32, u32)> = bundle
        .primary
        .iter()
        .chain(bundle.supporting.iter())
        .map(|snippet| (snippet.file.clone(), snippet.start_line, snippet.end_line))
        .collect();
    let total = spans.len();
    spans.sort();
    spans.dedup();
    assert_eq!(spans.len(), total, "no two included snippets share a span");
}

#[test]
fn plan_bundle_is_deterministic_across_repeated_runs() {
    let fixture = build_fixture("deterministic");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();
    let request = BundleRequest::new(fixture.target, ContextPurpose::Modify);

    let first = plan_bundle(&service, &fixture.repo, &request).unwrap();
    let second = plan_bundle(&service, &fixture.repo, &request).unwrap();
    assert_eq!(first, second);
}

#[test]
fn unreadable_definition_is_omitted_with_the_documented_reason() {
    let fixture = build_fixture("unreadable");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();
    let request = BundleRequest::new(fixture.target, ContextPurpose::Understand);
    let bundle = plan_bundle(&service, &fixture.repo, &request).unwrap();

    let omitted = bundle
        .omitted
        .iter()
        .find(|candidate| candidate.symbol.norm_id == fixture.no_def)
        .unwrap();
    assert_eq!(omitted.reason_included_would_be, "no readable definition");
}

#[test]
fn purpose_reorders_an_exact_caller_and_an_exact_callee() {
    let fixture = build_fixture("purpose-order");
    let service = QueryService::open(Arc::clone(&fixture.store), fixture.snapshot).unwrap();

    let modify = plan_bundle(
        &service,
        &fixture.repo,
        &BundleRequest::new(fixture.target, ContextPurpose::Modify)
            .with_budget_tokens(AMPLE_BUDGET),
    )
    .unwrap();
    let debug = plan_bundle(
        &service,
        &fixture.repo,
        &BundleRequest::new(fixture.target, ContextPurpose::Debug).with_budget_tokens(AMPLE_BUDGET),
    )
    .unwrap();

    let position_of = |bundle: &crate::ContextBundle, norm_id: u32| {
        bundle
            .supporting
            .iter()
            .position(|snippet| snippet.symbol.norm_id == norm_id)
            .unwrap()
    };

    let modify_caller = position_of(&modify, fixture.caller_a);
    let modify_callee = position_of(&modify, fixture.base_helper);
    assert!(
        modify_caller < modify_callee,
        "purpose=modify should rank the exact caller ahead of the exact callee"
    );

    let debug_caller = position_of(&debug, fixture.caller_a);
    let debug_callee = position_of(&debug, fixture.base_helper);
    assert!(
        debug_callee < debug_caller,
        "purpose=debug should rank the exact callee ahead of the exact caller"
    );
}
