//! Integration tests for the resident UDS daemon and the thin-client
//! routing it backs (`plan/codekb.md` item 17, Phase B'-2).
//!
//! Every test here is isolated by construction: `$CODEKB_SOCKET` always
//! points at a path inside that test's own temp directory (never the
//! repository default), so tests never contend for the same daemon, and a
//! daemon accidentally left resident by another test process cannot leak
//! into this one. Fixture repositories are built directly through
//! `codekb_core`/`codekb_store`/`codekb_normalize` (mirroring
//! `codekb-cli`'s own `commands::query::tests::prepared_repo`), not through
//! `codekb update`'s real extraction toolchains -- these tests exercise the
//! daemon's connection/job/version-handshake machinery, not extraction, so
//! there is no reason to require cargo/rustc/clang to run them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::let_underscore_must_use,
    reason = "test code"
)]

use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use codekb_core::{Config, init_repository};
use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    SemanticAuthority, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId,
    SymbolKind, Visibility,
};
use codekb_store::Store;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-daemon-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn span(file: FileId, line: u32) -> SourceSpan {
    SourceSpan {
        file,
        start_line: line,
        start_col: 1,
        end_line: line,
        end_col: 2,
    }
}

fn key(path: &str) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Rust,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind: SymbolKind::Function,
        signature_fingerprint: u128::try_from(path.len()).unwrap_or(0),
    }
}

fn symbol(id: u32, path: &str, build_context: BuildContextId, evidence_id: u64) -> SymbolFact {
    let stable_key = key(path);
    SymbolFact {
        id: SymbolId(id),
        stable_key: stable_key.clone(),
        language: stable_key.language,
        kind: stable_key.kind,
        display_name: path.to_owned(),
        qualified_name: path.to_owned(),
        definition: None,
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence_id),
    }
}

fn evidence(id: u64, build_context: BuildContextId, file: FileId) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(span(file, 1)),
        expansion_span: None,
        origin: FactOrigin::RustAnalyzer,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

/// Builds a fresh repository at a temp directory with an already-active
/// snapshot containing exactly one symbol (`app::widget`), without going
/// through `codekb update`'s real extraction toolchains -- fast and
/// toolchain-free, so the daemon lifecycle tests below need no
/// cargo/rustc/clang. `rust.enabled = false` so a real `codekb update` run
/// through the daemon (the update-job test) completes immediately: Rust
/// discovery is skipped ("no `Cargo.toml` under `rust.workspace_root`") rather
/// than attempting to probe a toolchain, and no `cxx.compile_commands` is
/// configured at all.
fn prepared_repo(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let mut config = Config::default_for(tag);
    config.rust.enabled = false;
    let repo = init_repository(&dir, &config).expect("init repository");

    let store = Store::open(&repo.db_path()).expect("open store");
    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let bc0 = store
        .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
        .expect("intern build context");
    let file0 = FileId(0);

    let batch = FactBatch {
        files: vec![FileFact {
            id: file0,
            relative_path: "src/lib.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol(0, "app::widget", bc0, 0)],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![evidence(0, bc0, file0)],
    };
    store
        .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
        .expect("ingest batch");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(&store, snapshot).expect("normalize snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    store.activate_snapshot(snapshot).expect("activate");

    dir
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `codekb <args> --dir <dir>` with `$CODEKB_NO_DAEMON=1` -- the direct
/// path, regardless of whatever `$CODEKB_SOCKET` this test process may have
/// inherited.
fn codekb_direct(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .arg("--dir")
        .arg(dir)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

/// Runs `codekb <args> --dir <dir>` with `$CODEKB_SOCKET` pointed at
/// `socket` and `$CODEKB_NO_DAEMON` explicitly unset -- the thin-client
/// daemon path.
fn codekb_via_socket(args: &[&str], dir: &Path, socket: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .arg("--dir")
        .arg(dir)
        .env_remove("CODEKB_NO_DAEMON")
        .env("CODEKB_SOCKET", socket)
        .output()
        .expect("spawn codekb")
}

/// Polls (every 20ms) until `path` no longer exists, or `timeout` elapses;
/// returns whether it disappeared in time.
fn wait_for_gone(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A `codekb daemon run` child process bound to an isolated socket, killed
/// on drop so a failing assertion never leaves an orphaned daemon behind.
struct DaemonGuard {
    child: Child,
    socket: PathBuf,
}

impl DaemonGuard {
    /// Spawns `codekb daemon run --dir <dir>` against `socket` and waits for
    /// it to become connectable.
    fn spawn(dir: &Path, socket: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["daemon", "run", "--dir"])
            .arg(dir)
            .args(["--idle-timeout-secs", "300"])
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn codekb daemon run");
        let guard = Self {
            child,
            socket: socket.to_path_buf(),
        };
        guard.wait_ready(Duration::from_secs(5));
        guard
    }

    /// Spawns `codekb daemon run --dir <dir> --watch --watch-debounce-ms
    /// <debounce_ms>` against `socket`, redirecting stderr to `stderr_path`
    /// (created fresh) so [`watch_triggers_incremental_update`] can observe
    /// the watcher's "watch triggered update job" line
    /// (`codekb_mcp::daemon::spawn_watcher`) without depending on any other
    /// side channel. `debounce_ms` overrides the 2-second production
    /// default (`codekb_mcp::daemon::DEFAULT_WATCH_DEBOUNCE`) via
    /// [`DaemonOptions::watch_debounce`](codekb_mcp::daemon::DaemonOptions) so
    /// this test -- and its 5x flake-check re-run -- does not have to wait
    /// out the real default on every trigger.
    fn spawn_watching(dir: &Path, socket: &Path, debounce_ms: u64, stderr_path: &Path) -> Self {
        let stderr_file = fs::File::create(stderr_path).expect("create stderr capture file");
        let child = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["daemon", "run", "--dir"])
            .arg(dir)
            .args(["--idle-timeout-secs", "300"])
            .args(["--watch", "--watch-debounce-ms"])
            .arg(debounce_ms.to_string())
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn codekb daemon run --watch");
        let guard = Self {
            child,
            socket: socket.to_path_buf(),
        };
        guard.wait_ready(Duration::from_secs(5));
        guard
    }

    fn wait_ready(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready (connectable at {}) within {timeout:?}",
                self.socket.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        // Best-effort: a graceful `codekb daemon stop` already reaps the
        // happy path in the lifecycle test below. This only matters if a
        // prior assertion panicked first.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Extracts `Response<T>`'s `snapshot_id` field from a parsed `--json`
/// answer -- present on every `codekb query` envelope, on both the direct
/// and daemon paths (see `commands::query::render::emit_remote`'s doc
/// comment on why the two are byte-identical).
fn snapshot_id_of(value: &serde_json::Value) -> u64 {
    value
        .get("snapshot_id")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(|| panic!("no snapshot_id in response: {value}"))
}

/// End-to-end daemon lifecycle: a query routed through the resident daemon
/// answers identically to the direct path (the equivalence requirement),
/// `codekb update` run through the daemon executes as a job (visible via
/// its `[daemon]` progress lines) and the very next query sees the new
/// active snapshot without restarting anything (`DaemonState`'s
/// active-snapshot cache invalidation -- `crate::state`'s core Phase B'-2
/// mechanism), `codekb daemon status` reports the running daemon, and
/// `codekb daemon stop` shuts it down cleanly (the socket disappears).
#[test]
fn daemon_serves_queries_updates_as_a_job_and_stops_cleanly() {
    let dir = prepared_repo("lifecycle");
    let socket = dir.join("codekb.sock");
    let daemon = DaemonGuard::spawn(&dir, &socket);

    // `daemon status` reports the running daemon with a matching version
    // (same binary that was just spawned).
    let status_output = codekb_via_socket(&["daemon", "status"], &dir, &socket);
    let status_text = stdout_of(&status_output);
    assert!(
        status_text.contains("daemon: running"),
        "expected a running daemon, got: {status_text}"
    );
    assert!(
        status_text.contains("version match: yes"),
        "expected the freshly spawned daemon to match this binary's version, got: {status_text}"
    );

    let query_args = ["query", "search-symbols", "", "--json"];

    // Via the daemon: resolves through `try_remote_read` and renders through
    // `render::emit_remote`.
    let via_daemon = codekb_via_socket(&query_args, &dir, &socket);
    assert!(
        via_daemon.status.success(),
        "query via daemon failed: {}",
        stderr_of(&via_daemon)
    );
    let via_daemon_json: serde_json::Value =
        serde_json::from_slice(&via_daemon.stdout).expect("daemon answer is valid JSON");
    let results = via_daemon_json
        .get("results")
        .and_then(serde_json::Value::as_array)
        .expect("results array");
    assert_eq!(results.len(), 1, "expected exactly one seeded symbol");
    assert_eq!(
        results[0]
            .get("qualified_name")
            .and_then(serde_json::Value::as_str),
        Some("app::widget")
    );
    let snapshot_before = snapshot_id_of(&via_daemon_json);

    // Direct: the exact same query, bypassing the daemon entirely.
    let direct = codekb_direct(&query_args, &dir);
    assert!(
        direct.status.success(),
        "direct query failed: {}",
        stderr_of(&direct)
    );

    // Equivalence (plan/codekb.md item 17's most important test): the two
    // paths must produce byte-identical `--json` output for the same
    // snapshot.
    assert_eq!(
        via_daemon.stdout,
        direct.stdout,
        "daemon-path and direct-path --json output diverged:\nvia daemon:\n{}\ndirect:\n{}",
        stdout_of(&via_daemon),
        stdout_of(&direct)
    );

    // `codekb update` through the daemon: routes to `run_update`/
    // `update_job_status` (`commands::daemon::remote_run_update`), which
    // prints one `[daemon] <phase>` line per progress transition.
    let update_output = codekb_via_socket(&["update"], &dir, &socket);
    let update_stdout = stdout_of(&update_output);
    assert!(
        update_output.status.success(),
        "update via daemon failed: {}",
        stderr_of(&update_output)
    );
    assert!(
        update_stdout.contains("[daemon]"),
        "expected update-job progress lines printed with a '[daemon]' prefix, got: {update_stdout}"
    );
    assert!(
        update_stdout.contains("activated"),
        "expected the rendered update summary to report an activated snapshot, got: {update_stdout}"
    );

    // The very next query, still through the same live daemon, must see the
    // new active snapshot -- `DaemonState::query_service`'s cache
    // invalidation, not a stale cached `QueryService`.
    let via_daemon_after = codekb_via_socket(&query_args, &dir, &socket);
    assert!(
        via_daemon_after.status.success(),
        "post-update query via daemon failed: {}",
        stderr_of(&via_daemon_after)
    );
    let after_json: serde_json::Value =
        serde_json::from_slice(&via_daemon_after.stdout).expect("daemon answer is valid JSON");
    let snapshot_after = snapshot_id_of(&after_json);
    assert!(
        snapshot_after > snapshot_before,
        "expected a newer active snapshot after the update job \
         (before={snapshot_before}, after={snapshot_after})"
    );

    // `codekb daemon stop`: graceful shutdown via the `shutdown` tool.
    let stop_output = codekb_via_socket(&["daemon", "stop"], &dir, &socket);
    assert!(
        stop_output.status.success(),
        "daemon stop failed: {}",
        stderr_of(&stop_output)
    );
    assert!(
        wait_for_gone(&socket, Duration::from_secs(5)),
        "daemon socket {} was not removed after `daemon stop`",
        socket.display()
    );

    let status_after_stop = codekb_via_socket(&["daemon", "status"], &dir, &socket);
    assert!(
        stdout_of(&status_after_stop).contains("daemon: not running"),
        "expected 'not running' after stop, got: {}",
        stdout_of(&status_after_stop)
    );

    drop(daemon);
}

/// A socket file left behind by a killed daemon (no listener behind it) must
/// not wedge the thin client: `ensure_daemon_client` detects the dead
/// listener, auto-spawns a fresh daemon (whose own `bind_listener` unlinks
/// the stale file first), and the query still succeeds.
#[test]
fn stale_socket_is_recovered_by_auto_spawn() {
    let dir = prepared_repo("stale-socket");
    let socket = dir.join("codekb.sock");

    // Simulate a daemon that was killed without a chance to clean up: bind a
    // listener at `socket` (creating the special file) and drop it without
    // ever accepting a connection or unlinking it -- `std::os::unix::net`
    // does not unlink on `Drop`, so the file is left exactly as a killed
    // process would leave it.
    drop(UnixListener::bind(&socket).expect("bind stale socket"));
    assert!(
        socket.exists(),
        "stale socket file must exist before the test"
    );
    // Single-shot `connect(..).is_err()` here is racy under parallel
    // tests: a sibling test's `Command::spawn` forks while the listener fd
    // above is still open, and the child keeps that copy alive until its
    // `execve` (`O_CLOEXEC` closes at exec, not at fork), so the "dropped"
    // listener can stay connectable for a few milliseconds. Poll until the
    // phantom reference is gone.
    let dead_deadline = Instant::now() + Duration::from_secs(2);
    while UnixStream::connect(&socket).is_ok() {
        assert!(
            Instant::now() < dead_deadline,
            "the stale socket must stop being connectable once every forked \
             holder of the dropped listener fd has exec'd"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let output = codekb_via_socket(&["query", "search-symbols", "", "--json"], &dir, &socket);
    assert!(
        output.status.success(),
        "query against a stale socket must recover via auto-spawn, got: {}",
        stderr_of(&output)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("recovered daemon answer is valid JSON");
    let results = value
        .get("results")
        .and_then(serde_json::Value::as_array)
        .expect("results array");
    assert_eq!(results.len(), 1, "expected the seeded symbol to be visible");

    // Clean up the daemon that auto-spawn brought up, so the test process
    // does not leave it resident.
    let stop_output = codekb_via_socket(&["daemon", "stop"], &dir, &socket);
    assert!(
        stop_output.status.success(),
        "cleanup daemon stop failed: {}",
        stderr_of(&stop_output)
    );
    assert!(wait_for_gone(&socket, Duration::from_secs(5)));
}

/// A tool-level failure from the daemon (here: a symbol that matches
/// nothing) is the query's own error, not a daemon-path failure: the thin
/// client must relay it verbatim -- byte-identical stderr and exit status
/// to the direct path -- and must NOT print "falling back to direct mode"
/// or re-run the query directly (dogfooding finding 2026-08-09).
#[test]
fn tool_level_error_is_relayed_not_treated_as_daemon_unavailable() {
    let dir = prepared_repo("tool-error-relay");
    let socket = dir.join("codekb.sock");

    let query = &["query", "callers", "zzz::no_such_symbol", "--json"];
    let via_daemon = codekb_via_socket(query, &dir, &socket);
    let direct = codekb_direct(query, &dir);

    assert!(!via_daemon.status.success(), "unknown symbol must fail");
    assert_eq!(
        via_daemon.status.code(),
        direct.status.code(),
        "daemon and direct paths must exit identically"
    );
    assert_eq!(
        stderr_of(&via_daemon),
        stderr_of(&direct),
        "daemon and direct paths must render the same error"
    );
    assert!(
        !stderr_of(&via_daemon).contains("falling back"),
        "a tool-level error must not trigger the direct-path fallback: {}",
        stderr_of(&via_daemon)
    );

    let stop_output = codekb_via_socket(&["daemon", "stop"], &dir, &socket);
    assert!(
        stop_output.status.success(),
        "cleanup daemon stop failed: {}",
        stderr_of(&stop_output)
    );
    assert!(wait_for_gone(&socket, Duration::from_secs(5)));
}

/// `SIGTERM` must take the same graceful path as the `shutdown` tool: the
/// daemon unlinks its socket and pid file on the way out (the
/// version-mismatch restart, `codekb daemon stop`'s pid fallback, and
/// service managers all deliver `SIGTERM`; a pre-fix daemon died leaving
/// the socket file behind, stalling the restart flow -- dogfooding finding
/// 2026-08-09).
#[test]
fn sigterm_cleans_up_socket_and_pid_file() {
    let dir = prepared_repo("sigterm-cleanup");
    let socket = dir.join("codekb.sock");
    let daemon = DaemonGuard::spawn(&dir, &socket);

    let pid_path = dir.join(".codekb").join("daemon.pid");
    let pid = std::fs::read_to_string(&pid_path)
        .expect("daemon wrote its pid file")
        .trim()
        .to_owned();

    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("run kill -TERM");
    assert!(kill_status.success(), "kill -TERM {pid} failed");

    assert!(
        wait_for_gone(&socket, Duration::from_secs(5)),
        "socket file must be unlinked on SIGTERM"
    );
    assert!(
        wait_for_gone(&pid_path, Duration::from_secs(5)),
        "pid file must be removed on SIGTERM"
    );
    drop(daemon);
}

/// `SIGHUP` must NOT take the same path as `SIGTERM`/`SIGINT`: a resident
/// daemon is designed to outlive its spawning terminal (closing that
/// terminal, or the parent process exiting, delivers `SIGHUP` under the
/// default disposition, which kills the process). `codekb_mcp::daemon`'s
/// `accept_loop` selects on a `SIGHUP` stream whose arm only logs and lets
/// the loop continue, so the daemon must still be connectable and still
/// answer a query afterward -- pinned here the same way
/// `sigterm_cleans_up_socket_and_pid_file` pins the opposite, terminating
/// signals.
#[test]
fn sighup_is_ignored_and_the_daemon_keeps_serving() {
    let dir = prepared_repo("sighup-ignored");
    let socket = dir.join("codekb.sock");
    let daemon = DaemonGuard::spawn(&dir, &socket);

    let pid_path = dir.join(".codekb").join("daemon.pid");
    let pid = std::fs::read_to_string(&pid_path)
        .expect("daemon wrote its pid file")
        .trim()
        .to_owned();

    let kill_status = Command::new("kill")
        .args(["-HUP", &pid])
        .status()
        .expect("run kill -HUP");
    assert!(kill_status.success(), "kill -HUP {pid} failed");

    // The daemon must remain up: neither the socket nor the pid file goes
    // away the way they do on SIGTERM (`sigterm_cleans_up_socket_and_pid_file`).
    assert!(
        !wait_for_gone(&socket, Duration::from_millis(500)),
        "SIGHUP must not remove the daemon socket"
    );
    assert!(
        pid_path.exists(),
        "SIGHUP must not remove the daemon pid file"
    );

    // The socket must still accept connections, and a query through it must
    // still answer normally.
    daemon.wait_ready(Duration::from_secs(5));
    let query_args = ["query", "search-symbols", "", "--json"];
    let via_daemon = codekb_via_socket(&query_args, &dir, &socket);
    assert!(
        via_daemon.status.success(),
        "query via daemon failed after SIGHUP: {}",
        stderr_of(&via_daemon)
    );

    // `codekb daemon stop`: SIGHUP being ignored must not prevent the
    // ordinary graceful-shutdown path from still working.
    let stop_output = codekb_via_socket(&["daemon", "stop"], &dir, &socket);
    assert!(
        stop_output.status.success(),
        "daemon stop failed: {}",
        stderr_of(&stop_output)
    );
    assert!(
        wait_for_gone(&socket, Duration::from_secs(5)),
        "daemon socket {} was not removed after `daemon stop`",
        socket.display()
    );

    drop(daemon);
}

/// The opt-in file watcher (`plan/codekb.md` item 18, Phase C-2,
/// `codekb_mcp::daemon`'s "File watching" doc section): a non-ignored file
/// created under the repository root debounces into exactly one incremental
/// `codekb update` job, observable here as the active snapshot id advancing
/// on the very next query -- chosen because `run_update` always creates and
/// activates a fresh snapshot on success (the lifecycle test above pins this
/// even for `prepared_repo`'s zero-build-context configuration), so it is a
/// deterministic, content-independent signal that a real update job ran to
/// completion, not just that the watcher noticed something. The daemon's own
/// stderr (captured to a file, since [`DaemonGuard::spawn`]'s usual
/// `Stdio::null()` would discard it) is asserted too, as direct evidence
/// the watcher (not some other path) submitted the job. A file created
/// under `.codekb/` -- where `codekb update` itself writes -- must NOT
/// trigger anything: this pins the mandatory ignore filter that prevents the
/// watcher from triggering an update, observing its own output as a change,
/// and triggering another update forever.
#[test]
fn watch_triggers_incremental_update() {
    let dir = prepared_repo("watch-trigger");
    let socket = dir.join("codekb.sock");
    // Deliberately a SIBLING of `dir`, never a descendant: the daemon's
    // stderr (including the watcher's own "watch triggered" line) is
    // written here on every relevant event, and the repo root is itself
    // being watched recursively -- capturing into a path under `dir` would
    // make every debug/trigger line about to be written a *new* watched
    // change, self-triggering forever (caught exactly this way while
    // developing this test).
    let stderr_path = temp_dir("watch-trigger-stderr").join("daemon-stderr.log");
    // A short debounce (`DaemonOptions::watch_debounce`, wired through
    // `--watch-debounce-ms`) keeps this test -- and its 5x flake-check
    // re-run -- fast, without weakening what it exercises: the same
    // debounce/coalesce code path runs regardless of the quiet period's
    // length.
    let daemon = DaemonGuard::spawn_watching(&dir, &socket, 300, &stderr_path);

    let query_args = ["query", "search-symbols", "", "--json"];
    let before = codekb_via_socket(&query_args, &dir, &socket);
    assert!(
        before.status.success(),
        "initial query failed: {}",
        stderr_of(&before)
    );
    let before_json: serde_json::Value =
        serde_json::from_slice(&before.stdout).expect("initial answer is valid JSON");
    let snapshot_before = snapshot_id_of(&before_json);

    // A new, non-ignored file under the repo root: the recursive watcher
    // must pick this up and, after the debounce quiet period, submit it as
    // one incremental update job.
    fs::write(dir.join("touched.txt"), b"trigger\n").expect("write trigger file");

    let trigger_deadline = Instant::now() + Duration::from_secs(20);
    let snapshot_after = loop {
        let output = codekb_via_socket(&query_args, &dir, &socket);
        assert!(
            output.status.success(),
            "poll query failed: {}",
            stderr_of(&output)
        );
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("poll answer is valid JSON");
        let snapshot = snapshot_id_of(&value);
        if snapshot > snapshot_before {
            break snapshot;
        }
        assert!(
            Instant::now() < trigger_deadline,
            "watcher did not trigger an update within 20s (snapshot stuck at {snapshot_before})"
        );
        std::thread::sleep(Duration::from_millis(200));
    };

    let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        stderr_text.contains("watch triggered update job"),
        "expected the watcher's trigger line on stderr, got: {stderr_text}"
    );

    // A file under `.codekb/` (exactly where the update just above wrote
    // its own snapshot database) must not trigger anything: a fixed wait
    // comfortably longer than the debounce, then confirm the snapshot id is
    // still unchanged.
    fs::write(dir.join(".codekb").join("ignored-write.txt"), b"noop\n")
        .expect("write file under .codekb/");
    std::thread::sleep(Duration::from_secs(4));
    let after_ignored = codekb_via_socket(&query_args, &dir, &socket);
    assert!(
        after_ignored.status.success(),
        "post-ignored-write query failed: {}",
        stderr_of(&after_ignored)
    );
    let after_ignored_json: serde_json::Value =
        serde_json::from_slice(&after_ignored.stdout).expect("post-ignored answer is valid JSON");
    assert_eq!(
        snapshot_id_of(&after_ignored_json),
        snapshot_after,
        "a write under .codekb/ must not trigger a watcher-submitted update"
    );

    let stop_output = codekb_via_socket(&["daemon", "stop"], &dir, &socket);
    assert!(
        stop_output.status.success(),
        "cleanup daemon stop failed: {}",
        stderr_of(&stop_output)
    );
    assert!(wait_for_gone(&socket, Duration::from_secs(5)));
    drop(daemon);
}
