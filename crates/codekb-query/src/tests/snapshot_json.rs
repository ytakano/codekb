//! Asserts the exact JSON shape of one full [`crate::Response`]
//! (plan/codekb.md Phase 10 "Shared response metadata";
//! docs/semantic-model.md section 7): field names and nesting are locked
//! down here so a future refactor cannot silently rename a field a CLI or
//! MCP client already depends on.
//!
//! Norm ids, the snapshot id, and the build-context id are not literal
//! constants (`codekb-normalize` assigns them), so the expected JSON is
//! built with those values substituted in via `serde_json::json!` rather
//! than a fully hand-written literal string.

use std::sync::Arc;

use serde_json::json;

use crate::limits::QueryLimits;
use crate::service::QueryService;
use crate::tests::fixture::build_fixture;

#[test]
fn explain_impact_response_has_the_documented_json_shape() {
    let fx = build_fixture("snapshot-json");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .explain_impact(fx.base_method, fx.private_helper)
        .expect("explain_impact");

    let actual = serde_json::to_value(&response).expect("serialize response");
    let expected = json!({
        "snapshot_id": fx.snapshot.0,
        "semantic_coverage": {
            "requested_contexts": 2,
            "indexed_contexts": 1,
            "failed_contexts": 1,
        },
        "results": {
            "relation": "definitely_affected",
            "root": {
                "norm_id": fx.base_method,
                "qualified_name": "app::Base::method",
                "kind": "method",
                "language": "cxx",
                "definition": { "file": "src/app.cpp", "line": 3 },
            },
            "result": {
                "norm_id": fx.private_helper,
                "qualified_name": "app::PrivateHelper",
                "kind": "function",
                "language": "cxx",
                "definition": { "file": "src/app.cpp", "line": 7 },
            },
            "modality": "must",
            "steps": [
                {
                    "relation": "exact_reverse_dependency",
                    "from": {
                        "norm_id": fx.base_method,
                        "qualified_name": "app::Base::method",
                        "kind": "method",
                        "language": "cxx",
                        "definition": { "file": "src/app.cpp", "line": 3 },
                    },
                    "to": {
                        "norm_id": fx.private_helper,
                        "qualified_name": "app::PrivateHelper",
                        "kind": "function",
                        "language": "cxx",
                        "definition": { "file": "src/app.cpp", "line": 7 },
                    },
                    "source": "src/app.cpp:21",
                    "reason": null,
                    "candidate_completeness": null,
                    "build_context": fx.bc0.0,
                },
            ],
        },
        "unresolved_frontier": [],
        "empty_candidates": [],
        "truncated": false,
        "diagnostics": [],
    });

    assert_eq!(actual, expected);
}

/// Locks down the JSON shape of a populated `empty_candidates` entry
/// (docs/semantic-model.md sections 3.1 and 7): file, line, caller,
/// dispatch, and completeness -- and confirms it never merges into
/// `unresolved_frontier`, even though `app::Caller` carries both an
/// unresolved call site and an empty-candidate one.
#[test]
fn find_callees_response_has_the_documented_empty_candidates_json_shape() {
    let fx = build_fixture("snapshot-json-empty-candidates");
    let service = QueryService::open(Arc::clone(&fx.store), fx.snapshot).expect("open service");
    let response = service
        .find_callees(fx.caller, true, &QueryLimits::default())
        .expect("find_callees");

    let actual = serde_json::to_value(&response).expect("serialize response");
    let expected = json!({
        "snapshot_id": fx.snapshot.0,
        "semantic_coverage": {
            "requested_contexts": 2,
            "indexed_contexts": 1,
            "failed_contexts": 1,
        },
        "results": [
            {
                "from": {
                    "norm_id": fx.caller,
                    "qualified_name": "app::Caller",
                    "kind": "function",
                    "language": "cxx",
                    "definition": { "file": "src/app.cpp", "line": 6 },
                },
                "to": {
                    "norm_id": fx.derived_method,
                    "qualified_name": "app::Derived::method",
                    "kind": "method",
                    "language": "cxx",
                    "definition": { "file": "src/app.cpp", "line": 5 },
                },
                "modality": "must",
                "dispatch": "direct",
                "completeness": null,
                "provenance": "base",
                "call_site": { "file": "src/app.cpp", "line": 20 },
                "build_context": fx.bc0.0,
            },
        ],
        "unresolved_frontier": [
            {
                "file": "src/app.cpp",
                "line": 22,
                "reason": "unknown_function_pointer_target",
                "caller": "app::Caller",
            },
        ],
        "empty_candidates": [
            {
                "file": "src/app.cpp",
                "line": 25,
                "caller": "app::Caller",
                "dispatch": "cxx_virtual",
                // Base completeness is `repository_local`; `bc1`'s failed
                // extractor run degrades every non-`partial` candidate set
                // snapshot-wide (Part 3 of the merge-time candidate
                // widening effort), so the effective value is reported here.
                "completeness": "partial",
            },
        ],
        "truncated": false,
        "diagnostics": [],
    });

    assert_eq!(actual, expected);
}
