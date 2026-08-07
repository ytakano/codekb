//! Integration test: builds the real `codekb-clang-driver` (if it is not
//! already built or pinned via `$CODEKB_CLANG_DRIVER`) and runs it through
//! [`run_driver`] against two of the shared `fixtures/cxx` projects, over
//! its real stdout/stderr pipes and real process lifecycle.
//!
//! This complements `tests/wire_conformance.rs`, which proves the wire
//! contract with hand-assembled bytes and never spawns a process; this
//! test proves the actual driver binary and `run_driver`'s process
//! management agree with that contract end-to-end.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]

use std::path::Path;
use std::sync::Once;

use codekb_extract_cxx::{DRIVER_ENV_VAR, DriverConfig, locate_driver, run_driver};
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, Language, PROTOCOL_VERSION, SCHEMA_VERSION,
};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
fn build_driver(repo_root: &Path) {
    let script = repo_root.join("tools").join("build-clang-driver.sh");
    let status = std::process::Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
    assert!(
        status.success(),
        "{} exited with {status}",
        script.display()
    );
}

/// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`,
/// building it first if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_config() -> DriverConfig {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && locate_driver(Some(&repo_root)).is_none() {
        BUILD_ONCE.call_once(|| build_driver(&repo_root));
    }
    let binary = locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found at the default build location after \
             running tools/build-clang-driver.sh, and {DRIVER_ENV_VAR} is unset"
        )
    });
    DriverConfig::new(binary)
}

#[test]
fn member_calls_fixture_extracts_cleanly() {
    let config = driver_config();
    let fixture = codekb_fixtures::repo_root().join("fixtures/cxx/member_calls");
    let compile_commands = fixture.join("compile_commands.json");
    let main_file = fixture.join("src/member_calls.cpp");

    let extraction = run_driver(&config, &compile_commands, &main_file, BuildContextId(0))
        .expect("run_driver completes a protocol session for a clean fixture");

    assert_eq!(extraction.header.language, Language::Cxx);
    assert_eq!(extraction.header.protocol_version, PROTOCOL_VERSION);
    assert_eq!(extraction.header.schema_version, SCHEMA_VERSION);
    assert!(
        !extraction.summary.failed,
        "member_calls.cpp is valid C++ and must not be reported failed: {:?}",
        extraction.summary
    );
    assert!(
        extraction.batches.is_empty(),
        "fact extraction is not implemented yet; the driver must not emit any Facts frame"
    );
}

#[test]
fn parse_failure_fixture_reports_a_failed_summary_and_an_error_diagnostic() {
    let config = driver_config();
    let fixture = codekb_fixtures::repo_root().join("fixtures/cxx/parse_failure");
    let compile_commands = fixture.join("compile_commands.json");
    let main_file = fixture.join("src/broken.cpp");

    let extraction = run_driver(&config, &compile_commands, &main_file, BuildContextId(0)).expect(
        "run_driver is Ok even when the translation unit fails to parse: \
             that failure is data on Done.failed, not a process error",
    );

    assert!(
        extraction.summary.failed,
        "broken.cpp does not parse and must be reported failed"
    );
    assert!(
        extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error),
        "expected at least one error-severity diagnostic, got {:?}",
        extraction.diagnostics
    );
}
