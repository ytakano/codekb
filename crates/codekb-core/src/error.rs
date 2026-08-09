//! Shared error type for `codekb-core`.

use std::io;
use std::path::PathBuf;

/// Errors produced while discovering a repository, loading or saving its
/// configuration, or initializing a new repository.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// An I/O operation on `path` failed.
    #[error("I/O error at {path}")]
    Io {
        /// Path the failing operation targeted.
        path: PathBuf,
        /// Underlying I/O failure.
        source: io::Error,
    },

    /// `path` could not be parsed as a `codekb` configuration file.
    #[error("failed to parse configuration {path}")]
    ConfigParse {
        /// Path of the configuration file that failed to parse.
        path: PathBuf,
        /// Underlying TOML parse failure.
        source: Box<toml::de::Error>,
    },

    /// A [`Config`](crate::Config) could not be serialized to TOML.
    #[error("failed to serialize configuration")]
    ConfigSerialize {
        /// Underlying TOML serialization failure.
        source: Box<toml::ser::Error>,
    },

    /// `path` is not inside an initialized `codekb` repository: no
    /// `.codekb/` directory was found in `path` or any of its ancestors.
    #[error("{path} is not inside a codekb repository (no .codekb directory found)")]
    NotARepository {
        /// Path discovery started from.
        path: PathBuf,
    },

    /// `path` already has a `.codekb/config.toml`, so `codekb init` refuses
    /// to overwrite it.
    #[error("{path} is already an initialized codekb repository")]
    AlreadyInitialized {
        /// Path of the existing `config.toml`.
        path: PathBuf,
    },

    /// The configuration file declares a `[config] version` this crate does
    /// not understand.
    #[error("unsupported config version {found} (supported: {supported})")]
    UnsupportedConfigVersion {
        /// Version declared by the configuration file.
        found: u32,
        /// Highest version this crate knows how to read.
        supported: u32,
    },

    /// A `[[rust.contexts]]` entry's `name` is empty or contains a byte
    /// outside `[a-z0-9_-]`.
    #[error("invalid [[rust.contexts]] name {name:?}: must be non-empty and match [a-z0-9_-]+")]
    InvalidRustContextName {
        /// The offending name.
        name: String,
    },

    /// Two or more `[[rust.contexts]]` entries share the same `name`.
    #[error("duplicate [[rust.contexts]] name {name:?}")]
    DuplicateRustContextName {
        /// The name that appeared more than once.
        name: String,
    },

    /// Opening or (exclusively) locking a repository's
    /// `.codekb/update.lock` failed (`plan/codekb.md` item 16, Phase 0; see
    /// [`crate::acquire_update_lock`]/[`crate::try_acquire_update_lock`]).
    ///
    /// Not reported for the expected "another process already holds the
    /// lock" case -- [`crate::try_acquire_update_lock`] reports that as
    /// `Ok(None)` instead, since it is not a failure. This variant is for
    /// everything else: the lock file could not be opened, or the
    /// underlying `flock`/`LockFileEx` call failed for a reason other than
    /// contention.
    #[error("failed to lock {path}")]
    UpdateLockIo {
        /// Path of the lock file.
        path: PathBuf,
        /// Underlying I/O failure.
        source: io::Error,
    },
}
