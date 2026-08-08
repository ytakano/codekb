use serde_json::Value;

use super::fixture::build_route_fixture;
use crate::routes::handle;

fn parse(body: &str) -> Value {
    serde_json::from_str(body).expect("valid JSON body")
}

#[test]
fn status_reports_partial_coverage() {
    let fixture = build_route_fixture("status");
    let (status, body) = handle("/api/status", "", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    assert_eq!(json["active_snapshot"], fixture.snapshot.0);
    let coverage = &json["coverage"];
    assert_eq!(coverage["requested_contexts"], 2);
    assert_eq!(coverage["indexed_contexts"], 1);
    assert_eq!(coverage["failed_contexts"], 1);
}

#[test]
fn search_finds_matching_symbol() {
    let fixture = build_route_fixture("search");
    let (status, body) = handle("/api/search", "q=Caller", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    let results = json["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["norm_id"], fixture.caller);
}

#[test]
fn search_missing_query_param_is_400() {
    let fixture = build_route_fixture("search-missing");
    let (status, body) = handle("/api/search", "", &fixture.store);
    assert_eq!(status, 400);
    assert!(parse(&body)["error"].is_string());
}

#[test]
fn unknown_route_is_404() {
    let fixture = build_route_fixture("unknown-route");
    let (status, body) = handle("/api/does-not-exist", "", &fixture.store);
    assert_eq!(status, 404);
    assert!(parse(&body)["error"].is_string());
}

#[test]
fn neighborhood_marks_may_edges_and_includes_evidence() {
    let fixture = build_route_fixture("neighborhood");
    let path = format!("/api/neighborhood/{}", fixture.derived_method);
    let (status, body) = handle(&path, "candidates=true", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    let edges = json["results"]["edges"].as_array().expect("edges array");
    assert_eq!(edges.len(), 2);

    let may_edge = edges
        .iter()
        .find(|edge| edge["modality"] == "may")
        .expect("derived_method's candidate call to base_method should appear");
    assert_eq!(may_edge["completeness"], "partial");
    assert!(
        may_edge["evidence_id"].is_number(),
        "evidence id should resolve for {may_edge}"
    );

    let must_edge = edges
        .iter()
        .find(|edge| edge["modality"] == "must")
        .expect("caller's exact call to derived_method should appear");
    assert!(must_edge["completeness"].is_null());
}

#[test]
fn neighborhood_without_candidates_omits_may_edges() {
    let fixture = build_route_fixture("neighborhood-no-candidates");
    let path = format!("/api/neighborhood/{}", fixture.derived_method);
    let (status, body) = handle(&path, "candidates=false", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    let edges = json["results"]["edges"].as_array().expect("edges array");
    assert!(!edges.is_empty());
    assert!(edges.iter().all(|edge| edge["modality"] == "must"));
}

#[test]
fn neighborhood_marks_warning_node_for_unresolved_caller() {
    let fixture = build_route_fixture("neighborhood-warning");
    let path = format!("/api/neighborhood/{}", fixture.private_helper);
    let (status, body) = handle(&path, "", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    let nodes = json["results"]["nodes"].as_array().expect("nodes array");
    let center = nodes
        .iter()
        .find(|node| node["role"] == "center")
        .expect("center node present");
    assert_eq!(center["has_unresolved"], true);
    let unresolved = json["results"]["unresolved"]
        .as_array()
        .expect("unresolved array");
    assert!(!unresolved.is_empty());
    let frontier = json["unresolved_frontier"]
        .as_array()
        .expect("unresolved_frontier array");
    assert_eq!(frontier.len(), unresolved.len());
}

#[test]
fn neighborhood_unknown_symbol_is_404() {
    let fixture = build_route_fixture("neighborhood-unknown");
    let (status, _) = handle("/api/neighborhood/999999", "", &fixture.store);
    assert_eq!(status, 404);
}

#[test]
fn neighborhood_bad_symbol_id_is_400() {
    let fixture = build_route_fixture("neighborhood-bad-id");
    let (status, _) = handle("/api/neighborhood/not-a-number", "", &fixture.store);
    assert_eq!(status, 400);
}

#[test]
fn neighborhood_bad_candidates_value_is_400() {
    let fixture = build_route_fixture("neighborhood-bad-candidates");
    let path = format!("/api/neighborhood/{}", fixture.derived_method);
    let (status, _) = handle(&path, "candidates=maybe", &fixture.store);
    assert_eq!(status, 400);
}

#[test]
fn symbol_happy_path() {
    let fixture = build_route_fixture("symbol");
    let path = format!("/api/symbol/{}", fixture.base_method);
    let (status, body) = handle(&path, "", &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    assert_eq!(json["results"]["symbol"]["norm_id"], fixture.base_method);
}

#[test]
fn symbol_unknown_id_is_404() {
    let fixture = build_route_fixture("symbol-unknown");
    let (status, _) = handle("/api/symbol/999999", "", &fixture.store);
    assert_eq!(status, 404);
}

#[test]
fn impact_happy_path() {
    let fixture = build_route_fixture("impact");
    let query = format!("changed={}", fixture.base_method);
    let (status, body) = handle("/api/impact", &query, &fixture.store);
    assert_eq!(status, 200);
    let json = parse(&body);
    assert!(json["results"]["definitely"].is_array());
}

#[test]
fn impact_missing_param_is_400() {
    let fixture = build_route_fixture("impact-missing");
    let (status, _) = handle("/api/impact", "", &fixture.store);
    assert_eq!(status, 400);
}

#[test]
fn effects_unknown_effect_is_400() {
    let fixture = build_route_fixture("effects-unknown");
    let (status, body) = handle("/api/effects", "effect=not_a_real_effect", &fixture.store);
    assert_eq!(status, 400);
    assert!(parse(&body)["error"].is_string());
}

#[test]
fn explain_not_derivable_is_404() {
    let fixture = build_route_fixture("explain-not-derivable");
    let query = format!(
        "root={}&affected={}",
        fixture.caller, fixture.private_helper
    );
    let (status, _) = handle("/api/explain", &query, &fixture.store);
    assert_eq!(status, 404);
}

#[test]
fn explain_missing_params_is_400() {
    let fixture = build_route_fixture("explain-missing");
    let (status, _) = handle("/api/explain", "root=1", &fixture.store);
    assert_eq!(status, 400);
}
