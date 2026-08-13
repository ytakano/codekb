//! Errors produced while running `codekb-clang-driver`.

use std::path::PathBuf;
use std::process::ExitStatus;

use codekb_schema::ProtocolError;

/// Errors produced by [`crate::run_driver`].
///
/// `#[non_exhaustive]` so a future refinement (for example, distinguishing
/// more child-process failure modes) can add a variant without breaking
/// downstream `match` expressions.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ExtractCxxError {
    /// The driver binary could not be spawned at all (not found, not
    /// executable, permission denied, ...).
    #[error("failed to spawn the clang driver at {binary:?}")]
    Spawn {
        /// The binary path [`crate::run_driver`] tried to execute.
        binary: PathBuf,
        /// Underlying I/O failure from [`std::process::Command::spawn`].
        source: std::io::Error,
    },

    /// The driver's stdout violated the extractor wire protocol
    /// (`codekb-schema`'s `ExtractorSession`) while the process itself
    /// exited cleanly — a driver/encoder bug rather than a crash.
    #[error("clang driver protocol error")]
    Protocol {
        /// The underlying protocol violation.
        #[source]
        source: ProtocolError,
    },

    /// The driver did not complete a protocol session within
    /// [`crate::DriverConfig::timeout`] and was killed.
    #[error("clang driver did not finish within {seconds}s and was killed")]
    Timeout {
        /// The timeout, in whole seconds, that elapsed.
        seconds: u64,
    },

    /// The driver exited before completing a protocol session (no `Done`
    /// message was ever seen). Carries the last bytes of its stderr output
    /// to help diagnose why.
    #[error(
        "clang driver exited with {status} before completing a protocol session\n\
         --- stderr tail ---\n{stderr_tail}"
    )]
    DriverExit {
        /// The child process's exit status.
        status: ExitStatus,
        /// Up to the last few KiB of the driver's stderr output.
        stderr_tail: String,
    },

    /// [`crate::run_emit_pch`] exited with a nonzero status: the prefix
    /// header failed to compile, or the driver could not otherwise produce
    /// the requested PCH. Carries the last bytes of its stderr output to
    /// help diagnose why. Distinct from [`ExtractCxxError::DriverExit`]
    /// because `--emit-pch` never produces a protocol session at all --
    /// there is no "session" for this failure to have happened before
    /// completing.
    #[error(
        "clang driver failed to emit a PCH, exiting with {status}\n\
         --- stderr tail ---\n{stderr_tail}"
    )]
    PchEmitFailed {
        /// The child process's exit status.
        status: ExitStatus,
        /// Up to the last few KiB of the driver's stderr output.
        stderr_tail: String,
    },

    /// An internal invariant was violated: a piped child stream was not
    /// captured, a helper thread ended without delivering a result, or
    /// waiting for/killing the child process failed for a reason other
    /// than an expected race. Kept as a typed error (rather than a panic)
    /// so a violation of these invariants surfaces as a `Result` instead
    /// of aborting the process.
    #[error("internal error running the clang driver: {0}")]
    Internal(String),
}
