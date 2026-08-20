//! Integration smoke test for `codekb serve --mcp`: spawns the real
//! `codekb` binary as a child process against a prepared temp repository
//! (Rust disabled, no C++ configured, so `codekb update` produces an empty
//! but active snapshot -- no extraction toolchain required) and speaks the
//! minimal JSON-RPC handshake over its stdin/stdout by hand, without
//! depending on any MCP client crate.
//!
//! MCP's stdio transport is newline-delimited JSON-RPC (one message per
//! line, no `Content-Length` framing) -- confirmed against the pinned
//! `rmcp` 3.1.1's own transport implementation
//! (`rmcp::transport::io`/`async_rw`, which frames messages with
//! `tokio_util::codec::LinesCodec`-style newline splitting), matching the
//! spec.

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
use std::time::Duration;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-mcp-stdio-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn codekb(args: &[&str], dir: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

/// Prepares a temp repository with Rust disabled and no C++ configured,
/// then runs `codekb update` so it has an empty, active snapshot -- exactly
/// the fixture the task calls for: "no extraction needed: rust disabled, no
/// cxx -> empty active snapshot via update".
fn prepared_repo(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let init = codekb(&["init"], &dir);
    assert!(init.status.success(), "init failed: {init:?}");
    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n[rust]\nenabled = false\n",
    )
    .unwrap();
    let update = codekb(&["update"], &dir);
    assert!(update.status.success(), "update failed: {update:?}");
    dir
}

/// A running `codekb serve --mcp` child process, with line-buffered access
/// to its stdout. Kills the child on drop so a failing assertion never
/// leaves an orphaned server process behind.
struct McpChild {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
}

impl McpChild {
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_codekb"))
            .args(["serve", "--mcp"])
            .current_dir(dir)
            .env("CODEKB_NO_DAEMON", "1")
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
    /// server to exit on its own, bounded by `timeout`.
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
                    panic!("codekb serve --mcp did not exit within {timeout:?} of stdin closing");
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

/// The exact tool set `codekb-mcp` exposes today (`plan/codekb.md` Phase 10
/// MCP tools plus `get_context_bundle`, Phase 12's context bundle planner --
/// see `codekb_mcp`'s crate docs).
const EXPECTED_TOOL_NAMES: &[&str] = &[
    "knowledge_base_status",
    "semantic_coverage",
    "repository_overview",
    "list_build_contexts",
    "search_symbols",
    "get_symbol",
    "find_references",
    "find_callers",
    "find_callees",
    "find_implementations",
    "find_overrides",
    "find_paths",
    "change_impact",
    "explain_relation",
    "find_effects",
    "explain_effect",
    "get_context_bundle",
    // Phase B'-2 daemon-lifecycle tools: listed in stdio mode too (one
    // shared tool router), but `run_update`/`update_job_status` answer
    // `jobs_unavailable` there -- pinned below.
    "run_update",
    "update_job_status",
    "shutdown",
    // `codekb-viz`'s live-monitoring dashboard rewrite: the daemon-side
    // read API over the event ring (`codekb_mcp::state`'s docs). Listed in
    // stdio mode too (one shared tool router), and functional there too --
    // unlike `run_update`/`update_job_status`, `monitor_poll`/
    // `monitor_status` need no daemon-only job queue, just the event ring
    // every `DaemonState` (stdio or daemon) already holds.
    "monitor_poll",
    "monitor_status",
    // The dashboard's unrecorded variant of `knowledge_base_status`, so its
    // 15s `/api/status` poll never floods the event ring it displays.
    "monitor_knowledge_base_status",
];

#[test]
fn initialize_list_tools_and_call_knowledge_base_status() {
    let dir = prepared_repo("handshake");
    let mut mcp = McpChild::spawn(&dir);

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "codekb-cli-test", "version": "0.0.0" }
        }
    }));
    let initialize_response = mcp.recv();
    assert_eq!(initialize_response["jsonrpc"], "2.0");
    assert!(
        initialize_response.get("result").is_some(),
        "initialize response had no result: {initialize_response:?}"
    );

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }));
    let list_response = mcp.recv();
    assert_eq!(list_response["jsonrpc"], "2.0");
    let tools = list_response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list had no result.tools array: {list_response:?}"));
    let mut names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name is a string"))
        .collect();
    names.sort_unstable();
    let mut expected: Vec<&str> = EXPECTED_TOOL_NAMES.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);

    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "knowledge_base_status", "arguments": {} }
    }));
    let status_response = mcp.recv();
    assert_eq!(status_response["jsonrpc"], "2.0");
    let result = &status_response["result"];
    assert_ne!(
        result.get("isError"),
        Some(&serde_json::Value::Bool(true)),
        "knowledge_base_status returned a tool-level error: {status_response:?}"
    );
    let structured = &result["structuredContent"];
    assert!(structured.get("active_snapshot").is_some());
    assert!(structured.get("fact_counts").is_some());
    assert!(structured.get("snapshots").is_some());

    // stdio mode has no update-job worker thread: `run_update` must fail
    // with the documented `jobs_unavailable` tool-level error rather than
    // silently running an update inline (codekb-mcp/src/tools/daemon.rs).
    mcp.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": { "name": "run_update", "arguments": { "full": false } }
    }));
    let run_update_response = mcp.recv();
    assert_eq!(run_update_response["jsonrpc"], "2.0");
    assert_eq!(
        run_update_response["result"]["isError"],
        serde_json::Value::Bool(true),
        "run_update in stdio mode must be a tool-level error: {run_update_response:?}"
    );

    mcp.shutdown(Duration::from_secs(10));
}
