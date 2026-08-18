//! Integration tests: run the real `codekb-ra-worker` binary (via
//! `env!("CARGO_BIN_EXE_codekb-ra-worker")`, which Cargo sets because this
//! test lives in `codekb-ra-worker`'s own `tests/` directory) through
//! `codekb_extract_rust::run_worker` against selected fixtures under
//! `fixtures/rust/`, and check the output against each fixture's
//! `expected/facts.toml` via the shared `codekb-fixtures` checker.
//!
//! This is not the full fixture matrix (that is task 21's golden-harness
//! job): it targets the resolution-pass fixtures this task's worker
//! extension is responsible for, plus the pre-existing `modules` fixture
//! (now checked in full -- calls included -- since call resolution is no
//! longer out of scope).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]

use std::time::Duration;

use codekb_extract_rust::{RaWorkerConfig, RustExtraction, RustTarget, run_worker};
use codekb_fixtures::{ExpectedFacts, Fixture, FixtureLanguage, check};
use codekb_schema::{BuildContextId, Language};

/// Locates `fixtures/rust/<name>` via the shared `codekb-fixtures` harness.
fn find_fixture(name: &str) -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Rust && fixture.name == name)
        .unwrap_or_else(|| panic!("no fixtures/rust/{name} fixture found"))
}

/// Runs the worker binary against `fixture`'s `package`/`target`, with
/// `run_build_scripts` controlling proc-macro expansion.
fn extract(
    fixture: &Fixture,
    package: &str,
    target: &RustTarget,
    run_build_scripts: bool,
) -> RustExtraction {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts,
        ..RaWorkerConfig::new(worker_binary.into())
    };
    run_worker(
        &config,
        &fixture.dir,
        BuildContextId(0),
        package,
        target,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

fn assert_checks(expected: &ExpectedFacts, extraction: &RustExtraction) {
    assert_eq!(extraction.header.language, Language::Rust);
    assert_eq!(extraction.header.extractor_name, "codekb-ra-worker");
    assert!(
        !extraction.batches.is_empty(),
        "expected at least one Facts batch"
    );
    let violations = check(expected, &extraction.batches);
    assert!(
        violations.is_empty(),
        "fixture assertions violated:\n{}",
        violations.join("\n")
    );
}

/// plan/codekb.md's live extractor-version staleness fix:
/// `--print-extractor-version` (via
/// [`codekb_extract_rust::probe_extractor_version`]) must report exactly
/// the same version this worker stamps on every extraction session's own
/// protocol header ([`codekb_schema::ExtractorOutputHeader::extractor_version`]),
/// so `codekb update`'s decide-time comparison against a previously
/// recorded run and the header's own field can never silently drift apart.
/// Asserted against whatever the real worker binary reports right now --
/// never a hardcoded literal -- so a future version bump does not break
/// this test.
///
/// Sets `CODEKB_RA_WORKER` to `env!("CARGO_BIN_EXE_codekb-ra-worker")` for
/// the duration of the probe call: `probe_extractor_version`, like
/// [`codekb_extract_rust::locate_worker`], cannot rely on this test
/// binary's own location (see `locate_worker`'s doc comment: a `cargo
/// test` binary does not run from `target/{debug,release}/` in a way that
/// makes a `codekb-ra-worker` sibling discoverable), so the environment
/// variable is the only way to point it at exactly the same binary
/// `extract`'s `RaWorkerConfig` already names directly. No other test in
/// this file reads that variable, so this is safe without an additional
/// lock.
#[test]
#[allow(
    unsafe_code,
    reason = "test code: std::env::set_var/remove_var are unsafe in edition 2024; no other \
              test in this integration binary reads CODEKB_RA_WORKER"
)]
fn print_extractor_version_matches_the_extraction_session_header() {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    // SAFETY: not FFI; no other test in this integration binary reads or
    // mutates `CODEKB_RA_WORKER`, so there is no concurrent access to race.
    unsafe {
        std::env::set_var(codekb_extract_rust::WORKER_ENV_VAR, worker_binary);
    }
    let probed = codekb_extract_rust::probe_extractor_version(None);
    // SAFETY: see above.
    unsafe {
        std::env::remove_var(codekb_extract_rust::WORKER_ENV_VAR);
    }
    let probed =
        probed.expect("the real worker must report a version via --print-extractor-version");
    assert!(!probed.is_empty());

    let fixture = find_fixture("modules");
    let extraction = extract(&fixture, "fixture_modules", &RustTarget::Lib, false);
    assert_eq!(
        extraction.header.extractor_version, probed,
        "--print-extractor-version must match the version stamped on a real extraction \
         session's own header"
    );
}

#[test]
fn modules_fixture_extracts_expected_symbols_relations_and_calls() {
    let fixture = find_fixture("modules");
    let extraction = extract(&fixture, "fixture_modules", &RustTarget::Lib, false);
    assert!(
        !extraction.summary.failed,
        "the modules fixture is valid Rust and must not be reported failed: {:?}",
        extraction.summary
    );
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn inherent_impls_fixture_resolves_exact_inherent_method_calls() {
    let fixture = find_fixture("inherent_impls");
    let extraction = extract(&fixture, "fixture_inherent_impls", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn static_trait_dispatch_fixture_resolves_to_the_selected_impl() {
    let fixture = find_fixture("static_trait_dispatch");
    let extraction = extract(
        &fixture,
        "fixture_static_trait_dispatch",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

/// `fixtures/rust/trait_objects/expected/facts.toml` asserts facts from
/// *both* the lib target (`Matcher`/`Prefix`, `repository_local`) and the
/// bin target (`PrivateMatcher`/`Suffix`, `complete_within_repository`) in
/// one file -- mirroring how `codekb-fixtures::check` pools multiple C++
/// translation units' batches, this extracts both crate instances and
/// checks the union against the one expected file.
#[test]
fn trait_objects_fixture_distinguishes_completeness_by_trait_visibility() {
    let fixture = find_fixture("trait_objects");
    let lib_extraction = extract(&fixture, "fixture_trait_objects", &RustTarget::Lib, false);
    assert!(!lib_extraction.summary.failed);
    let bin_extraction = extract(
        &fixture,
        "fixture_trait_objects",
        &RustTarget::Bin("fixture_trait_objects".to_owned()),
        false,
    );
    assert!(!bin_extraction.summary.failed);

    let mut batches = lib_extraction.batches;
    batches.extend(bin_extraction.batches);
    let violations = check(&fixture.expected, &batches);
    assert!(
        violations.is_empty(),
        "fixture assertions violated:\n{}",
        violations.join("\n")
    );
}

#[test]
fn reexports_fixture_records_the_reexport_and_resolves_the_call_to_the_defining_path() {
    let fixture = find_fixture("reexports");
    let extraction = extract(&fixture, "fixture_reexports", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn declarative_macros_fixture_keeps_both_spelling_and_expansion_spans() {
    let fixture = find_fixture("declarative_macros");
    let extraction = extract(
        &fixture,
        "fixture_declarative_macros",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

/// plan/codekb.md item 40: a call reached only after a macro re-invokes
/// itself (the `tokio::select!` shape) must still surface, and so must a
/// method call inside a macro expansion; `tests/nested_macro_calls.rs`
/// asserts the recovered call facts directly (dispatch, caller, target),
/// this test covers the same fixture through the generic
/// `expected/facts.toml` checker plus the "doesn't hang or fail" guarantee
/// for the fixture's deliberately infinitely-recursive macro.
#[test]
fn nested_macro_calls_fixture_recovers_calls_through_recursive_macro_expansion() {
    let fixture = find_fixture("nested_macro_calls");
    let extraction = extract(
        &fixture,
        "fixture_nested_macro_calls",
        &RustTarget::Lib,
        false,
    );
    assert!(
        !extraction.summary.failed,
        "the deliberately infinitely-recursive forever!() macro must not fail extraction: {:?}",
        extraction.summary
    );
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn extern_abi_fixture_crosses_the_ffi_boundary() {
    let fixture = find_fixture("extern_abi");
    let extraction = extract(&fixture, "fixture_extern_abi", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn function_pointers_fixture_stays_unresolved_despite_a_knowable_caller() {
    let fixture = find_fixture("function_pointers");
    let extraction = extract(
        &fixture,
        "fixture_function_pointers",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn dynamic_loading_fixture_is_unsupported_not_guessed() {
    let fixture = find_fixture("dynamic_loading");
    let extraction = extract(&fixture, "fixture_dynamic_loading", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn procedural_macros_fixture_expands_when_build_scripts_are_permitted() {
    let fixture = find_fixture("procedural_macros");
    let extraction = extract(
        &fixture,
        "fixture_procedural_macros",
        &RustTarget::Lib,
        true,
    );
    assert!(
        !extraction.summary.failed,
        "expansion is permitted for this test, so the derive must succeed: {:?}",
        extraction.summary
    );
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn macro_expansion_unavailable_fixture_degrades_without_build_scripts() {
    let fixture = find_fixture("macro_expansion_unavailable");
    let extraction = extract(
        &fixture,
        "fixture_macro_expansion_unavailable",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn trait_impls_fixture_records_implements_and_overrides() {
    let fixture = find_fixture("trait_impls");
    let extraction = extract(&fixture, "fixture_trait_impls", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn blanket_impls_fixture_names_the_anonymous_impl_symbol() {
    let fixture = find_fixture("blanket_impls");
    let extraction = extract(&fixture, "fixture_blanket_impls", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn generic_bounds_fixture_resolves_the_observed_instantiation() {
    let fixture = find_fixture("generic_bounds");
    let extraction = extract(&fixture, "fixture_generic_bounds", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn associated_items_fixture_records_contains_and_defines() {
    let fixture = find_fixture("associated_items");
    let extraction = extract(
        &fixture,
        "fixture_associated_items",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn closures_fixture_resolves_the_observed_closure_instantiation() {
    let fixture = find_fixture("closures");
    let extraction = extract(&fixture, "fixture_closures", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn async_functions_fixture_records_awaits_separately_from_the_call() {
    let fixture = find_fixture("async_functions");
    let extraction = extract(&fixture, "fixture_async_functions", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn cfg_and_features_fixture_extracts_the_default_context_definition() {
    let fixture = find_fixture("cfg_and_features");
    let extraction = extract(
        &fixture,
        "fixture_cfg_and_features",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn unsafe_blocks_fixture_extracts_the_enclosing_function() {
    let fixture = find_fixture("unsafe_blocks");
    let extraction = extract(&fixture, "fixture_unsafe_blocks", &RustTarget::Lib, false);
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}

#[test]
fn type_inference_failure_fixture_records_the_failure_without_a_call() {
    let fixture = find_fixture("type_inference_failure");
    // This crate is deliberately broken and does not type-check; the
    // worker's own extraction must still complete a well-formed protocol
    // session (rust-analyzer degrades gracefully rather than failing to
    // load), reporting the failure as an unresolved record instead.
    let extraction = extract(
        &fixture,
        "fixture_type_inference_failure",
        &RustTarget::Lib,
        false,
    );
    assert_checks(&fixture.expected, &extraction);
}

/// Baseline checker pass over `fixtures/rust/test_gated_impls` (plan/codekb.md
/// item 28): every positive assertion `expected/facts.toml` can express --
/// symbols still indexed for both test-double impls, their `test_gated`
/// relations, the `#[test]` functions' `declares_test` relations, and the
/// call site's one required (but not exhaustive) target. What this checker
/// cannot express -- that the candidate set contains ONLY `RealRunner::run`,
/// excluding both test doubles -- is asserted separately in
/// `tests/test_gated_impls.rs`, which inspects the raw `call_targets`
/// directly.
#[test]
fn test_gated_impls_fixture_passes_the_generic_checker() {
    let fixture = find_fixture("test_gated_impls");
    let extraction = extract(
        &fixture,
        "fixture_test_gated_impls",
        &RustTarget::Lib,
        false,
    );
    assert!(!extraction.summary.failed);
    assert_checks(&fixture.expected, &extraction);
}
