//! [`VizError`]: errors from binding or running the visualization server
//! (`plan/codekb.md` Phase 14: "Visualization").
//!
//! Per-request failures (a bad query parameter, an unknown symbol, a
//! `codekb-query`/`codekb-store` failure while answering one HTTP request)
//! never appear here: [`crate::routes::handle`] turns every one of those
//! into a JSON error body with an HTTP status code instead, exactly the way
//! `codekb-mcp` turns every `codekb_query::QueryError` into a tool-level
//! error rather than a protocol failure (see its `server` module docs) --
//! one bad request must never take the whole server down. This type covers
//! only the failures that prevent the server from starting at all.

use std::error::Error as StdError;

use thiserror::Error;

/// Errors from [`crate::serve`] / [`crate::BoundServer`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum VizError {
    /// The requested address could not be bound.
    #[error("failed to bind {addr}: {source}")]
    Bind {
        /// The address that could not be bound.
        addr: String,
        /// The underlying bind failure, as reported by `tiny_http`.
        source: Box<dyn StdError + Send + Sync + 'static>,
    },

    /// [`crate::BoundServer::local_port`] was asked for a bound address that
    /// is not an IP socket. Never produced in practice: [`crate::BoundServer::bind`]
    /// only ever asks `tiny_http` to bind an IP address.
    #[error("the server's bound address is not an IP socket")]
    LocalAddr,

    /// The current-thread Tokio runtime this crate drives its daemon calls
    /// on (`crate::daemon_link::DaemonLink`'s synchronous routes, and the
    /// background SSE poll loop) could not be built.
    #[error("failed to start the daemon-link async runtime: {0}")]
    Runtime(std::io::Error),
}
