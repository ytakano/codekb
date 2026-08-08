//! `codekb serve --mcp` / `codekb serve --viz`: run the read-only MCP
//! server over stdio, or the Phase 14 visualization HTTP server
//! (`plan/codekb.md` Phase 10: "the MCP server -- `codekb-mcp` on the
//! official Rust SDK exposing the read-only tool set over stdio, wired as
//! `codekb serve --mcp`"; Phase 14: "`codekb serve --viz`").
//!
//! Exactly one of `--mcp`/`--viz` is required explicitly: a bare
//! `codekb serve` is rejected with [`CliError::ServeModeRequired`] rather
//! than silently doing nothing, and both together are rejected with
//! [`CliError::ServeModeExclusive`] rather than picking one arbitrarily --
//! either way, `codekb serve` never runs two servers, or none, without
//! saying so.

use std::path::Path;

use codekb_core::RepoRoot;

use super::resolve_dir;
use crate::error::CliError;

/// Runs `codekb serve (--mcp | --viz [--port <port>]) [--dir <dir>]`.
///
/// With `--mcp`: discovers the repository at `dir` (or the current
/// directory), then drives [`codekb_mcp::serve_stdio`] to completion on a
/// current-thread Tokio runtime built here in this synchronous command (see
/// this crate's `main`, which stays entirely synchronous): the MCP server
/// answers every tool call with a single synchronous SQLite read through
/// `codekb_store::Store`'s internal mutex, so there is no concurrent I/O of
/// its own to justify a multi-threaded runtime's thread pool.
///
/// With `--viz`: discovers the repository the same way, then drives
/// [`codekb_viz::serve`] to completion -- `codekb-viz` is built directly on
/// `tiny_http`'s synchronous server, so this path needs no Tokio runtime at
/// all.
///
/// # Errors
///
/// Returns [`CliError::ServeModeRequired`] if neither `mcp` nor `viz` is
/// set, [`CliError::ServeModeExclusive`] if both are, [`CliError::McpRuntime`]
/// if the MCP path's Tokio runtime cannot be built, [`CliError::Mcp`] if the
/// MCP server itself fails (the `initialize` handshake, or its background
/// task), and [`CliError::Viz`] if the visualization server cannot bind
/// `port`.
pub fn run(dir: Option<&Path>, mcp: bool, viz: bool, port: u16) -> Result<(), CliError> {
    match (mcp, viz) {
        (false, false) => Err(CliError::ServeModeRequired),
        (true, true) => Err(CliError::ServeModeExclusive),
        (true, false) => run_mcp(dir),
        (false, true) => run_viz(dir, port),
    }
}

fn run_mcp(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(CliError::McpRuntime)?;
    runtime.block_on(codekb_mcp::serve_stdio(repo))?;
    Ok(())
}

fn run_viz(dir: Option<&Path>, port: u16) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    codekb_viz::serve(repo, port)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::run;
    use crate::error::CliError;

    #[test]
    fn neither_flag_is_serve_mode_required() {
        let err = run(None, false, false, codekb_viz::DEFAULT_PORT).unwrap_err();
        assert!(matches!(err, CliError::ServeModeRequired));
    }

    #[test]
    fn both_flags_together_is_serve_mode_exclusive() {
        let err = run(None, true, true, codekb_viz::DEFAULT_PORT).unwrap_err();
        assert!(matches!(err, CliError::ServeModeExclusive));
    }
}
