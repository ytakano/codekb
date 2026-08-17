//! Errors produced while loading and normalizing a Clang JSON Compilation
//! Database (<https://clang.llvm.org/docs/JSONCompilationDatabase.html>).

use std::path::PathBuf;

use thiserror::Error;

/// Errors produced by [`crate::load_compilation_database`] and the
/// normalization pipeline it drives.
#[derive(Debug, Error)]
pub enum CompileCommandsError {
    /// The compilation database file could not be read.
    #[error("failed to read compilation database {path:?}")]
    Io {
        /// Path of the compilation database that could not be read.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },

    /// The compilation database (or a value derived from it, such as a
    /// serialized [`crate::CxxBuildContext`] payload) is not valid JSON, or
    /// does not match the expected shape.
    #[error("failed to parse compilation database {path:?}")]
    Json {
        /// Path associated with the failure: the compilation database file
        /// when parsing fails, or a build context's `main_file` when
        /// [`crate::CxxBuildContext::payload_json`] fails to serialize.
        path: PathBuf,
        /// Underlying JSON failure.
        source: Box<serde_json::Error>,
    },

    /// An entry's command line (`arguments` or `command`) contains no
    /// tokens at all, so there is no compiler to resolve a driver mode
    /// for.
    #[error("compile command for {file:?} has an empty argument list")]
    EmptyCommand {
        /// The entry's `file` field, as recorded in the database.
        file: String,
    },

    /// An entry could not be normalized: it has neither `arguments` nor
    /// `command`, its `command` could not be conservatively split into
    /// shell words, or one of its flags requires a value that is not
    /// present.
    #[error("compile command for {file:?} is not supported: {reason}")]
    UnsupportedEntry {
        /// The entry's `file` field, as recorded in the database.
        file: String,
        /// Human-readable explanation of why the entry is unsupported.
        reason: String,
    },

    /// The excluded-assembly-source count
    /// [`crate::load_compilation_database`] computes (`plan/codekb.md` item
    /// 43 DEFECT-A) would not fit a `u32`: not expected in practice, since
    /// it would require more than [`u32::MAX`] assembler entries in a single
    /// compilation database.
    #[error("excluded assembly source count overflowed u32")]
    ExcludedAssemblyCountOverflow,
}
