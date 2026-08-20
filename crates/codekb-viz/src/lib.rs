//! Live-monitoring dashboard for coding-agent queries against the resident
//! daemon (user-directed pivot away from this crate's earlier query-UI
//! incarnation): a real-time feed of every MCP tool call the daemon answers,
//! plus an investigation-chain view linking queries whose inputs came from
//! an earlier result. Wired up as `codekb serve --viz`.
//!
//! # Data path: the daemon only, never a `Store` directly
//!
//! Unlike this crate's previous incarnation (which opened a fresh
//! `codekb_store::Store` handle per request), every route here answers
//! through `crate::daemon_link::MonitorSource` -- the resident daemon's
//! `monitor_poll`/`monitor_status`/`knowledge_base_status` MCP tools over
//! Unix-domain-socket (`codekb_mcp::client::DaemonClient`). `codekb serve
//! --viz` ensures a daemon is running before this crate's `serve` is ever
//! called (`codekb-cli`'s `commands::daemon::ensure_viz_daemon`, the same
//! auto-spawn/version-handshake machinery `codekb query` uses) -- see that
//! function's doc comment for why the *initial* ensure-and-spawn step lives
//! in `codekb-cli` rather than here (this crate cannot depend on
//! `codekb-cli` without a cycle, since `codekb-cli` depends on this crate).
//! If the daemon later disappears mid-session, this crate's own long-poll
//! loop (`crate::stream::spawn_poll_loop`) only *reconnects* -- it does
//! not spawn a new daemon process itself -- see that module's doc comment.
//!
//! # Security boundary
//!
//! [`serve`] binds `127.0.0.1` only, same as this crate's previous
//! incarnation: a localhost developer tool with no authentication, session,
//! or transport security of its own.
//!
//! # Layout
//!
//! * `crate::daemon_link` -- `MonitorSource`, this crate's one seam onto the
//!   daemon (implemented by `DaemonLink` in production, faked in tests).
//! * `crate::routes` -- `/api/status` and `/api/backlog`'s JSON handlers,
//!   dispatched by `crate::routes::handle`, which never touches the network
//!   and is this crate's main route-shape test surface.
//! * `crate::stream` -- `/api/stream`'s Server-Sent Events fan-out: the
//!   background poll-loop thread and the per-client `StreamRegistry`.
//! * `crate::query_string` -- the hand-rolled URL path/query parsing this
//!   crate needs (unchanged from the previous incarnation).
//! * `crate::frontend` -- the embedded `GET /` dashboard page.

mod daemon_link;
mod error;
mod frontend;
mod query_string;
mod routes;
mod stream;
mod support;

pub use error::VizError;

use std::sync::Arc;

use codekb_core::RepoRoot;

use daemon_link::{DaemonLink, MonitorSource};
use stream::StreamRegistry;

/// Default port `codekb serve --viz` binds when `--port` is not given.
pub const DEFAULT_PORT: u16 = 7911;

/// A codekb visualization server bound to one TCP port, not yet accepting
/// requests until [`BoundServer::run`] is called.
///
/// Split out from [`serve`] so tests can learn the actual bound port
/// (useful when binding port `0`, letting the OS pick one) and shut the
/// server down cleanly from another thread via [`BoundServer::shutdown`] --
/// [`tiny_http::Server::incoming_requests`] otherwise blocks forever.
pub struct BoundServer {
    server: tiny_http::Server,
    monitor_source: Arc<dyn MonitorSource>,
    registry: Arc<StreamRegistry>,
}

impl BoundServer {
    /// Binds to `127.0.0.1:<port>` (see this crate's security-boundary
    /// docs for why not wider) and starts the background daemon long-poll
    /// loop (`stream::spawn_poll_loop`) that feeds `/api/stream`.
    ///
    /// # Errors
    ///
    /// Returns [`VizError::Bind`] if the port cannot be bound, or
    /// [`VizError::Runtime`] if the daemon-link's async runtime cannot be
    /// built.
    pub fn bind(repo: RepoRoot, port: u16) -> Result<Self, VizError> {
        let addr = format!("127.0.0.1:{port}");
        let server = tiny_http::Server::http(&addr).map_err(|source| VizError::Bind {
            addr: addr.clone(),
            source,
        })?;
        let monitor_source: Arc<dyn MonitorSource> = Arc::new(DaemonLink::new(&repo)?);
        let registry = Arc::new(StreamRegistry::new());
        stream::spawn_poll_loop(repo, Arc::clone(&registry));
        Ok(Self {
            server,
            monitor_source,
            registry,
        })
    }

    /// The server's actual bound TCP port (differs from the port requested
    /// in [`BoundServer::bind`] only when that was `0`, letting the OS pick
    /// one).
    ///
    /// # Errors
    ///
    /// Returns [`VizError::LocalAddr`] if the bound address is not an IP
    /// socket; never the case for a server built by [`BoundServer::bind`],
    /// which only ever asks for one.
    pub fn local_port(&self) -> Result<u16, VizError> {
        self.server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or(VizError::LocalAddr)
    }

    /// Unblocks a concurrent call to [`BoundServer::run`], which then
    /// returns `Ok(())` once its current request (if any) finishes.
    pub fn shutdown(&self) {
        self.server.unblock();
    }

    /// Serves requests until [`BoundServer::shutdown`] is called (or the
    /// process exits). Each accepted connection is handled on its own OS
    /// thread (`tiny_http` is synchronous): a `/api/stream` connection stays
    /// open for as long as the browser tab does, and would otherwise stall
    /// every other request behind it.
    ///
    /// # Errors
    ///
    /// Currently never returns `Err`; the `Result` return type is kept so
    /// this signature can absorb a future fallible step without becoming a
    /// breaking change.
    pub fn run(&self) -> Result<(), VizError> {
        for request in self.server.incoming_requests() {
            let monitor_source = Arc::clone(&self.monitor_source);
            let registry = Arc::clone(&self.registry);
            std::thread::spawn(move || handle_one(request, &monitor_source, &registry));
        }
        Ok(())
    }
}

/// Runs `codekb serve --viz [--port <port>]`: binds `127.0.0.1:<port>` and
/// serves the dashboard until the process is killed.
///
/// # Errors
///
/// Returns [`VizError::Bind`]/[`VizError::Runtime`] as documented on
/// [`BoundServer::bind`].
pub fn serve(repo: RepoRoot, port: u16) -> Result<(), VizError> {
    BoundServer::bind(repo, port)?.run()
}

/// Answers one `tiny_http` request: the embedded dashboard at `GET /`, the
/// SSE stream at `GET /api/stream`, or [`routes::handle`] for everything
/// else.
fn handle_one(
    request: tiny_http::Request,
    monitor_source: &Arc<dyn MonitorSource>,
    registry: &Arc<StreamRegistry>,
) {
    let raw_url = request.url().to_owned();
    let (path, query) = query_string::split_path_and_query(&raw_url);

    if path == "/" {
        respond(
            request,
            200,
            frontend::INDEX_HTML.to_owned(),
            "text/html; charset=utf-8",
        );
        return;
    }
    if path == "/api/stream" {
        let pairs = query_string::parse_query(query);
        stream::handle_sse(request, &pairs, registry);
        return;
    }

    let pairs = query_string::parse_query(query);
    let (status, body) = routes::handle(path, &pairs, monitor_source.as_ref());
    respond(request, status, body, "application/json");
}

/// Sends `body` back to `request` with `status` and `content_type`.
///
/// A response that fails mid-write (client disconnected, broken pipe) is a
/// normal condition for a long-running network server, not a bug in this
/// crate's request handling: printing it to stderr keeps the failure
/// visible (never silent, per this project's hardening rules) while letting
/// the request loop keep serving the next client, exactly how any other
/// production HTTP server treats a client that abandoned its response.
fn respond(request: tiny_http::Request, status: u16, body: String, content_type: &str) {
    let Ok(header) =
        tiny_http::Header::from_bytes(b"Content-Type".as_slice(), content_type.as_bytes())
    else {
        eprintln!("codekb-viz: failed to build a Content-Type header for {content_type:?}");
        return;
    };
    let response = tiny_http::Response::from_string(body)
        .with_status_code(status)
        .with_header(header);
    if let Err(err) = request.respond(response) {
        eprintln!("codekb-viz: failed to send a response: {err}");
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use codekb_core::{Config, RepoRoot, init_repository};

    use crate::BoundServer;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root =
            std::env::temp_dir().join(format!("codekb-viz-lib-{tag}-{}", std::process::id()));
        if std::fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        std::fs::create_dir_all(&root).expect("create temp dir");
        init_repository(&root, &Config::default_for(tag)).expect("init repository");
        RepoRoot::discover(&root).expect("discover repository")
    }

    fn connect_when_ready(port: u16) -> TcpStream {
        for _ in 0..50 {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)) {
                return stream;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("server never accepted a connection on port {port}");
    }

    /// Regression test for the buffered-SSE defect: the `/api/stream`
    /// response head and every broadcast chunk must reach the client
    /// promptly (flushed per chunk), not once ~1KiB has accumulated behind
    /// `tiny_http`'s connection `BufWriter` -- with only 14-byte keepalives
    /// every 15s, the old `Request::respond`-based implementation kept the
    /// browser's `EventSource` stuck in "connecting" for ~18 minutes (see
    /// `crate::stream::SSE_RESPONSE_HEAD`'s doc comment).
    #[test]
    fn sse_stream_flushes_head_and_events_immediately() {
        let repo = temp_repo("sse-flush");
        let server = Arc::new(BoundServer::bind(repo, 0).expect("bind an ephemeral port"));
        let port = server.local_port().expect("local_port");
        let registry = Arc::clone(&server.registry);
        {
            let server = Arc::clone(&server);
            std::thread::spawn(move || server.run());
        }

        let mut stream = connect_when_ready(port);
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set read timeout");
        stream
            .write_all(
                b"GET /api/stream?cursor=0 HTTP/1.1\r\n\
                  Host: 127.0.0.1\r\n\
                  Accept: text/event-stream\r\n\r\n",
            )
            .expect("write request");

        // The handler registers the client on its own thread; a broadcast
        // before that registration lands is a no-op, so keep nudging until
        // the event shows up (bounded by the deadline).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            registry.broadcast_all("data: ping\n\n");
            if let Ok(n) = stream.read(&mut buf) {
                received.extend_from_slice(&buf[..n]);
            }
            let text = String::from_utf8_lossy(&received);
            if text.contains("data: ping") {
                assert!(text.starts_with("HTTP/1.1 200 OK"), "response was: {text}");
                assert!(text.contains("text/event-stream"), "response was: {text}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no flushed SSE data within the deadline; got: {text}"
            );
        }
        server.shutdown();
    }
}
