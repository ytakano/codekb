//! [`serve_uds`]: the resident daemon's Unix-domain-socket accept loop
//! (`plan/codekb.md` item 17, Phase B'-2).
//!
//! Every connection accepted here gets its own `rmcp` server
//! ([`crate::server::CodekbServer`]) wrapping the *same* shared
//! [`crate::state::DaemonState`] (see that module's docs for the cached
//! `QueryService`/update-job machinery this buys) -- exactly the same server
//! type [`crate::serve_stdio`] uses over stdio, just handed a
//! [`tokio::net::UnixStream`] instead of stdin/stdout. `rmcp`'s
//! `transport-async-rw` feature gives a `UnixStream` (or any single type
//! implementing both [`tokio::io::AsyncRead`] and [`tokio::io::AsyncWrite`])
//! a blanket `IntoTransport` impl, so no custom transport adapter is needed
//! here at all.
//!
//! # Socket hygiene
//!
//! A path already occupied by a socket file is not necessarily a live
//! daemon: the previous process may have been killed (`SIGKILL`, OOM, power
//! loss) without a chance to clean up. [`serve_uds`] tells the two apart by
//! trying to *connect* to whatever is there first: success means another
//! daemon is genuinely listening ([`crate::error::McpError::DaemonAlreadyRunning`]),
//! any failure means the socket file is stale and is unlinked before this
//! process binds its own listener there.
//!
//! # Idle exit
//!
//! A background task wakes on a short interval and exits the whole process
//! -- via `crate::state::DaemonState::request_shutdown`'s same signal --
//! once zero connections have been open for at least `opts.idle_timeout`
//! (default 30 minutes). A resident daemon that nobody is using should not
//! outlive its usefulness indefinitely; the next CLI invocation's
//! auto-spawn (`codekb-cli`'s `commands::daemon`) brings up a fresh one on
//! demand.
//!
//! # Signals
//!
//! `accept_loop` selects on three Unix signals in addition to the
//! `shutdown` [`tokio::sync::Notify`]: `SIGTERM` and `SIGINT` both trigger
//! the same graceful shutdown as the `shutdown` tool (unlinking the socket
//! and pid file before exiting), while `SIGHUP` is deliberately ignored --
//! logged to stderr and the loop continues -- since a resident daemon is
//! designed to outlive the terminal that spawned it; idle exit (above) is
//! the only way an unattended daemon goes away on its own.
//!
//! # File watching (`plan/codekb.md` item 18, Phase C-2)
//!
//! Opt-in (`opts.watch`, `codekb daemon run --watch` or the repository's
//! `[daemon] watch = true`): when enabled, [`serve_uds`] starts a
//! `notify::RecommendedWatcher` on `repo.path()` (recursive) and spawns a
//! task that owns it for the daemon's whole lifetime. That task turns a
//! burst of filesystem events into at most one incremental `codekb update`
//! job at a time:
//!
//! * **Write-class kinds only**: an event is dropped unless its kind is
//!   create/modify/remove (`is_write_kind`). Read-class events (opens,
//!   reads, directory scans) are delivered by `notify` too, and an update's
//!   own source-file reads would otherwise re-trigger the watcher forever.
//! * **Ignore list**: an event is dropped unless at least one of its paths
//!   is outside `.codekb/`, `target/`, `.git/`, and `fixtures/` (relative to
//!   the repository root) -- see `is_ignored_event`. This is mandatory,
//!   not an optimization: `codekb update` itself writes into `.codekb/`, so
//!   without this filter the watcher would trigger an update, observe its
//!   own output as a change, and trigger another update forever.
//! * **Debounce**: after the first relevant event, the task waits for a
//!   quiet period ([`DaemonOptions::watch_debounce`], 2 seconds by default)
//!   with no further relevant event before acting -- every additional event
//!   resets the quiet timer, so a burst of saves (an editor, a `git
//!   checkout`) collapses into one trigger.
//! * **Coalescing**: if the watcher's own previously submitted job is still
//!   `Queued`/`Running`, the task waits for it to reach a terminal state
//!   before submitting the next one, so a fast run of edits never queues up
//!   more than one extra incremental update behind the one already running.
//!
//! A `submit_update_job` failure (or the watcher itself failing to start)
//! never crashes the daemon by silently continuing to watch -- except at
//! startup, where a failure to construct/start the watcher at all fails
//! [`serve_uds`] outright, since watching was explicitly requested.

use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use codekb_core::RepoRoot;
use rmcp::ServiceExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::error::McpError;
use crate::server::CodekbServer;
use crate::state::{DaemonState, JobId, JobState, UpdateRunner};

/// Default idle timeout before the daemon exits on its own: 30 minutes
/// (plan/codekb.md item 17).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(30);

/// How often the idle-exit background task checks whether the daemon has
/// been connection-free for long enough to stop. Deliberately much shorter
/// than any realistic `idle_timeout` so the exit happens close to on time
/// without adding measurable CPU load.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Default quiet period `spawn_watcher`'s debounce loop waits for before
/// acting on a burst of filesystem events (this module's "File watching" doc
/// section).
pub const DEFAULT_WATCH_DEBOUNCE: Duration = Duration::from_secs(2);

/// How often [`wait_for_watch_job`] polls a still-running watcher-submitted
/// job for a terminal state.
const WATCH_JOB_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Directories under the repository root a source-change event is never
/// interesting for (this module's "File watching" doc section): `codekb
/// update` writes into `.codekb/`, build tooling writes into `target/`, and
/// `.git/`/`fixtures/` are never inputs to extraction.
const WATCH_IGNORED_DIRS: [&str; 4] = [".codekb", "target", ".git", "fixtures"];

/// Options for [`serve_uds`].
#[derive(Debug, Clone)]
pub struct DaemonOptions {
    /// How long the daemon may have zero open connections before it exits
    /// on its own. See this module's "Idle exit" doc section.
    pub idle_timeout: Duration,
    /// Overrides the repository's default `.codekb/codekb.sock` path
    /// (`$CODEKB_SOCKET`, resolved by `codekb-cli`, not by this crate).
    pub socket_override: Option<PathBuf>,
    /// Whether to start the opt-in file watcher (this module's "File
    /// watching" doc section). Defaults to `false`.
    pub watch: bool,
    /// The watcher's debounce quiet period. A [`DaemonOptions`] field
    /// (rather than a hardcoded constant) so tests can use a much shorter
    /// one than production's default and observe debouncing without an
    /// actual multi-second wait.
    pub watch_debounce: Duration,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            socket_override: None,
            watch: false,
            watch_debounce: DEFAULT_WATCH_DEBOUNCE,
        }
    }
}

/// Runs the resident daemon for `repo` until it is shut down (the
/// `shutdown` tool, or the idle-exit timer), serving every accepted Unix
/// domain socket connection with a fresh [`CodekbServer`] sharing one
/// [`DaemonState`]. `updater` is injected into that state to back the
/// `run_update` tool's job queue (see `crate::state`'s "The `UpdateRunner`
/// inversion of control" doc section).
///
/// # Errors
///
/// Returns [`McpError::DaemonAlreadyRunning`] if another daemon is already
/// listening on the target socket, [`McpError::DaemonSocketIo`]/
/// [`McpError::DaemonPidIo`] if the socket or pid file cannot be
/// created/removed, [`McpError::Store`] if `repo`'s snapshot database
/// cannot be opened, and [`McpError::DaemonAcceptLoop`] if the listener
/// itself fails (never for a single connection's own error -- see this
/// module's per-connection handling).
pub async fn serve_uds(
    repo: RepoRoot,
    updater: Arc<dyn UpdateRunner>,
    opts: DaemonOptions,
) -> Result<(), McpError> {
    let socket_path = opts
        .socket_override
        .clone()
        .unwrap_or_else(|| repo.daemon_socket_path());
    let pid_path = repo.daemon_pid_path();

    let listener = bind_listener(&socket_path).await?;
    write_pid_file(&pid_path)?;

    let state = DaemonState::open_with_updater(repo, Some(updater))?;
    let shutdown = state.shutdown_signal();
    let connections = Arc::new(AtomicUsize::new(0));
    let last_activity = Arc::new(StdMutex::new(Instant::now()));

    spawn_idle_task(
        Arc::clone(&shutdown),
        Arc::clone(&connections),
        Arc::clone(&last_activity),
        opts.idle_timeout,
        IDLE_CHECK_INTERVAL,
    );

    if opts.watch {
        spawn_watcher(Arc::clone(&state), opts.watch_debounce)?;
    }

    let result = accept_loop(listener, state, shutdown, connections, last_activity).await;

    // Cleanup runs regardless of whether the accept loop returned `Ok`
    // (graceful shutdown/idle exit) or `Err` (a broken listener): either
    // way this process is about to stop being the daemon at `socket_path`,
    // so leaving a stale socket/pid file behind would confuse the next
    // `codekb` invocation's socket-hygiene check.
    let cleanup_result = cleanup(&socket_path, &pid_path);
    match result {
        Ok(()) => cleanup_result,
        // The accept loop's own failure is the primary, actionable error;
        // a secondary cleanup failure on top of it is not additionally
        // surfaced here (mirrors `commands::update::demote_failed_snapshot`'s
        // identical reasoning: replacing the real cause with a bookkeeping
        // error on the way out would only obscure it).
        Err(accept_err) => Err(accept_err),
    }
}

/// Tries to connect to a pre-existing socket at `socket_path`; a successful
/// connect means a live daemon is already there
/// ([`McpError::DaemonAlreadyRunning`]), any failure means it is a stale
/// leftover and is unlinked. Then binds a fresh listener and restricts its
/// permissions to `0600` (owner read/write only -- a Unix domain socket has
/// no notion of "execute", so `0600` is the exact equivalent of the parent
/// `.codekb/` directory's already-restrictive permissions).
async fn bind_listener(socket_path: &Path) -> Result<UnixListener, McpError> {
    if socket_path.exists() {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Err(McpError::DaemonAlreadyRunning {
                path: socket_path.to_path_buf(),
            });
        }
        remove_if_exists(socket_path).map_err(|source| McpError::DaemonSocketIo {
            path: socket_path.to_path_buf(),
            source,
        })?;
    }
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| McpError::DaemonSocketIo {
            path: socket_path.to_path_buf(),
            source,
        })?;
    }
    let listener = UnixListener::bind(socket_path).map_err(|source| McpError::DaemonSocketIo {
        path: socket_path.to_path_buf(),
        source,
    })?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
        |source| McpError::DaemonSocketIo {
            path: socket_path.to_path_buf(),
            source,
        },
    )?;
    Ok(listener)
}

/// Writes this process's pid to `pid_path`, overwriting any previous
/// content (a leftover pid file from a killed daemon is simply replaced,
/// not treated as an error).
fn write_pid_file(pid_path: &Path) -> Result<(), McpError> {
    std::fs::write(pid_path, std::process::id().to_string()).map_err(|source| {
        McpError::DaemonPidIo {
            path: pid_path.to_path_buf(),
            source,
        }
    })
}

/// Removes `path` if it exists; a `NotFound` error is not an error here
/// (the goal, "nothing left at `path`", is already satisfied).
fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(source),
    }
}

/// Removes the daemon's socket and pid files. Called once, on the way out
/// of [`serve_uds`], regardless of why the accept loop stopped.
fn cleanup(socket_path: &Path, pid_path: &Path) -> Result<(), McpError> {
    remove_if_exists(socket_path).map_err(|source| McpError::DaemonSocketIo {
        path: socket_path.to_path_buf(),
        source,
    })?;
    remove_if_exists(pid_path).map_err(|source| McpError::DaemonPidIo {
        path: pid_path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Starts the opt-in file watcher (this module's "File watching" doc
/// section): a `notify::RecommendedWatcher` on `state.repo()`'s path, and a
/// spawned task that owns it for the daemon's whole lifetime and drives the
/// debounce/coalesce loop that turns a quiet period into at most one
/// `submit_update_job` call at a time.
///
/// # Errors
///
/// Returns [`McpError::DaemonWatch`] if the underlying watcher cannot be
/// created or cannot start watching the repository root. Watching was
/// explicitly requested (`opts.watch`), so this failure is not swallowed --
/// [`serve_uds`] propagates it and never starts the daemon in a state where
/// the caller believes watching is active but it silently is not.
fn spawn_watcher(state: Arc<DaemonState>, debounce: Duration) -> Result<(), McpError> {
    use notify::Watcher;

    let repo_root = state.repo().path().to_path_buf();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    let filter_root = repo_root.clone();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        if let Ok(event) = result
            && !is_ignored_event(&filter_root, &event)
            && let Err(_send_err) = tx.send(())
        {
            // An unbounded `send` only fails once the receiver has been
            // dropped, which only happens once the watch task below has
            // already exited (e.g. the daemon is shutting down) -- nothing
            // more to do at that point, and this closure runs on `notify`'s
            // own background thread, not the daemon's async runtime, so
            // there is no `?`/async context to propagate an error through
            // anyway.
        }
    })?;
    watcher.watch(&repo_root, notify::RecursiveMode::Recursive)?;

    tokio::spawn(async move {
        // `watcher` must stay alive for as long as this task runs -- notify
        // stops delivering events as soon as it is dropped -- so it is
        // simply moved in here and never touched again.
        let _watcher = watcher;
        let mut last_job: Option<JobId> = None;
        while rx.recv().await.is_some() {
            // Debounce: keep resetting the quiet timer for as long as
            // further relevant events keep arriving.
            loop {
                match tokio::time::timeout(debounce, rx.recv()).await {
                    Ok(Some(())) => {}
                    Ok(None) => return,
                    Err(_elapsed) => break,
                }
            }
            if let Some(job_id) = last_job {
                wait_for_watch_job(&state, job_id).await;
            }
            match state.submit_update_job(false) {
                Ok(job_id) => {
                    eprintln!("codekb daemon: watch triggered update job {}", job_id.0);
                    last_job = Some(job_id);
                }
                Err(err) => {
                    eprintln!("codekb daemon: watch could not submit update job: {err}");
                }
            }
        }
    });

    Ok(())
}

/// Polls `state.job_status(job_id)` (every [`WATCH_JOB_POLL_INTERVAL`])
/// until it reaches a terminal state, so [`spawn_watcher`] never has more
/// than one of its own jobs in flight at a time. Also returns on any error
/// (an unknown job id, jobs unavailable, a poisoned lock): none of those are
/// a reason to keep the watch task waiting forever, and the next
/// `submit_update_job` call surfaces the same failure again if it persists.
async fn wait_for_watch_job(state: &DaemonState, job_id: JobId) {
    loop {
        match state.job_status(job_id) {
            Ok(status) if matches!(status.state, JobState::Queued | JobState::Running) => {
                tokio::time::sleep(WATCH_JOB_POLL_INTERVAL).await;
            }
            Ok(_) | Err(_) => return,
        }
    }
}

/// `true` iff `event` should not trigger an update: it is not a
/// write-class event at all ([`is_write_kind`]), it carries no path, or
/// every path it carries is ignored by [`is_ignored_path`] (this module's
/// "File watching" doc section).
fn is_ignored_event(repo_root: &Path, event: &notify::Event) -> bool {
    !is_write_kind(event.kind)
        || event.paths.is_empty()
        || event
            .paths
            .iter()
            .all(|path| is_ignored_path(repo_root, path))
}

/// `true` iff `kind` describes a change to the tree's *contents* --
/// create, modify (data, metadata, or rename), or remove.
///
/// Read-class kinds (`Access`: opens, reads, read-only closes) and the
/// catch-all `Any`/`Other` MUST be excluded: `notify`'s inotify backend
/// delivers directory-scan and file-read activity too, and `codekb update`
/// itself reads every source file (content hashing) and walks every crate
/// directory (discovery / rust-analyzer). With reads treated as triggers,
/// each watch-triggered update's own reads re-trigger the next one -- a
/// self-sustaining update loop outside the path filter's reach, observed
/// live on the self repository (dogfooding, 2026-08-09: one `touch`
/// produced an unbounded job 0,1,2,... chain at ~2s intervals until the
/// daemon was stopped).
fn is_write_kind(kind: notify::EventKind) -> bool {
    matches!(
        kind,
        notify::EventKind::Create(_) | notify::EventKind::Modify(_) | notify::EventKind::Remove(_)
    )
}

/// `true` iff `path`, made relative to `repo_root`, starts with one of
/// [`WATCH_IGNORED_DIRS`]. A `path` that cannot be made relative to
/// `repo_root` at all (should not happen -- the watcher only ever watches
/// `repo_root` itself) is conservatively treated as NOT ignored, so an
/// unexpected path shape triggers an update rather than silently vanishing.
fn is_ignored_path(repo_root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(repo_root) else {
        return false;
    };
    matches!(
        relative.components().next(),
        Some(Component::Normal(name))
            if WATCH_IGNORED_DIRS.iter().any(|dir| name == std::ffi::OsStr::new(*dir))
    )
}

/// Spawns the background task that exits the daemon once it has had zero
/// open connections for at least `idle_timeout` (this module's "Idle exit"
/// doc section). Fires `shutdown` via [`tokio::sync::Notify::notify_one`],
/// the same signal the `shutdown` tool uses, so [`accept_loop`] has exactly
/// one place to react to either. `check_interval` is a parameter (rather
/// than always [`IDLE_CHECK_INTERVAL`]) so tests can use a much shorter one
/// than production's 5 seconds and observe idle-exit firing without an
/// actual multi-second wait.
fn spawn_idle_task(
    shutdown: Arc<Notify>,
    connections: Arc<AtomicUsize>,
    last_activity: Arc<StdMutex<Instant>>,
    idle_timeout: Duration,
    check_interval: Duration,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(check_interval);
        loop {
            ticker.tick().await;
            if connections.load(Ordering::SeqCst) != 0 {
                continue;
            }
            let idle_for = match last_activity.lock() {
                Ok(guard) => guard.elapsed(),
                // A poisoned lock here means a previous accessor panicked
                // while holding it; treat that as "not idle yet" rather
                // than guessing, so a transient panic elsewhere cannot
                // spuriously trigger an idle exit.
                Err(_) => Duration::ZERO,
            };
            if idle_for >= idle_timeout {
                shutdown.notify_one();
                return;
            }
        }
    });
}

/// Accepts connections until `shutdown` fires, serving each one on its own
/// spawned task (this module's doc comment). Only a listener-level failure
/// is returned as an `Err` here -- a single connection's own error
/// ([`handle_connection`]) never propagates out of its task.
async fn accept_loop(
    listener: UnixListener,
    state: Arc<DaemonState>,
    shutdown: Arc<Notify>,
    connections: Arc<AtomicUsize>,
    last_activity: Arc<StdMutex<Instant>>,
) -> Result<(), McpError> {
    // `SIGTERM` (the thin client's version-mismatch restart, `codekb daemon
    // stop`'s pid-file fallback, service managers) and `SIGINT` (Ctrl-C on
    // a foreground `codekb daemon run`) must both take the same graceful
    // path as the `shutdown` tool: returning `Ok` here lets `serve_uds`
    // unlink the socket and pid file. Without this the default signal
    // disposition kills the process with the socket file left behind,
    // which stalled the restart flow's socket-gone wait (dogfooding
    // finding 2026-08-09).
    //
    // `SIGHUP` is deliberately NOT one of these: a resident daemon is meant
    // to outlive the terminal that spawned it (plan/codekb.md item 17's
    // whole point -- a warm query model surviving across CLI invocations),
    // but the default `SIGHUP` disposition kills the process, so closing
    // the spawning terminal (or its controlling process exiting) would
    // silently take the daemon down with it. The arm below only logs and
    // lets the loop continue; idle-exit is still the only way an unused
    // daemon goes away on its own.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(McpError::DaemonSignalHandler)?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(McpError::DaemonSignalHandler)?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(McpError::DaemonSignalHandler)?;
    loop {
        tokio::select! {
            () = shutdown.notified() => return Ok(()),
            _ = sigterm.recv() => return Ok(()),
            _ = sigint.recv() => return Ok(()),
            _ = sighup.recv() => {
                eprintln!(
                    "ignoring SIGHUP; the daemon outlives its spawning terminal, idle-exit still applies"
                );
            }
            accepted = listener.accept() => {
                let (stream, _addr) = accepted.map_err(McpError::DaemonAcceptLoop)?;
                connections.fetch_add(1, Ordering::SeqCst);
                touch_activity(&last_activity);

                let connection_id = state.next_connection_id();
                let server = CodekbServer::new(Arc::clone(&state), connection_id);
                let conn_connections = Arc::clone(&connections);
                let conn_activity = Arc::clone(&last_activity);
                tokio::spawn(async move {
                    handle_connection(server, stream).await;
                    conn_connections.fetch_sub(1, Ordering::SeqCst);
                    touch_activity(&conn_activity);
                });
            }
        }
    }
}

/// Records "activity happened now": called when a connection opens *and*
/// when one closes, so the idle timer only starts counting from the last
/// time the connection count actually changed (a poisoned lock is ignored
/// here -- a missed activity timestamp only risks the idle-exit check
/// firing one interval early or late, never an incorrect shutdown of a
/// still-busy daemon, since [`spawn_idle_task`] also checks the live
/// connection count directly).
fn touch_activity(last_activity: &StdMutex<Instant>) {
    if let Ok(mut guard) = last_activity.lock() {
        *guard = Instant::now();
    }
}

/// Drives one accepted connection's MCP session to completion. Every error
/// here -- a failed `initialize` handshake, or the connection ending
/// uncleanly -- is specific to this one client and does not affect the
/// daemon or any other connection, so it is deliberately not propagated
/// anywhere (this function is spawned as its own detached task with no
/// caller to report to).
async fn handle_connection(server: CodekbServer, stream: UnixStream) {
    match server.serve(stream).await {
        Ok(running) => {
            if let Err(_err) = running.waiting().await {
                // This client's connection ended uncleanly (e.g. it was
                // killed mid-request); nothing else to do.
            }
        }
        Err(_err) => {
            // This client's `initialize` handshake failed; nothing else to
            // do.
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    use tokio::sync::Notify;

    use super::spawn_idle_task;

    /// A short interval so these tests observe idle-exit firing without an
    /// actual multi-second wait (see [`spawn_idle_task`]'s doc comment).
    const TEST_CHECK_INTERVAL: Duration = Duration::from_millis(10);

    #[tokio::test]
    async fn idle_task_fires_shutdown_once_connection_free_past_timeout() {
        let shutdown = Arc::new(Notify::new());
        let connections = Arc::new(AtomicUsize::new(0));
        let last_activity = Arc::new(StdMutex::new(Instant::now()));
        spawn_idle_task(
            Arc::clone(&shutdown),
            Arc::clone(&connections),
            Arc::clone(&last_activity),
            Duration::from_millis(20),
            TEST_CHECK_INTERVAL,
        );

        let fired = tokio::time::timeout(Duration::from_secs(2), shutdown.notified()).await;
        assert!(
            fired.is_ok(),
            "idle task must fire shutdown once idle_timeout has elapsed with zero connections"
        );
    }

    #[tokio::test]
    async fn idle_task_does_not_fire_while_a_connection_is_open() {
        let shutdown = Arc::new(Notify::new());
        // A connection is "open" for the whole test: idle-exit must never
        // fire regardless of how much wall-clock time passes.
        let connections = Arc::new(AtomicUsize::new(1));
        let last_activity = Arc::new(StdMutex::new(Instant::now()));
        spawn_idle_task(
            Arc::clone(&shutdown),
            Arc::clone(&connections),
            Arc::clone(&last_activity),
            Duration::from_millis(20),
            TEST_CHECK_INTERVAL,
        );

        let fired = tokio::time::timeout(Duration::from_millis(200), shutdown.notified()).await;
        assert!(
            fired.is_err(),
            "idle task must not fire while a connection is open, no matter how long"
        );
    }

    /// Regression pin for the read-driven self-trigger loop (dogfooding
    /// 2026-08-09, see [`super::is_write_kind`]'s doc comment): `notify`
    /// delivers read-class events too, and `codekb update` reads every
    /// source file, so treating an `Access` event as a trigger makes each
    /// watch-triggered update re-trigger the next one forever.
    #[test]
    fn read_class_events_never_trigger_an_update() {
        use notify::EventKind;
        use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};

        let repo_root = std::path::Path::new("/repo");
        let source_file = repo_root.join("crates/lib/src/lib.rs");
        let event = |kind: EventKind| notify::Event::new(kind).add_path(source_file.clone());

        // Read-class and catch-all kinds are ignored even on a
        // non-ignored source path.
        assert!(super::is_ignored_event(
            repo_root,
            &event(EventKind::Access(AccessKind::Any))
        ));
        assert!(super::is_ignored_event(repo_root, &event(EventKind::Any)));
        assert!(super::is_ignored_event(repo_root, &event(EventKind::Other)));

        // Write-class kinds on the same path do trigger.
        assert!(!super::is_ignored_event(
            repo_root,
            &event(EventKind::Create(CreateKind::File))
        ));
        assert!(!super::is_ignored_event(
            repo_root,
            &event(EventKind::Modify(ModifyKind::Any))
        ));
        assert!(!super::is_ignored_event(
            repo_root,
            &event(EventKind::Remove(RemoveKind::File))
        ));

        // And a write-class kind under an ignored directory stays ignored.
        assert!(super::is_ignored_event(
            repo_root,
            &notify::Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(repo_root.join(".codekb/codekb.db"))
        ));
    }
}
