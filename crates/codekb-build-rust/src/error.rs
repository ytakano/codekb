//! Errors produced while probing the Rust toolchain or discovering crate
//! build contexts from `cargo metadata`.

use std::io;
use std::path::PathBuf;

/// Errors produced by [`crate::probe_toolchain`] and
/// [`crate::discover_contexts`].
#[derive(Debug, thiserror::Error)]
pub enum RustDiscoveryError {
    /// `cargo metadata` failed to run, or its output could not be parsed.
    #[error("cargo metadata failed")]
    CargoMetadata {
        /// Underlying `cargo_metadata` failure.
        source: Box<cargo_metadata::Error>,
    },

    /// `program` ran but exited with a non-zero status.
    #[error("`{program}` failed with {status}: {stderr}")]
    CommandFailed {
        /// The program (and arguments) that was run.
        program: String,
        /// The process's exit status, formatted for display.
        status: String,
        /// Captured standard error.
        stderr: String,
    },

    /// An I/O operation failed while spawning or running `path`.
    #[error("I/O error running {path:?}")]
    Io {
        /// Path of the program the failing operation targeted.
        path: PathBuf,
        /// Underlying I/O failure.
        source: io::Error,
    },

    /// `program` produced output this crate could not parse.
    #[error("malformed output from `{program}`: {reason}")]
    MalformedOutput {
        /// The program whose output could not be parsed.
        program: String,
        /// Human-readable description of what was wrong.
        reason: String,
    },

    /// [`crate::context::discover_contexts`]'s excluded-target count for
    /// `kind` would not fit a `u32` (`plan/codekb.md` item 29): not
    /// expected in practice, since it would require more than
    /// [`u32::MAX`] targets of one excluded kind in a single workspace.
    #[error("excluded target count for kind {kind:?} overflowed u32")]
    ExcludedTargetCountOverflow {
        /// The excluded target kind whose count would have overflowed.
        kind: String,
    },
}
