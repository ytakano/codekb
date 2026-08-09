//! [`DaemonState`]: the shared, cacheable state every tool call answers
//! from (`plan/codekb.md` item 17, Phase B'-2).
//!
//! Before this module, every `tool_*` function opened its own [`Store`]
//! handle and rebuilt a [`QueryService`] from scratch on every single call
//! (see `crate::tools`'s old module docs) -- correct, but wasteful: rebuilding
//! the derived query model (the call graph, the Ascent logic inputs) is the
//! dominant cost of a `codekb query` invocation, far more than the
//! underlying SQLite reads. [`DaemonState`] fixes this by holding one
//! [`Store`] handle and one cached [`QueryService`] for the life of a
//! connection (the resident daemon) or a whole `serve_stdio` session (a
//! single MCP client over stdio): [`DaemonState::query_service`] reads the
//! active snapshot id (one cheap SQLite read) and only rebuilds the cached
//! [`QueryService`] when that id changed since the cache was last populated
//! -- exactly the check a concurrent `codekb update` activating a new
//! snapshot needs to be picked up by the very next tool call, at a fraction
//! of the previous per-call cost.
//!
//! This module also owns the Phase B'-2 update-job machinery
//! ([`UpdateRunner`], [`JobId`], [`JobStatus`]): the daemon's `run_update`
//! tool enqueues a job here and returns immediately; a dedicated
//! single-writer `std::thread` (the update pipeline is synchronous, not
//! `async`) drains the queue and reports progress/outcome back through
//! [`DaemonState::job_status`].
//!
//! # The `UpdateRunner` inversion of control
//!
//! `codekb update`'s orchestration (`run_update` in `codekb-cli`'s
//! `commands::update`) lives in `codekb-cli`, which already depends on
//! `codekb-mcp` (for `codekb serve --mcp`). This crate cannot depend back on
//! `codekb-cli` without a dependency cycle, so it cannot call that
//! orchestration directly. [`UpdateRunner`] inverts the dependency instead:
//! this crate defines the trait, and `codekb-cli`'s daemon command module
//! (`commands::daemon`) implements it and injects a `dyn UpdateRunner`
//! into [`DaemonState::open`] at daemon startup. Everything in this crate
//! that needs to run an update goes through the trait object; nothing here
//! knows how an update is actually performed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use codekb_core::RepoRoot;
use codekb_query::QueryService;
use codekb_schema::SnapshotId;
use codekb_store::Store;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::error::McpError;

/// Runs `codekb update` (or `--full`) synchronously, for the daemon's
/// update-job worker thread to call. See this module's doc comment for why
/// this is a trait object injected by `codekb-cli` rather than a direct
/// call.
///
/// Implementations run on a dedicated `std::thread`, never on the daemon's
/// async runtime -- the update pipeline (build discovery, extraction,
/// normalization, validation) is entirely synchronous, and blocking an
/// `async` executor thread for the minutes a full update can take would
/// stall every other connection's tool calls.
pub trait UpdateRunner: Send + Sync {
    /// Runs one update to completion and returns a rendered, human-readable
    /// summary on success (exactly what `codekb update`'s own stdout would
    /// have printed), or an error message on failure.
    ///
    /// # Errors
    ///
    /// Returns `Err(message)` -- a human-readable description, not a
    /// structured error type, since implementations live in `codekb-cli`
    /// (see this module's "The `UpdateRunner` inversion of control" doc
    /// section) and this crate has no error type of `codekb-cli`'s own to
    /// name here -- if the update itself fails for any reason.
    fn run_update(&self, full: bool) -> Result<String, String>;
}

/// Opaque handle to one enqueued update job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct JobId(pub u64);

/// The lifecycle state of one update job.
///
/// Derives [`Deserialize`] (not just [`Serialize`]) so `codekb-cli`'s thin
/// client (`commands::daemon`) can parse `update_job_status`'s JSON answer
/// straight back into this type rather than picking the string apart by
/// hand -- this crate owns both ends of that wire format, unlike
/// `codekb-query`'s `Response<T>`, which this crate deliberately does not
/// gain a dependency-shaped reason to add `Deserialize` to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Enqueued, not yet picked up by the worker thread.
    Queued,
    /// The worker thread is currently running this job's update.
    Running,
    /// The update completed successfully; `summary` on [`JobStatus`] is the
    /// rendered summary.
    Succeeded,
    /// The update failed; `summary` on [`JobStatus`] is the error message.
    Failed,
}

/// A snapshot of one job's progress, returned by the `update_job_status`
/// tool. See [`JobState`]'s doc comment for why this also derives
/// [`Deserialize`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    /// The job's current lifecycle state.
    pub state: JobState,
    /// Coarse phase markers recorded so far (`"queued"`, `"running"`, then
    /// `"succeeded"`/`"failed"`). Deliberately coarse: the update pipeline
    /// itself (`codekb-cli`'s `run_update`) is not instrumented with
    /// progress callbacks (plan/codekb.md item 17 -- "do NOT rewrite update
    /// internals"), so these mark the job's own state transitions rather
    /// than internal update phases.
    pub progress: Vec<String>,
    /// The rendered final summary (success) or error message (failure).
    /// `None` while the job is `queued`/`running`.
    pub summary: Option<String>,
}

/// One job's mutable record, held behind [`Jobs`]'s shared lock.
struct JobRecord {
    state: JobState,
    progress: Vec<String>,
    summary: Option<String>,
}

/// The update-job queue and its single-writer worker thread.
struct Jobs {
    records: Arc<Mutex<HashMap<u64, JobRecord>>>,
    next_id: AtomicU64,
    sender: mpsc::Sender<(u64, bool)>,
}

impl Jobs {
    /// Spawns the dedicated worker thread and returns the queue handle.
    /// `updater` is called exactly once per submitted job, from that thread,
    /// never from the caller of [`Jobs::submit`].
    fn spawn(updater: Arc<dyn UpdateRunner>) -> Self {
        let records: Arc<Mutex<HashMap<u64, JobRecord>>> = Arc::new(Mutex::new(HashMap::new()));
        let (sender, receiver) = mpsc::channel::<(u64, bool)>();
        let worker_records = Arc::clone(&records);
        thread::spawn(move || {
            while let Ok((id, full)) = receiver.recv() {
                Self::mark(&worker_records, id, JobState::Running, "running", None);
                let outcome = updater.run_update(full);
                match outcome {
                    Ok(summary) => {
                        Self::mark(
                            &worker_records,
                            id,
                            JobState::Succeeded,
                            "succeeded",
                            Some(summary),
                        );
                    }
                    Err(message) => {
                        Self::mark(
                            &worker_records,
                            id,
                            JobState::Failed,
                            "failed",
                            Some(message),
                        );
                    }
                }
            }
        });
        Self {
            records,
            next_id: AtomicU64::new(0),
            sender,
        }
    }

    /// Best-effort record update: a poisoned lock here (only reachable if a
    /// previous access panicked while holding it, which never happens in
    /// this module's own code) simply means this particular progress
    /// update is lost; the job's eventual terminal state, if the poison
    /// clears, is still whatever the next successful update leaves behind.
    /// Silently dropping a *lock* is not the same as silently dropping a
    /// *result*: [`Jobs::submit`]/[`Jobs::status`] still surface
    /// [`McpError::JobLockPoisoned`] to their callers when the poison is on
    /// their own critical path.
    fn mark(
        records: &Mutex<HashMap<u64, JobRecord>>,
        id: u64,
        state: JobState,
        phase: &str,
        summary: Option<String>,
    ) {
        if let Ok(mut guard) = records.lock()
            && let Some(record) = guard.get_mut(&id)
        {
            record.state = state;
            record.progress.push(phase.to_owned());
            if summary.is_some() {
                record.summary = summary;
            }
        }
    }

    fn submit(&self, full: bool) -> Result<JobId, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = self.records.lock().map_err(|_| McpError::JobLockPoisoned)?;
            guard.insert(
                id,
                JobRecord {
                    state: JobState::Queued,
                    progress: vec!["queued".to_owned()],
                    summary: None,
                },
            );
        }
        self.sender
            .send((id, full))
            .map_err(|_| McpError::JobWorkerGone)?;
        Ok(JobId(id))
    }

    fn status(&self, id: JobId) -> Result<JobStatus, McpError> {
        let guard = self.records.lock().map_err(|_| McpError::JobLockPoisoned)?;
        let record = guard.get(&id.0).ok_or(McpError::UnknownJob(id.0))?;
        Ok(JobStatus {
            state: record.state,
            progress: record.progress.clone(),
            summary: record.summary.clone(),
        })
    }
}

/// Shared state behind every tool call: one [`Store`] handle, a cached
/// [`QueryService`] kept in sync with the active snapshot, and (daemon mode
/// only) the update-job queue and the graceful-shutdown signal. See this
/// module's doc comment.
pub struct DaemonState {
    repo: RepoRoot,
    store: Arc<Store>,
    model_cache: Mutex<Option<(SnapshotId, Arc<QueryService>)>>,
    jobs: Option<Jobs>,
    shutdown: Arc<Notify>,
}

// A manual (rather than derived) `Debug` impl: `QueryService` (cached inside
// `model_cache`) does not itself implement `Debug`, and this crate does not
// own that type (`codekb-query` is out of Phase B'-2's scope), so deriving
// here is not available. `CodekbServer` (`crate::server`) derives `Debug`
// and needs this; a shallow view naming just the bound repository is enough
// for that purpose.
impl std::fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonState")
            .field("repo", &self.repo)
            .finish_non_exhaustive()
    }
}

impl DaemonState {
    /// Opens `repo`'s store with no update-job support: used by
    /// [`crate::serve_stdio`], where there is no daemon process (and hence
    /// no update-job worker thread) to run `run_update` jobs on. `run_update`/
    /// `update_job_status` answer [`McpError::JobsUnavailable`] in this mode.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Store`] if `repo`'s snapshot database cannot be
    /// opened.
    pub fn open(repo: RepoRoot) -> Result<Arc<Self>, McpError> {
        Self::open_with_updater(repo, None)
    }

    /// Opens `repo`'s store with `updater` wired up to the update-job queue
    /// (used by the resident daemon, `commands::daemon::run` in
    /// `codekb-cli`). See this module's "The `UpdateRunner` inversion of
    /// control" doc section for why `updater` is injected rather than
    /// called directly.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Store`] if `repo`'s snapshot database cannot be
    /// opened.
    pub fn open_with_updater(
        repo: RepoRoot,
        updater: Option<Arc<dyn UpdateRunner>>,
    ) -> Result<Arc<Self>, McpError> {
        let store = Arc::new(Store::open(&repo.db_path())?);
        Ok(Arc::new(Self {
            repo,
            store,
            model_cache: Mutex::new(None),
            jobs: updater.map(Jobs::spawn),
            shutdown: Arc::new(Notify::new()),
        }))
    }

    /// The repository this state is bound to.
    pub(crate) fn repo(&self) -> &RepoRoot {
        &self.repo
    }

    /// The open store handle and the current active snapshot, for tools
    /// that read store/config metadata directly without needing a
    /// [`QueryService`] (`crate::tools::overview`).
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Store`] on a store failure, or
    /// [`McpError::NoActiveSnapshot`] if the repository has no active
    /// snapshot.
    pub(crate) fn store_and_snapshot(&self) -> Result<(Arc<Store>, SnapshotId), McpError> {
        let snapshot = self
            .store
            .active_snapshot()?
            .ok_or(McpError::NoActiveSnapshot)?;
        Ok((Arc::clone(&self.store), snapshot))
    }

    /// Returns a [`QueryService`] over the current active snapshot: the
    /// cached one if the active snapshot has not changed since it was
    /// built, otherwise a freshly built one that replaces the cache (this
    /// module's doc comment).
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Store`] on a store failure,
    /// [`McpError::NoActiveSnapshot`] if the repository has no active
    /// snapshot, [`McpError::Query`] if opening the service fails, and
    /// [`McpError::CachePoisoned`] if a previous panic left the cache's lock
    /// poisoned.
    pub(crate) fn query_service(&self) -> Result<Arc<QueryService>, McpError> {
        let snapshot = self
            .store
            .active_snapshot()?
            .ok_or(McpError::NoActiveSnapshot)?;
        let mut cache = self
            .model_cache
            .lock()
            .map_err(|_| McpError::CachePoisoned)?;
        if let Some((cached_snapshot, service)) = cache.as_ref()
            && *cached_snapshot == snapshot
        {
            return Ok(Arc::clone(service));
        }
        let service = Arc::new(
            QueryService::open(Arc::clone(&self.store), snapshot)?
                .with_graph_cache_dir(self.repo.graph_cache_dir()),
        );
        *cache = Some((snapshot, Arc::clone(&service)));
        Ok(service)
    }

    /// Enqueues an update job (`run_update` tool). See [`McpError::JobsUnavailable`]
    /// for the stdio-mode case.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::JobsUnavailable`] if this state was opened
    /// without an [`UpdateRunner`] (stdio mode), or [`McpError::JobLockPoisoned`]/
    /// [`McpError::JobWorkerGone`] if the job queue itself is broken.
    pub(crate) fn submit_update_job(&self, full: bool) -> Result<JobId, McpError> {
        self.jobs
            .as_ref()
            .ok_or(McpError::JobsUnavailable)?
            .submit(full)
    }

    /// Reads one job's current status (`update_job_status` tool).
    ///
    /// # Errors
    ///
    /// Returns [`McpError::JobsUnavailable`] in stdio mode,
    /// [`McpError::UnknownJob`] if `id` was never submitted (or this process
    /// was restarted since), or [`McpError::JobLockPoisoned`].
    pub(crate) fn job_status(&self, id: JobId) -> Result<JobStatus, McpError> {
        self.jobs
            .as_ref()
            .ok_or(McpError::JobsUnavailable)?
            .status(id)
    }

    /// A clone of the shared shutdown signal: the daemon's accept loop
    /// awaits [`tokio::sync::Notify::notified`] on this handle to know when
    /// to stop (`crate::daemon`); [`DaemonState::request_shutdown`] is what
    /// fires it.
    pub(crate) fn shutdown_signal(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// Requests a graceful shutdown (the `shutdown` tool). Uses
    /// [`tokio::sync::Notify::notify_one`] (not `notify_waiters`) so the
    /// signal is not lost if the accept loop is between `notified().await`
    /// calls when this fires: a permit is stored and consumed by the next
    /// call instead.
    pub(crate) fn request_shutdown(&self) {
        self.shutdown.notify_one();
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use codekb_core::{Config, RepoRoot, init_repository};

    use super::{DaemonState, JobId, JobState, JobStatus, UpdateRunner};
    use crate::error::McpError;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-mcp-state-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        init_repository(&root, &Config::default_for(tag)).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    /// An [`UpdateRunner`] whose outcome and whether it actually ran are
    /// both controlled by the test, for exercising [`Jobs`]'s state machine
    /// without a real `codekb update` toolchain.
    struct FakeUpdater {
        fail: bool,
        ran: Arc<AtomicBool>,
    }

    impl UpdateRunner for FakeUpdater {
        fn run_update(&self, _full: bool) -> Result<String, String> {
            self.ran.store(true, Ordering::SeqCst);
            if self.fail {
                Err("boom".to_owned())
            } else {
                Ok("ok summary".to_owned())
            }
        }
    }

    /// Polls `state.job_status(id)` until it reaches a terminal state,
    /// bounded by a generous wall-clock deadline so a genuine regression
    /// (the worker thread never running the job) fails the test instead of
    /// hanging it.
    fn wait_for_terminal(state: &DaemonState, id: JobId) -> JobStatus {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let status = state.job_status(id).unwrap();
            if matches!(status.state, JobState::Succeeded | JobState::Failed) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "job did not reach a terminal state in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn submitted_job_transitions_queued_running_succeeded() {
        let repo = temp_repo("job-success");
        let ran = Arc::new(AtomicBool::new(false));
        let updater = Arc::new(FakeUpdater {
            fail: false,
            ran: Arc::clone(&ran),
        });
        let state = DaemonState::open_with_updater(repo, Some(updater)).unwrap();

        let job_id = state.submit_update_job(false).unwrap();
        let status = wait_for_terminal(&state, job_id);

        assert_eq!(status.state, JobState::Succeeded);
        assert_eq!(status.summary.as_deref(), Some("ok summary"));
        assert_eq!(status.progress, vec!["queued", "running", "succeeded"]);
        assert!(ran.load(Ordering::SeqCst));
    }

    #[test]
    fn failing_job_transitions_to_failed_with_message() {
        let repo = temp_repo("job-fail");
        let updater = Arc::new(FakeUpdater {
            fail: true,
            ran: Arc::new(AtomicBool::new(false)),
        });
        let state = DaemonState::open_with_updater(repo, Some(updater)).unwrap();

        let job_id = state.submit_update_job(true).unwrap();
        let status = wait_for_terminal(&state, job_id);

        assert_eq!(status.state, JobState::Failed);
        assert_eq!(status.summary.as_deref(), Some("boom"));
        assert_eq!(status.progress, vec!["queued", "running", "failed"]);
    }

    #[test]
    fn unknown_job_id_is_an_error() {
        let repo = temp_repo("job-unknown");
        let updater = Arc::new(FakeUpdater {
            fail: false,
            ran: Arc::new(AtomicBool::new(false)),
        });
        let state = DaemonState::open_with_updater(repo, Some(updater)).unwrap();

        let err = state.job_status(JobId(9999)).unwrap_err();
        assert!(matches!(err, McpError::UnknownJob(9999)));
    }

    #[test]
    fn jobs_are_unavailable_without_an_updater() {
        let repo = temp_repo("job-no-updater");
        let state = DaemonState::open(repo).unwrap();

        let err = state.submit_update_job(false).unwrap_err();
        assert!(matches!(err, McpError::JobsUnavailable));
        let err = state.job_status(JobId(0)).unwrap_err();
        assert!(matches!(err, McpError::JobsUnavailable));
    }
}
