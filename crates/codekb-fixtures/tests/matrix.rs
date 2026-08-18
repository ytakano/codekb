//! Completeness and vocabulary tests over the real fixtures tree.
//!
//! These tests enforce the fixture obligations of docs/semantic-model.md
//! section 10: every feature in the plan Phase 0 matrices has a fixture,
//! every source-derivable `ResolutionFailure` variant and every
//! `CandidateCompleteness` variant appears at least once, and every
//! expected-facts string field uses the vocabulary the semantic model
//! defines.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;

use codekb_fixtures::{Fixture, FixtureLanguage, discover, repo_root};

const CXX_FEATURES: &[&str] = &[
    // Plan Phase 0 matrix.
    "namespaces",
    "overload_resolution",
    "argument_dependent_lookup",
    "member_calls",
    "inheritance",
    "virtual_override",
    "multiple_inheritance",
    "function_templates",
    "class_templates",
    "explicit_specialization",
    "implicit_instantiation",
    "macros",
    "conditional_compilation",
    "function_pointers",
    "member_pointers",
    "constructors",
    "destructors",
    "operators",
    "generated_headers",
    // Supplementary failure-mode fixtures (semantic-model section 10).
    "dynamic_loading",
    "parse_failure",
    "missing_build_context",
    "partial_candidates",
    // Supplementary driver-robustness fixtures (plan/codekb.md item 24).
    "werror_neutralized",
    "external_header_filter",
    // Supplementary PCH-acceleration fixture (plan's PCH Stage 1;
    // crates/codekb-extract-cxx/tests/pch.rs).
    "pch_shared_headers",
    // Supplementary type-position-references fixture (plan/codekb.md item
    // 33 Stage 1).
    "type_position_references",
    // First-class C support: pure C constructs plus the mixed-header C/C++
    // cross-language unification case (docs/semantic-model.md's C
    // language-coverage discussion).
    "c_basics",
    "relative_command_source",
    // First-class C support: C's only dynamic-dispatch idiom (an
    // ops-struct of function pointers).
    "c_function_pointers",
    // plan/codekb.md item 43 Stage FP-1: cross-TU seed for C ops-struct
    // function-pointer binding relations and the call site's declared
    // target, unified by the shared header's field StableSymbolKey.
    "c_ops_struct_cross_tu",
];

const RUST_FEATURES: &[&str] = &[
    // Plan Phase 0 matrix.
    "modules",
    "reexports",
    "inherent_impls",
    "trait_impls",
    "blanket_impls",
    "generic_bounds",
    "associated_items",
    "static_trait_dispatch",
    "trait_objects",
    "closures",
    "function_pointers",
    "declarative_macros",
    "nested_macro_calls",
    "procedural_macros",
    "async_functions",
    "cfg_and_features",
    "extern_abi",
    "unsafe_blocks",
    // Supplementary failure-mode fixtures (semantic-model section 10).
    "dynamic_loading",
    "type_inference_failure",
    "macro_expansion_unavailable",
    // Supplementary candidate-set correctness fixture (plan/codekb.md item 28).
    "test_gated_impls",
];

const SYMBOL_KINDS: &[&str] = &[
    "namespace",
    "module",
    "struct",
    "class",
    "union",
    "enum",
    "enum_variant",
    "type_alias",
    "trait",
    "concept",
    "function",
    "method",
    "constructor",
    "destructor",
    "operator",
    "field",
    "variable",
    "macro",
    "template_parameter",
    "generic_parameter",
    "impl",
    "crate",
    "package",
    "file",
];

const RELATION_KINDS: &[&str] = &[
    "contains",
    "declares",
    "defines",
    "references",
    "imports",
    "includes",
    "reexports",
    "depends_on",
    "has_type",
    "inherits",
    "implements",
    "overrides",
    "specializes",
    "instantiates",
    "satisfies_bound",
    "call_site",
    "call_target",
    "constructs",
    "destroys",
    "awaits",
    "spawns",
    "exports_symbol",
    "imports_symbol",
    "crosses_ffi_boundary",
    "declares_test",
    "references_test_target",
    "test_gated",
    "binds_function_pointer",
];

const DISPATCH_KINDS: &[&str] = &[
    "direct",
    "cxx_virtual",
    "cxx_member_pointer",
    "function_pointer",
    "rust_inherent_method",
    "rust_trait_static",
    "rust_trait_object",
    "closure",
    "constructor",
    "destructor",
    "operator",
    "macro_generated",
    "foreign_function",
    "unknown",
];

const LANGUAGES: &[&str] = &["cxx", "rust", "c"];
const RESOLUTIONS: &[&str] = &["exact", "candidate_set", "unresolved"];
const MODALITIES: &[&str] = &["must", "may"];
const COMPLETENESS: &[&str] = &[
    "complete_within_build_context",
    "complete_within_repository",
    "repository_local",
    "partial",
    "unknown",
];
const SOURCE_DERIVABLE_REASONS: &[&str] = &[
    "missing_build_context",
    "parse_failure",
    "type_inference_failure",
    "unresolved_macro_expansion",
    "unknown_function_pointer_target",
    "unsupported_dynamic_loading",
];
const ALL_REASONS: &[&str] = &[
    "missing_build_context",
    "parse_failure",
    "type_inference_failure",
    "unresolved_macro_expansion",
    "unknown_function_pointer_target",
    "unsupported_dynamic_loading",
    "incomplete_dependency_source",
    "extractor_failure",
];

fn load_all() -> Vec<Fixture> {
    discover(&repo_root()).expect("fixtures tree must parse")
}

fn names(fixtures: &[Fixture], language: FixtureLanguage) -> BTreeSet<String> {
    fixtures
        .iter()
        .filter(|f| f.language == language)
        .map(|f| f.name.clone())
        .collect()
}

#[test]
fn every_required_feature_has_a_fixture() {
    let fixtures = load_all();
    for (language, required) in [
        (FixtureLanguage::Cxx, CXX_FEATURES),
        (FixtureLanguage::Rust, RUST_FEATURES),
    ] {
        let present = names(&fixtures, language);
        let missing: Vec<_> = required.iter().filter(|f| !present.contains(**f)).collect();
        assert!(
            missing.is_empty(),
            "missing {language:?} fixtures: {missing:?}"
        );
    }
}

#[test]
fn no_unexpected_fixtures() {
    let fixtures = load_all();
    for (language, required) in [
        (FixtureLanguage::Cxx, CXX_FEATURES),
        (FixtureLanguage::Rust, RUST_FEATURES),
    ] {
        let required: BTreeSet<_> = required.iter().copied().collect();
        let extra: Vec<_> = names(&fixtures, language)
            .into_iter()
            .filter(|n| !required.contains(n.as_str()))
            .collect();
        assert!(
            extra.is_empty(),
            "fixtures not in the matrix (add them to matrix.rs): {extra:?}"
        );
    }
}

#[test]
fn feature_field_matches_directory_name() {
    for fixture in load_all() {
        assert_eq!(
            fixture.expected.feature,
            fixture.name,
            "feature field must equal directory name in {}",
            fixture.dir.display()
        );
    }
}

#[test]
fn vocabulary_is_known() {
    for fixture in load_all() {
        let at = fixture.dir.display().to_string();
        for s in &fixture.expected.symbols {
            assert!(
                SYMBOL_KINDS.contains(&s.kind.as_str()),
                "unknown symbol kind {:?} in {at}",
                s.kind
            );
            if let Some(language) = &s.language {
                assert!(
                    LANGUAGES.contains(&language.as_str()),
                    "unknown language {language:?} in {at}"
                );
            }
        }
        for r in &fixture.expected.relations {
            assert!(
                RELATION_KINDS.contains(&r.kind.as_str()),
                "unknown relation kind {:?} in {at}",
                r.kind
            );
        }
        for c in &fixture.expected.calls {
            assert!(
                DISPATCH_KINDS.contains(&c.dispatch.as_str()),
                "unknown dispatch {:?} in {at}",
                c.dispatch
            );
            assert!(
                RESOLUTIONS.contains(&c.resolution.as_str()),
                "unknown resolution {:?} in {at}",
                c.resolution
            );
            if let Some(comp) = &c.completeness {
                assert!(
                    COMPLETENESS.contains(&comp.as_str()),
                    "unknown completeness {comp:?} in {at}"
                );
            }
            for t in &c.targets {
                assert!(
                    MODALITIES.contains(&t.modality.as_str()),
                    "unknown modality {:?} in {at}",
                    t.modality
                );
            }
        }
        for u in &fixture.expected.unresolved {
            assert!(
                ALL_REASONS.contains(&u.reason.as_str()),
                "unknown unresolved reason {:?} in {at}",
                u.reason
            );
        }
    }
}

#[test]
fn resolution_and_completeness_are_consistent() {
    for fixture in load_all() {
        let at = fixture.dir.display().to_string();
        for c in &fixture.expected.calls {
            match c.resolution.as_str() {
                "candidate_set" => {
                    assert!(
                        c.completeness.is_some(),
                        "candidate_set call by {} in {at} must state completeness",
                        c.caller
                    );
                    assert!(
                        c.targets.iter().all(|t| t.modality == "may"),
                        "candidate_set targets must be `may` in {at}"
                    );
                }
                "exact" => {
                    assert!(
                        c.completeness.is_none(),
                        "exact call by {} in {at} must not state completeness",
                        c.caller
                    );
                    assert_eq!(
                        c.targets.len(),
                        1,
                        "exact call by {} in {at} must have exactly one target",
                        c.caller
                    );
                    assert!(
                        c.targets.iter().all(|t| t.modality == "must"),
                        "exact call targets must be `must` in {at}"
                    );
                }
                _ => {
                    assert!(
                        c.targets.is_empty(),
                        "unresolved call in {at} must not carry target edges"
                    );
                }
            }
        }
    }
}

#[test]
fn source_derivable_failure_reasons_all_covered() {
    let fixtures = load_all();
    let seen: BTreeSet<_> = fixtures
        .iter()
        .flat_map(|f| f.expected.unresolved.iter().map(|u| u.reason.clone()))
        .collect();
    let missing: Vec<_> = SOURCE_DERIVABLE_REASONS
        .iter()
        .filter(|r| !seen.contains(**r))
        .collect();
    assert!(
        missing.is_empty(),
        "failure reasons not exercised by any fixture: {missing:?}"
    );
}

#[test]
fn all_completeness_variants_covered() {
    let fixtures = load_all();
    let seen: BTreeSet<_> = fixtures
        .iter()
        .flat_map(|f| {
            f.expected
                .calls
                .iter()
                .filter_map(|c| c.completeness.clone())
        })
        .collect();
    let missing: Vec<_> = COMPLETENESS
        .iter()
        .filter(|c| !seen.contains(**c))
        .collect();
    assert!(
        missing.is_empty(),
        "completeness variants not exercised by any fixture: {missing:?}"
    );
}
