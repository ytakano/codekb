//! Shared error type for `codekb-core`.

use std::io;
use std::path::PathBuf;

/// Errors produced while discovering a repository, loading or saving its
/// configuration, or initializing a new repository.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// An I/O operation on `path` failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path the failing operation targeted.
        path: PathBuf,
        /// Underlying I/O failure.
        source: io::Error,
    },

    /// `path` could not be parsed as a `codekb` configuration file.
    #[error("failed to parse configuration {path}: {source}")]
    ConfigParse {
        /// Path of the configuration file that failed to parse.
        path: PathBuf,
        /// Underlying TOML parse failure.
        source: Box<toml::de::Error>,
    },

    /// A [`Config`](crate::Config) could not be serialized to TOML.
    #[error("failed to serialize configuration: {source}")]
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
}
