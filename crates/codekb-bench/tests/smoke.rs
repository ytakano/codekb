//! Smoke test: exercises `codekb-bench`'s core library functions (fixture
//! merging, per-fixture accuracy checking) on ONE fixture, to keep them
//! from rotting between full `cargo run -p codekb-bench` runs.
//!
//! The expensive full run -- every C++ fixture, 5x query sampling, and
//! actually driving the built `codekb` binary -- lives behind the
//! `codekb-bench` binary itself (`src/main.rs`), not this test:
//! `codekb-cli` (the package that builds `codekb`) has no library target,
//! so `cargo test` cannot pull it into this crate's build graph the way it
//! can `codekb-extract-cxx`; running the actual timing bench requires the
//! `codekb` binary to already exist on disk (a workspace-level `cargo
//! build` step outside `cargo test`'s automatic dependency graph). This
//! test instead exercises the timing-independent core -- merging and
//! per-fixture accuracy checking -- which only needs `codekb-clang-driver`,
//! already built by the many other tests in this workspace that depend on
//! it (`tools/build-clang-driver.sh`, shared via the same `Once` pattern).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::Path;
use std::sync::Once;

use codekb_bench::{build_merged_cxx_repo, check_cxx_fixture};
use codekb_extract_cxx::{DRIVER_ENV_VAR, DriverConfig, locate_driver};
use codekb_fixtures::FixtureLanguage;

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times (duplicated from other
/// crates' identical helper; see e.g.
/// `codekb-extract-cxx/tests/driver_integration.rs`'s doc comment for why
/// this workspace prefers the duplication).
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

/// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`, building
/// it first if neither `$CODEKB_CLANG_DRIVER` nor an already-built binary
/// at the default location is available.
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

/// Recursively copies every file under `src` into `dst` (created if
/// necessary), preserving the directory structure.
fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("create dest dir");
    for entry in std::fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let file_type = entry.file_type().expect("file type");
        let dest_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path);
        } else {
            std::fs::copy(entry.path(), &dest_path).expect("copy file");
        }
    }
}

#[test]
fn merge_and_accuracy_check_work_on_one_fixture() {
    let repo_root = codekb_fixtures::repo_root();

    // Merge exactly one fixture (member_calls) into its own throwaway
    // "fixtures/cxx"-shaped parent, so `build_merged_cxx_repo` is exercised
    // without the cost of copying all ~20 C++ fixtures.
    let one_fixture_parent = std::env::temp_dir().join(format!(
        "codekb-bench-smoke-fixtures-{}",
        std::process::id()
    ));
    if std::fs::remove_dir_all(&one_fixture_parent).is_err() {
        // first run: nothing to clean up
    }
    copy_dir_recursive(
        &repo_root.join("fixtures").join("cxx").join("member_calls"),
        &one_fixture_parent.join("member_calls"),
    );

    let work_dir =
        std::env::temp_dir().join(format!("codekb-bench-smoke-work-{}", std::process::id()));
    if std::fs::remove_dir_all(&work_dir).is_err() {
        // first run: nothing to clean up
    }

    let merged = build_merged_cxx_repo(&one_fixture_parent, &work_dir).expect("merge one fixture");
    assert_eq!(merged, 1, "exactly one fixture should have been merged");

    let compile_commands_path = work_dir.join("compile_commands.json");
    assert!(compile_commands_path.is_file());
    let text =
        std::fs::read_to_string(&compile_commands_path).expect("read merged compile_commands.json");
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(&text).expect("merged compile_commands.json is valid JSON");
    assert!(
        !entries.is_empty(),
        "merged compile_commands.json must have at least one entry"
    );
    assert!(
        work_dir
            .join("member_calls")
            .join("src")
            .join("member_calls.cpp")
            .is_file(),
        "the fixture's source file must have been copied into the merged repo"
    );

    // Accuracy: `check_cxx_fixture` (the core per-fixture accuracy-check
    // function `run_accuracy_bench` loops over) must still fully satisfy
    // `member_calls`'s own `expected/facts.toml`, run directly against the
    // real fixture directory (not the merged copy above).
    let fixture = codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Cxx && fixture.name == "member_calls")
        .expect("fixtures/cxx/member_calls exists");

    let config = driver_config();
    let problems = check_cxx_fixture(&config, fixture);
    assert!(
        problems.is_empty(),
        "member_calls fixture should satisfy its own expected/facts.toml: {problems:?}"
    );
}
