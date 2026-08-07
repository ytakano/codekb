//! Integration test: runs the real `codekb-ra-worker` binary (via
//! `env!("CARGO_BIN_EXE_codekb-ra-worker")`, which Cargo sets because this
//! test lives in `codekb-ra-worker`'s own `tests/` directory) through
//! `codekb_extract_rust::run_worker` against `fixtures/rust/modules`, and
//! checks its output against that fixture's `expected/facts.toml` symbol
//! and relation assertions via the shared `codekb-fixtures` checker.
//!
//! Calls aren't implemented until the next task (resolution/calls/traits),
//! even though `fixtures/rust/modules/expected/facts.toml` asserts some:
//! this test strips the `[[call]]`/`[[unresolved]]` assertions out of the
//! loaded `ExpectedFacts` before checking, so only the `[[symbol]]`/
//! `[[relation]]` assertions -- the ones this task is responsible for --
//! are enforced here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]

use codekb_extract_rust::{RaWorkerConfig, RustTarget, run_worker};
use codekb_fixtures::{ExpectedFacts, Fixture, FixtureLanguage, check};
use codekb_schema::{BuildContextId, Language};

/// Loads `fixtures/rust/modules` and its parsed `expected/facts.toml` via
/// the shared `codekb-fixtures` harness.
fn modules_fixture() -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Rust && fixture.name == "modules")
        .expect("no fixtures/rust/modules fixture found")
}

/// Strips `[[call]]`/`[[unresolved]]` assertions from `expected`, keeping
/// only `[[symbol]]`/`[[relation]]` -- the fact kinds this task's worker
/// actually emits.
fn symbols_and_relations_only(expected: ExpectedFacts) -> ExpectedFacts {
    ExpectedFacts {
        calls: Vec::new(),
        unresolved: Vec::new(),
        ..expected
    }
}

#[test]
fn modules_fixture_extracts_expected_symbols_and_relations() {
    let fixture = modules_fixture();
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig::new(worker_binary.into());

    let extraction = run_worker(
        &config,
        &fixture.dir,
        BuildContextId(0),
        "fixture_modules",
        &RustTarget::Lib,
    )
    .expect("run_worker completes a protocol session for the modules fixture");

    assert_eq!(extraction.header.language, Language::Rust);
    assert_eq!(extraction.header.extractor_name, "codekb-ra-worker");
    assert!(
        !extraction.summary.failed,
        "the modules fixture is valid Rust and must not be reported failed: {:?}",
        extraction.summary
    );
    assert!(
        !extraction.batches.is_empty(),
        "expected at least one Facts batch"
    );

    let expected = symbols_and_relations_only(fixture.expected);
    let violations = check(&expected, &extraction.batches);
    assert!(
        violations.is_empty(),
        "fixture assertions violated:\n{}",
        violations.join("\n")
    );
}
