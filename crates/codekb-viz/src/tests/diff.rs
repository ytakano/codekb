use serde_json::Value;

use super::fixture::build_diff_fixtures;
use crate::diff::handle;

fn parse(body: &str) -> Value {
    serde_json::from_str(body).expect("valid JSON body")
}

fn pairs(from: u64, to: u64) -> Vec<(String, String)> {
    vec![
        ("from".to_owned(), from.to_string()),
        ("to".to_owned(), to.to_string()),
    ]
}

#[test]
fn diff_reports_added_removed_changed_definition_and_changed_target() {
    let fixtures = build_diff_fixtures("diff-categories");
    let (status, body) = handle(&fixtures.store, &pairs(fixtures.from.0, fixtures.to.0));
    assert_eq!(status, 200);
    let json = parse(&body);

    let added = json["added_symbols"].as_array().expect("added array");
    assert_eq!(added.len(), 1);
    assert_eq!(added[0]["qualified_name"], "app::New");

    let removed = json["removed_symbols"].as_array().expect("removed array");
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0]["qualified_name"], "app::Old");

    let changed_defs = json["changed_definitions"]
        .as_array()
        .expect("changed_definitions array");
    assert_eq!(changed_defs.len(), 1);
    assert_eq!(changed_defs[0]["symbol"]["qualified_name"], "app::Bravo");
    assert_eq!(changed_defs[0]["from_definition"]["line"], 10);
    assert_eq!(changed_defs[0]["to_definition"]["line"], 20);

    let changed_targets = json["changed_exact_call_targets"]
        .as_array()
        .expect("changed_exact_call_targets array");
    assert_eq!(changed_targets.len(), 1);
    assert_eq!(changed_targets[0]["caller"]["qualified_name"], "app::Alpha");
    let from_targets: Vec<&str> = changed_targets[0]["from_targets"]
        .as_array()
        .expect("from_targets array")
        .iter()
        .map(|target| target["qualified_name"].as_str().expect("string"))
        .collect();
    assert_eq!(from_targets, vec!["app::Bravo"]);
    let to_targets: Vec<&str> = changed_targets[0]["to_targets"]
        .as_array()
        .expect("to_targets array")
        .iter()
        .map(|target| target["qualified_name"].as_str().expect("string"))
        .collect();
    assert_eq!(to_targets, vec!["app::Charlie"]);
}

#[test]
fn diff_reports_new_unresolved_and_resolved_former_unknowns() {
    let fixtures = build_diff_fixtures("diff-frontier-categories");
    let (status, body) = handle(&fixtures.store, &pairs(fixtures.from.0, fixtures.to.0));
    assert_eq!(status, 200);
    let json = parse(&body);

    let new_unresolved = json["new_unresolved_sites"]
        .as_array()
        .expect("new_unresolved_sites array");
    assert_eq!(new_unresolved.len(), 1);
    assert_eq!(new_unresolved[0]["caller"]["qualified_name"], "app::Fresh");
    assert_eq!(new_unresolved[0]["line"], 50);

    let resolved = json["resolved_former_unknowns"]
        .as_array()
        .expect("resolved_former_unknowns array");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["qualified_name"], "app::Flaky");
}

#[test]
fn diff_missing_params_is_400() {
    let fixtures = build_diff_fixtures("diff-missing-params");
    let (status, body) = handle(&fixtures.store, &[]);
    assert_eq!(status, 400);
    assert!(parse(&body)["error"].is_string());
}

#[test]
fn diff_nonexistent_snapshot_is_400() {
    let fixtures = build_diff_fixtures("diff-missing-snapshot");
    let (status, _) = handle(&fixtures.store, &pairs(fixtures.from.0, 999_999));
    assert_eq!(status, 400);
}

#[test]
fn diff_works_on_non_active_snapshots() {
    let fixtures = build_diff_fixtures("diff-non-active");
    assert_eq!(
        fixtures.store.active_snapshot().expect("active_snapshot"),
        None
    );
    let (status, _) = handle(&fixtures.store, &pairs(fixtures.from.0, fixtures.to.0));
    assert_eq!(status, 200);
}
