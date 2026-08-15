//! `codekb daemon run|start|stop|status`, and the thin-client dispatch
//! shared by `commands::query`/`commands::update` (`plan/codekb.md` item
//! 17, Phase B'-2).
//!
//! # The dispatch rule
//!
//! Every *read* (`codekb query ...`) prefers the resident daemon (warm
//! cached [`codekb_query::QueryService`], no per-invocation rebuild) but
//! always has a working fallback: [`try_remote_read`] answers
//! [`RemoteRead::Unavailable`] for any *daemon-path* failure -- disabled,
//! unreachable, spawn failed, handshake failed -- and its caller then runs
//! the same query directly against the store, exactly as if the daemon did
//! not exist. A *tool-level* failure ([`RemoteRead::ToolError`]: unknown
//! symbol, no active snapshot, ...) is the query's own error and is
//! relayed as-is instead -- falling back there would re-run the same
//! failing query and mislabel a semantic error as daemon unavailability.
//! `codekb update` is
//! different: once a daemon has actually accepted a `run_update` job
//! ([`remote_run_update`]), a failure the job itself reports is a real
//! update failure, not a reason to silently retry the same update a second
//! time through the direct path -- only a *connection*-level failure (no
//! daemon, none could be spawned, handshake failed) falls back there.
//! `codekb serve --mcp` ([`run_stdio_proxy`], `plan/codekb.md` item 23) is a
//! third shape: it falls back to `codekb_mcp::serve_stdio` only if the
//! daemon connection needed to open the raw proxy socket could not be
//! established at all; once that connection exists and the byte pump has
//! started relaying the MCP client's session, a later failure is reported
//! as-is rather than silently retried through the direct path (the client's
//! `initialize` handshake has already gone through the daemon by then, so
//! restarting the session over `serve_stdio` would not be transparent).
//!
//! # Environment
//!
//! * `CODEKB_NO_DAEMON=1` disables every daemon interaction from this
//!   module -- [`daemon_disabled`] -- so the direct path is used
//!   unconditionally. Every integration test in this workspace sets this
//!   (see `tests/cli.rs`'s `codekb` helper and its siblings), so the test
//!   suite is deterministic regardless of whether a daemon happens to be
//!   running on the machine.
//! * `CODEKB_SOCKET=<path>` overrides the socket path this module resolves
//!   ([`socket_path`]) instead of `repo`'s default `.codekb/codekb.sock` --
//!   used by this crate's own daemon integration tests (`tests/daemon.rs`)
//!   to run an isolated daemon per test.
//!
//! # Auto-spawn and the version handshake
//!
//! [`ensure_daemon_client`] is the shared connect-or-recover routine
//! [`try_remote_read`], [`remote_run_update`], and [`run_stdio_proxy`] all
//! build on:
//!
//! 1. Try to connect. Any failure (no socket, or a stale one left by a
//!    killed daemon -- `codekb_mcp::daemon`'s own bind-side hygiene unlinks
//!    a stale socket once a fresh daemon starts, so reconnecting after an
//!    auto-spawn succeeds either way) triggers step 2.
//! 2. Spawn a detached `codekb daemon run` process ([`spawn_detached`],
//!    also used directly by [`start`]) and wait up to
//!    [`AUTO_SPAWN_WAIT_TIMEOUT`] for its socket to become connectable,
//!    then connect.
//! 3. Compare the connected daemon's `serverInfo.version`
//!    ([`codekb_mcp::client::DaemonClient::server_version`]) against this
//!    binary's own [`codekb_mcp::version::expected_server_version`]. A
//!    mismatch means a stale daemon (built from different sources) is
//!    still resident: [`restart_and_reconnect`] closes the connection,
//!    sends `SIGTERM` to the pid in `.codekb/daemon.pid`, waits for the
//!    socket to disappear, and re-runs steps 2-3.
//!
//! Any failure at any step becomes a single `String` reason; every caller
//! in this module treats it as "the daemon path is not usable right now"
//! rather than a hard error (see the dispatch rule above).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use codekb_core::RepoRoot;
use codekb_mcp::client::{ClientError, DaemonClient};
use codekb_mcp::{JobState, JobStatus};
use serde_json::{Map, Value};
use tokio::io::AsyncWriteExt;

use super::resolve_dir;
use crate::error::CliError;

/// How long [`ensure_daemon_client`]'s auto-spawn step waits for a freshly
/// spawned daemon's socket to become connectable before giving up.
const AUTO_SPAWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long `codekb daemon start` (an explicit, interactive command, unlike
/// the thin client's auto-spawn) waits for the socket to become
/// connectable before reporting failure. More generous than
/// [`AUTO_SPAWN_WAIT_TIMEOUT`] since a human running this command directly
/// would rather wait a little longer than see a spurious failure.
const EXPLICIT_START_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`restart_and_reconnect`] waits for a stale daemon's socket to
/// disappear after `SIGTERM` before giving up.
const RESTART_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Polling interval for both socket-readiness and socket-gone waits.
const SOCKET_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Polling interval for `remote_run_update`'s `update_job_status` loop.
const JOB_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// `true` iff the daemon path must not be used: under the unit-test
/// harness (`cfg!(test)`), or when `$CODEKB_NO_DAEMON` is exactly `"1"`
/// (this module's doc comment).
///
/// The `cfg!(test)` arm is a structural fork-bomb guard, not a
/// convenience: [`spawn_detached`] execs `current_exe()`, and inside the
/// unit-test harness that is the *harness binary itself* -- libtest then
/// reinterprets the `daemon run` arguments as test-name filters and re-runs
/// every `*run*`/`*daemon*` test, each of which auto-spawns again
/// (exponential self-replication; the 2026-08-09 OOM incident reached 1420
/// simultaneous harness processes and took the login session down).
/// Integration tests are separate binaries compiled without `cfg(test)` in
/// this crate, so `crates/codekb-cli/tests/daemon.rs` still exercises the
/// real daemon through the real `codekb` binary.
fn daemon_disabled() -> bool {
    cfg!(test) || std::env::var("CODEKB_NO_DAEMON").as_deref() == Ok("1")
}

/// Resolves the daemon socket path: `$CODEKB_SOCKET` if set, else `repo`'s
/// default `.codekb/codekb.sock` (this module's doc comment).
pub(crate) fn socket_path(repo: &RepoRoot) -> PathBuf {
    std::env::var_os("CODEKB_SOCKET").map_or_else(|| repo.daemon_socket_path(), PathBuf::from)
}

/// Builds the small current-thread Tokio runtime every synchronous entry
/// point in this module drives its one async daemon interaction on.
fn build_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CliError::ClientRuntime)
}

/// Spawns a detached `codekb daemon run` process rooted at `repo` (used by
/// both [`start`] and [`ensure_daemon_client`]'s auto-spawn step).
///
/// `--dir` is not passed explicitly: `repo.path()` is set as the child's
/// working directory instead, so `RepoRoot::discover` inside `daemon run`
/// finds the same repository regardless of this process's own `--dir`.
/// `$CODEKB_SOCKET`, if set in this process's environment, is inherited by
/// the child automatically (`std::process::Command` inherits the parent
/// environment by default).
///
/// # Detachment limitations
///
/// This does not call `setsid` or otherwise create a new session: the
/// child's stdio is redirected to `/dev/null` so it does not compete for
/// this process's terminal, but it remains in this process's process group
/// and session. A `SIGHUP` delivered to that session (e.g. the controlling
/// terminal closing) could still reach the daemon. Full double-fork/`setsid`
/// daemonization is deliberately out of scope for Phase B'-2 (plan/codekb.md
/// item 17: "setsid unnecessary for tests -- document limitations");
/// revisit if this proves to matter in practice.
fn spawn_detached(repo: &RepoRoot) -> Result<std::process::Child, CliError> {
    let exe = std::env::current_exe().map_err(CliError::DaemonSpawn)?;
    Command::new(exe)
        .args(["daemon", "run"])
        // Recursion hard-stop: whatever this child turns out to be (the
        // real daemon never reads it -- its job runner takes the direct
        // update path), it and its descendants must never auto-spawn
        // another daemon. Without this, an `exe` that is not the real
        // `codekb` binary (see `daemon_disabled`'s fork-bomb note) can
        // self-replicate.
        .env("CODEKB_NO_DAEMON", "1")
        .current_dir(repo.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(CliError::DaemonSpawn)
}

/// Polls (every [`SOCKET_POLL_INTERVAL`]) until a plain, synchronous
/// connect attempt to `socket` succeeds, or `timeout` elapses.
/// Deliberately uses `std::os::unix::net::UnixStream` (not `tokio`'s) --
/// this is a cheap readiness probe, not a real connection, so there is no
/// reason to route it through the async client.
async fn wait_for_socket_ready(socket: &Path, timeout: Duration) -> bool {
    // `checked_add`: an overflowing deadline can only happen with a
    // pathologically large `timeout`, never one of this module's own fixed,
    // small constants -- treating it as "not ready" is a safe, conservative
    // answer for a condition that cannot occur in practice.
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    loop {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(SOCKET_POLL_INTERVAL).await;
    }
}

/// Polls until a connect attempt to `socket` FAILS -- the daemon behind it
/// is dead -- or `timeout` elapses. Deliberately not "until the file is
/// unlinked": the current daemon removes its socket on `SIGTERM`
/// (`codekb_mcp::daemon`'s graceful signal handling), but a daemon built
/// before that fix -- exactly what the version-mismatch restart is
/// recovering from -- dies leaving the file behind, and a `SIGKILL`ed one
/// always does. The next daemon's bind-side hygiene unlinks the leftover
/// file, so "dead" is the condition that matters, not "gone" (dogfooding
/// finding 2026-08-09: the file-based wait stalled every mismatch restart
/// against a pre-fix daemon).
async fn wait_for_socket_dead(socket: &Path, timeout: Duration) -> bool {
    // See `wait_for_socket_ready`'s identical comment on `checked_add`.
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    loop {
        if std::os::unix::net::UnixStream::connect(socket).is_err() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(SOCKET_POLL_INTERVAL).await;
    }
}

/// Spawns a detached daemon and waits for its socket to become
/// connectable, as a single `String`-erroring step for
/// [`ensure_daemon_client`] (this module's dispatch functions never
/// propagate a `CliError` for a daemon-path failure -- see the module doc
/// comment).
async fn spawn_and_wait(repo: &RepoRoot, socket: &Path) -> Result<(), String> {
    let mut child = spawn_detached(repo).map_err(|err| err.to_string())?;
    if wait_for_socket_ready(socket, AUTO_SPAWN_WAIT_TIMEOUT).await {
        Ok(())
    } else {
        // The child never bound its socket: it is not (or not yet) a
        // usable daemon, and leaving it running would leak one stray
        // process per failed auto-spawn attempt. Reap it before falling
        // back to the direct path.
        kill_and_reap(&mut child);
        Err("daemon did not become ready in time".to_owned())
    }
}

/// Best-effort kill-and-wait for a spawned daemon child that never became
/// ready ([`spawn_and_wait`], [`start`]). Failures are deliberately
/// ignored: the child may have already exited on its own, and the caller
/// is already on an error path.
fn kill_and_reap(child: &mut std::process::Child) {
    if let Err(_kill_err) = child.kill() {
        // Already exited (or unkillable); `wait` below still reaps a
        // zombie if one exists.
    }
    if let Err(_wait_err) = child.wait() {
        // Nothing further to do on an error path.
    }
}

/// Sends `SIGTERM` to the process id recorded in `repo`'s
/// `.codekb/daemon.pid`.
///
/// # Errors
///
/// Returns [`CliError::DaemonPidRead`] if the pid file cannot be read
/// (including "does not exist" -- callers distinguish that case by its
/// `std::io::ErrorKind::NotFound` source), [`CliError::DaemonPidParse`] if
/// its content is not a valid process id, and [`CliError::DaemonKill`] if
/// `kill(2)` itself reports a failure (no such process, permission denied).
fn kill_via_pid_file(repo: &RepoRoot) -> Result<(), CliError> {
    let pid_path = repo.daemon_pid_path();
    let content = std::fs::read_to_string(&pid_path).map_err(|source| CliError::DaemonPidRead {
        path: pid_path.clone(),
        source,
    })?;
    let pid: i32 = content
        .trim()
        .parse()
        .map_err(|_parse_err| CliError::DaemonPidParse {
            path: pid_path.clone(),
            content: content.clone(),
        })?;
    // SAFETY: `libc::kill` is sound to call with any `pid`/`signo` pair --
    // it is a pure syscall wrapper with no pointer/buffer arguments to
    // validate. A nonzero return means the syscall itself failed (no such
    // process, permission denied); that `errno` is read immediately below
    // via `std::io::Error::last_os_error`, which is safe by construction
    // regardless of which errno value is current.
    #[allow(unsafe_code, reason = "FFI call to libc::kill; see SAFETY above")]
    let outcome = unsafe { libc::kill(pid, libc::SIGTERM) };
    if outcome == 0 {
        Ok(())
    } else {
        Err(CliError::DaemonKill {
            pid,
            source: std::io::Error::last_os_error(),
        })
    }
}

/// Connects to the daemon at `socket`, auto-spawning and/or restarting it
/// as needed (this module's doc comment). Every failure mode collapses to
/// one `String` reason: callers treat any of them identically ("the daemon
/// path is not usable").
async fn ensure_daemon_client(socket: &Path, repo: &RepoRoot) -> Result<DaemonClient, String> {
    let client = match DaemonClient::connect(socket).await {
        Ok(client) => client,
        Err(_connect_err) => {
            // No socket at all, or a stale one left by a dead daemon
            // (`codekb_mcp::daemon::serve_uds`'s own bind-side hygiene
            // unlinks a stale socket once the fresh daemon binds).
            spawn_and_wait(repo, socket).await?;
            DaemonClient::connect(socket)
                .await
                .map_err(|err| err.to_string())?
        }
    };
    match client.server_version() {
        Some(ref version) if codekb_mcp::version::version_matches(version) => Ok(client),
        _ => restart_and_reconnect(client, socket, repo).await,
    }
}

/// The version-mismatch recovery step of [`ensure_daemon_client`]: close
/// the stale connection, `SIGTERM` the daemon process, wait for it to die
/// ([`wait_for_socket_dead`] -- the file itself may legitimately remain),
/// then spawn and connect to a fresh one.
async fn restart_and_reconnect(
    client: DaemonClient,
    socket: &Path,
    repo: &RepoRoot,
) -> Result<DaemonClient, String> {
    if let Err(_close_err) = client.close().await {
        // Best effort: the daemon is about to be killed regardless.
    }
    kill_via_pid_file(repo).map_err(|err| err.to_string())?;
    if !wait_for_socket_dead(socket, RESTART_WAIT_TIMEOUT).await {
        return Err("stale daemon did not exit after SIGTERM".to_owned());
    }
    spawn_and_wait(repo, socket).await?;
    DaemonClient::connect(socket)
        .await
        .map_err(|err| err.to_string())
}

/// Injects `codekb-cli`'s real update orchestration
/// ([`super::update::run_update_and_render`]) into `codekb-mcp`'s
/// [`codekb_mcp::UpdateRunner`] trait object, for [`run`] (`codekb daemon
/// run`) to pass to [`codekb_mcp::daemon::serve_uds`]. See
/// `codekb_mcp::state`'s "The `UpdateRunner` inversion of control" doc
/// section for why this indirection exists at all.
struct CliUpdateRunner {
    /// The repository root `codekb daemon run` was started against,
    /// resolved once at daemon startup. Re-resolved into a fresh
    /// [`RepoRoot`]/[`codekb_core::Config`] on every job, exactly as a
    /// direct `codekb update` invocation would, by
    /// [`super::update::run_update_and_render`].
    root: PathBuf,
}

impl codekb_mcp::UpdateRunner for CliUpdateRunner {
    fn run_update(&self, full: bool) -> Result<String, String> {
        super::update::run_update_and_render(&self.root, full).map_err(|err| err.to_string())
    }
}

/// Runs `codekb daemon run [--dir <dir>] [--idle-timeout-secs <n>] [--watch]
/// [--watch-debounce-ms <n>]`: the resident daemon's foreground entry point.
///
/// The file watcher (`codekb_mcp::daemon`'s "File watching" doc section) is
/// started when `watch` is `true` OR the repository's `[daemon] watch`
/// config is `true` -- either one is enough to turn it on. This is why
/// [`spawn_detached`]'s auto-spawn path (which never passes `--watch`) still
/// honors a repository's configured `[daemon] watch = true`.
/// `watch_debounce_ms` is ignored when watching ends up off.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery or config loading fails,
/// the async runtime cannot be built, or [`codekb_mcp::daemon::serve_uds`]
/// itself fails (see that function's own error documentation).
pub fn run(
    dir: Option<&Path>,
    idle_timeout_secs: u64,
    watch: bool,
    watch_debounce_ms: u64,
) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let config = codekb_core::Config::load(&repo.config_path())?;
    let updater: Arc<dyn codekb_mcp::UpdateRunner> = Arc::new(CliUpdateRunner {
        root: repo.path().to_path_buf(),
    });
    let opts = codekb_mcp::daemon::DaemonOptions {
        idle_timeout: Duration::from_secs(idle_timeout_secs),
        socket_override: std::env::var_os("CODEKB_SOCKET").map(PathBuf::from),
        watch: watch || config.daemon.watch,
        watch_debounce: Duration::from_millis(watch_debounce_ms),
    };
    let runtime = build_runtime()?;
    runtime.block_on(codekb_mcp::daemon::serve_uds(repo, updater, opts))?;
    Ok(())
}

/// Runs `codekb daemon start [--dir <dir>]`: spawns a detached daemon (see
/// [`spawn_detached`]'s doc comment for its detachment limitations) and
/// waits for it to become ready.
///
/// # Errors
///
/// Returns [`CliError::DaemonSpawn`] if the detached process could not be
/// spawned, or [`CliError::DaemonNotReady`] if its socket never became
/// connectable within [`EXPLICIT_START_WAIT_TIMEOUT`].
pub fn start(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let socket = socket_path(&repo);

    let mut child = spawn_detached(&repo)?;

    let runtime = build_runtime()?;
    let ready = runtime.block_on(wait_for_socket_ready(&socket, EXPLICIT_START_WAIT_TIMEOUT));
    if ready {
        println!("daemon started (socket: {})", socket.display());
        Ok(())
    } else {
        kill_and_reap(&mut child);
        Err(CliError::DaemonNotReady {
            waited_secs: EXPLICIT_START_WAIT_TIMEOUT.as_secs(),
        })
    }
}

/// Runs `codekb daemon stop [--dir <dir>]`: requests a graceful shutdown
/// through the `shutdown` tool if a connection can be made, falling back to
/// `SIGTERM` via `.codekb/daemon.pid` otherwise.
///
/// # Errors
///
/// Returns [`CliError::DaemonNotRunning`] if neither a live socket nor a
/// readable pid file could be found, or [`CliError::DaemonKill`]/
/// [`CliError::DaemonPidParse`] if the `SIGTERM` fallback itself fails.
pub fn stop(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let socket = socket_path(&repo);

    let runtime = build_runtime()?;
    let graceful = runtime.block_on(async {
        let client = DaemonClient::connect(&socket).await.ok()?;
        let result = client.call_tool("shutdown", None).await;
        if let Err(_close_err) = client.close().await {
            // Best effort: the daemon is shutting down regardless.
        }
        result.ok()
    });

    if graceful.is_some() {
        println!("daemon shutdown requested (socket: {})", socket.display());
        return Ok(());
    }

    match kill_via_pid_file(&repo) {
        Ok(()) => {
            println!("sent SIGTERM to the daemon process (no live socket connection found)");
            Ok(())
        }
        Err(CliError::DaemonPidRead { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(CliError::DaemonNotRunning)
        }
        Err(other) => Err(other),
    }
}

/// Runs `codekb daemon status [--dir <dir>]`: reports whether a daemon is
/// running, and if so, its socket path, pid, and version-handshake string
/// (compared against this binary's own -- see the `codekb` skill docs for
/// why a mismatch after a rebuild is expected and how to clear it).
///
/// # Errors
///
/// Returns [`CliError::DaemonClient`] if a socket is present but the
/// handshake itself fails (a genuinely broken daemon, not merely "not
/// running" -- that case prints a report and returns `Ok`).
pub fn status(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let socket = socket_path(&repo);

    if !socket.exists() {
        println!("daemon: not running");
        println!("  socket: {} (absent)", socket.display());
        return Ok(());
    }

    let runtime = build_runtime()?;
    let outcome: Result<Option<String>, ClientError> = runtime.block_on(async {
        let client = DaemonClient::connect(&socket).await?;
        let version = client.server_version();
        client.close().await?;
        Ok(version)
    });

    // A socket file with nothing listening behind it is a normal leftover
    // of a killed pre-cleanup daemon, not an error: the next daemon-path
    // command's auto-spawn unlinks and replaces it (bind-side hygiene).
    if let Err(ClientError::Connect(_connect_err)) = &outcome {
        println!("daemon: not running");
        println!(
            "  socket: {} (stale -- nothing is listening; the next `codekb query`/`codekb \
             update` will clean it up)",
            socket.display()
        );
        return Ok(());
    }
    let version = outcome.map_err(CliError::DaemonClient)?;
    let expected = codekb_mcp::version::expected_server_version();
    let reported = version.unwrap_or_else(|| "<unknown>".to_owned());
    println!("daemon: running");
    println!("  socket: {}", socket.display());
    println!("  version: {reported}");
    println!("  expected version (this binary): {expected}");
    if reported == expected {
        println!("  version match: yes");
    } else {
        println!(
            "  version match: no -- this daemon was built from different sources than this \
             CLI invocation; `codekb daemon stop` then let the next command auto-spawn a \
             fresh one, or it will happen automatically on the next daemon-path invocation"
        );
    }
    if let Ok(pid) = std::fs::read_to_string(repo.daemon_pid_path()) {
        println!("  pid: {}", pid.trim());
    }
    Ok(())
}

/// Outcome of [`try_remote_read`] (this module's dispatch rule).
pub(crate) enum RemoteRead {
    /// The daemon answered; render this envelope.
    Answered(Value),
    /// The daemon ran the tool and the *tool itself* failed (unknown
    /// symbol, no active snapshot, ...). This is the query's own error,
    /// not a daemon-path failure: falling back here would re-run the same
    /// failing query directly and mislabel a semantic error as daemon
    /// unavailability (dogfooding finding 2026-08-09). The message is the
    /// daemon-reported error text, which matches what the direct path's
    /// own error would display.
    ToolError(String),
    /// The daemon path is not usable right now (disabled, unreachable,
    /// spawn failed, handshake failed); the caller runs the direct path.
    /// A one-line stderr note has already been printed for every cause
    /// except `daemon_disabled()`.
    Unavailable,
}

/// Attempts one read-only tool call through the resident daemon (this
/// module's dispatch rule); see [`RemoteRead`] for the three outcomes.
pub(crate) fn try_remote_read(
    repo: &RepoRoot,
    tool: &'static str,
    arguments: Option<Map<String, Value>>,
) -> RemoteRead {
    if daemon_disabled() {
        return RemoteRead::Unavailable;
    }
    let socket = socket_path(repo);
    let Ok(runtime) = build_runtime() else {
        return RemoteRead::Unavailable;
    };
    runtime.block_on(async {
        let client = match ensure_daemon_client(&socket, repo).await {
            Ok(client) => client,
            Err(reason) => {
                eprintln!("codekb: daemon unavailable ({reason}); falling back to direct mode");
                return RemoteRead::Unavailable;
            }
        };
        let result = client.call_tool(tool, arguments).await;
        if let Err(_close_err) = client.close().await {
            // Best effort: the tool call's own result already landed.
        }
        match result {
            Ok(value) => RemoteRead::Answered(value),
            Err(ClientError::ToolError { message, .. }) => RemoteRead::ToolError(message),
            Err(other) => {
                eprintln!("codekb: daemon unavailable ({other}); falling back to direct mode");
                RemoteRead::Unavailable
            }
        }
    })
}

/// Attempts to run `codekb update` through the resident daemon's
/// `run_update` job, polling and printing progress until it completes (this
/// module's dispatch rule: unlike [`try_remote_read`], a job-level failure
/// here is *not* a reason to fall back -- only a connection-level one is).
///
/// Returns `Some(Ok(rendered))` on a successful update, `Some(Err(message))`
/// if the daemon ran the update and it failed, or `None` if the daemon path
/// itself could not be used at all (the caller should run the direct path).
pub(crate) fn remote_run_update(repo: &RepoRoot, full: bool) -> Option<Result<String, String>> {
    if daemon_disabled() {
        return None;
    }
    let socket = socket_path(repo);
    let runtime = build_runtime().ok()?;
    runtime.block_on(async {
        let client = match ensure_daemon_client(&socket, repo).await {
            Ok(client) => client,
            Err(reason) => {
                eprintln!("codekb: daemon unavailable ({reason}); falling back to direct mode");
                return None;
            }
        };
        let outcome = run_job_to_completion(&client, full).await;
        if let Err(_close_err) = client.close().await {
            // Best effort: the job's own outcome already landed.
        }
        Some(outcome)
    })
}

/// Submits one `run_update` job and polls `update_job_status` (every
/// [`JOB_POLL_INTERVAL`]) until it reaches a terminal state, printing each
/// newly appeared progress line as it arrives.
async fn run_job_to_completion(client: &DaemonClient, full: bool) -> Result<String, String> {
    let mut submit_args = Map::new();
    submit_args.insert("full".to_owned(), Value::Bool(full));
    let submitted = client
        .call_tool("run_update", Some(submit_args))
        .await
        .map_err(|err| err.to_string())?;
    let job_id = submitted
        .get("job_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "daemon run_update did not return a job_id".to_owned())?;

    let mut printed = 0usize;
    loop {
        let mut status_args = Map::new();
        status_args.insert("job_id".to_owned(), Value::from(job_id));
        let status_value = client
            .call_tool("update_job_status", Some(status_args))
            .await
            .map_err(|err| err.to_string())?;
        let status: JobStatus =
            serde_json::from_value(status_value).map_err(|err| err.to_string())?;

        for line in status.progress.iter().skip(printed) {
            println!("  [daemon] {line}");
        }
        printed = status.progress.len();

        match status.state {
            JobState::Succeeded => {
                return status
                    .summary
                    .ok_or_else(|| "daemon job succeeded with no summary".to_owned());
            }
            JobState::Failed => {
                return Err(status
                    .summary
                    .unwrap_or_else(|| "update failed with no message".to_owned()));
            }
            JobState::Queued | JobState::Running => {
                tokio::time::sleep(JOB_POLL_INTERVAL).await;
            }
        }
    }
}

/// Outcome of [`run_stdio_proxy`].
pub(crate) enum StdioProxyOutcome {
    /// The proxy's daemon connection was established and the byte pump ran
    /// (successfully or not). The caller must NOT fall back to
    /// `codekb_mcp::serve_stdio` here even on `Ran(Err(_))`: the MCP
    /// client's `initialize` handshake has already gone through the daemon
    /// by this point, so re-running the session over the direct path would
    /// not be transparent (this module's doc comment).
    Ran(Result<(), CliError>),
    /// The daemon path could not be established at all (disabled,
    /// unreachable, spawn failed, handshake failed, or the raw proxy socket
    /// could not be opened); a one-line stderr note has already been
    /// printed for every cause except `daemon_disabled()`. The caller
    /// should fall back to `codekb_mcp::serve_stdio`.
    Unavailable,
}

/// Serves `codekb serve --mcp` as a raw byte proxy to the resident daemon
/// (`plan/codekb.md` item 23) instead of running an in-process,
/// updater-less `codekb_mcp::serve_stdio` session: connects via
/// [`ensure_daemon_client`] (auto-spawn, version handshake, and
/// mismatch-restart all apply exactly as they do for [`try_remote_read`]/
/// [`remote_run_update`], including the `daemon_disabled()` short circuit --
/// this module's fork-bomb guard), closes that throwaway handshake
/// connection, opens a second, raw [`tokio::net::UnixStream`] to the same
/// socket, and pumps bytes bidirectionally between it and this process's
/// stdin/stdout ([`pump_stdio_and_socket`]).
///
/// # Why a raw byte pump is a correct MCP proxy
///
/// The pinned `rmcp` 3.1's stdio transport and its Unix-domain-socket
/// transport (`transport-async-rw`, used by [`DaemonClient`] and
/// `codekb_mcp::daemon::serve_uds`) frame messages identically --
/// newline-delimited JSON-RPC, the same codec -- and neither one ever writes
/// anything but JSON-RPC to its output side. Relaying raw bytes in both
/// directions therefore requires no message parsing to remain a
/// spec-correct MCP session from the client's point of view.
///
/// # Effect
///
/// The MCP client's session now runs against the daemon's shared
/// [`codekb_mcp::DaemonState`] instead of a private, updater-less one: it
/// gets the same warm cached `QueryService` a resident daemon's other
/// connections share, and `run_update`/`update_job_status` work (the job
/// runs on the daemon's own worker thread) instead of answering
/// `jobs_unavailable`.
pub(crate) fn run_stdio_proxy(repo: &RepoRoot) -> StdioProxyOutcome {
    if daemon_disabled() {
        return StdioProxyOutcome::Unavailable;
    }
    let socket = socket_path(repo);
    let Ok(runtime) = build_runtime() else {
        return StdioProxyOutcome::Unavailable;
    };
    runtime.block_on(async {
        let client = match ensure_daemon_client(&socket, repo).await {
            Ok(client) => client,
            Err(reason) => {
                eprintln!("codekb: daemon unavailable ({reason}); falling back to direct mode");
                return StdioProxyOutcome::Unavailable;
            }
        };
        if let Err(_close_err) = client.close().await {
            // Best effort: this was only the throwaway handshake
            // connection -- the raw socket connection opened just below is
            // what actually carries the proxied session.
        }
        let stream = match tokio::net::UnixStream::connect(&socket).await {
            Ok(stream) => stream,
            Err(source) => {
                eprintln!(
                    "codekb: daemon unavailable (failed to open the proxy socket: {source}); \
                     falling back to direct mode"
                );
                return StdioProxyOutcome::Unavailable;
            }
        };
        StdioProxyOutcome::Ran(
            pump_stdio_and_socket(stream)
                .await
                .map_err(CliError::StdioProxy),
        )
    })
}

/// Bidirectionally pumps raw bytes between this process's stdin/stdout and
/// `stream` (a connection to the resident daemon's UDS listener) until the
/// daemon side closes ([`run_stdio_proxy`]'s doc comment on why a raw byte
/// pump is a correct MCP proxy):
///
/// * Client (this process's stdin) EOF: the stdin-side task shuts the
///   daemon-facing write half down -- so the daemon sees EOF on its end of
///   the socket too -- and the daemon-to-stdout copy keeps running
///   UNCANCELLED until the daemon closes, so every queued response byte
///   reaches stdout. (An earlier draft `select!`ed the two copies against
///   each other; `select!` drops the losing future, and a dropped
///   `tokio::io::copy` discards whatever it had read into its internal
///   buffer but not yet written -- a truncated-response race whenever the
///   client closed stdin while a response was in flight.)
/// * Daemon (the UDS read half) EOF -- including because the daemon process
///   died mid-session -- completes the pump, and the stdin-side task is
///   aborted (any unsent stdin bytes have no live recipient). **This is
///   indistinguishable from a normal server exit to the MCP client** on the
///   other end of stdout: there is no MCP-level "the transport died" signal
///   this proxy could inject without becoming more than a byte pump, so a
///   mid-session daemon death is documented here rather than special-cased.
///
/// # Errors
///
/// Returns the underlying [`std::io::Error`] from the daemon-to-stdout copy
/// or the final stdout flush. The stdin-side task's own errors (a write to
/// an already-dead daemon, a failed shutdown) are deliberately not
/// propagated: the daemon-to-stdout side observes the same connection death
/// and reports it, and the stdin task has no channel left to matter through.
async fn pump_stdio_and_socket(stream: tokio::net::UnixStream) -> std::io::Result<()> {
    let (mut daemon_read, mut daemon_write) = tokio::io::split(stream);
    let mut stdout = tokio::io::stdout();

    let stdin_task = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        if let Err(_copy_err) = tokio::io::copy(&mut stdin, &mut daemon_write).await {
            // The daemon side is gone; the read half's EOF (observed by the
            // main pump below) is the authoritative report of that.
        }
        if let Err(_shutdown_err) = daemon_write.shutdown().await {
            // Same: nothing left to shut down cleanly is not actionable
            // here.
        }
    });

    let copy_result = tokio::io::copy(&mut daemon_read, &mut stdout).await;
    stdin_task.abort();
    copy_result?;
    stdout.flush().await?;
    Ok(())
}

/// Ensures a resident, version-matched daemon is reachable for `codekb serve
/// --viz` (`commands::serve::run_viz`), through the exact same auto-spawn/
/// version-handshake path [`try_remote_read`]/[`remote_run_update`] use
/// (this module's doc comment) -- "ensure the daemon like `codekb query`
/// does". Unlike those two, a failure here is NOT a "fall back to the direct
/// path" signal: `codekb-viz`'s dashboard rewrite has no direct path at all
/// (every route answers through the daemon, see that crate's docs), so this
/// function's only two outcomes are "a daemon is up" or a hard error.
///
/// The connection opened to confirm this is closed again immediately:
/// `codekb-viz` opens its own connections against the same socket path as it
/// needs them (`codekb_viz::daemon_link::DaemonLink`, and the background
/// stream poll loop), entirely independently of this one-shot check.
///
/// # Errors
///
/// Returns [`CliError::VizDaemonUnavailable`] if no daemon could be reached,
/// spawned, or version-matched (including under `$CODEKB_NO_DAEMON=1`/the
/// unit-test harness, where the daemon path is structurally disabled --
/// see [`daemon_disabled`]).
pub(crate) fn ensure_viz_daemon(repo: &RepoRoot) -> Result<(), CliError> {
    if daemon_disabled() {
        return Err(CliError::VizDaemonUnavailable {
            reason: "the daemon path is disabled ($CODEKB_NO_DAEMON=1, or running under a test \
                     harness)"
                .to_owned(),
        });
    }
    let socket = socket_path(repo);
    let runtime = build_runtime()?;
    runtime.block_on(async {
        let client = ensure_daemon_client(&socket, repo)
            .await
            .map_err(|reason| CliError::VizDaemonUnavailable { reason })?;
        client
            .close()
            .await
            .map_err(|err| CliError::VizDaemonUnavailable {
                reason: err.to_string(),
            })
    })
}

/// `codekb doctor`'s daemon health check (`commands::doctor::check_daemon`):
/// `Ok(None)` means no socket is present (not running -- not a failure),
/// `Ok(Some(version))` means a live daemon answered its handshake, `Err`
/// means a socket is present but the handshake itself failed.
pub(crate) fn doctor_probe(repo: &RepoRoot) -> Result<Option<String>, String> {
    let socket = socket_path(repo);
    if !socket.exists() {
        return Ok(None);
    }
    let runtime = build_runtime().map_err(|err| err.to_string())?;
    runtime
        .block_on(async {
            let client = DaemonClient::connect(&socket).await?;
            let version = client.server_version();
            client.close().await?;
            Ok::<_, ClientError>(version)
        })
        .map(|version| Some(version.unwrap_or_else(|| "<unknown>".to_owned())))
        .map_err(|err| err.to_string())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    /// Regression pin for the 2026-08-09 fork-bomb OOM incident (see
    /// `daemon_disabled`'s doc comment): inside the unit-test harness the
    /// daemon path must be structurally disabled, regardless of
    /// `$CODEKB_NO_DAEMON`, because auto-spawn would exec the harness
    /// binary itself and libtest would recursively re-run spawning tests.
    #[test]
    fn daemon_is_structurally_disabled_under_the_unit_test_harness() {
        assert!(super::daemon_disabled());
    }

    /// The dispatch entry points must short-circuit to `Unavailable`
    /// (direct path) under the harness without touching sockets or
    /// spawning anything -- exercised through `try_remote_read` on a
    /// freshly created temp repo.
    #[test]
    fn try_remote_read_is_a_noop_under_the_unit_test_harness() {
        let dir = std::env::temp_dir().join(format!(
            "codekb-daemon-guard-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(dir.join(".codekb")).unwrap();
        let repo = codekb_core::RepoRoot::discover(&dir).unwrap();
        assert!(matches!(
            super::try_remote_read(&repo, "knowledge_base_status", None),
            super::RemoteRead::Unavailable
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
