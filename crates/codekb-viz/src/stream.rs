//! `GET /api/stream`: Server-Sent Events fan-out of the daemon's live-
//! monitoring event ring to every connected dashboard tab.
//!
//! One dedicated background thread ([`spawn_poll_loop`]) owns a persistent
//! `codekb_mcp::client::DaemonClient` long-poll loop against `monitor_poll`
//! and fans newly-received events out to every currently registered SSE
//! client ([`StreamRegistry`]) via a plain [`std::sync::mpsc`] channel per
//! client. `tiny_http` is synchronous, so each accepted `/api/stream`
//! connection is served on its own OS thread for as long as the browser tab
//! stays open (`crate::lib`'s per-request thread spawn) -- fine for a local,
//! single-user dashboard; concurrent clients are capped at
//! [`MAX_SSE_CLIENTS`], rejecting anything beyond with `503`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use codekb_core::RepoRoot;
use codekb_mcp::client::DaemonClient;
use serde_json::{Map, Value, json};

use crate::query_string::query_param;

/// Concurrent `/api/stream` connections this server accepts; a request
/// beyond this cap is rejected with `503` rather than queued or dropped
/// silently.
const MAX_SSE_CLIENTS: usize = 8;

/// `monitor_poll`'s long-poll timeout the background poll loop uses --
/// comfortably under the daemon's own 30s hard cap
/// (`codekb_mcp::params::MonitorPollParams`), leaving headroom for one round
/// trip.
const POLL_TIMEOUT_MS: u64 = 20_000;

/// How long the poll loop waits before retrying after losing (or failing to
/// establish) its daemon connection.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

/// How long an SSE client's [`SseBody::read`] waits for a new chunk before
/// emitting a `: keepalive` comment, so intermediary proxies/browsers do not
/// time the connection out.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

const KEEPALIVE_CHUNK: &str = ": keepalive\n\n";

/// One registered SSE client: its own resume cursor (advanced as events are
/// delivered to it) and the channel its [`SseBody`] reads from.
struct ClientSlot {
    id: u64,
    cursor: u64,
    sender: mpsc::Sender<String>,
}

/// Shared fan-out registry for every connected `/api/stream` client. Held
/// behind an `Arc` by [`crate::BoundServer`], the background poll loop, and
/// every SSE connection's own thread.
pub(crate) struct StreamRegistry {
    clients: Mutex<Vec<ClientSlot>>,
    next_id: AtomicU64,
}

impl StreamRegistry {
    pub(crate) fn new() -> Self {
        Self {
            clients: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Registers a new client resuming from `cursor`. Returns `None` (the
    /// caller answers `503`) if [`MAX_SSE_CLIENTS`] are already registered,
    /// or if the registry's lock is poisoned (treated the same as "at
    /// capacity" -- there is no safe way to register into a lock a previous
    /// panic left inconsistent).
    pub(crate) fn register(&self, cursor: u64) -> Option<(u64, mpsc::Receiver<String>)> {
        let mut guard = self.clients.lock().ok()?;
        if guard.len() >= MAX_SSE_CLIENTS {
            return None;
        }
        let (sender, receiver) = mpsc::channel();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        guard.push(ClientSlot { id, cursor, sender });
        Some((id, receiver))
    }

    /// Removes a client (its SSE connection ended -- the browser tab closed,
    /// or the write to it failed). A poisoned lock is a no-op here: the
    /// entry is already unreachable through a healthy registry, and the
    /// dead sender will simply fail every future send, pruning itself via
    /// [`StreamRegistry::broadcast_event`]/[`StreamRegistry::broadcast_all`].
    pub(crate) fn unregister(&self, id: u64) {
        if let Ok(mut guard) = self.clients.lock() {
            guard.retain(|client| client.id != id);
        }
    }

    /// The lowest cursor among every registered client, or `None` if there
    /// are none -- the background poll loop's next `monitor_poll` cursor.
    pub(crate) fn min_cursor(&self) -> Option<u64> {
        let guard = self.clients.lock().ok()?;
        guard.iter().map(|client| client.cursor).min()
    }

    /// Delivers `sse_chunk` (an already-rendered `"data: ...\n\n"` block for
    /// the event at `seq`) to every client whose cursor is at or before
    /// `seq`, advancing that client's cursor past it. A client whose sender
    /// has disconnected (its SSE thread already returned) is pruned here
    /// rather than left to accumulate.
    pub(crate) fn broadcast_event(&self, seq: u64, sse_chunk: &str) {
        if let Ok(mut guard) = self.clients.lock() {
            guard.retain_mut(|client| {
                if client.cursor > seq {
                    return true;
                }
                if client.sender.send(sse_chunk.to_owned()).is_err() {
                    return false;
                }
                client.cursor = seq.saturating_add(1);
                true
            });
        }
    }

    /// Delivers `sse_chunk` to every registered client regardless of
    /// cursor (keepalive comments, the synthetic `daemon-restarted` event).
    pub(crate) fn broadcast_all(&self, sse_chunk: &str) {
        if let Ok(mut guard) = self.clients.lock() {
            guard.retain(|client| client.sender.send(sse_chunk.to_owned()).is_ok());
        }
    }

    #[cfg(test)]
    pub(crate) fn client_count(&self) -> usize {
        self.clients.lock().map_or(0, |guard| guard.len())
    }
}

/// Spawns the background thread that owns the daemon long-poll loop for the
/// lifetime of the viz process (this module's doc comment).
pub(crate) fn spawn_poll_loop(repo: RepoRoot, registry: Arc<StreamRegistry>) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                eprintln!("codekb-viz: failed to start the stream poll loop's runtime: {err}");
                return;
            }
        };
        runtime.block_on(poll_loop(repo, registry));
    });
}

/// Renders the synthetic event the dashboard shows when the daemon
/// connection was lost and then re-established -- not a real
/// `codekb_mcp::state::QueryEvent` (it never went through the daemon's own
/// ring), just a same-shaped SSE data chunk the frontend recognizes by
/// `tool: "daemon-restarted"`.
fn daemon_restarted_chunk() -> String {
    format!(
        "data: {}\n\n",
        json!({ "tool": "daemon-restarted", "outcome": "ok" })
    )
}

/// The background poll loop body: connect, long-poll `monitor_poll` in a
/// loop broadcasting whatever comes back, and on any connection loss, wait
/// [`RECONNECT_BACKOFF`] and try again -- forever, for the life of the viz
/// process. Emits a synthetic `daemon-restarted` event on every reconnect
/// that follows at least one previously successful connection (a genuine
/// restart/disconnect, not merely "the daemon was not up yet at startup").
async fn poll_loop(repo: RepoRoot, registry: Arc<StreamRegistry>) {
    let socket_path = repo.daemon_socket_path();
    let mut cursor_hint = 0u64;
    let mut ever_connected = false;
    loop {
        if let Ok(client) = DaemonClient::connect(&socket_path).await {
            ever_connected = true;
            run_until_disconnected(&client, &registry, &mut cursor_hint).await;
            if let Err(_close_err) = client.close().await {
                // Best effort: the connection is already unusable by the
                // time we get here (that's why the inner loop returned).
            }
        }
        if ever_connected {
            registry.broadcast_all(&daemon_restarted_chunk());
        }
        tokio::time::sleep(RECONNECT_BACKOFF).await;
    }
}

/// Repeatedly calls `monitor_poll` and broadcasts its events until the call
/// itself fails (connection lost), updating `cursor_hint` to
/// `next_cursor` on every successful poll so the outer loop's next
/// reconnect resumes from the right place even with zero clients attached.
async fn run_until_disconnected(
    client: &DaemonClient,
    registry: &Arc<StreamRegistry>,
    cursor_hint: &mut u64,
) {
    loop {
        let cursor = registry.min_cursor().unwrap_or(*cursor_hint);
        let mut arguments = Map::new();
        arguments.insert("cursor".to_owned(), json!(cursor));
        arguments.insert("timeout_ms".to_owned(), json!(POLL_TIMEOUT_MS));
        let Ok(value) = client.call_tool("monitor_poll", Some(arguments)).await else {
            return;
        };
        if let Some(events) = value.get("events").and_then(Value::as_array) {
            for event in events {
                if let Some(seq) = event.get("seq").and_then(Value::as_u64) {
                    registry.broadcast_event(seq, &format!("data: {event}\n\n"));
                }
            }
        }
        if let Some(next_cursor) = value.get("next_cursor").and_then(Value::as_u64) {
            *cursor_hint = next_cursor;
        }
    }
}

/// The hand-written response head [`handle_sse`] sends before streaming.
///
/// Written raw through [`tiny_http::Request::into_writer`] instead of
/// [`tiny_http::Request::respond`]: `respond` buffers the whole response
/// behind the connection's 1KiB `BufWriter` and only flushes once the body
/// reader reaches EOF -- i.e. once the stream *ends* -- so neither the
/// headers nor any event would reach the browser until ~1KiB accumulated
/// (an 18-minute stall at one 14-byte keepalive per 15s). Streaming needs a
/// flush after every chunk, which only the raw writer allows. The body is
/// close-delimited (`Connection: close`, no `Content-Length`), which is
/// valid HTTP/1.1 and exactly how an SSE stream terminates anyway.
const SSE_RESPONSE_HEAD: &str = "HTTP/1.1 200 OK\r\n\
    Content-Type: text/event-stream\r\n\
    Cache-Control: no-cache\r\n\
    Connection: close\r\n\
    \r\n";

/// Serves one accepted `GET /api/stream[?cursor=N]` request: registers a new
/// SSE client (or answers `503` if [`MAX_SSE_CLIENTS`] is already reached),
/// then blocks this request's own thread streaming chunks until the client
/// disconnects (this module's doc comment on per-connection threads).
///
/// Each chunk (and the response head itself) is flushed as soon as it is
/// written -- see [`SSE_RESPONSE_HEAD`] for why this bypasses
/// `tiny_http::Request::respond` entirely. A failed write or flush means the
/// browser is gone; the loop ends and the client is unregistered, so a dead
/// tab's slot is reclaimed within one [`KEEPALIVE_INTERVAL`] rather than
/// lingering against [`MAX_SSE_CLIENTS`].
pub(crate) fn handle_sse(
    request: tiny_http::Request,
    pairs: &[(String, String)],
    registry: &Arc<StreamRegistry>,
) {
    let cursor = query_param(pairs, "cursor")
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0);
    let Some((id, receiver)) = registry.register(cursor) else {
        respond_capacity_reached(request);
        return;
    };

    let mut writer = request.into_writer();
    let outcome = stream_to_client(writer.as_mut(), &receiver);
    if let Err(err) = outcome {
        // A client that closed its tab mid-stream is a normal condition for
        // a long-lived SSE endpoint, not a bug; keep it visible on stderr
        // (never silent) and reclaim the slot below.
        eprintln!("codekb-viz: SSE stream ended with an error: {err}");
    }
    registry.unregister(id);
}

/// The blocking per-client stream loop: response head first, then every
/// chunk from `receiver` (or a keepalive comment after
/// [`KEEPALIVE_INTERVAL`] of silence), each flushed immediately. Returns
/// `Ok(())` when the sender side is gone (the registry pruned this client),
/// `Err` when a write or flush fails (the browser disconnected).
fn stream_to_client(
    writer: &mut dyn std::io::Write,
    receiver: &mpsc::Receiver<String>,
) -> Result<(), std::io::Error> {
    writer.write_all(SSE_RESPONSE_HEAD.as_bytes())?;
    writer.flush()?;
    loop {
        match receiver.recv_timeout(KEEPALIVE_INTERVAL) {
            Ok(chunk) => {
                writer.write_all(chunk.as_bytes())?;
                writer.flush()?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                writer.write_all(KEEPALIVE_CHUNK.as_bytes())?;
                writer.flush()?;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn respond_capacity_reached(request: tiny_http::Request) {
    let body = serde_json::json!({
        "error": format!("too many concurrent /api/stream clients (max {MAX_SSE_CLIENTS})")
    })
    .to_string();
    let response = tiny_http::Response::from_string(body).with_status_code(503);
    if let Err(err) = request.respond(response) {
        eprintln!("codekb-viz: failed to send a 503 stream-capacity response: {err}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::StreamRegistry;

    #[test]
    fn registers_up_to_the_cap_then_rejects() {
        let registry = StreamRegistry::new();
        let mut receivers = Vec::new();
        for _ in 0..super::MAX_SSE_CLIENTS {
            let (_id, receiver) = registry.register(0).expect("register within cap");
            receivers.push(receiver);
        }
        assert_eq!(registry.client_count(), super::MAX_SSE_CLIENTS);
        assert!(
            registry.register(0).is_none(),
            "registering beyond the cap must fail"
        );
    }

    #[test]
    fn broadcast_event_only_reaches_clients_at_or_behind_the_cursor() {
        let registry = StreamRegistry::new();
        let (early_id, early_rx) = registry.register(0).unwrap();
        let (late_id, late_rx) = registry.register(10).unwrap();

        registry.broadcast_event(5, "data: five\n\n");
        assert_eq!(early_rx.try_recv().as_deref(), Ok("data: five\n\n"));
        assert!(late_rx.try_recv().is_err(), "cursor 10 must not see seq 5");

        registry.broadcast_event(10, "data: ten\n\n");
        assert_eq!(late_rx.try_recv().as_deref(), Ok("data: ten\n\n"));

        registry.unregister(early_id);
        registry.unregister(late_id);
        assert_eq!(registry.client_count(), 0);
    }

    #[test]
    fn broadcast_all_reaches_every_client_regardless_of_cursor() {
        let registry = StreamRegistry::new();
        let (_id_a, rx_a) = registry.register(1_000).unwrap();
        let (_id_b, rx_b) = registry.register(0).unwrap();

        registry.broadcast_all("data: restart\n\n");
        assert_eq!(rx_a.try_recv().as_deref(), Ok("data: restart\n\n"));
        assert_eq!(rx_b.try_recv().as_deref(), Ok("data: restart\n\n"));
    }

    #[test]
    fn a_dropped_receiver_is_pruned_on_the_next_broadcast() {
        let registry = StreamRegistry::new();
        let (_id, receiver) = registry.register(0).unwrap();
        drop(receiver);

        registry.broadcast_event(0, "data: x\n\n");
        assert_eq!(
            registry.client_count(),
            0,
            "a client whose receiver was dropped must be pruned, not linger"
        );
    }

    #[test]
    fn min_cursor_is_none_when_no_clients_are_registered() {
        let registry = StreamRegistry::new();
        assert_eq!(registry.min_cursor(), None);
    }
}
