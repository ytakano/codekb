//! The `codekb` CLI's error type.
//!
//! Every fallible operation in this binary returns [`CliError`]. `main`
//! never unwinds on a domain error: it prints `CliError`'s `Display` (and,
//! per the error's `source()` chain, one `caused by:` line per cause) and
//! exits with a non-zero status instead.

use std::path::PathBuf;

/// Errors produced by the `codekb` CLI.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// A `codekb-core` operation failed (repository discovery, config
    /// load/save, `init_repository`).
    #[error(transparent)]
    Core(#[from] codekb_core::CoreError),

    /// A `codekb-store` operation failed (opening the snapshot database,
    /// snapshot lifecycle transitions, build-context/file interning).
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// Loading or normalizing `compile_commands.json` failed.
    #[error(transparent)]
    CxxDiscovery(#[from] codekb_build_cxx::CompileCommandsError),

    /// Running `codekb-clang-driver` failed at the process/protocol level
    /// (it could not be spawned, its output violated the wire protocol, or
    /// it timed out). A driver session that completed but reported a
    /// translation-unit parse/compile failure is *not* this variant --
    /// that is recorded as a failed extractor run instead (see
    /// `commands::update::extract_cxx`).
    #[error(transparent)]
    ExtractCxx(#[from] codekb_extract_cxx::ExtractCxxError),

    /// Probing the Rust toolchain or discovering Cargo build contexts
    /// failed.
    #[error(transparent)]
    RustDiscovery(#[from] codekb_build_rust::RustDiscoveryError),

    /// Running `codekb-ra-worker` failed at the process/protocol level (it
    /// could not be spawned, its output violated the wire protocol, or it
    /// timed out). A worker session that completed but reported a crate
    /// instance's own extraction failure is *not* this variant -- that is
    /// recorded as a failed extractor run instead (see
    /// `commands::update::extract_rust`).
    #[error(transparent)]
    ExtractRust(#[from] codekb_extract_rust::ExtractRustError),

    /// A [`codekb_build_rust::RustBuildContext`] could not be serialized to
    /// its JSON storage payload.
    #[error("failed to serialize a Rust build context: {0}")]
    RustContextPayload(#[from] serde_json::Error),

    /// Phase 5 normalization failed (reading session facts, or writing
    /// normalization output, from `codekb-normalize::normalize_snapshot`).
    #[error(transparent)]
    Normalize(#[from] codekb_normalize::NormalizeError),

    /// Loading a configured SCIP index or importing its facts failed.
    #[error(transparent)]
    Scip(#[from] codekb_scip::ScipError),

    /// Phase 6 semantic validation itself failed to run (reading a
    /// snapshot's fact tables, or a metric counter overflow) --
    /// distinct from [`CliError::ValidationFailed`], which is validation
    /// running to completion and reporting a violation.
    #[error(transparent)]
    Validate(#[from] codekb_validate::ValidateError),

    /// Phase 6 semantic validation ran to completion during `codekb
    /// update`'s `Validating` stage and found at least one invariant
    /// violation: the plan's "an incomplete snapshot is never queryable as
    /// active" release-gate spirit (plan/codekb.md Phase 1 acceptance
    /// criterion, restated as a Phase 6 release gate), enforced here by
    /// failing the update outright instead of activating an
    /// internally-inconsistent snapshot.
    #[error("semantic validation found {count} violation(s): {details}")]
    ValidationFailed {
        /// Total number of violations found.
        count: usize,
        /// The rule id and detail string of up to the first few violations
        /// found, so the failure is diagnosable from the error message alone
        /// rather than requiring a re-run with a debugger attached (see
        /// `commands::update::summarize_violations`).
        details: String,
    },

    /// A SCIP build context's identity payload could not be serialized to
    /// JSON.
    ///
    /// A separate variant from [`CliError::RustContextPayload`] since both
    /// wrap `serde_json::Error` and `#[from]` cannot be implemented twice
    /// for the same source type.
    #[error("failed to serialize a SCIP build context payload: {0}")]
    ScipContextPayload(serde_json::Error),

    /// A Rust extractor shard's `active_cfgs`/failure diagnostics object
    /// could not be serialized to JSON.
    ///
    /// A separate variant from [`CliError::RustContextPayload`] since both
    /// wrap `serde_json::Error` and `#[from]` cannot be implemented twice
    /// for the same source type.
    #[error("failed to serialize a Rust extractor run's diagnostics: {0}")]
    RustDiagnosticsPayload(serde_json::Error),

    /// `path` (given via `--dir`, or the current directory) could not be
    /// resolved to an absolute path.
    #[error("failed to resolve {path} to an absolute path")]
    ResolveDir {
        /// The path that could not be resolved.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// A repository-relative configuration path (`cxx.compile_commands` or
    /// `rust.workspace_root`) resolves outside the repository root.
    #[error("{field} ({path}) is outside the repository root")]
    PathEscapesRepo {
        /// The configuration field naming the offending path (e.g.
        /// `"cxx.compile_commands"`).
        field: &'static str,
        /// The resolved (and rejected) absolute path.
        path: PathBuf,
    },

    /// A `cxx.compile_commands` config entry contains a glob metacharacter
    /// (see `commands::is_glob_pattern`) but is not a syntactically valid
    /// glob pattern.
    #[error("invalid glob pattern in {field} (`{pattern}`): {source}")]
    InvalidGlobPattern {
        /// The configuration field the pattern came from (always
        /// `"cxx.compile_commands"` today).
        field: &'static str,
        /// The offending pattern, exactly as configured.
        pattern: PathBuf,
        /// The underlying pattern-syntax error.
        source: glob::PatternError,
    },

    /// Iterating a `cxx.compile_commands` glob pattern's matches
    /// (`commands::expand_glob_entry`) failed at the filesystem level --
    /// for example, a directory the pattern would need to read is not
    /// readable.
    #[error("failed to expand {field} glob pattern: {source}")]
    GlobEntryIo {
        /// The configuration field the pattern came from (always
        /// `"cxx.compile_commands"` today).
        field: &'static str,
        /// The underlying I/O failure, including which path triggered it.
        source: glob::GlobError,
    },

    /// A discovered build context's main file could not be read to compute
    /// its content hash.
    ///
    /// A missing file is deliberately *not* represented by this variant:
    /// `codekb update` treats a missing main file as a countable, non-fatal
    /// condition (see `commands::update`), not an error.
    #[error("failed to read {path}")]
    ReadFile {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// Rendering `codekb update`'s summary into an in-memory `String`
    /// failed (`commands::update::render_summary`; Phase B'-2, plan/codekb.md
    /// item 17, needs the summary as a `String` rather than printed
    /// directly, so the resident daemon's update job can report it back
    /// over the wire).
    #[error("failed to render the update summary: {0}")]
    SummaryRender(std::fmt::Error),

    /// A summary counter would have overflowed `usize`.
    ///
    /// Not expected to happen in practice (it would require more discovered
    /// build contexts or recorded files than fit in a `usize`), but the
    /// counters are incremented with checked arithmetic regardless, per the
    /// project's hardening rules.
    #[error("an internal counter overflowed while summarizing the update")]
    CountOverflow,

    /// A `codekb query` operation failed inside `codekb-query`'s service:
    /// an unknown norm id, an unmapped symbol (an unvalidated snapshot), a
    /// `NotDerivable` pair from `codekb query explain`, or a lower-level
    /// store/graph/logic failure it wraps.
    #[error(transparent)]
    Query(#[from] codekb_query::QueryError),

    /// `codekb query` was run against a repository with no active
    /// snapshot (`plan/codekb.md` Phase 10: every query operates on the
    /// active snapshot).
    #[error("no active snapshot; run codekb update")]
    NoActiveSnapshot,

    /// A `codekb query` name-based symbol argument (the name-or-id
    /// convenience: a non-numeric argument is resolved through
    /// `search_symbols`) matched no symbol.
    #[error("no symbol matches '{pattern}'")]
    SymbolNotFound {
        /// The search pattern that matched nothing.
        pattern: String,
    },

    /// A `codekb query` name-based symbol argument matched more than one
    /// symbol, so the name-or-id convenience refuses to guess.
    #[error("'{pattern}' matches multiple symbols: {matches:?}")]
    AmbiguousSymbol {
        /// The search pattern that matched more than one symbol.
        pattern: String,
        /// Every match, rendered as `"<qualified_name> (norm <id>)"`.
        matches: Vec<String>,
    },

    /// `codekb query paths --min-completeness` was given a value that is
    /// not one of the five documented `snake_case`
    /// [`codekb_schema::CandidateCompleteness`] names.
    #[error(
        "invalid --min-completeness value '{0}'; expected one of: \
         complete_within_build_context, complete_within_repository, \
         repository_local, partial, unknown"
    )]
    InvalidCandidateCompleteness(String),

    /// A `codekb query --json` response envelope could not be serialized
    /// to JSON.
    ///
    /// A separate variant from [`CliError::RustContextPayload`] since both
    /// wrap `serde_json::Error` and `#[from]` cannot be implemented twice
    /// for the same source type.
    #[error("failed to render the query response as JSON: {0}")]
    QueryJsonRender(serde_json::Error),

    /// A `codekb_query::ResolveError` variant added after this file was
    /// last updated (the type is `#[non_exhaustive]`) fell through to this
    /// catch-all instead of one of the two named variants above.
    #[error("{0}")]
    SymbolResolution(String),

    /// `codekb serve` was run with neither `--mcp` nor `--viz` (one of the
    /// two is required, so a bare `codekb serve` is never mistaken for a
    /// no-op).
    #[error("exactly one of --mcp or --viz is required")]
    ServeModeRequired,

    /// `codekb serve` was run with both `--mcp` and `--viz`: they start two
    /// different servers, and this command never runs more than one.
    #[error("--mcp and --viz are mutually exclusive")]
    ServeModeExclusive,

    /// The current-thread Tokio runtime `codekb serve --mcp` drives
    /// [`codekb_mcp::serve_stdio`] on could not be built.
    #[error("failed to start the MCP server's async runtime: {0}")]
    McpRuntime(std::io::Error),

    /// The MCP server itself failed (the `initialize` handshake, or the
    /// background task driving it).
    #[error(transparent)]
    Mcp(#[from] codekb_mcp::McpError),

    /// `codekb serve --viz` failed to bind its port.
    #[error(transparent)]
    Viz(#[from] codekb_viz::VizError),

    /// `codekb serve --viz` could not ensure a resident daemon is running
    /// (`commands::daemon::ensure_viz_daemon`): the live-monitoring
    /// dashboard's whole data path goes through the daemon
    /// (`codekb-viz`'s rewrite), so unlike `codekb query`'s direct-path
    /// fallback, there is no way to serve the dashboard at all without one.
    #[error("codekb serve --viz requires a resident daemon, and none could be started: {reason}")]
    VizDaemonUnavailable {
        /// The daemon-path failure reason (`commands::daemon::ensure_daemon_client`'s
        /// collapsed `String` reason).
        reason: String,
    },

    /// [`codekb_context::plan_bundle`] failed (an unknown norm id, a store
    /// failure reading definition spans, or no active snapshot).
    ///
    /// `codekb query context --purpose`'s own parse failures never reach
    /// this type: `--purpose` is typed as [`codekb_context::ContextPurpose`]
    /// directly in the `clap` derive, so `clap` rejects an invalid value
    /// during argument parsing, before `codekb-cli`'s own command dispatch
    /// ever runs.
    #[error(transparent)]
    Context(#[from] codekb_context::ContextError),

    /// A thin-client operation against the resident daemon failed at the
    /// protocol level (`plan/codekb.md` item 17, Phase B'-2).
    ///
    /// Only ever surfaced by `codekb daemon status`/`stop` and by
    /// `commands::daemon::run_foreground`'s own use of `codekb_mcp::daemon`
    /// -- `commands::query`/`commands::update`'s thin-client dispatch never
    /// propagates this variant, since a daemon that cannot be used there
    /// falls back to the direct path instead (see `commands::daemon`'s
    /// module docs).
    #[error(transparent)]
    DaemonClient(#[from] codekb_mcp::client::ClientError),

    /// The thin client's (or `codekb daemon run`'s own) Tokio runtime could
    /// not be built.
    #[error("failed to start the daemon client's async runtime: {0}")]
    ClientRuntime(std::io::Error),

    /// A read query executed through the resident daemon failed at the
    /// tool level (`commands::daemon::RemoteRead::ToolError`): the query's
    /// own error (unknown symbol, no active snapshot, ...), relayed
    /// verbatim so the daemon path and the direct path render the same
    /// message -- never a reason to fall back and re-run the query
    /// directly.
    #[error("{message}")]
    DaemonTool {
        /// The daemon-reported error text.
        message: String,
    },

    /// Spawning a detached `codekb daemon run` process failed (`codekb
    /// daemon start`, or the thin client's auto-spawn).
    #[error("failed to spawn a detached daemon process: {0}")]
    DaemonSpawn(std::io::Error),

    /// `codekb daemon stop`/`status`, or the thin client's version-mismatch
    /// restart, could not read the daemon's `.codekb/daemon.pid` file.
    #[error("failed to read {path}: {source}")]
    DaemonPidRead {
        /// The pid file path.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// `.codekb/daemon.pid`'s content was not a valid process id.
    #[error("{path} does not contain a valid process id: {content:?}")]
    DaemonPidParse {
        /// The pid file path.
        path: PathBuf,
        /// The file's (invalid) content.
        content: String,
    },

    /// Sending `SIGTERM` to the daemon process failed.
    #[error("failed to send SIGTERM to daemon process {pid}: {source}")]
    DaemonKill {
        /// The process id `SIGTERM` was sent to.
        pid: i32,
        /// The underlying `errno`, as an [`std::io::Error`].
        source: std::io::Error,
    },

    /// `codekb daemon stop` found neither a live socket nor a readable pid
    /// file: there is nothing to stop.
    #[error("no daemon appears to be running for this repository")]
    DaemonNotRunning,

    /// `codekb daemon start` (or the thin client's auto-spawn) spawned a
    /// detached daemon process, but its socket never became connectable
    /// within the wait budget.
    #[error("daemon did not become ready within {waited_secs}s of starting")]
    DaemonNotReady {
        /// How long this process waited before giving up.
        waited_secs: u64,
    },

    /// `codekb update` ran through the resident daemon's `run_update` job
    /// and the job itself reported a failure (as opposed to a protocol- or
    /// connection-level failure, which falls back to the direct path
    /// instead -- see `commands::daemon`'s module docs). `message` is
    /// exactly the error [`crate::commands::update::run_update_and_render`]
    /// produced inside the daemon's job thread.
    #[error("update failed: {0}")]
    RemoteUpdateFailed(String),

    /// `codekb serve --mcp`'s stdio-to-daemon byte pump
    /// (`commands::daemon::run_stdio_proxy`) failed at the I/O level after
    /// the daemon connection was already established -- not a reason to
    /// fall back to `codekb_mcp::serve_stdio`, since the MCP client's
    /// session has already gone through the daemon by that point (see
    /// `commands::daemon`'s module docs).
    #[error("stdio-to-daemon proxy failed: {0}")]
    StdioProxy(std::io::Error),

    /// An internal invariant was violated in a code path that has no other
    /// way to report it: an out-of-bounds index into a slice this module
    /// itself constructed (`commands::update::run_one_cxx_driver`), or a
    /// parallel C++ extraction worker thread
    /// (`commands::update::run_cxx_driver_phase`, plan/codekb.md item 5's
    /// "parallel extraction" lever) panicking instead of returning
    /// normally. Not expected to happen in practice, but modeled as a typed
    /// error rather than an indexing panic or an unhandled thread panic, per
    /// this project's hardening rules.
    #[error("internal invariant violated: {0}")]
    Internal(String),

    /// After a successful `codekb update` garbage-collected one or more
    /// snapshots, removing a corresponding `graph-<id>.rmp` on-disk
    /// `CallGraph` cache file (plan/codekb.md item 18, Phase C-1) failed
    /// for a reason other than the file already being absent (that case is
    /// not an error -- see `commands::update::remove_graph_caches`).
    #[error("failed to remove graph cache file {path}: {source}")]
    GraphCacheCleanup {
        /// The cache file that could not be removed.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },
}

/// Maps `codekb_query::QueryService::resolve_symbol`'s error into the two
/// existing name-or-id [`CliError`] variants (a manual `impl` rather than
/// `#[from]`: one source type mapping to more than one target variant is
/// not something `#[from]` can express), preserving the CLI's original
/// error messages now that the resolution logic itself lives in
/// `codekb-query` (shared with the MCP server).
impl From<codekb_query::ResolveError> for CliError {
    fn from(err: codekb_query::ResolveError) -> Self {
        match err {
            codekb_query::ResolveError::Query(source) => Self::Query(source),
            codekb_query::ResolveError::NotFound { pattern } => Self::SymbolNotFound { pattern },
            codekb_query::ResolveError::Ambiguous { pattern, matches } => {
                Self::AmbiguousSymbol { pattern, matches }
            }
            other => Self::SymbolResolution(other.to_string()),
        }
    }
}
