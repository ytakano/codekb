//! Regression test for plan/codekb.md item 28 ("`#[cfg(test)]`-gated trait
//! impls leak into production candidate sets"): runs the real
//! `codekb-ra-worker` against `fixtures/rust/test_gated_impls` and inspects
//! the raw extraction directly for assertions `codekb_fixtures::check`
//! cannot express -- it only ever asserts a fact's *presence*, never its
//! absence (see that crate's module docs), so "the candidate set contains
//! ONLY `RealRunner::run`" and "these two relations never coexist on the
//! same item" both need this dedicated test instead of `expected/facts.toml`.
//!
//! This complements `tests/integration.rs`'s
//! `test_gated_impls_fixture_passes_the_generic_checker`, which covers every
//! positive assertion the fixture's `facts.toml` makes over the same
//! extraction.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::time::Duration;

use codekb_extract_rust::{RaWorkerConfig, RustExtraction, RustTarget, run_worker};
use codekb_schema::{BuildContextId, FactBatch, RelationKind, SymbolFact, SymbolId};

/// Locates `fixtures/rust/test_gated_impls` via the shared `codekb-fixtures`
/// harness (mirroring `tests/integration.rs`'s identically named helper,
/// duplicated here since integration test binaries in this crate do not
/// share a module).
fn find_fixture_dir() -> std::path::PathBuf {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| {
            fixture.language == codekb_fixtures::FixtureLanguage::Rust
                && fixture.name == "test_gated_impls"
        })
        .expect("no fixtures/rust/test_gated_impls fixture found")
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
        "fixture_test_gated_impls",
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

/// Flattens every batch's `symbols`/`relations`/`call_sites`/`call_targets`
/// into one pooled [`FactBatch`] (this fixture is a single lib target, so ids
/// never collide across the pool -- unlike `tests/integration.rs`'s
/// two-target `trait_objects` case).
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

/// The one symbol whose `qualified_name` is exactly `path` (unlike
/// `display_name`, which collides across this fixture's three `run`
/// methods).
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

fn has_relation(
    batch: &FactBatch,
    kind: RelationKind,
    subject: SymbolId,
    object: SymbolId,
) -> bool {
    batch.relations.iter().any(|relation| {
        relation.kind == kind && relation.subject == subject && relation.object == object
    })
}

#[test]
fn same_crate_candidate_set_excludes_both_test_doubles_and_marks_them_test_gated() {
    let extraction = extract();
    assert!(!extraction.summary.failed, "{:?}", extraction.summary);
    let batch = pooled(&extraction);

    let real_run = symbol_by_qualified_name(&batch, "fixture_test_gated_impls::RealRunner::run");
    let direct_test_run = symbol_by_qualified_name(
        &batch,
        "fixture_test_gated_impls::direct::DirectTestRunner::run",
    );
    let nested_panic_run = symbol_by_qualified_name(
        &batch,
        "fixture_test_gated_impls::tests::nested::PanicRunnerImpl::run",
    );
    let crate_symbol = symbol_by_qualified_name(&batch, "fixture_test_gated_impls");
    let call_runner = symbol_by_qualified_name(&batch, "fixture_test_gated_impls::call_runner");

    // --- The bug: item 28's false candidate must be gone. ---
    let call_site = batch
        .call_sites
        .iter()
        .find(|site| site.caller == call_runner.id)
        .expect("call_runner has exactly one call site (the dyn Runner call)");
    let targets: Vec<SymbolId> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == call_site.id)
        .map(|target| target.target)
        .collect();
    assert_eq!(
        targets,
        vec![real_run.id],
        "call_runner's dyn Runner candidate set must contain ONLY RealRunner::run -- \
         neither test double (impl-level or ancestor-module-level cfg(test)) may appear, \
         got targets: {targets:?}"
    );

    // --- Both test doubles are still indexed with their own facts (not
    // silently dropped -- they are real symbols in this snapshot, simply
    // unreachable from a non-test binary). ---
    assert!(direct_test_run.definition.is_some());
    assert!(nested_panic_run.definition.is_some());

    // --- Both get `test_gated` (crate symbol -> the item), covering both
    // detection branches: `direct::DirectTestRunner::run`'s impl carries
    // `#[cfg(test)]` directly on itself, while
    // `tests::nested::PanicRunnerImpl::run`'s impl carries no cfg of its
    // own -- only its ancestor module two levels up (`mod tests`) does, so
    // this specifically exercises the ancestor-module walk beyond a single
    // hop, not just an item's own attribute. ---
    assert!(
        has_relation(
            &batch,
            RelationKind::TestGated,
            crate_symbol.id,
            direct_test_run.id
        ),
        "DirectTestRunner::run (impl-level cfg(test)) must carry test_gated"
    );
    assert!(
        has_relation(
            &batch,
            RelationKind::TestGated,
            crate_symbol.id,
            nested_panic_run.id
        ),
        "PanicRunnerImpl::run (ancestor-module cfg(test), two levels up) must carry test_gated"
    );

    // --- RealRunner::run, the one production impl, must never be marked
    // test_gated. ---
    assert!(
        !has_relation(
            &batch,
            RelationKind::TestGated,
            crate_symbol.id,
            real_run.id
        ),
        "RealRunner::run is production code and must never carry test_gated"
    );
}

/// Design item 28's non-blurring requirement: `test_gated` and
/// `declares_test` must never both describe the same kind of item --
/// `declares_test` is for `#[test]`-attributed free functions,
/// `test_gated` is for `#[cfg(test)]`-gated impl methods, and neither
/// relation may leak onto the other's item.
#[test]
fn test_gated_and_declares_test_never_blur_into_each_other() {
    let extraction = extract();
    assert!(!extraction.summary.failed, "{:?}", extraction.summary);
    let batch = pooled(&extraction);

    let nested_panic_run = symbol_by_qualified_name(
        &batch,
        "fixture_test_gated_impls::tests::nested::PanicRunnerImpl::run",
    );
    let test_fn = symbol_by_qualified_name(
        &batch,
        "fixture_test_gated_impls::tests::panic_runner_is_a_valid_test_double",
    );

    // A `#[cfg(test)]`-gated impl method carries no `#[test]` attribute of
    // its own, so it must never get `declares_test` regardless of what
    // marks its containing module.
    let panic_run_has_declares_test = batch.relations.iter().any(|relation| {
        relation.kind == RelationKind::DeclaresTest && relation.object == nested_panic_run.id
    });
    assert!(
        !panic_run_has_declares_test,
        "PanicRunnerImpl::run must never carry declares_test -- it has no #[test] attribute"
    );

    // A `#[test]`-attributed free function is not an impl's associated
    // item, so `emit_impl`'s `test_gated` marking must never reach it, even
    // though it lives inside the very `#[cfg(test)] mod tests` that gates
    // the impls above.
    let test_fn_has_test_gated = batch
        .relations
        .iter()
        .any(|relation| relation.kind == RelationKind::TestGated && relation.object == test_fn.id);
    assert!(
        !test_fn_has_test_gated,
        "the #[test] fn panic_runner_is_a_valid_test_double must never carry test_gated"
    );
}
