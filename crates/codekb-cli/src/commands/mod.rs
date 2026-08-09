//! Subcommand implementations.

pub mod daemon;
pub mod doctor;
pub mod init;
pub mod query;
pub mod serve;
pub mod status;
pub mod update;
pub mod validate;

use std::path::{Path, PathBuf};

use crate::error::CliError;

/// Resolves `dir` (or the current directory, if `dir` is `None`) to an
/// absolute path.
///
/// Resolution is purely lexical (via [`std::path::absolute`]): it never
/// touches the filesystem, so `codekb init --dir some/new/dir` can name a
/// directory that does not exist yet, and every other command sees a
/// consistent absolute root to run [`codekb_core::RepoRoot::discover`]
/// and [`codekb_core::RepoRoot::contains`] against.
///
/// # Errors
///
/// Returns [`CliError::ResolveDir`] if the path cannot be resolved (for
/// example, if the current directory cannot be determined).
pub(crate) fn resolve_dir(dir: Option<&Path>) -> Result<PathBuf, CliError> {
    let raw = dir.unwrap_or_else(|| Path::new("."));
    std::path::absolute(raw).map_err(|source| CliError::ResolveDir {
        path: raw.to_path_buf(),
        source,
    })
}
