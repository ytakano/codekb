//! Regression test for plan/codekb.md item 40 ("calls inside
//! recursively-expanding macros (`tokio::select!` and its kind) are
//! missing from the call graph"): runs the real `codekb-ra-worker` against
//! `fixtures/rust/nested_macro_calls` and inspects the raw extraction
//! directly, asserting the two recovered call facts by dispatch/caller/
//! target -- mirroring `tests/test_gated_impls.rs`'s rationale for a
//! dedicated test file (some assertions here, like "no call site at all"
//! for the deliberately infinitely-recursive macro, are absences
//! `codekb_fixtures::check` cannot express).
//!
//! This complements `tests/integration.rs`'s
//! `nested_macro_calls_fixture_recovers_calls_through_recursive_macro_expansion`,
//! which covers every positive assertion the fixture's `facts.toml` makes
//! over the same extraction.
//!
//! # Proven pre-fix failure
//!
//! Before this task's fix (recursing into nested `ast::MacroCall`s inside a
//! macro expansion, and handling `ast::MethodCallExpr` there --
//! `crate::body::{scan_expansion, handle_expanded_call_expr,
//! handle_expanded_method_call}`, previously a single non-recursing
//! `ast::CallExpr`-only scan in `handle_macro_call`), temporarily reverting
//! `crates/codekb-ra-worker/src/body.rs` and running this file's tests
//! failed exactly as expected, with both recovered-call tests observing
//! zero call sites (only `infinitely_recursive_macro_contributes_no_call_fact`
//! passed, since it never depended on the fix):
//!
//! ```text
//! thread 'method_caller_reaches_w_method_through_the_macro_expansion' panicked:
//! assertion `left == right` failed: method_caller() must have exactly one
//! call site (the sel! macro-generated call to W::method), got: []
//!   left: 0
//!  right: 1
//!
//! thread 'caller_reaches_target_through_the_recursive_sel_expansion' panicked:
//! assertion `left == right` failed: caller() must have exactly one call
//! site (the sel! macro-generated call to target()), got: []
//!   left: 0
//!  right: 1
//!
//! test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out
//! ```
//!
//! `caller()`'s `sel!(target())` expands one level to `sel!(@inner
//! target())`, which is STILL a macro call (not a `CallExpr`), so the old
//! single-level `ast::CallExpr`-only scan found no call at all inside the
//! expansion; `method_caller()`'s `sel!(@inner w.method())` expands in one
//! level to a plain `MethodCallExpr`, which the old scan did not match at
//! all (it only ever cast `ast::CallExpr`). Restoring the fix makes both
//! tests pass again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::time::Duration;

use codekb_extract_rust::{RaWorkerConfig, RustExtraction, RustTarget, run_worker};
use codekb_schema::{BuildContextId, DispatchKind, EdgeModality, FactBatch, SymbolFact, SymbolId};

/// Locates `fixtures/rust/nested_macro_calls` via the shared
/// `codekb-fixtures` harness (mirroring `tests/integration.rs`'s
/// identically named helper, duplicated here since integration test
/// binaries in this crate do not share a module).
fn find_fixture_dir() -> std::path::PathBuf {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| {
            fixture.language == codekb_fixtures::FixtureLanguage::Rust
                && fixture.name == "nested_macro_calls"
        })
        .expect("no fixtures/rust/nested_macro_calls fixture found")
        .dir
}

fn extract() -> RustExtraction {
    let dir = find_fixture_dir();
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts: false,
        ..RaWorkerConfig::new(worker_binary.into())
    };
    run_worker(
        &config,
        &dir,
        BuildContextId(0),
        "fixture_nested_macro_calls",
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

/// Flattens every batch's `symbols`/`relations`/`call_sites`/`call_targets`
/// into one pooled [`FactBatch`] (this fixture is a single lib target, so
/// ids never collide across the pool).
fn pooled(extraction: &RustExtraction) -> FactBatch {
    FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: extraction
            .batches
            .iter()
            .flat_map(|b| b.symbols.clone())
            .collect(),
        relations: extraction
            .batches
            .iter()
            .flat_map(|b| b.relations.clone())
            .collect(),
        call_sites: extraction
            .batches
            .iter()
            .flat_map(|b| b.call_sites.clone())
            .collect(),
        call_targets: extraction
            .batches
            .iter()
            .flat_map(|b| b.call_targets.clone())
            .collect(),
        evidence: Vec::new(),
    }
}

fn symbol_by_qualified_name<'a>(batch: &'a FactBatch, path: &str) -> &'a SymbolFact {
    let matches: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == path)
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one symbol with qualified_name {path:?}, got {matches:#?}"
    );
    matches[0]
}

/// Every call site whose `caller` is `caller_id`.
fn call_sites_for(batch: &FactBatch, caller_id: SymbolId) -> Vec<&codekb_schema::CallSiteFact> {
    batch
        .call_sites
        .iter()
        .filter(|site| site.caller == caller_id)
        .collect()
}

#[test]
fn caller_reaches_target_through_the_recursive_sel_expansion() {
    let extraction = extract();
    assert!(!extraction.summary.failed, "{:?}", extraction.summary);
    let batch = pooled(&extraction);

    let target = symbol_by_qualified_name(&batch, "fixture_nested_macro_calls::target");
    let caller = symbol_by_qualified_name(&batch, "fixture_nested_macro_calls::caller");

    let sites = call_sites_for(&batch, caller.id);
    assert_eq!(
        sites.len(),
        1,
        "caller() must have exactly one call site (the sel! macro-generated call to \
         target()), got: {sites:#?}"
    );
    let site = sites[0];
    assert_eq!(site.dispatch, DispatchKind::MacroGenerated);

    let targets: Vec<(SymbolId, EdgeModality)> = batch
        .call_targets
        .iter()
        .filter(|t| t.call_site == site.id)
        .map(|t| (t.target, t.modality))
        .collect();
    assert_eq!(
        targets,
        vec![(target.id, EdgeModality::Must)],
        "caller()'s call site must target target() with Must modality, got {targets:?}"
    );
}

#[test]
fn method_caller_reaches_w_method_through_the_macro_expansion() {
    let extraction = extract();
    assert!(!extraction.summary.failed, "{:?}", extraction.summary);
    let batch = pooled(&extraction);

    let method = symbol_by_qualified_name(&batch, "fixture_nested_macro_calls::W::method");
    let method_caller =
        symbol_by_qualified_name(&batch, "fixture_nested_macro_calls::method_caller");

    let sites = call_sites_for(&batch, method_caller.id);
    assert_eq!(
        sites.len(),
        1,
        "method_caller() must have exactly one call site (the sel! macro-generated call \
         to W::method), got: {sites:#?}"
    );
    let site = sites[0];
    assert_eq!(site.dispatch, DispatchKind::MacroGenerated);

    let targets: Vec<(SymbolId, EdgeModality)> = batch
        .call_targets
        .iter()
        .filter(|t| t.call_site == site.id)
        .map(|t| (t.target, t.modality))
        .collect();
    assert_eq!(
        targets,
        vec![(method.id, EdgeModality::Must)],
        "method_caller()'s call site must target W::method with Must modality, got {targets:?}"
    );
}

/// Pins the expansion-depth cap's safety: a deliberately infinitely
/// self-recursive macro invocation must contribute zero call facts, never
/// a hang or an extraction failure (`extract()` above already asserts
/// `!summary.failed`; this asserts the "emits nothing" half).
#[test]
fn infinitely_recursive_macro_contributes_no_call_fact() {
    let extraction = extract();
    assert!(!extraction.summary.failed, "{:?}", extraction.summary);
    let batch = pooled(&extraction);

    let recurses_forever =
        symbol_by_qualified_name(&batch, "fixture_nested_macro_calls::recurses_forever");
    let sites = call_sites_for(&batch, recurses_forever.id);
    assert!(
        sites.is_empty(),
        "recurses_forever() must contribute no call fact, got: {sites:#?}"
    );
}
