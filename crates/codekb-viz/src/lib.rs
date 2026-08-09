//! Phase 14 visualization: a small HTTP/JSON API plus one embedded static
//! frontend page, both wired up as `codekb serve --viz`
//! (`plan/codekb.md` Phase 14: "Expose the semantic model to humans through
//! query-driven views").
//!
//! # Security boundary
//!
//! [`serve`] binds `127.0.0.1` only. This is a localhost developer tool
//! with no authentication, session, or transport security of its own;
//! exposing its port beyond localhost (a reverse proxy, a container port
//! mapping to `0.0.0.0`, an SSH tunnel opened to the wrong audience, ...) is
//! the operator's responsibility and outside this crate's scope.
//!
//! # Snapshots are re-read on every request
//!
//! Exactly like `codekb-mcp` (see its module docs): every request opens a
//! fresh [`codekb_store::Store`] handle and resolves whatever snapshot it
//! needs (usually the active one; `/api/diff` takes two explicit snapshot
//! ids) at request time. A concurrent `codekb update` that activates a new
//! snapshot while this server is running is picked up by the very next
//! request; nothing here caches a snapshot handle across requests.
//!
//! # Layout
//!
//! * [`crate::routes`] -- the `/api/*` JSON route handlers, dispatched by
//!   [`crate::routes::handle`], which never touches the network and is this
//!   crate's main unit-test surface.
//! * [`crate::neighborhood`] / [`crate::diff`] -- the two routes complex
//!   enough to own a module (the combined callers+callees graph, and the
//!   snapshot semantic diff).
//! * [`crate::evidence`] -- the per-snapshot call-site index
//!   [`crate::neighborhood`] uses to attach an evidence id and an
//!   unresolved-call-site flag to rendered graph edges/nodes.
//! * [`crate::query_string`] -- the hand-rolled URL path/query parsing this
//!   crate needs (see its module docs for why no URL crate is a
//!   dependency).
//! * [`crate::frontend`] -- the embedded `GET /` page.

mod diff;
mod error;
mod evidence;
mod frontend;
mod neighborhood;
mod query_string;
mod routes;
mod support;

#[cfg(test)]
mod tests;

pub use error::VizError;

use std::sync::Arc;

use codekb_core::RepoRoot;
use codekb_store::Store;

/// Default port `codekb serve --viz` binds when `--port` is not given
/// (`plan/codekb.md` Phase 14).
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
    repo: RepoRoot,
}

impl BoundServer {
    /// Binds to `127.0.0.1:<port>` (see this crate's security-boundary
    /// docs for why not wider).
    ///
    /// # Errors
    ///
    /// Returns [`VizError::Bind`] if the port cannot be bound.
    pub fn bind(repo: RepoRoot, port: u16) -> Result<Self, VizError> {
        let addr = format!("127.0.0.1:{port}");
        let server = tiny_http::Server::http(&addr).map_err(|source| VizError::Bind {
            addr: addr.clone(),
            source,
        })?;
        Ok(Self { server, repo })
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
    /// process exits).
    ///
    /// # Errors
    ///
    /// Currently never returns `Err`; the `Result` return type is kept so
    /// this signature can absorb a future fallible step (and to match
    /// [`serve`]'s) without becoming a breaking change.
    pub fn run(&self) -> Result<(), VizError> {
        for request in self.server.incoming_requests() {
            handle_one(request, &self.repo);
        }
        Ok(())
    }
}

/// Runs `codekb serve --viz [--port <port>]`: binds `127.0.0.1:<port>` and
/// serves the visualization API and frontend until the process is killed.
///
/// # Errors
///
/// Returns [`VizError::Bind`] if `port` cannot be bound.
pub fn serve(repo: RepoRoot, port: u16) -> Result<(), VizError> {
    BoundServer::bind(repo, port)?.run()
}

/// Answers one `tiny_http` request: the embedded frontend at `GET /`, or a
/// fresh [`Store`] handle plus [`routes::handle`] for everything else.
fn handle_one(request: tiny_http::Request, repo: &RepoRoot) {
    let raw_url = request.url().to_owned();
    let (path, query) = query_string::split_path_and_query(&raw_url);

    let (status, body, content_type) = if path == "/" {
        (
            200,
            frontend::INDEX_HTML.to_owned(),
            "text/html; charset=utf-8",
        )
    } else {
        match Store::open(&repo.db_path()) {
            Ok(store) => {
                let store = Arc::new(store);
                let (status, body) = routes::handle(path, query, &store);
                (status, body, "application/json")
            }
            Err(err) => {
                let body = serde_json::json!({
                    "error": format!("failed to open the snapshot database: {err}")
                })
                .to_string();
                (500, body, "application/json")
            }
        }
    };
    respond(request, status, body, content_type);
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
