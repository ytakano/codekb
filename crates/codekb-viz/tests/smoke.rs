//! End-to-end smoke test for `codekb-viz`'s HTTP server (the live-monitoring
//! dashboard rewrite): binds a real `tiny_http` server on an OS-assigned
//! port, fetches `/` and `/api/status` over a real TCP connection, then
//! shuts the server down cleanly.
//!
//! No daemon is started for this test (that full round trip -- a real
//! daemon behind `/api/status`/`/api/backlog` -- is covered by
//! `crates/codekb-cli/tests/daemon.rs`'s CLI-level smoke test and this
//! project's own end-to-end verification of `codekb serve --viz`): with no
//! daemon reachable, `/api/status` is expected to answer `503` with an
//! `{"error": ...}` body, which this test asserts explicitly rather than
//! silently accepting whatever comes back.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use codekb_core::{Config, RepoRoot, init_repository};
use codekb_viz::BoundServer;

fn temp_repo(tag: &str) -> RepoRoot {
    let root = std::env::temp_dir().join(format!("codekb-viz-smoke-{tag}-{}", std::process::id()));
    if std::fs::remove_dir_all(&root).is_err() {
        // first run: nothing to clean up
    }
    std::fs::create_dir_all(&root).expect("create temp dir");
    init_repository(&root, &Config::default_for(tag)).expect("init repository");
    RepoRoot::discover(&root).expect("discover repository")
}

/// Sends a minimal `GET <path> HTTP/1.1` request to `127.0.0.1:<port>` and
/// returns `(status_code, body)`.
fn get(port: u16, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("write request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status_line = text.lines().next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = match text.split_once("\r\n\r\n") {
        Some((_, body)) => body.to_owned(),
        None => text,
    };
    (status, body)
}

#[test]
fn server_answers_root_and_status_then_shuts_down() {
    let repo = temp_repo("root-and-status");
    let server = Arc::new(BoundServer::bind(repo, 0).expect("bind an ephemeral port"));
    let port = server.local_port().expect("local_port");

    let run_handle = {
        let server = Arc::clone(&server);
        thread::spawn(move || server.run())
    };

    // Poll until the server accepts connections instead of a fixed sleep:
    // the background thread needs a moment to reach `incoming_requests()`.
    let mut connected = false;
    for _ in 0..50 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            connected = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        connected,
        "server never accepted a connection on port {port}"
    );

    let (root_status, root_body) = get(port, "/");
    assert_eq!(root_status, 200);
    assert!(root_body.contains("<html"), "body was: {root_body}");

    // No daemon is running behind this test, so `/api/status` must answer a
    // clear "daemon unavailable" error rather than hanging or panicking.
    let (status_code, status_body) = get(port, "/api/status");
    assert_eq!(status_code, 503, "body was: {status_body}");
    let status_json: serde_json::Value =
        serde_json::from_str(&status_body).expect("status body is valid JSON");
    assert!(status_json.get("error").is_some());

    server.shutdown();
    let result = run_handle.join().expect("server thread panicked");
    assert!(result.is_ok());
}
