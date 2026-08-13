//! End-to-end test for plan/codekb.md item 29: `codekb query`'s coverage
//! block must name the local workspace-member Cargo targets Rust build-
//! context discovery structurally excludes by kind (`test`/`bench`/
//! `example`; `docs/semantic-model.md` section 2.3), instead of leaving
//! that whole class of build targets invisible with no signal.
//!
//! Runs the real `codekb` binary's `init`/`update` through a hermetic
//! scratch crate (never a `fixtures/rust/` project, per
//! `tests/rust_contexts_golden.rs`'s identical rationale) that has one
//! `lib` target plus one Cargo-autodiscovered integration-test target
//! under `tests/`, then checks that:
//!
//! * `codekb query callers ... --json`'s `semantic_coverage.
//!   excluded_target_kinds` reports `test` excluded once;
//! * the human-readable rendering appends ` excluded: test=1` to the
//!   coverage line.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

use codekb_extract_rust::WORKER_ENV_VAR;

static BUILD_RA_WORKER_ONCE: Once = Once::new();

/// Invokes `cargo build -p codekb-ra-worker`, panicking if it fails. Called
/// through [`BUILD_RA_WORKER_ONCE`] so concurrently running tests share one
/// build rather than racing to build it multiple times.
fn build_ra_worker() {
    let status = Command::new("cargo")
        .args(["build", "-p", "codekb-ra-worker"])
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn cargo build -p codekb-ra-worker: {err}"));
    assert!(
        status.success(),
        "cargo build -p codekb-ra-worker exited with {status}"
    );
}

/// The `codekb-ra-worker` binary a sibling `cargo build` places next to
/// this test binary's own `target/{debug,release}/` directory, building it
/// first if it is not already there.
fn ra_worker_binary() -> PathBuf {
    let current_exe = std::env::current_exe().unwrap();
    let profile_dir = current_exe
        .parent() // target/{debug,release}/deps
        .unwrap()
        .parent() // target/{debug,release}
        .unwrap();
    let candidate = profile_dir.join("codekb-ra-worker");
    if !candidate.is_file() {
        BUILD_RA_WORKER_ONCE.call_once(build_ra_worker);
    }
    assert!(
        candidate.is_file(),
        "codekb-ra-worker not found at {} after cargo build -p codekb-ra-worker",
        candidate.display()
    );
    candidate
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-excluded-target-kinds-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

const CARGO_TOML: &str = r#"[package]
name = "fixture_excluded_target_kinds"
version = "0.1.0"
edition = "2021"

[workspace]
"#;

const LIB_RS: &str = r"//! Hermetic scratch crate for `tests/excluded_target_kinds.rs`.

pub fn always_here() -> i32 {
    1
}
";

const INTEGRATION_TEST_RS: &str = r"#[test]
fn calls_always_here() {
    assert_eq!(fixture_excluded_target_kinds::always_here(), 1);
}
";

/// Writes the hermetic scratch crate directly into `dir` (never under
/// `fixtures/`): a `lib` target plus one Cargo-autodiscovered `test`
/// target under `tests/` -- exactly the kind `discover_contexts` excludes.
fn write_scratch_crate(dir: &Path) {
    let src = dir.join("src");
    let tests = dir.join("tests");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&tests).unwrap();
    fs::write(dir.join("Cargo.toml"), CARGO_TOML).unwrap();
    fs::write(src.join("lib.rs"), LIB_RS).unwrap();
    fs::write(tests.join("it.rs"), INTEGRATION_TEST_RS).unwrap();
}

fn codekb(args: &[&str], dir: &Path, worker: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env(WORKER_ENV_VAR, worker)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn coverage_surfaces_the_excluded_integration_test_target() {
    let worker = ra_worker_binary();
    let dir = temp_dir("basic");
    write_scratch_crate(&dir);

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir, &worker);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir, &worker);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    // JSON rendering: `semantic_coverage.excluded_target_kinds` names the
    // excluded `tests/it.rs` target.
    let json_output = codekb(
        &[
            "query",
            "callers",
            "fixture_excluded_target_kinds::always_here",
            "--json",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &worker,
    );
    assert!(
        json_output.status.success(),
        "query callers --json failed: {}",
        stderr_of(&json_output)
    );
    let json_text = stdout_of(&json_output);
    let envelope: serde_json::Value = serde_json::from_str(&json_text)
        .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{json_text}"));
    let excluded = envelope["semantic_coverage"]["excluded_target_kinds"]
        .as_array()
        .unwrap_or_else(|| panic!("missing excluded_target_kinds array in {json_text}"));
    assert_eq!(excluded.len(), 1, "{json_text}");
    assert_eq!(excluded[0]["kind"], "test", "{json_text}");
    assert_eq!(excluded[0]["count"], 1, "{json_text}");

    // Text rendering: the coverage line's ` excluded:` suffix.
    let text_output = codekb(
        &[
            "query",
            "callers",
            "fixture_excluded_target_kinds::always_here",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &worker,
    );
    assert!(
        text_output.status.success(),
        "query callers failed: {}",
        stderr_of(&text_output)
    );
    let text = stdout_of(&text_output);
    let coverage_line = text
        .lines()
        .find(|line| line.starts_with("coverage:"))
        .unwrap_or_else(|| panic!("no coverage line in {text}"));
    assert!(
        coverage_line.contains(" excluded: test=1"),
        "{coverage_line}"
    );
}
