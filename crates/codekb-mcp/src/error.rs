//! [`McpError`]: the error type every plain `tool_*` function in
//! [`crate::tools`] returns.
//!
//! Kept deliberately separate from `rmcp`'s own [`rmcp::ErrorData`]: the
//! `tool_*` functions this type comes from are plain, SDK-independent
//! functions (see the crate docs), so their error type must not depend on
//! `rmcp` either. [`crate::server`] is the one place an [`McpError`] is
//! translated into a `rmcp` tool-level result (almost always
//! `Ok(CallToolResult::error(..))`, per that module's docs), and into the
//! `rmcp::ErrorData` [`serve_stdio`](crate::serve_stdio) itself can fail
//! with before the protocol handshake even begins.

/// Errors produced while opening a repository's store, querying its active
/// snapshot, or serving the MCP protocol itself.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum McpError {
    /// Opening the repository's snapshot database, or reading its snapshot
    /// or build-context tables, failed.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// A `codekb-query` operation failed (an unknown norm id, an unmapped
    /// symbol, a `NotDerivable` explain-relation pair, or a lower-level
    /// store/graph/logic failure it wraps).
    #[error(transparent)]
    Query(#[from] codekb_query::QueryError),

    /// A name-or-id symbol argument did not resolve to exactly one symbol
    /// (see [`codekb_query::QueryService::resolve_symbol`]).
    #[error(transparent)]
    Resolve(#[from] codekb_query::ResolveError),

    /// The repository has no active snapshot: every tool answers from the
    /// active snapshot, so there is nothing to query yet.
    #[error("no active snapshot; run `codekb update` in this repository first")]
    NoActiveSnapshot,

    /// `find_paths`'s `min_completeness` parameter was not one of the five
    /// documented `snake_case` [`codekb_schema::CandidateCompleteness`]
    /// names.
    #[error(
        "invalid min_completeness value '{0}'; expected one of: \
         complete_within_build_context, complete_within_repository, \
         repository_local, partial, unknown"
    )]
    InvalidCandidateCompleteness(String),

    /// `get_context_bundle`'s `purpose` parameter was not one of the six
    /// documented `snake_case` [`codekb_context::ContextPurpose`] names.
    #[error(transparent)]
    InvalidContextPurpose(#[from] codekb_context::ContextPurposeParseError),

    /// [`codekb_context::plan_bundle`] failed (an unknown norm id, a store
    /// failure reading definition spans, or no active snapshot).
    #[error(transparent)]
    Context(#[from] codekb_context::ContextError),

    /// A repository's `.codekb/config.toml` could not be loaded (needed by
    /// `repository_overview`).
    #[error(transparent)]
    Core(#[from] codekb_core::CoreError),

    /// An internal counter (`repository_overview`'s or `semantic_coverage`'s
    /// per-language/per-context tallies) would have overflowed `usize`.
    #[error("an internal counter overflowed while building the tool result")]
    CountOverflow,

    /// A tool's result could not be serialized to JSON.
    ///
    /// Not expected in practice: every value this crate serializes is
    /// composed of `Serialize`-derived `codekb-query`/`codekb-schema` types
    /// or plain `serde_json::json!` literals.
    #[error("failed to serialize the tool result as JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The MCP server failed to complete its initialize handshake with the
    /// client.
    ///
    /// Boxed (rather than `#[from]`-derived directly): `ServerInitializeError`
    /// is large enough that embedding it inline would make every
    /// `Result<_, McpError>` in this crate pay for its size, even though
    /// this variant is produced in exactly one place
    /// ([`crate::serve_stdio`]'s handshake). [`crate::serve_stdio`] maps it
    /// in with `Box::new` explicitly.
    #[error(transparent)]
    Initialize(Box<rmcp::service::ServerInitializeError>),

    /// The background task driving the MCP server panicked.
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),

    /// [`crate::state::DaemonState`]'s cached-`QueryService` lock was
    /// poisoned by a previous panic while held.
    #[error("internal query-service cache lock was poisoned by a previous panic")]
    CachePoisoned,

    /// `run_update`/`update_job_status` was called against a
    /// [`crate::state::DaemonState`] opened without an
    /// [`crate::state::UpdateRunner`] (`crate::serve_stdio`'s stdio mode,
    /// which has no daemon process to run an update-job worker thread on).
    #[error(
        "update jobs are only available through the resident daemon; run `codekb daemon start`"
    )]
    JobsUnavailable,

    /// `update_job_status` was given a job id this process never submitted
    /// (or does not remember, e.g. after a daemon restart).
    #[error("unknown update job id {0}")]
    UnknownJob(u64),

    /// The update-job queue's internal lock was poisoned by a previous
    /// panic while held.
    #[error("internal update-job queue lock was poisoned by a previous panic")]
    JobLockPoisoned,

    /// `run_update` could not enqueue a job because the daemon's update-job
    /// worker thread has already exited (a bug, not a normal condition:
    /// that thread's loop only ends if its channel disconnects, which only
    /// happens if every [`crate::state::DaemonState`] handle -- including
    /// the one the accept loop itself holds -- was already dropped).
    #[error("the update-job worker thread is no longer running")]
    JobWorkerGone,

    /// Binding, unlinking, or setting permissions on the daemon's Unix
    /// domain socket failed (`crate::daemon::serve_uds`).
    #[error("daemon socket I/O failed at {path}: {source}")]
    DaemonSocketIo {
        /// The socket path the failing operation targeted.
        path: std::path::PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// Writing or removing the daemon's `.codekb/daemon.pid` file failed.
    #[error("daemon pid file I/O failed at {path}: {source}")]
    DaemonPidIo {
        /// The pid file path the failing operation targeted.
        path: std::path::PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// `crate::daemon::serve_uds` found a socket at its target path that a
    /// live daemon (something accepted the connect attempt) is already
    /// listening on.
    #[error("a daemon is already listening on {path}")]
    DaemonAlreadyRunning {
        /// The socket path a live daemon answered on.
        path: std::path::PathBuf,
    },

    /// The daemon accept loop's listener itself failed (not a single
    /// connection -- see [`crate::daemon`]'s per-connection handling, which
    /// never propagates a single client's error here).
    #[error("daemon socket accept loop failed: {0}")]
    DaemonAcceptLoop(std::io::Error),

    /// Installing the daemon's `SIGTERM`/`SIGINT` handlers failed at
    /// startup (see [`crate::daemon`]'s graceful-shutdown doc section).
    #[error("daemon could not install its signal handlers: {0}")]
    DaemonSignalHandler(std::io::Error),

    /// `opts.watch` was requested but the underlying `notify` filesystem
    /// watcher could not be created or could not start watching the
    /// repository root (see [`crate::daemon`]'s "File watching" doc
    /// section). Watching was explicitly opted into, so this fails
    /// [`crate::daemon::serve_uds`] outright rather than silently starting
    /// the daemon without it.
    #[error("daemon could not start its file watcher: {0}")]
    DaemonWatch(#[from] notify::Error),

    /// The system clock could not be read as a valid millisecond Unix
    /// timestamp: either it is set before the Unix epoch, or the
    /// millisecond count does not fit `u64` (practically unreachable --
    /// roughly 584 million years past the epoch). Used by `crate::state`'s
    /// event-recording ring buffer, both for
    /// [`crate::state::DaemonState::open_with_updater`]'s own startup
    /// timestamp (a genuine failure there) and for each recorded
    /// `crate::state::QueryEvent`'s `timestamp_ms` (where this failure is
    /// deliberately absorbed into a diagnostic counter instead -- see that
    /// module's live-monitoring docs -- since a query must never fail
    /// because of a monitoring side effect).
    #[error("system clock could not be read as a millisecond Unix timestamp")]
    ClockUnavailable,
}

impl McpError {
    /// A short, stable, `snake_case` classification of this error's kind,
    /// for the live-monitoring event ring's `outcome` field
    /// (`crate::state::build_event`) -- not meant for display to a user (see
    /// `Display`/[`std::fmt::Display`] for that), just cheap and stable
    /// enough to group/filter on in a dashboard. Matched exhaustively (no
    /// wildcard arm) so a variant added to this `#[non_exhaustive]` enum
    /// forces this classification to be updated too, rather than silently
    /// falling into a catch-all.
    #[must_use]
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Store(_) => "store_error",
            Self::Query(_) => "query_error",
            Self::Resolve(_) => "resolve_error",
            Self::NoActiveSnapshot => "no_active_snapshot",
            Self::InvalidCandidateCompleteness(_) => "invalid_candidate_completeness",
            Self::InvalidContextPurpose(_) => "invalid_context_purpose",
            Self::Context(_) => "context_error",
            Self::Core(_) => "core_error",
            Self::CountOverflow => "count_overflow",
            Self::Json(_) => "json_error",
            Self::Initialize(_) => "initialize_error",
            Self::Join(_) => "join_error",
            Self::CachePoisoned => "cache_poisoned",
            Self::JobsUnavailable => "jobs_unavailable",
            Self::UnknownJob(_) => "unknown_job",
            Self::JobLockPoisoned => "job_lock_poisoned",
            Self::JobWorkerGone => "job_worker_gone",
            Self::DaemonSocketIo { .. } => "daemon_socket_io",
            Self::DaemonPidIo { .. } => "daemon_pid_io",
            Self::DaemonAlreadyRunning { .. } => "daemon_already_running",
            Self::DaemonAcceptLoop(_) => "daemon_accept_loop",
            Self::DaemonSignalHandler(_) => "daemon_signal_handler",
            Self::DaemonWatch(_) => "daemon_watch",
            Self::ClockUnavailable => "clock_unavailable",
        }
    }
}
