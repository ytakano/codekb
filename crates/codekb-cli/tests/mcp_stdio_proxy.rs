//! Integration test for the stdio-MCP-to-daemon proxy (`plan/codekb.md`
//! item 23): `codekb serve --mcp` run WITHOUT `$CODEKB_NO_DAEMON` proxies its
//! session to a resident daemon (auto-spawned through the same
//! `ensure_daemon_client` machinery `codekb query`/`codekb update` use)
//! instead of answering from an in-process, updater-less `DaemonState` --
//! `crates/codekb-cli/tests/mcp_stdio.rs` stays unmodified and continues to
//! pin that direct-fallback behavior (including `run_update`'s
//! `jobs_unavailable` there) under `$CODEKB_NO_DAEMON=1`.
//!
//! Isolation follows `tests/daemon.rs`'s idiom: `$CODEKB_SOCKET` always
//! points at a path inside this test's own temp directory, never the
//! repository default, so this suite never contends with another test's
//! daemon. The fixture repository is built directly through
//! `codekb_core`/`codekb_store`/`codekb_normalize` (mirroring
//! `tests/daemon.rs::prepared_repo`), not through `codekb update`'s real
//! extraction toolchains, so this suite needs no cargo/rustc/clang. The
//! JSON-RPC handshake helpers (`McpChild`) mirror `tests/mcp_stdio.rs`,
//! adapted to spawn with the daemon path enabled instead of
//! `$CODEKB_NO_DAEMON=1`.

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
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
        "codekb-cli-mcp-stdio-proxy-test-{tag}-{}",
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
/// toolchain-free (mirrors `tests/daemon.rs::prepared_repo` verbatim).
/// `rust.enabled = false` so the real `codekb update` run this test drives
/// through `run_update` (over the proxied stdio session) completes
/// immediately: Rust discovery is skipped rather than attempting to probe a
/// toolchain, and no `cxx.compile_commands` is configured at all.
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

/// Runs `codekb daemon stop --dir <dir>` against the isolated `socket`, best
/// effort (never asserted -- used only for cleanup).
fn stop_daemon(dir: &Path, socket: &Path) {
    let _ = Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(["daemon", "stop", "--dir"])
        .arg(dir)
        .env_remove("CODEKB_NO_DAEMON")
        .env("CODEKB_SOCKET", socket)
        .output();
}

/// Runs `codekb daemon status --dir <dir>` against the isolated `socket` and
/// extracts the `  version: <x>` line it prints (the live daemon's own
/// reported `serverInfo.version`, fetched by `commands::daemon::status`
/// through its own direct connection to the socket -- independent of this
/// test's proxied stdio session).
///
/// This -- not `codekb_mcp::version::expected_server_version()` called
/// in-process -- is the only reliable way to learn "what version string
/// would this build of the `codekb` binary report": the version string's
/// `+build.<exe mtime>` component ties it to one specific executable file
/// ([`codekb_mcp::version`]'s doc comment), and the test harness binary
/// this function itself runs in is a *different* file from
/// `CARGO_BIN_EXE_codekb` with its own, unrelated mtime.
fn daemon_status_version(dir: &Path, socket: &Path) -> Option<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(["daemon", "status", "--dir"])
        .arg(dir)
        .env_remove("CODEKB_NO_DAEMON")
        .env("CODEKB_SOCKET", socket)
        .output()
        .expect("spawn codekb daemon status");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("  version: "))
        .map(str::to_owned)
}

/// Best-effort safety net for the daemon `run_stdio_proxy` auto-spawns: if
/// an assertion panics before this test's own graceful [`stop_daemon`] call
/// runs, `SIGKILL` whatever pid `.codekb/daemon.pid` names so a failing run
/// never leaves a resident daemon behind (mirrors `tests/daemon.rs`'s
/// `DaemonGuard::drop`, adapted for a daemon this test process never spawned
/// directly -- `run_stdio_proxy`'s auto-spawn did).
struct AutoSpawnedDaemonGuard {
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for AutoSpawnedDaemonGuard {
    fn drop(&mut self) {
        stop_daemon(&self.dir, &self.socket);
        if let Ok(pid) = fs::read_to_string(self.dir.join(".codekb").join("daemon.pid")) {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
    }
}

/// A running `codekb serve --mcp` child process, spawned WITHOUT
/// `$CODEKB_NO_DAEMON` and with `$CODEKB_SOCKET` pointed at an isolated
/// per-test socket, so it takes the daemon-proxy path
/// (`commands::daemon::run_stdio_proxy`) rather than the direct
/// `codekb_mcp::serve_stdio` fallback `tests/mcp_stdio.rs`'s `McpChild`
/// exercises. Line-buffered access to its stdout; kills the child on drop
/// so a failing assertion never leaves an orphaned proxy process behind.
struct McpChild {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
}

impl McpChild {
    fn spawn(dir: &Path, socket: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["serve", "--mcp", "--dir"])
            .arg(dir)
            .env_remove("CODEKB_NO_DAEMON")
            .env("CODEKB_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn codekb serve --mcp");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self { child, stdout }
    }

    /// Writes one JSON-RPC message as a single newline-terminated line.
    fn send(&mut self, message: &serde_json::Value) {
        let mut stdin = self.child.stdin.as_ref().expect("child stdin");
        writeln!(stdin, "{message}").expect("write request line");
        stdin.flush().expect("flush request line");
    }

    /// Reads and parses one newline-delimited JSON-RPC response line.
    fn recv(&mut self) -> serde_json::Value {
        let mut line = String::new();
        let read = self
            .stdout
            .read_line(&mut line)
            .expect("read response line");
        assert!(read > 0, "child closed stdout before responding");
        serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("response line was not valid JSON: {err}: {line:?}"))
    }

    /// Closes stdin (the client's half of the connection) and waits for the
    /// proxy child to exit on its own, bounded by `timeout` -- pins that
    /// stdin EOF makes `run_stdio_proxy`'s byte pump shut down the daemon
    /// write half, drain, and exit promptly rather than hanging.
    fn shutdown(mut self, timeout: Duration) {
        drop(self.child.stdin.take());
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("try_wait") {
                Some(status) => {
                    assert!(status.success(), "codekb serve --mcp exited with {status}");
                    return;
                }
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                None => {
                    let _ = self.child.kill();
                    panic!(
                        "codekb serve --mcp (proxy) did not exit within {timeout:?} of stdin \
                         closing"
                    );
                }
            }
        }
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        // Best-effort: `shutdown` already reaps the happy path. This only
        // matters if a prior assertion panicked first.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// End-to-end proxy session: `initialize` is answered by the (auto-spawned)
/// daemon itself -- proven by `serverInfo.version` matching
/// [`daemon_status_version`]'s independent, direct-socket reading of the
/// same live daemon -- `knowledge_base_status` answers correctly, and
/// `run_update`/`update_job_status` (jobs stdio mode alone could never
/// service -- `tests/mcp_stdio.rs` pins the `jobs_unavailable` error there)
/// run a real update job to completion over the proxied stdio connection.
/// Closing stdin then terminates the proxy child promptly, and a final
/// `daemon stop` leaves nothing resident.
#[allow(
    clippy::too_many_lines,
    reason = "test code: one full stdio-proxy session walkthrough sharing a single daemon"
)]
#[test]
fn stdio_proxy_shares_the_daemon_and_supports_update_jobs() {
    let dir = prepared_repo("handshake");
    let socket = dir.join("codekb.sock");
    let _guard = AutoSpawnedDaemonGuard {
        dir: dir.clone(),
        socket: socket.clone(),
    };

    let mut mcp = McpChild::spawn(&dir, &socket);

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "codekb-cli-proxy-test", "version": "0.0.0" }
        }
    }));
    let initialize_response = mcp.recv();
    assert_eq!(initialize_response["jsonrpc"], "2.0");
    let reported_version = initialize_response["result"]["serverInfo"]["version"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("initialize response had no serverInfo.version: {initialize_response:?}")
        })
        .to_owned();

    // Independently confirm the live daemon's own reported version (fetched
    // over `daemon status`'s own direct socket connection, never through
    // this test's proxied stdio session) matches what `initialize` reported
    // over the proxy -- proof the daemon, not an in-process fallback,
    // answered the handshake.
    let status_version = daemon_status_version(&dir, &socket)
        .unwrap_or_else(|| panic!("`codekb daemon status` reported no version line"));
    assert_eq!(
        reported_version, status_version,
        "the daemon (not an in-process fallback) must have answered initialize"
    );

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "knowledge_base_status", "arguments": {} }
    }));
    let status_response = mcp.recv();
    let status_result = &status_response["result"];
    assert_ne!(
        status_result.get("isError"),
        Some(&serde_json::Value::Bool(true)),
        "knowledge_base_status returned a tool-level error: {status_response:?}"
    );
    let structured = &status_result["structuredContent"];
    assert!(structured.get("active_snapshot").is_some());
    assert!(structured.get("fact_counts").is_some());
    assert!(structured.get("snapshots").is_some());

    // `run_update` over the proxied stdio session: unlike the direct
    // fallback (`tests/mcp_stdio.rs`, which gets `jobs_unavailable`), the
    // daemon has a real job worker thread behind this call.
    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "run_update", "arguments": { "full": false } }
    }));
    let run_update_response = mcp.recv();
    let run_update_result = &run_update_response["result"];
    assert_ne!(
        run_update_result.get("isError"),
        Some(&serde_json::Value::Bool(true)),
        "run_update over the stdio proxy must not be jobs_unavailable: {run_update_response:?}"
    );
    let job_id = run_update_result["structuredContent"]["job_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("run_update did not return a job_id: {run_update_response:?}"));

    let poll_deadline = Instant::now() + Duration::from_secs(20);
    let mut next_id = 4;
    let final_status = loop {
        mcp.send(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": next_id,
            "method": "tools/call",
            "params": { "name": "update_job_status", "arguments": { "job_id": job_id } }
        }));
        let response = mcp.recv();
        next_id += 1;
        let result = &response["result"];
        assert_ne!(
            result.get("isError"),
            Some(&serde_json::Value::Bool(true)),
            "update_job_status returned a tool-level error: {response:?}"
        );
        let state = result["structuredContent"]["state"]
            .as_str()
            .unwrap_or_else(|| panic!("update_job_status had no state: {response:?}"))
            .to_owned();
        if state == "succeeded" || state == "failed" {
            break result["structuredContent"].clone();
        }
        assert!(
            Instant::now() < poll_deadline,
            "update job did not reach a terminal state within 20s"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        final_status["state"], "succeeded",
        "update job did not succeed: {final_status:?}"
    );
    assert!(
        final_status["summary"].as_str().is_some(),
        "a succeeded job must carry a rendered summary: {final_status:?}"
    );

    // Stdin close must terminate the proxy child promptly.
    mcp.shutdown(Duration::from_secs(10));

    // Clean up the daemon `run_stdio_proxy` auto-spawned so it does not
    // stay resident on the test machine.
    stop_daemon(&dir, &socket);
    assert!(
        wait_for_gone(&socket, Duration::from_secs(5)),
        "daemon socket {} was not removed after `daemon stop`",
        socket.display()
    );
}
