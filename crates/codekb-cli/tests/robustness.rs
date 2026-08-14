//! Crash/interruption robustness suite (hardening campaign, user-directed:
//! process death or corrupted input must never wedge a repository; the next
//! `codekb update` must fully recover, queries must never panic, and every
//! failure must be a clear, typed error).
//!
//! Four categories, each its own `mod` below:
//!
//! 1. [`kill_during_update`] -- `codekb update --full` killed with `SIGKILL`
//!    at staggered points, recovered by a plain `codekb update`.
//! 2. [`daemon_kill`] -- the resident daemon killed with `SIGKILL` while an
//!    update job it accepted is running, recovered by a direct-path update.
//! 3. [`corrupted_database`] -- a valid `.codekb/codekb.sqlite3` truncated or
//!    overwritten with garbage; every command must fail cleanly, never
//!    panic, and never silently rebuild the file.
//! 4. [`malformed_inputs`] -- invalid/wrong-shaped `compile_commands.json`,
//!    an entry pointing at a directory that does not exist, and a
//!    syntactically invalid or unknown-key `.codekb/config.toml`.
//!
//! Protocol garbage at the driver-runner level (truncated frame, oversized
//! length prefix, non-`MessagePack` bytes) lives in
//! `codekb-extract-cxx/tests/fake_driver_protocol_garbage.rs` instead of
//! here -- that is where `codekb_extract_cxx::run_driver` itself lives, and
//! putting a fake-driver test in a crate that does not own `run_driver`
//! would need to depend on `codekb-extract-cxx` just to reuse its child
//! `DriverConfig`/`ExtractCxxError` types for no benefit over testing it in
//! place.
//!
//! Every subprocess this file spawns sets `$CODEKB_NO_DAEMON=1` except
//! [`daemon_kill`], which uses an isolated `$CODEKB_SOCKET` per test
//! (mirroring `tests/daemon.rs`'s convention) so a daemon accidentally left
//! resident on the machine can never make this suite nondeterministic.
//!
//! Kill-loop iterations run strictly sequentially -- never more than one
//! `codekb update`/`codekb daemon run` process alive at a time within a
//! single test -- to keep this suite's memory footprint bounded: it spawns
//! real `codekb`/`codekb-ra-worker` processes against small (but real)
//! fixture crates, not the self-repository.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Once;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use codekb_extract_rust::WORKER_ENV_VAR;

// ---------------------------------------------------------------------
// Shared helpers (duplicated across this workspace's integration test
// binaries by convention -- see `tests/cross_crate_rust.rs`'s doc comment
// for why).
// ---------------------------------------------------------------------

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-robustness-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

static BUILD_RA_WORKER_ONCE: Once = Once::new();

/// Builds `codekb-ra-worker` in **release** mode, unlike most of this
/// workspace's integration tests (which build it in whatever profile the
/// test binary itself runs in). This suite spawns a real `codekb update`
/// several times per test (the kill loop iterates it 7 times), and the
/// debug-mode worker's rust-analyzer sysroot loading measured roughly 50s
/// per invocation on the development machine versus roughly 4s for a
/// release build (matching the `codekb` skill's own "always use release
/// builds ... an order of magnitude slower in debug mode" guidance) --
/// required to keep this suite's total runtime within the campaign's
/// 2-3 minute budget per kill loop.
fn build_ra_worker_release() {
    let status = Command::new("cargo")
        .args(["build", "--release", "-p", "codekb-ra-worker"])
        .status()
        .unwrap_or_else(|err| {
            panic!("failed to spawn cargo build --release -p codekb-ra-worker: {err}")
        });
    assert!(
        status.success(),
        "cargo build --release -p codekb-ra-worker exited with {status}"
    );
}

/// The workspace root, derived from this crate's own manifest directory
/// (`crates/codekb-cli/Cargo.toml` -> two levels up) rather than
/// `current_exe`'s profile directory, since the release `codekb-ra-worker`
/// and `codekb-clang-driver` this file locates live under a different
/// profile directory (`target/release/`) than this (debug-profile, under
/// `cargo test`) test binary.
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/codekb-cli/../.. is the workspace root")
        .to_path_buf()
}

fn ra_worker_release_binary() -> PathBuf {
    let candidate = workspace_root()
        .join("target")
        .join("release")
        .join("codekb-ra-worker");
    if !candidate.is_file() {
        BUILD_RA_WORKER_ONCE.call_once(build_ra_worker_release);
    }
    assert!(
        candidate.is_file(),
        "codekb-ra-worker not found at {} after cargo build --release -p codekb-ra-worker",
        candidate.display()
    );
    candidate
}

/// How long [`run_with_timeout`] waits before treating a hang as a wedged
/// repository -- exactly the failure mode this suite exists to rule out, so
/// a hang must fail the test loudly rather than block `cargo test` forever.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);

/// Runs `codekb <args> --dir <dir>` to completion with `$CODEKB_NO_DAEMON=1`
/// and (when `worker` is `Some`) `$CODEKB_RA_WORKER` set.
fn codekb(args: &[&str], dir: &Path, worker: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codekb"));
    command
        .args(args)
        .arg("--dir")
        .arg(dir)
        .env("CODEKB_NO_DAEMON", "1");
    if let Some(worker) = worker {
        command.env(WORKER_ENV_VAR, worker);
    }
    run_with_timeout(command, DEFAULT_TIMEOUT)
}

/// Spawns `command` and waits for it on a helper thread, failing loudly if
/// it does not complete within `timeout` instead of hanging the test suite
/// forever -- see [`DEFAULT_TIMEOUT`]'s doc comment.
fn run_with_timeout(mut command: Command, timeout: Duration) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codekb");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = child.wait_with_output();
        // The receiver may already be gone if `recv_timeout` below timed
        // out first; nothing to do about that here.
        let _ignored = tx.send(result);
    });
    let Ok(result) = rx.recv_timeout(timeout) else {
        panic!("command did not complete within {timeout:?} -- the repository appears wedged")
    };
    result.expect("wait_with_output")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Every stderr assertion in this suite also checks this: whatever else
/// went wrong, a Rust panic message must never reach a user.
fn assert_no_panic(output: &Output) {
    let stderr = stderr_of(output);
    assert!(
        !stderr.contains("panicked at"),
        "codekb must never panic, got:\n{stderr}"
    );
}

const FIXTURE_CARGO_TOML: &str = r#"[package]
name = "robustness_fixture"
version = "0.1.0"
edition = "2021"
"#;

/// A small single-crate Rust fixture: enough real symbols and a call chain
/// for `search-symbols`/`validate` to exercise the full pipeline, small
/// enough for `codekb-ra-worker` (release build) to process in a few
/// seconds.
const FIXTURE_LIB_RS: &str = r"pub fn a() -> i32 { b() + 1 }
pub fn b() -> i32 { c() + 1 }
pub fn c() -> i32 { d() + 1 }
pub fn d() -> i32 { e() + 1 }
pub fn e() -> i32 { 1 }

pub struct Widget {
    pub value: i32,
}

impl Widget {
    pub fn new(value: i32) -> Self {
        Widget { value }
    }

    pub fn double(&self) -> i32 {
        self.value * 2
    }
}
";

/// Number of distinct symbols [`FIXTURE_LIB_RS`] contains, pinned once here
/// so every test that checks "all fixture symbols survived recovery" shares
/// the same expected count.
const FIXTURE_SYMBOL_COUNT: usize = 10;

fn write_rust_fixture(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("Cargo.toml"), FIXTURE_CARGO_TOML).unwrap();
    fs::write(dir.join("src").join("lib.rs"), FIXTURE_LIB_RS).unwrap();
}

/// Parses a `codekb query ... --json` envelope's `semantic_coverage` and
/// completeness fields, and asserts they report a *complete* answer: full
/// build-context coverage, an empty unresolved frontier, and no
/// truncation. This is the JSON-level equivalent of "the claim (queries
/// never silently report an incomplete answer as a clean one) holds".
fn assert_full_coverage(json: &serde_json::Value) {
    let coverage = json
        .get("semantic_coverage")
        .expect("semantic_coverage present");
    let requested = coverage
        .get("requested_contexts")
        .and_then(serde_json::Value::as_u64)
        .expect("requested_contexts present");
    let indexed = coverage
        .get("indexed_contexts")
        .and_then(serde_json::Value::as_u64)
        .expect("indexed_contexts present");
    let failed = coverage
        .get("failed_contexts")
        .and_then(serde_json::Value::as_u64)
        .expect("failed_contexts present");
    assert!(
        requested > 0,
        "expected at least one build context to have been discovered: {json}"
    );
    assert_eq!(
        requested, indexed,
        "expected full indexed coverage after recovery: {json}"
    );
    assert_eq!(failed, 0, "expected zero failed contexts: {json}");
    assert_eq!(
        json.get("unresolved_frontier")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(0),
        "expected an empty unresolved frontier: {json}"
    );
    assert_eq!(
        json.get("truncated").and_then(serde_json::Value::as_bool),
        Some(false),
        "expected truncated: false: {json}"
    );
}

/// Runs `codekb validate --dir <dir>` and asserts it reports zero
/// violations (exit `0`; `commands::validate::run`'s own convention encodes
/// pass/fail directly in the exit code rather than a `CliError`).
fn assert_validate_clean(dir: &Path, worker: Option<&Path>) {
    let output = codekb(&["validate"], dir, worker);
    assert!(
        output.status.success(),
        "codekb validate must report zero violations after recovery, got:\n{}",
        stdout_of(&output)
    );
    assert_no_panic(&output);
}

/// Runs `codekb query search-symbols "" --json --dir <dir>`, asserts it
/// succeeded with full coverage (see [`assert_full_coverage`]), and returns
/// the parsed envelope so callers can check `results` further (e.g. that
/// every fixture symbol survived recovery).
fn assert_query_sane(dir: &Path, worker: Option<&Path>) -> serde_json::Value {
    let output = codekb(&["query", "search-symbols", "", "--json"], dir, worker);
    assert!(
        output.status.success(),
        "search-symbols must succeed after recovery, stderr:\n{}",
        stderr_of(&output)
    );
    assert_no_panic(&output);
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("search-symbols answer is valid JSON");
    assert_full_coverage(&json);
    json
}

fn assert_all_fixture_symbols_present(json: &serde_json::Value, context: &str) {
    let results = json
        .get("results")
        .and_then(serde_json::Value::as_array)
        .expect("results array");
    assert_eq!(
        results.len(),
        FIXTURE_SYMBOL_COUNT,
        "{context}: expected all {FIXTURE_SYMBOL_COUNT} fixture symbols visible: {json}"
    );
}

// =======================================================================
// 1. Kill-during-update recovery loop
// =======================================================================

/// **Claim tested**: killing `codekb update --full` with `SIGKILL` at any
/// point never leaves the repository wedged -- a subsequent plain
/// `codekb update` always completes, activates a valid snapshot, and every
/// query answers with full coverage.
///
/// **Result: claim holds, no defect found.** `codekb update`'s Phase 0
/// design (`codekb_core::{acquire_update_lock, try_acquire_update_lock}`,
/// `commands::update::demote_orphaned_snapshots`) already exists
/// specifically for this case: the OS releases the `.codekb/update.lock`
/// `flock` the instant the killed process dies (no stale-lock cleanup
/// needed -- pinned directly below via `try_acquire_update_lock`), and the
/// next update demotes whatever snapshot the killed process left in a
/// mutable lifecycle state to `Failed` before proceeding. This test stages
/// the kill at 7 points spanning 5%-95% of a measured baseline duration and
/// found every one of them recovers cleanly.
mod kill_during_update {
    use super::{
        Command, Instant, Stdio, WORKER_ENV_VAR, assert_all_fixture_symbols_present,
        assert_no_panic, assert_query_sane, assert_validate_clean, codekb,
        ra_worker_release_binary, stderr_of, temp_dir, write_rust_fixture,
    };

    /// Fractions of the measured baseline duration at which `codekb update
    /// --full` is killed, spanning the requested 5%-95% range across 7
    /// staggered points.
    const KILL_FRACTIONS: [f64; 7] = [0.05, 0.20, 0.35, 0.50, 0.65, 0.80, 0.95];

    #[test]
    fn kill_during_update_always_recovers() {
        let worker = ra_worker_release_binary();
        let dir = temp_dir("kill-loop");
        write_rust_fixture(&dir);

        let init = codekb(&["init"], &dir, None);
        assert!(init.status.success(), "init failed: {}", stderr_of(&init));

        // Baseline: one full, uninterrupted `codekb update --full`, timed,
        // and establishing the repository's first active snapshot (so
        // every subsequent killed iteration's recovery update is a fast
        // incremental reuse rather than a from-scratch extraction, keeping
        // the loop's total runtime bounded).
        let baseline_start = Instant::now();
        let baseline = codekb(&["update", "--full"], &dir, Some(&worker));
        let baseline_duration = baseline_start.elapsed();
        assert!(
            baseline.status.success(),
            "baseline update --full failed: {}",
            stderr_of(&baseline)
        );

        let repo =
            codekb_core::RepoRoot::discover(&dir).expect("discover the repo just initialized");

        for (iteration, fraction) in KILL_FRACTIONS.iter().enumerate() {
            let kill_delay = baseline_duration.mul_f64(*fraction);

            let mut child = Command::new(env!("CARGO_BIN_EXE_codekb"))
                .args(["update", "--full", "--dir"])
                .arg(&dir)
                .env(WORKER_ENV_VAR, &worker)
                .env("CODEKB_NO_DAEMON", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap_or_else(|err| panic!("iteration {iteration}: spawn update --full: {err}"));

            std::thread::sleep(kill_delay);

            // `Child::kill` sends `SIGKILL` on Unix -- an uncatchable,
            // unblockable process death, exactly what this test claims
            // survives.
            child
                .kill()
                .unwrap_or_else(|err| panic!("iteration {iteration}: kill -9: {err}"));
            child
                .wait()
                .unwrap_or_else(|err| panic!("iteration {iteration}: reap killed child: {err}"));

            // Direct proof (not just "the next update happened to work")
            // that the flock was released the instant the process died,
            // per `codekb_core::lock`'s documented contract: acquiring it
            // ourselves, right here, must not block.
            let lock = codekb_core::try_acquire_update_lock(&repo).unwrap_or_else(|err| {
                panic!("iteration {iteration}: try_acquire_update_lock errored: {err}")
            });
            assert!(
                lock.is_some(),
                "iteration {iteration}: update.lock was still held after the killed process died \
                 -- the repository is wedged"
            );
            drop(lock);

            let recovery = codekb(&["update"], &dir, Some(&worker));
            assert!(
                recovery.status.success(),
                "iteration {iteration} (kill at {:.0}% of {baseline_duration:?}): recovery update \
                 failed: {}",
                fraction * 100.0,
                stderr_of(&recovery)
            );
            assert_no_panic(&recovery);

            let json = assert_query_sane(&dir, Some(&worker));
            assert_all_fixture_symbols_present(&json, &format!("iteration {iteration}"));

            assert_validate_clean(&dir, Some(&worker));
        }
    }
}

// =======================================================================
// 2. Daemon kill -9 mid-update-job recovery
// =======================================================================

/// **Claim tested**: killing the resident daemon with `SIGKILL` while it is
/// running an accepted `run_update` job never wedges the repository -- a
/// subsequent direct-path `codekb update` (never touching the dead daemon)
/// always recovers the orphaned snapshot cleanly.
///
/// **Result: claim holds, no defect found.** The daemon's update job
/// (`commands::daemon::CliUpdateRunner`) calls the exact same
/// `run_update_and_render` the direct path uses, under the exact same
/// `.codekb/update.lock`/orphan-snapshot recovery as
/// [`super::kill_during_update`] -- there is no daemon-specific state for a
/// killed job to corrupt beyond what that mechanism already handles. This
/// complements (rather than duplicates) `tests/daemon.rs`'s
/// `stale_socket_is_recovered_by_auto_spawn` test, which kills the daemon
/// *between* jobs (a dead listener with no work in flight); this test kills
/// it *during* one.
mod daemon_kill {
    use std::os::unix::net::UnixStream;

    use super::{
        Command, DEFAULT_TIMEOUT, Duration, Instant, Stdio, WORKER_ENV_VAR,
        assert_all_fixture_symbols_present, assert_no_panic, assert_query_sane,
        assert_validate_clean, codekb, ra_worker_release_binary, run_with_timeout, stderr_of,
        stdout_of, temp_dir, thread, write_rust_fixture,
    };

    fn codekb_via_socket(
        args: &[&str],
        dir: &std::path::Path,
        socket: &std::path::Path,
        worker: &std::path::Path,
    ) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codekb"));
        command
            .args(args)
            .arg("--dir")
            .arg(dir)
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", socket)
            .env(WORKER_ENV_VAR, worker);
        run_with_timeout(command, DEFAULT_TIMEOUT)
    }

    fn wait_for_socket_ready(socket: &std::path::Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if UnixStream::connect(socket).is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready (connectable at {}) within {timeout:?}",
                socket.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn spawn_daemon(
        dir: &std::path::Path,
        socket: &std::path::Path,
        worker: &std::path::Path,
    ) -> std::process::Child {
        let child = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["daemon", "run", "--dir"])
            .arg(dir)
            .args(["--idle-timeout-secs", "300"])
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", socket)
            .env(WORKER_ENV_VAR, worker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn codekb daemon run");
        wait_for_socket_ready(socket, Duration::from_secs(5));
        child
    }

    #[test]
    fn kill_9_mid_update_job_recovers_via_direct_update() {
        let worker = ra_worker_release_binary();
        let dir = temp_dir("daemon-kill");
        write_rust_fixture(&dir);
        let socket = dir.join("codekb.sock");

        let init = codekb(&["init"], &dir, None);
        assert!(init.status.success(), "init failed: {}", stderr_of(&init));

        let mut daemon = spawn_daemon(&dir, &socket, &worker);

        // Baseline: one full update through the daemon, timed, establishing
        // the repository's first active snapshot.
        let baseline_start = Instant::now();
        let baseline = codekb_via_socket(&["update", "--full"], &dir, &socket, &worker);
        let baseline_duration = baseline_start.elapsed();
        assert!(
            baseline.status.success(),
            "baseline update via daemon failed: {}",
            stderr_of(&baseline)
        );
        assert!(
            stdout_of(&baseline).contains("[daemon]"),
            "expected daemon-job progress lines: {}",
            stdout_of(&baseline)
        );

        // A second full update, submitted via the daemon and left running
        // in the background while the daemon itself is killed mid-job.
        let mut client = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["update", "--full", "--dir"])
            .arg(&dir)
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", &socket)
            .env(WORKER_ENV_VAR, &worker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn update via daemon");

        thread::sleep(baseline_duration.mul_f64(0.5));

        // Kill -9 the DAEMON process itself -- not the polling client --
        // simulating the daemon dying mid-job (OOM kill, crash, ...).
        daemon.kill().expect("kill -9 the daemon");
        daemon.wait().expect("reap killed daemon");

        // The client polling `update_job_status` observes the broken
        // connection and exits (its own error text is not this test's
        // claim); bound the wait so a hung client cannot leak a process
        // past this test (this suite's "never more than 2 concurrent
        // codekb processes" ground rule).
        let client_deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if client.try_wait().expect("try_wait client").is_some() {
                break;
            }
            if Instant::now() >= client_deadline {
                client.kill().expect("kill hung client");
                client.wait().expect("reap hung client");
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        // Give an orphaned `codekb-ra-worker` child (if the daemon died
        // while one was still running under it) a moment to notice its
        // pipe broke and exit on its own before we start the recovery
        // update.
        thread::sleep(Duration::from_millis(500));

        // Recovery: a completely independent, direct-path `codekb update`
        // (never touching the dead daemon) must still recover cleanly.
        let repo = codekb_core::RepoRoot::discover(&dir).expect("discover repo");
        let lock = codekb_core::try_acquire_update_lock(&repo).expect("try_acquire_update_lock");
        assert!(
            lock.is_some(),
            "update.lock still held after the daemon died -- the repository is wedged"
        );
        drop(lock);

        let recovery = codekb(&["update"], &dir, Some(&worker));
        assert!(
            recovery.status.success(),
            "direct recovery update after killing the daemon mid-job failed: {}",
            stderr_of(&recovery)
        );
        assert_no_panic(&recovery);

        let json = assert_query_sane(&dir, Some(&worker));
        assert_all_fixture_symbols_present(&json, "post-daemon-kill recovery");

        assert_validate_clean(&dir, Some(&worker));
    }
}

// =======================================================================
// 3. Corrupted database
// =======================================================================

/// **Claim tested**: a corrupted `.codekb/codekb.sqlite3` (truncated, or
/// overwritten with interior garbage) makes every command fail with a
/// clear, non-zero-exit error mentioning the database -- never a Rust
/// panic -- and `codekb update` never silently rebuilds the file (which
/// would destroy forensic evidence of the corruption).
///
/// **Result: claim holds, no defect found.** `codekb-store::Store::open`
/// and every subsequent query already propagate `rusqlite::Error` through
/// `StoreError::Sqlite`/`CliError::Store` via `?`; SQLite itself detects
/// both corruption shapes reliably (`"database disk image is malformed"`)
/// and no code path in this workspace catches or downgrades that error.
mod corrupted_database {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{
        assert_no_panic, codekb, ra_worker_release_binary, stderr_of, temp_dir, write_rust_fixture,
    };

    /// Builds a fresh repository with a real, populated snapshot (via the
    /// release `codekb-ra-worker`) so the resulting `codekb.sqlite3` has
    /// actual table data on more than just its first page -- required for
    /// the interior-garbage test below to reliably land on a page SQLite
    /// actually reads (see that test's own doc comment).
    fn build_valid_repo(tag: &str) -> (PathBuf, PathBuf) {
        let worker = ra_worker_release_binary();
        let dir = temp_dir(tag);
        write_rust_fixture(&dir);
        let init = codekb(&["init"], &dir, None);
        assert!(init.status.success(), "init failed: {}", stderr_of(&init));
        let update = codekb(&["update"], &dir, Some(&worker));
        assert!(
            update.status.success(),
            "update failed: {}",
            stderr_of(&update)
        );
        (dir, worker)
    }

    /// Deterministic (not truly random, so this suite stays reproducible
    /// under the "run it twice" requirement) filler bytes via a tiny
    /// xorshift PRNG -- good enough to be neither valid `MessagePack` nor a
    /// valid SQLite page, without pulling in a `rand` dependency for one
    /// test file.
    fn filler_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed | 1;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    /// Copies only `src_dir`'s `.codekb/config.toml` and `codekb.sqlite3`
    /// into a fresh repository directory -- a corrupted-database test needs
    /// a valid config plus the database file, not the source crate itself.
    fn copy_db_only(src_dir: &Path, tag: &str) -> (PathBuf, PathBuf) {
        let dst = temp_dir(tag);
        fs::create_dir_all(dst.join(".codekb")).unwrap();
        fs::copy(
            src_dir.join(".codekb").join("config.toml"),
            dst.join(".codekb").join("config.toml"),
        )
        .unwrap();
        let db_path = dst.join(".codekb").join("codekb.sqlite3");
        fs::copy(src_dir.join(".codekb").join("codekb.sqlite3"), &db_path).unwrap();
        (dst, db_path)
    }

    fn assert_command_fails_cleanly(args: &[&str], dir: &Path, worker: Option<&Path>) {
        let output = codekb(args, dir, worker);
        assert!(
            !output.status.success(),
            "{args:?} must fail on a corrupted database"
        );
        assert_no_panic(&output);
        let stderr = stderr_of(&output).to_lowercase();
        assert!(
            stderr.contains("database") || stderr.contains("sqlite"),
            "{args:?}: error must mention the database, got:\n{}",
            stderr_of(&output)
        );
    }

    #[test]
    fn truncated_database_fails_cleanly_never_panics_never_rebuilds() {
        let (src_dir, worker) = build_valid_repo("corrupt-trunc-src");
        let (dir, db_path) = copy_db_only(&src_dir, "corrupt-trunc");

        let original_len = fs::metadata(&db_path).unwrap().len();
        let file = fs::OpenOptions::new().write(true).open(&db_path).unwrap();
        file.set_len(original_len / 2).unwrap();
        drop(file);

        assert_command_fails_cleanly(&["status"], &dir, None);
        assert_command_fails_cleanly(&["query", "search-symbols", ""], &dir, None);
        assert_command_fails_cleanly(&["update"], &dir, Some(&worker));

        // Never silently rebuilt: the file on disk is exactly as truncated
        // as we left it (a rebuild would destroy the evidence of the
        // corruption).
        assert_eq!(
            fs::metadata(&db_path).unwrap().len(),
            original_len / 2,
            "codekb must never rebuild a corrupted database on its own"
        );
    }

    #[test]
    fn interior_garbage_fails_cleanly_never_panics_never_rebuilds() {
        let (src_dir, worker) = build_valid_repo("corrupt-garbage-src");
        let (dir, db_path) = copy_db_only(&src_dir, "corrupt-garbage");

        // Offset chosen deliberately, not at random: SQLite only detects
        // corruption in pages a query actually touches, and a small
        // fixture database has plenty of never-allocated pages a genuinely
        // random offset could land in, which would make this test flaky
        // (sometimes silently exercising nothing) rather than proving
        // anything. 8192 -- the start of the third default-size page --
        // was confirmed empirically (against this exact fixture, probing
        // every page boundary in a 229KB fixture database) to reliably fall
        // inside an always-populated schema/table page for `status`,
        // `query`, and `update` alike. Re-tuned from 4096 by plan item 7's
        // interning migration (migration 10 in `codekb-store`): that
        // migration changed what physically lives on early pages (new
        // `stable_keys`/`strings` tables, `WITHOUT ROWID` fact tables), so
        // the previously-confirmed offset 4096 stopped landing on a page any
        // of these three commands touch -- proof that this offset is a
        // property of the current on-disk schema, not a portable constant,
        // and needs re-confirming whenever `codekb-store`'s schema changes
        // its physical layout.
        let offset = 8192_usize;
        let mut corrupted = fs::read(&db_path).unwrap();
        let garbage = filler_bytes(0xC0FF_EE01, 1024);
        corrupted[offset..offset + garbage.len()].copy_from_slice(&garbage);
        fs::write(&db_path, &corrupted).unwrap();

        assert_command_fails_cleanly(&["status"], &dir, None);
        assert_command_fails_cleanly(&["query", "search-symbols", ""], &dir, None);
        assert_command_fails_cleanly(&["update"], &dir, Some(&worker));

        // Never silently rebuilt: bytes on disk are unchanged from what we
        // corrupted them to.
        assert_eq!(
            fs::read(&db_path).unwrap(),
            corrupted,
            "codekb must never rebuild a corrupted database on its own"
        );
    }
}

// =======================================================================
// 4. Malformed inputs
// =======================================================================

/// **Claim tested**: malformed `compile_commands.json` (invalid JSON, valid
/// JSON of the wrong shape, an entry whose directory does not exist) and a
/// malformed `.codekb/config.toml` (a syntax error, an unknown key) all fail
/// `codekb update`/`codekb status` with a clear, typed error -- never a
/// panic.
///
/// **Result: claim holds, no defect found**, with one nuance pinned by two
/// separate tests rather than one: an entry whose main file resolves
/// *outside* the repository root is, by design (`plan/codekb.md` item 24's
/// external-header volume bound), skipped as an external translation unit
/// without ever spawning the driver -- not an error. The same missing
/// directory *inside* the repo root does reach the driver (under `--full`,
/// which forces re-extraction) and the driver itself aborts (`chdir` into a
/// path that does not exist); `codekb-extract-cxx::run_driver` already
/// decodes that as a clean `ExtractCxxError::DriverExit`, not a Rust panic.
/// `compile_commands.json` and `config.toml` parse failures were already
/// unit-tested in `codekb-build-cxx`/`codekb-core`; the tests here close the
/// previously-uncovered CLI-level path (a real `codekb update`/`status`
/// invocation against a malformed file on disk).
mod malformed_inputs {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::Once;

    use super::{
        DEFAULT_TIMEOUT, assert_no_panic, codekb, run_with_timeout, stderr_of, stdout_of, temp_dir,
        workspace_root,
    };

    static BUILD_DRIVER_ONCE: Once = Once::new();

    /// Invokes `tools/build-clang-driver.sh`, mirroring `tests/cli.rs`'s
    /// identical helper (duplicated per this workspace's convention of not
    /// sharing helpers across separate integration test binaries).
    fn build_driver() {
        let script = workspace_root().join("tools").join("build-clang-driver.sh");
        let status = Command::new("bash")
            .arg(&script)
            .status()
            .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
        assert!(status.success(), "{} failed", script.display());
    }

    fn driver_binary() -> PathBuf {
        let candidate = workspace_root()
            .join("crates")
            .join("codekb-clang-driver")
            .join("build")
            .join("codekb-clang-driver");
        if !candidate.is_file() {
            BUILD_DRIVER_ONCE.call_once(build_driver);
        }
        assert!(
            candidate.is_file(),
            "codekb-clang-driver not found at {} after tools/build-clang-driver.sh",
            candidate.display()
        );
        candidate
    }

    fn codekb_with_driver(args: &[&str], dir: &Path, driver: &Path) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codekb"));
        command
            .args(args)
            .arg("--dir")
            .arg(dir)
            .env("CODEKB_NO_DAEMON", "1")
            .env("CODEKB_CLANG_DRIVER", driver);
        run_with_timeout(command, DEFAULT_TIMEOUT)
    }

    /// A freshly initialized repository with Rust discovery disabled and
    /// `cxx.compile_commands` pointed at `compile_commands.json` at the
    /// repo root, ready for a test to write whatever malformed content it
    /// wants there.
    fn cxx_repo(tag: &str) -> PathBuf {
        let dir = temp_dir(tag);
        let init = codekb(&["init"], &dir, None);
        assert!(init.status.success(), "init failed: {}", stderr_of(&init));
        let config_path = dir.join(".codekb").join("config.toml");
        let mut config = fs::read_to_string(&config_path).unwrap();
        config = config.replace("enabled = true", "enabled = false");
        config = config.replacen(
            "[cxx]\n",
            "[cxx]\ncompile_commands = \"compile_commands.json\"\n",
            1,
        );
        fs::write(&config_path, config).unwrap();
        dir
    }

    #[test]
    fn invalid_json_compile_commands_fails_the_update_cleanly() {
        let dir = cxx_repo("malformed-invalid-json");
        fs::write(dir.join("compile_commands.json"), "not valid json {{{").unwrap();
        let output = codekb(&["update"], &dir, None);
        assert!(!output.status.success(), "must fail on invalid JSON");
        assert_no_panic(&output);
        assert!(
            stderr_of(&output).contains("compilation database"),
            "expected a compile-commands-shaped error, got:\n{}",
            stderr_of(&output)
        );
    }

    #[test]
    fn wrong_shape_compile_commands_fails_the_update_cleanly() {
        let dir = cxx_repo("malformed-wrong-shape");
        fs::write(dir.join("compile_commands.json"), r#"{"not": "an array"}"#).unwrap();
        let output = codekb(&["update"], &dir, None);
        assert!(
            !output.status.success(),
            "must fail on the wrong JSON shape"
        );
        assert_no_panic(&output);
        assert!(
            stderr_of(&output).contains("compilation database"),
            "expected a compile-commands-shaped error, got:\n{}",
            stderr_of(&output)
        );
    }

    /// An entry whose `directory` does not exist, but resolves *inside* the
    /// repository root: forcing the clang driver to actually spawn against
    /// it (`--full`) makes the driver itself abort (`chdir` into a
    /// directory that does not exist), which `run_driver` must decode as a
    /// clean, non-zero-exit `ExtractCxxError::DriverExit`, never a Rust
    /// panic. See [`nonexistent_directory_outside_repo_is_skipped_not_an_error`]
    /// for the deliberately different outside-the-repo case.
    #[test]
    fn nonexistent_directory_inside_repo_fails_the_update_cleanly() {
        let driver = driver_binary();
        let dir = cxx_repo("malformed-nonexistent-dir-inside");
        let missing = dir.join("nonexistent_subdir");
        fs::write(
            dir.join("compile_commands.json"),
            format!(
                r#"[{{"directory": {missing:?}, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}}]"#
            ),
        )
        .unwrap();

        let output = codekb_with_driver(&["update", "--full"], &dir, &driver);
        assert!(
            !output.status.success(),
            "update must fail cleanly, got:\n{}",
            stdout_of(&output)
        );
        assert_no_panic(&output);
    }

    /// The same missing directory, but *outside* the repository root: by
    /// design (`plan/codekb.md` item 24's external-header volume bound) a
    /// main file outside the repo is treated as an external translation
    /// unit and skipped without ever spawning the driver -- the deliberate
    /// counterpart to
    /// [`nonexistent_directory_inside_repo_fails_the_update_cleanly`], not a
    /// defect.
    #[test]
    fn nonexistent_directory_outside_repo_is_skipped_not_an_error() {
        let dir = cxx_repo("malformed-nonexistent-dir-outside");
        fs::write(
            dir.join("compile_commands.json"),
            r#"[{"directory": "/nonexistent/outside/repo", "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}]"#,
        )
        .unwrap();

        let output = codekb(&["update"], &dir, None);
        assert!(
            output.status.success(),
            "expected a graceful skip of the external TU, got:\n{}",
            stderr_of(&output)
        );
        assert_no_panic(&output);
    }

    #[test]
    fn config_toml_syntax_error_fails_cleanly_at_the_cli_level() {
        let dir = temp_dir("malformed-config-syntax");
        fs::create_dir_all(dir.join(".codekb")).unwrap();
        fs::write(
            dir.join(".codekb").join("config.toml"),
            "[config\nversion = 1\n",
        )
        .unwrap();

        let output = codekb(&["status"], &dir, None);
        assert!(
            !output.status.success(),
            "must fail on a config.toml syntax error"
        );
        assert_no_panic(&output);
        assert!(
            stderr_of(&output).contains("configuration"),
            "expected a configuration-shaped error, got:\n{}",
            stderr_of(&output)
        );
    }

    #[test]
    fn config_toml_unknown_key_fails_cleanly_at_the_cli_level() {
        let dir = temp_dir("malformed-config-unknown-key");
        let init = codekb(&["init"], &dir, None);
        assert!(init.status.success(), "init failed: {}", stderr_of(&init));
        let config_path = dir.join(".codekb").join("config.toml");
        let mut config = fs::read_to_string(&config_path).unwrap();
        config = config.replacen("[config]\n", "[config]\nunknown_top_level_key = true\n", 1);
        fs::write(&config_path, config).unwrap();

        let output = codekb(&["status"], &dir, None);
        assert!(
            !output.status.success(),
            "must fail on an unknown config key"
        );
        assert_no_panic(&output);
        assert!(
            stderr_of(&output).contains("configuration"),
            "expected a configuration-shaped error, got:\n{}",
            stderr_of(&output)
        );
    }
}
