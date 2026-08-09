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
    clippy::panic,
    reason = "test code"
)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Once, mpsc};
use std::time::Duration;

use codekb_extract_cxx::DRIVER_ENV_VAR;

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
        // Every integration test in this suite must run deterministically
        // against a repository it fully controls: an ambient resident
        // daemon (left over from another test, or from interactive use of
        // this same repository) must never intercept these invocations.
        // Phase B'-2 (plan/codekb.md item 17) honors this to force every
        // subcommand onto the direct (non-daemon) code path.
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

// --- `codekb query` fixtures: a real C++ snapshot built with the real
// `codekb-clang-driver`, shared by every `codekb query` assertion in
// `query_subcommands_answer_against_a_real_snapshot` below. `BUILD_DRIVER_ONCE`
// and `driver_binary` are duplicated (rather than factored out) from
// `tests/determinism.rs`'s identical helpers -- see that file's doc comment
// for why this workspace prefers the duplication.

static BUILD_DRIVER_ONCE: Once = Once::new();

fn build_driver() {
    let repo_root = codekb_fixtures::repo_root();
    let script = repo_root.join("tools").join("build-clang-driver.sh");
    let status = Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
    assert!(
        status.success(),
        "{} exited with {status}",
        script.display()
    );
}

/// Resolves the real `codekb-clang-driver` binary, building it first (via
/// [`build_driver`]) if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_binary() -> PathBuf {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && codekb_extract_cxx::locate_driver(Some(&repo_root)).is_none() {
        BUILD_DRIVER_ONCE.call_once(build_driver);
    }
    codekb_extract_cxx::locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found after running tools/build-clang-driver.sh, \
             and {DRIVER_ENV_VAR} is unset"
        )
    })
}

/// Recursively copies every file under `src` into `dst` (which must already
/// exist), preserving the directory structure. Used to vendor a fixture
/// project into a throwaway repository without disturbing the checked-in
/// `fixtures/` tree.
fn copy_dir_recursive(src: &Path, dst: &Path) {
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir_all(&dst_path).unwrap();
            copy_dir_recursive(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), &dst_path).unwrap();
        }
    }
}

/// Like [`codekb`], but with `$CODEKB_CLANG_DRIVER` pointed at `driver` --
/// needed only by tests that actually run C++ extraction.
fn codekb_with_driver(args: &[&str], dir: &Path, driver: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env(DRIVER_ENV_VAR, driver)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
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

/// Phase 11 O-1 (plan/codekb.md): a second `codekb update` over a
/// repository that has not changed at all since the first short-circuits
/// instead of materializing another empty extraction pass, and says so.
#[test]
fn update_twice_reports_unchanged_on_the_second_run() {
    let dir = temp_dir("update-twice-unchanged");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success(), "init failed");
    disable_rust(&dir);

    let first_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        first_output.status.success(),
        "first update failed: {}",
        stderr_of(&first_output)
    );
    assert!(stdout_of(&first_output).contains("activated"));

    let second_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir);
    assert!(
        second_output.status.success(),
        "second update failed: {}",
        stderr_of(&second_output)
    );
    let second_text = stdout_of(&second_output);
    assert!(
        second_text.contains("remains active (no changes detected)"),
        "expected the O-1 no-change short-circuit to report, got: {second_text}"
    );

    let status_output = codekb(&["status", "--dir", dir.to_str().unwrap()], &dir);
    assert!(status_output.status.success());
    assert!(stdout_of(&status_output).contains("Active snapshot"));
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

/// One shared `codekb init` + `codekb update` (using the real
/// `codekb-clang-driver` over a copied `fixtures/cxx/virtual_override`)
/// backs every `codekb query` assertion below, so the driver only runs
/// once for this whole test (see this module's `BUILD_DRIVER_ONCE` doc
/// comment and `tests/determinism.rs`'s identical pattern).
///
/// `virtual_override` gives `app::invoke` a `may` (candidate-set) call to
/// `app::Base::run` through virtual dispatch, and `app::invoke_final` an
/// exact `must` call to `app::FinalDerived::run` -- exactly the mix of
/// resolution states `codekb query` needs to exercise.
#[allow(
    clippy::too_many_lines,
    reason = "test code: one full codekb-query walkthrough sharing a single driver run"
)]
#[test]
fn query_subcommands_answer_against_a_real_snapshot() {
    let driver = driver_binary();
    let dir = temp_dir("query");
    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/cxx/virtual_override");
    copy_dir_recursive(&fixture_dir, &dir);

    let init_output = codekb_with_driver(&["init", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n\
         [cxx]\ncompile_commands = \"compile_commands.json\"\n\n\
         [rust]\nenabled = false\n",
    )
    .unwrap();

    let update_output =
        codekb_with_driver(&["update", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    // `search-symbols run` matches every `run` method, exits 0, and always
    // states coverage.
    let search_output = codekb_with_driver(
        &[
            "query",
            "search-symbols",
            "run",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        search_output.status.success(),
        "search-symbols failed: {}",
        stderr_of(&search_output)
    );
    let search_text = stdout_of(&search_output);
    assert!(search_text.contains("coverage:"), "{search_text}");
    assert!(search_text.contains("app::Base::run"), "{search_text}");

    // `callers app::Base::run --include-candidates` resolves the symbol
    // through the name-or-id convenience (the pattern names exactly one
    // symbol) and shows the `may` edge from `app::invoke`'s virtual call.
    let callers_output = codekb_with_driver(
        &[
            "query",
            "callers",
            "app::Base::run",
            "--include-candidates",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        callers_output.status.success(),
        "callers failed: {}",
        stderr_of(&callers_output)
    );
    let callers_text = stdout_of(&callers_output);
    assert!(callers_text.contains("modality=may"), "{callers_text}");
    assert!(callers_text.contains("app::invoke"), "{callers_text}");

    // A pattern matching nothing still exits 0 with an explicit empty
    // result and coverage line -- incompleteness is explicit, but "no
    // results" is not an error.
    let empty_output = codekb_with_driver(
        &[
            "query",
            "search-symbols",
            "nonexistent-xyz",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(empty_output.status.success());
    let empty_text = stdout_of(&empty_output);
    assert!(empty_text.contains("coverage:"), "{empty_text}");
    assert!(empty_text.contains("(no results)"), "{empty_text}");

    // `--json` prints the full `Response<T>` envelope with every documented
    // top-level key.
    let json_output = codekb_with_driver(
        &[
            "query",
            "search-symbols",
            "run",
            "--json",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(json_output.status.success());
    let json_text = stdout_of(&json_output);
    let envelope: serde_json::Value = serde_json::from_str(&json_text)
        .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{json_text}"));
    for key in [
        "snapshot_id",
        "semantic_coverage",
        "results",
        "unresolved_frontier",
        "empty_candidates",
        "truncated",
    ] {
        assert!(
            envelope.get(key).is_some(),
            "missing top-level key {key:?} in {json_text}"
        );
    }

    // `impact --changed <norm-id>` prints a `definitely` section. The
    // reflexive `(root, root)` pair alone guarantees it is non-trivial for
    // any valid norm id, so `app::DerivedA::run`'s norm id (looked up via
    // `--json`) suffices.
    let derived_id = envelope["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["qualified_name"] == "app::DerivedA::run")
        .unwrap_or_else(|| panic!("app::DerivedA::run missing from {json_text}"))["norm_id"]
        .as_u64()
        .unwrap();

    let impact_output = codekb_with_driver(
        &[
            "query",
            "impact",
            "--changed",
            &derived_id.to_string(),
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        impact_output.status.success(),
        "impact failed: {}",
        stderr_of(&impact_output)
    );
    let impact_text = stdout_of(&impact_output);
    assert!(impact_text.contains("definitely"), "{impact_text}");

    // `context app::Base::run --purpose modify` (Phase 12's context bundle
    // planner) exits 0, always shows the target's own snippet
    // (`role=target_definition`), and always states its token budget.
    let context_output = codekb_with_driver(
        &[
            "query",
            "context",
            "app::Base::run",
            "--purpose",
            "modify",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        context_output.status.success(),
        "context failed: {}",
        stderr_of(&context_output)
    );
    let context_text = stdout_of(&context_output);
    assert!(
        context_text.contains("role=target_definition"),
        "{context_text}"
    );
    assert!(context_text.contains("budget:"), "{context_text}");

    // `--json` prints the full `ContextBundle` shape (not a `Response<T>`
    // envelope -- see `codekb-cli`'s `commands::query::render` module docs).
    let context_json_output = codekb_with_driver(
        &[
            "query",
            "context",
            "app::Base::run",
            "--purpose",
            "modify",
            "--json",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(context_json_output.status.success());
    let context_json_text = stdout_of(&context_json_output);
    let bundle: serde_json::Value = serde_json::from_str(&context_json_text)
        .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{context_json_text}"));
    for key in [
        "target",
        "purpose",
        "budget",
        "estimated_tokens",
        "primary",
        "supporting",
        "unresolved",
        "omitted",
        "selection_reasons",
    ] {
        assert!(
            bundle.get(key).is_some(),
            "missing bundle key {key:?} in {context_json_text}"
        );
    }
    assert_eq!(bundle["purpose"], "modify");

    // An unknown `--purpose` value is rejected by `clap` itself, before
    // `codekb-cli`'s own command dispatch runs.
    let bad_purpose_output = codekb_with_driver(
        &[
            "query",
            "context",
            "app::Base::run",
            "--purpose",
            "bogus",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(!bad_purpose_output.status.success());

    // A repository with no active snapshot refuses every `codekb query`
    // subcommand with a specific, non-panicking error rather than an
    // internal failure.
    let no_snapshot_dir = temp_dir("query-no-snapshot");
    let init_only = codekb(
        &["init", "--dir", no_snapshot_dir.to_str().unwrap()],
        &no_snapshot_dir,
    );
    assert!(init_only.status.success());
    let no_snapshot_output = codekb(
        &[
            "query",
            "search-symbols",
            "anything",
            "--dir",
            no_snapshot_dir.to_str().unwrap(),
        ],
        &no_snapshot_dir,
    );
    assert!(!no_snapshot_output.status.success());
    assert!(
        stderr_of(&no_snapshot_output).contains("no active snapshot; run codekb update"),
        "{}",
        stderr_of(&no_snapshot_output)
    );
}

/// Phase 0 (plan/codekb.md item 16): two concurrent `codekb update`
/// processes on the same repository serialize on `.codekb/update.lock`
/// instead of racing each other's orphan-snapshot recovery.
///
/// This test holds the lock itself (via `codekb_core`, already an ordinary
/// dependency of this crate) rather than spawning two child processes, so
/// it can deterministically observe the "waiting" line and the still-alive
/// child before releasing the lock. `rust.enabled = false` and no C++
/// database keep the child's `codekb update` fast.
#[test]
fn concurrent_updates_serialize_on_the_update_lock() {
    let dir = temp_dir("lock-serialize");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success(), "init failed");
    disable_rust(&dir);

    let repo = codekb_core::RepoRoot::discover(&dir).expect("discover repo");
    let held = codekb_core::acquire_update_lock(&repo).expect("acquire update.lock in-test");

    let mut child = Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(["update", "--dir", dir.to_str().unwrap()])
        .current_dir(&dir)
        .env("CODEKB_NO_DAEMON", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codekb update");

    // Keep draining the child's stdout for its whole lifetime (rather than
    // stopping once the "waiting" line is seen): the child keeps printing
    // its summary after the lock is released, and leaving the pipe's read
    // end closed while that happens would make the child's own `println!`
    // fail with a broken-pipe error and abort the update.
    let stdout = child.stdout.take().expect("child has piped stdout");
    let (line_tx, line_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line_tx.send(line.clone()).is_err() {
                        // Nobody is listening for lines anymore; keep
                        // draining the pipe anyway so the child never sees
                        // a broken-pipe write error.
                    }
                }
            }
        }
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "codekb update never printed the waiting line"
        );
        let line = line_rx
            .recv_timeout(remaining)
            .expect("codekb update's stdout closed before printing the waiting line");
        if line.contains("another update holds .codekb/update.lock; waiting...") {
            break;
        }
    }

    // The child must still be blocked on the lock a moment later -- it has
    // nothing else in its path (rust disabled, no C++ database) that could
    // plausibly take this long on its own.
    std::thread::sleep(Duration::from_millis(1000));
    assert!(
        child.try_wait().expect("poll child status").is_none(),
        "child exited before the in-test lock was released"
    );

    drop(held);

    let output = child
        .wait_with_output()
        .expect("wait for codekb update to finish");
    assert!(
        output.status.success(),
        "codekb update did not exit successfully; stderr: {}",
        stderr_of(&output)
    );
}
