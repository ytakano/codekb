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
/// directory), then prefers proxying the session to the resident daemon
/// ([`super::daemon::run_stdio_proxy`], `plan/codekb.md` item 23) over a
/// direct, updater-less [`codekb_mcp::serve_stdio`] session -- see
/// [`run_mcp`]'s doc comment for the fallback rule. The direct path drives
/// `serve_stdio` to completion on a current-thread Tokio runtime built here
/// in this synchronous command (see this crate's `main`, which stays
/// entirely synchronous): the MCP server answers every tool call with a
/// single synchronous SQLite read through `codekb_store::Store`'s internal
/// mutex, so there is no concurrent I/O of its own to justify a
/// multi-threaded runtime's thread pool.
///
/// With `--viz`: discovers the repository the same way, ensures a resident
/// daemon is reachable ([`super::daemon::ensure_viz_daemon`], "ensure the
/// daemon like `codekb query` does" -- `codekb-viz`'s live-monitoring
/// dashboard rewrite has no direct-`Store` fallback path at all, unlike
/// `codekb query`), then drives [`codekb_viz::serve`] to completion.
/// `codekb-viz` itself is built directly on `tiny_http`'s synchronous
/// server (plus its own small Tokio runtimes for talking to the daemon), so
/// this command needs no Tokio runtime of its own for the `--viz` path.
///
/// # Errors
///
/// Returns [`CliError::ServeModeRequired`] if neither `mcp` nor `viz` is
/// set, [`CliError::ServeModeExclusive`] if both are, [`CliError::McpRuntime`]
/// if the direct MCP path's Tokio runtime cannot be built,
/// [`CliError::Mcp`]/[`CliError::StdioProxy`] if the MCP server itself fails
/// (the `initialize` handshake, its background task, or -- proxy path only
/// -- the byte pump once the daemon connection was established),
/// [`CliError::VizDaemonUnavailable`] if `--viz` cannot reach/start a
/// resident daemon, and [`CliError::Viz`] if the visualization server cannot
/// bind `port`.
pub fn run(dir: Option<&Path>, mcp: bool, viz: bool, port: u16) -> Result<(), CliError> {
    match (mcp, viz) {
        (false, false) => Err(CliError::ServeModeRequired),
        (true, true) => Err(CliError::ServeModeExclusive),
        (true, false) => run_mcp(dir),
        (false, true) => run_viz(dir, port),
    }
}

/// `codekb serve --mcp`'s dispatch: tries the daemon-proxy path first
/// ([`super::daemon::run_stdio_proxy`]) and falls back to a direct
/// [`run_direct_stdio`] session only if that path could not be established
/// at all (disabled via `$CODEKB_NO_DAEMON`/`cfg!(test)`, unreachable, spawn
/// failed, handshake failed, or the raw proxy socket could not be opened --
/// [`super::daemon::StdioProxyOutcome::Unavailable`]). Once the proxy's
/// daemon connection has been established, a later failure is reported
/// as-is (`StdioProxyOutcome::Ran`) rather than silently retried through the
/// direct path -- see `commands::daemon`'s module docs for why.
fn run_mcp(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;

    match super::daemon::run_stdio_proxy(&repo) {
        super::daemon::StdioProxyOutcome::Ran(result) => result,
        super::daemon::StdioProxyOutcome::Unavailable => run_direct_stdio(repo),
    }
}

/// The direct, updater-less `codekb_mcp::serve_stdio` fallback (this
/// module's doc comment and [`run_mcp`]'s dispatch rule): a fresh
/// in-process [`codekb_mcp::DaemonState`] bound to
/// `repo`, private to this one stdio session -- `run_update`/
/// `update_job_status` answer `jobs_unavailable` here, since there is no
/// daemon process backing a job worker thread. The deterministic path every
/// test/CI invocation uses (`$CODEKB_NO_DAEMON=1`, or `cfg!(test)` under the
/// unit-test harness).
fn run_direct_stdio(repo: RepoRoot) -> Result<(), CliError> {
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
    super::daemon::ensure_viz_daemon(&repo)?;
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
