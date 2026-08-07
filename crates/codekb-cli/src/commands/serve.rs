//! `codekb serve --mcp`: run the read-only MCP server over stdio
//! (`plan/codekb.md` Phase 10: "the MCP server -- `codekb-mcp` on the
//! official Rust SDK exposing the read-only tool set over stdio, wired as
//! `codekb serve --mcp`").
//!
//! `--mcp` is required explicitly: `codekb serve` alone is rejected with
//! [`CliError::ServeModeRequired`] rather than silently doing nothing, since
//! `--mcp` is (for now) the only serving mode this command understands and
//! a bare `codekb serve` should never be mistaken for a no-op.

use std::path::Path;

use codekb_core::RepoRoot;

use super::resolve_dir;
use crate::error::CliError;

/// Runs `codekb serve --mcp [--dir <dir>]`.
///
/// Discovers the repository at `dir` (or the current directory), then
/// drives [`codekb_mcp::serve_stdio`] to completion on a current-thread
/// Tokio runtime built here in this synchronous command (see this crate's
/// `main`, which stays entirely synchronous): the MCP server answers every
/// tool call with a single synchronous SQLite read through
/// `codekb_store::Store`'s internal mutex, so there is no concurrent I/O of
/// its own to justify a multi-threaded runtime's thread pool.
///
/// # Errors
///
/// Returns [`CliError::ServeModeRequired`] if `mcp` is `false`,
/// [`CliError::McpRuntime`] if the Tokio runtime cannot be built, and
/// [`CliError::Mcp`] if the MCP server itself fails (the `initialize`
/// handshake, or its background task).
pub fn run(dir: Option<&Path>, mcp: bool) -> Result<(), CliError> {
    if !mcp {
        return Err(CliError::ServeModeRequired);
    }

    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(CliError::McpRuntime)?;
    runtime.block_on(codekb_mcp::serve_stdio(repo))?;
    Ok(())
}
