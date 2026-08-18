//! Regression test for the opt-in `SIGUSR1` backtrace dump
//! (`plan/codekb.md` item 43, DEFECT-D): `$CODEKB_BACKTRACE_ON_SIGUSR1=1`
//! must make a running `codekb` process print its interrupted thread's
//! backtrace to stderr on `SIGUSR1`, without disturbing the process's own
//! normal completion.
//!
//! Deterministically forces the child into a blocked, signal-interruptible
//! wait (holding `.codekb/update.lock` from this test process, exactly as
//! `cli.rs`'s `concurrent_updates_serialize_on_the_update_lock` does) rather
//! than racing an arbitrary sleep against the child's own progress, so this
//! test never needs to guess how long "mid-run" should be.
//!
//! Every helper here is intentionally duplicated from `tests/cli.rs` rather
//! than shared (this workspace's convention for its integration test
//! binaries -- see `tests/robustness.rs`'s doc comment).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-sigusr1-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn codekb(args: &[&str], dir: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

/// Disables Rust indexing (so `codekb update` never spawns `cargo`) by
/// overwriting `<dir>/.codekb/config.toml` outright, after `codekb init`
/// created it.
fn disable_rust(dir: &std::path::Path) {
    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n[rust]\nenabled = false\n",
    )
    .unwrap();
}

/// `kill(2)`ing an arbitrary signal at a child process: `std::process::
/// Child::kill` only ever sends `SIGKILL`, so this test reaches for `libc`
/// directly -- an ordinary (non-dev) dependency of `codekb-cli` already, so
/// it is available here too.
fn send_sigusr1(pid: u32) {
    #[allow(
        unsafe_code,
        reason = "test code: libc::kill is the only way to send an arbitrary signal; \
                  std::process::Child::kill is hardcoded to SIGKILL"
    )]
    let rc = unsafe {
        libc::kill(
            libc::pid_t::try_from(pid).expect("pid fits in pid_t"),
            libc::SIGUSR1,
        )
    };
    assert_eq!(rc, 0, "kill(2) failed: {}", std::io::Error::last_os_error());
}

/// `plan/codekb.md` item 43, DEFECT-D: with `$CODEKB_BACKTRACE_ON_SIGUSR1=1`
/// set, a `SIGUSR1` delivered mid-run must print the marker line + a
/// resolved backtrace to stderr, and must not stop the process from
/// finishing normally afterward -- the whole point of DEFECT-D's hardening
/// is a handler that helps attribute a stuck process without becoming a new
/// way to break a healthy one.
#[test]
fn sigusr1_dumps_a_backtrace_and_the_process_still_completes() {
    let dir = temp_dir("happy-path");

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir);
    assert!(init_output.status.success(), "init failed");
    disable_rust(&dir);

    let repo = codekb_core::RepoRoot::discover(&dir).expect("discover repo");
    let held = codekb_core::acquire_update_lock(&repo).expect("acquire update.lock in-test");

    let mut child = Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(["update", "--dir", dir.to_str().unwrap()])
        .current_dir(&dir)
        .env("CODEKB_NO_DAEMON", "1")
        .env("CODEKB_BACKTRACE_ON_SIGUSR1", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codekb update");

    // Drain stdout for the child's whole lifetime, watching for the
    // "waiting" line -- mirrors `cli.rs`'s
    // `concurrent_updates_serialize_on_the_update_lock` exactly (see that
    // test's own comment for why the drain must not stop once the line is
    // seen).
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
                        // draining the pipe anyway so the child never sees a
                        // broken-pipe write error.
                    }
                }
            }
        }
    });

    // Drain stderr for the child's whole lifetime too, from the start:
    // `Backtrace::force_capture`'s output can be large enough to fill the
    // OS pipe buffer, and the SIGUSR1 handler writes it synchronously
    // (inside signal handling), so nothing must be left un-drained while
    // this test still holds the lock the child is blocked on.
    let stderr = child.stderr.take().expect("child has piped stderr");
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if stderr_tx.send(line.clone()).is_err() {
                        // Same rationale as the stdout drain above.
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

    // The child is now guaranteed blocked on the flock -- send SIGUSR1 and
    // collect stderr for a bounded window before releasing the lock.
    send_sigusr1(child.id());

    let mut stderr_lines = Vec::new();
    let stderr_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saw_marker = false;
    while std::time::Instant::now() < stderr_deadline {
        let remaining = stderr_deadline.saturating_duration_since(std::time::Instant::now());
        match stderr_rx.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains("codekb: SIGUSR1 backtrace (CODEKB_BACKTRACE_ON_SIGUSR1)") {
                    saw_marker = true;
                    stderr_lines.push(line);
                    break;
                }
                stderr_lines.push(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        saw_marker,
        "never saw the SIGUSR1 marker line on stderr; captured so far: {stderr_lines:?}"
    );
    assert!(
        stderr_lines
            .iter()
            .any(|line| line.contains(&format!("pid={}", child.id()))),
        "marker line must carry this process's own pid: {stderr_lines:?}"
    );

    // The lock this test itself holds is the only thing keeping the child
    // blocked; releasing it lets `codekb update` proceed and finish exactly
    // as it would without the SIGUSR1 handler installed.
    drop(held);

    let status = child.wait().expect("wait for codekb update to finish");
    assert!(
        status.success(),
        "codekb update did not exit successfully after SIGUSR1 (marker lines seen: \
         {stderr_lines:?})"
    );
}
