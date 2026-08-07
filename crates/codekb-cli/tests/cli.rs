//! Integration tests for the `codekb` binary, driven through
//! `std::process::Command` against the built executable
//! (`env!("CARGO_BIN_EXE_codekb")`).
//!
//! Hermetic by construction: every test works inside its own temp
//! directory and writes `config.toml` directly to control which sections
//! are active, rather than relying on network access or a shared
//! repository. `rust.enabled` stays `false` in every test except
//! [`update_with_rust_enabled_discovers_a_context`], which points
//! `rust.workspace_root` at a small vendored Cargo project (no
//! dependencies, so `cargo metadata` never touches the network) created
//! inside the test's own temp directory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-integration-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn codekb(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn codekb")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Disables Rust indexing (so `codekb update` never spawns `cargo`) by
/// overwriting `<dir>/.codekb/config.toml` outright, after `codekb init`
/// created it.
fn disable_rust(dir: &Path) {
    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n[rust]\nenabled = false\n",
    )
    .unwrap();
}

#[test]
fn init_update_status_report_an_active_snapshot() {
    let dir = temp_dir("happy-path");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );
    assert!(dir.join(".codekb").join("config.toml").is_file());

    disable_rust(&dir);

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );
    assert!(stdout_of(&update_output).contains("activated"));

    let status_output = codekb(&["status", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        status_output.status.success(),
        "status failed: {}",
        stderr_of(&status_output)
    );
    let status_text = stdout_of(&status_output);
    assert!(status_text.contains("Active snapshot"));
}

#[test]
fn init_twice_errors_with_nonzero_exit() {
    let dir = temp_dir("init-twice");

    let first = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(first.status.success(), "first init failed");

    let second = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        !second.status.success(),
        "second init unexpectedly succeeded"
    );
    assert!(stderr_of(&second).starts_with("error:"));
}

#[test]
fn status_semantic_reports_unindexed_contexts() {
    let dir = temp_dir("status-semantic");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success());
    disable_rust(&dir);

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    let status_output = codekb(
        &["status", "--dir", dir.to_str().unwrap(), "--semantic"],
        &dir,
    );
    assert!(
        status_output.status.success(),
        "status --semantic failed: {}",
        stderr_of(&status_output)
    );
    let status_text = stdout_of(&status_output);
    assert!(status_text.contains("Semantic coverage"));
    // This repo has no C++ database and Rust disabled, so nothing is
    // discovered and nothing is indexed; coverage must say so rather than
    // fabricating data.
    assert!(status_text.contains("discovered=0 indexed=0 failed=0"));
}

#[test]
fn status_without_update_reports_no_active_snapshot() {
    let dir = temp_dir("status-no-update");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success());

    let status_output = codekb(&["status", "--dir", dir.to_str().unwrap()], &dir);
    assert!(status_output.status.success());
    assert!(stdout_of(&status_output).contains("No active snapshot"));
}

/// The only integration test that enables Rust indexing: it points
/// `rust.workspace_root` at a minimal vendored Cargo project (edition 2021,
/// no dependencies) created inside the temp repository, so `cargo metadata`
/// and `rustc -vV` run for real but never touch the network.
#[test]
fn update_with_rust_enabled_discovers_a_context() {
    let dir = temp_dir("rust-enabled");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success());

    let crate_dir = dir.join("rustproj");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"rustproj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(crate_dir.join("src").join("lib.rs"), "pub fn f() {}\n").unwrap();

    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n[rust]\nenabled = true\nworkspace_root = \"rustproj\"\nrun_build_scripts = false\n",
    )
    .unwrap();

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );
    let update_text = stdout_of(&update_output);
    assert!(update_text.contains("Rust build contexts interned: 1"));

    let status_output = codekb(&["status", "--dir", dir.to_str().unwrap()], &dir);
    assert!(status_output.status.success());
    assert!(stdout_of(&status_output).contains("Rust build contexts: 1"));
}

#[test]
fn validate_after_update_exits_zero_and_prints_metrics() {
    let dir = temp_dir("validate-happy-path");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success());
    disable_rust(&dir);

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    let validate_output = codekb(&["validate", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        validate_output.status.success(),
        "validate failed: {}",
        stderr_of(&validate_output)
    );
    let validate_text = stdout_of(&validate_output);
    assert!(
        validate_text.contains("Validation metrics:"),
        "expected a metrics line, got: {validate_text}"
    );
    assert!(!validate_text.contains("violation:"));
}

#[test]
fn doctor_in_uninitialized_dir_fails_but_still_prints_a_summary() {
    let dir = temp_dir("doctor-uninitialized");

    let doctor_output = codekb(&["doctor", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        !doctor_output.status.success(),
        "doctor unexpectedly succeeded outside a repository"
    );
    let doctor_text = stdout_of(&doctor_output);
    assert!(doctor_text.contains("fail: repository"));
    // Even outside a repository, doctor never aborts early: it still runs
    // (and prints) the tool checks, and always ends with a summary line.
    assert!(doctor_text.contains("rustc"));
    assert!(doctor_text.contains("cargo"));
    assert!(
        doctor_text
            .lines()
            .last()
            .is_some_and(|line| line.contains(" ok, ")
                && line.contains(" warn, ")
                && line.contains(" fail"))
    );
}

/// Runs `codekb doctor` in an initialized repository with Rust disabled
/// (this environment has a real `rustc`/`cargo`/`clang++` on `PATH`, so
/// disabling Rust and leaving `cxx.compile_commands` unset keeps this test
/// deterministic: every check that can fail is either skipped or backed by
/// a real, present tool).
#[test]
fn doctor_in_initialized_repo_with_rust_disabled_succeeds() {
    let dir = temp_dir("doctor-initialized");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success());
    disable_rust(&dir);

    let doctor_output = codekb(&["doctor", "--dir", dir.to_str().unwrap()], &dir);
    let doctor_text = stdout_of(&doctor_output);
    assert!(
        doctor_output.status.success(),
        "doctor failed: stdout={doctor_text} stderr={}",
        stderr_of(&doctor_output)
    );
    assert!(doctor_text.contains("ok: repository"));
    assert!(doctor_text.contains("ok: config"));
    assert!(
        doctor_text
            .lines()
            .last()
            .is_some_and(|line| line.contains(" ok, ")
                && line.contains(" warn, ")
                && line.contains("0 fail"))
    );
}
