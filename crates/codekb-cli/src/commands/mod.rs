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

use codekb_core::RepoRoot;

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

/// Whether `entry` (one `cxx.compile_commands` config value) contains a
/// glob metacharacter (`*`, `?`, or `[`) in the `glob` crate's pattern
/// syntax. A literal entry (none of these) is resolved and required to
/// exist, exactly like a single-path `cxx.compile_commands` always has; a
/// glob entry is expanded instead (see [`expand_glob_entry`]), where a
/// zero-match is only a warning -- a colcon/ROS 2 workspace before its
/// first build legitimately has none yet. Shared by `commands::update`'s
/// decide-cxx pass and `commands::doctor`'s `compile_commands.json` check,
/// so both treat a multi-entry `cxx.compile_commands` the same way.
pub(crate) fn is_glob_pattern(entry: &Path) -> bool {
    entry
        .to_string_lossy()
        .chars()
        .any(|c| matches!(c, '*' | '?' | '['))
}

/// Expands one glob `entry` (per [`is_glob_pattern`]) against `repo`'s
/// root, returning every match in sorted (lexicographic, hence
/// deterministic) order. Every match is re-checked against the same
/// repo-escape rule `commands::update::resolve_repo_relative` enforces for
/// a literal entry: a glob match is always at or under the root it was
/// matched against, so this should never trigger for a well-formed
/// pattern, but a configured pattern is untrusted input and the check is
/// cheap.
///
/// # Errors
///
/// Returns [`CliError::InvalidGlobPattern`] if `entry` is not syntactically
/// a valid glob pattern, [`CliError::GlobEntryIo`] if the filesystem could
/// not be read while iterating a match, or [`CliError::PathEscapesRepo`] if
/// a match resolves outside `repo`.
pub(crate) fn expand_glob_entry(repo: &RepoRoot, entry: &Path) -> Result<Vec<PathBuf>, CliError> {
    let pattern = repo.path().join(entry);
    let pattern_str = pattern.to_string_lossy().into_owned();
    let paths = glob::glob(&pattern_str).map_err(|source| CliError::InvalidGlobPattern {
        field: "cxx.compile_commands",
        pattern: entry.to_path_buf(),
        source,
    })?;

    let mut matches = Vec::new();
    for found in paths {
        let found = found.map_err(|source| CliError::GlobEntryIo {
            field: "cxx.compile_commands",
            source,
        })?;
        if !repo.contains(&found) {
            return Err(CliError::PathEscapesRepo {
                field: "cxx.compile_commands",
                path: found,
            });
        }
        matches.push(found);
    }
    matches.sort();
    Ok(matches)
}
