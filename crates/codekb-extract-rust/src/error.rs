//! Errors produced while running `codekb-ra-worker`.

use std::path::PathBuf;
use std::process::ExitStatus;

use codekb_schema::{BuildContextId, ProtocolError};

/// Errors produced by [`crate::run_worker`].
///
/// `#[non_exhaustive]` so a future refinement (for example, distinguishing
/// more child-process failure modes) can add a variant without breaking
/// downstream `match` expressions.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ExtractRustError {
    /// The worker binary could not be spawned at all (not found, not
    /// executable, permission denied, ...).
    #[error("failed to spawn the rust-analyzer worker at {binary:?}")]
    Spawn {
        /// The binary path [`crate::run_worker`] tried to execute.
        binary: PathBuf,
        /// Underlying I/O failure from [`std::process::Command::spawn`].
        source: std::io::Error,
    },

    /// The worker's stdout violated the extractor wire protocol
    /// (`codekb-schema`'s `ExtractorSession`) while the process itself
    /// exited cleanly -- a worker/encoder bug rather than a crash.
    #[error("rust-analyzer worker protocol error")]
    Protocol {
        /// The underlying protocol violation.
        #[source]
        source: ProtocolError,
    },

    /// The worker did not complete a protocol session within
    /// [`crate::RaWorkerConfig::timeout`] and was killed.
    #[error("rust-analyzer worker did not finish within {seconds}s and was killed")]
    Timeout {
        /// The timeout, in whole seconds, that elapsed.
        seconds: u64,
    },

    /// The worker exited before completing a protocol session (no `Done`
    /// message was ever seen). Carries the last bytes of its stderr output
    /// to help diagnose why.
    #[error(
        "rust-analyzer worker exited with {status} before completing a protocol session\n\
         --- stderr tail ---\n{stderr_tail}"
    )]
    WorkerExit {
        /// The child process's exit status.
        status: ExitStatus,
        /// Up to the last few KiB of the worker's stderr output.
        stderr_tail: String,
    },

    /// An internal invariant was violated: a piped child stream was not
    /// captured, a helper thread ended without delivering a result, or
    /// waiting for/killing the child process failed for a reason other
    /// than an expected race. Kept as a typed error (rather than a panic)
    /// so a violation of these invariants surfaces as a `Result` instead
    /// of aborting the process.
    #[error("internal error running the rust-analyzer worker: {0}")]
    Internal(String),

    /// A [`crate::run_worker_batch`] session at position `index` reported a
    /// different `header.build_context` than the [`crate::BatchEntry`]
    /// requested there -- a protocol-level inconsistency between the
    /// worker and its caller (mismatched batch file contents, or the
    /// worker emitting sessions out of order), not a property of any one
    /// crate instance.
    #[error(
        "ra worker batch entry {index} requested build_context {requested:?} but its session \
         reported build_context {reported:?}"
    )]
    BatchHeaderMismatch {
        /// The zero-based position of the mismatched entry/session.
        index: usize,
        /// The `build_context` the batch entry requested.
        requested: BuildContextId,
        /// The `build_context` the session's header actually reported.
        reported: BuildContextId,
    },
}
