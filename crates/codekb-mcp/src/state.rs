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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use codekb_core::RepoRoot;
use codekb_query::QueryService;
use codekb_schema::SnapshotId;
use codekb_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

/// Cap on the in-memory live-monitoring event ring (`codekb-viz`'s dashboard
/// rewrite): oldest events are evicted once this many are held. Memory-only,
/// by design -- the ring dies with the daemon process, along with every
/// event it held; nothing here is persisted to the store or the filesystem.
const EVENT_RING_CAPACITY: usize = 4096;

/// Cap on [`QueryEvent::result_symbols`] per event: every `SymbolRef`-shaped
/// object found anywhere in a tool's JSON result (see [`collect_result_symbols`]),
/// deduplicated by `norm_id`, stops being collected once this many have been
/// found -- a bound on both the event's own size and the walk's own work,
/// independent of whatever the query's own `QueryLimits` allowed.
const MAX_RESULT_SYMBOLS: usize = 100;

/// Default/maximum wait for `monitor_poll`'s long-poll (`crate::params::MonitorPollParams::timeout_ms`).
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Top-level parameter fields this crate treats as "the symbol argument" for
/// [`QueryEvent::symbol_arg`] (the investigation-chain view's matching key):
/// checked in order, the first one present and string-valued wins. Every
/// multi-symbol tool (`find_paths`'s `from`/`to`, `explain_relation`'s
/// `root`/`affected`) only contributes its first-listed field here -- a
/// deliberate "best effort" narrowing (`codekb-viz`'s live-monitoring design),
/// not a claim that the other argument never matters to the investigation
/// chain.
const SYMBOL_ARG_FIELDS: [&str; 5] = ["symbol", "from", "root", "to", "affected"];

/// One symbol carried by a recorded tool result (`QueryEvent::result_symbols`):
/// every `codekb_query::SymbolRef` in this crate's responses serializes with
/// exactly these two fields (see [`collect_result_symbols`]), which is also
/// everything the investigation-chain view needs to match a later query's
/// `symbol_arg` against an earlier query's results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultSymbol {
    /// The symbol's snapshot-local normalized id.
    pub norm_id: u32,
    /// The symbol's fully qualified name.
    pub qualified_name: String,
}

/// One recorded MCP tool call, held in [`DaemonState`]'s in-memory event
/// ring for the live-monitoring dashboard (`codekb-viz`'s rewrite). Built by
/// [`build_event`] and appended by [`EventLog::push`]; see this module's
/// "Live-monitoring event ring" doc section below for the recording path and
/// its failure-absorption policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryEvent {
    /// Monotonically increasing sequence number, unique within one daemon
    /// process's lifetime; the cursor `monitor_poll` resumes from.
    pub seq: u64,
    /// Unix milliseconds when this call was recorded.
    pub timestamp_ms: u64,
    /// The connection this call came in on (`CodekbServer::connection_id`).
    pub connection_id: u64,
    /// The tool's name, e.g. `"find_callers"`.
    pub tool: String,
    /// The exact JSON the tool received as its parameters (`{}`/`null` for a
    /// tool that takes none).
    pub params: Value,
    /// Wall-clock time the tool call took to answer, in milliseconds.
    pub duration_ms: u64,
    /// `"ok"` on success, or [`McpError::kind`]'s short classification on
    /// failure.
    pub outcome: String,
    /// Best-effort count of items in the tool's primary result list/object
    /// (see [`extract_result_count`]); `0` for a failed call or a tool with
    /// no result-shaped output.
    pub result_count: usize,
    /// The response envelope's `truncated` flag, `false` if the tool has no
    /// such field.
    pub truncated: bool,
    /// Length of the response envelope's `unresolved_frontier`, `0` if the
    /// tool has no such field.
    pub unresolved_frontier_len: usize,
    /// Length of the response envelope's `empty_candidates`, `0` if the tool
    /// has no such field.
    pub empty_candidates_len: usize,
    /// The response envelope's `snapshot_id`, `None` for a failed call or a
    /// tool with no such field.
    pub snapshot_id: Option<u64>,
    /// Every `SymbolRef`-shaped result found in the tool's JSON output,
    /// capped at [`MAX_RESULT_SYMBOLS`] (see [`collect_result_symbols`]).
    pub result_symbols: Vec<ResultSymbol>,
    /// The raw symbol-shaped argument string this call was made with, if its
    /// params carry one (see [`SYMBOL_ARG_FIELDS`]) -- the investigation-chain
    /// view's matching key.
    pub symbol_arg: Option<String>,
}

/// Result of one [`EventLog::poll`]/[`EventLog::collect_since`] call.
#[derive(Debug, Clone)]
pub(crate) struct PollResult {
    /// Every event with `seq >= cursor` currently in the ring, oldest first.
    pub(crate) events: Vec<QueryEvent>,
    /// The cursor to resume from on the next call.
    pub(crate) next_cursor: u64,
    /// How many events older than the ring's current oldest entry were
    /// requested (i.e. evicted before this call could see them) --
    /// `cursor`'s gap to the oldest surviving `seq`, or `0` if `cursor` is
    /// still covered by what the ring holds.
    pub(crate) dropped: u64,
}

/// Reported by the `monitor_status` tool: a cheap summary of the event ring
/// and this daemon's own lifetime, with no event payloads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MonitorStatus {
    pub(crate) ring_len: usize,
    pub(crate) next_seq: u64,
    pub(crate) connections_seen: u64,
    pub(crate) daemon_started_ms: u64,
}

/// Reads the current wall-clock time as Unix milliseconds.
///
/// # Errors
///
/// Returns [`McpError::ClockUnavailable`] if the system clock is set before
/// the Unix epoch, or if the millisecond count does not fit `u64` (roughly
/// 584 million years past the epoch -- unreachable in practice, but checked
/// rather than assumed, per this project's hardening rules).
fn now_ms() -> Result<u64, McpError> {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| McpError::ClockUnavailable)?;
    u64::try_from(since_epoch.as_millis()).map_err(|_| McpError::ClockUnavailable)
}

/// Renders `elapsed` as whole milliseconds, saturating at [`u64::MAX`] for a
/// (practically unreachable) call that somehow took longer than that many
/// milliseconds to answer -- `QueryEvent::duration_ms` is a monitoring
/// metric, not a correctness-relevant value, so clamping here is the
/// documented behavior rather than a failure this crate has any use
/// propagating (nothing downstream distinguishes "very slow" from
/// "impossibly slow").
fn duration_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Best-effort extraction of "the symbol argument" from a tool call's
/// already-serialized params (see [`SYMBOL_ARG_FIELDS`]).
fn extract_symbol_arg(params: &Value) -> Option<String> {
    let object = params.as_object()?;
    for field in SYMBOL_ARG_FIELDS {
        if let Some(Value::String(text)) = object.get(field) {
            return Some(text.clone());
        }
    }
    None
}

/// Best-effort count of items in `results` (a tool's JSON result, e.g. the
/// `Response<T>::results` field once serialized): an array's length, an
/// object's own array-valued fields summed (covers `ImpactResponse`'s
/// `definitely`/`possibly`/..., `Overrides`'s `overriders`/`overridden`,
/// `EffectReport`'s `direct`/`definitely`/`possibly`), or `1` for anything
/// else shaped like a single result (`SymbolDetails`, `Derivation`,
/// `ContextBundle`).
///
/// # Errors
///
/// Returns [`McpError::CountOverflow`] if summing an object's array lengths
/// would overflow `usize` -- not expected in practice (it would require more
/// array entries across one JSON object than fit in a `usize`), but checked
/// rather than assumed.
fn extract_result_count(results: &Value) -> Result<usize, McpError> {
    match results {
        Value::Array(items) => Ok(items.len()),
        Value::Object(map) => {
            let mut total = 0usize;
            let mut saw_array = false;
            for value in map.values() {
                if let Value::Array(items) = value {
                    saw_array = true;
                    total = total
                        .checked_add(items.len())
                        .ok_or(McpError::CountOverflow)?;
                }
            }
            Ok(if saw_array { total } else { 1 })
        }
        Value::Null => Ok(0),
        _ => Ok(1),
    }
}

/// Recursively collects every `SymbolRef`-shaped JSON object in `value`
/// (this module's `ResultSymbol` doc comment) into `out`, deduplicated by
/// `norm_id` via `seen`, stopping once `out` holds [`MAX_RESULT_SYMBOLS`]
/// entries. Safe on this crate's own already-bounded query responses (never
/// unbounded/adversarial input): recursion depth follows the response's own
/// nesting, which every tool's `QueryLimits` keeps small.
fn collect_result_symbols(value: &Value, out: &mut Vec<ResultSymbol>, seen: &mut HashSet<u32>) {
    if out.len() >= MAX_RESULT_SYMBOLS {
        return;
    }
    match value {
        Value::Object(map) => {
            if let (Some(norm_id_value), Some(Value::String(qualified_name))) =
                (map.get("norm_id"), map.get("qualified_name"))
                && let Some(norm_id) = norm_id_value.as_u64().and_then(|id| u32::try_from(id).ok())
                && seen.insert(norm_id)
                && out.len() < MAX_RESULT_SYMBOLS
            {
                out.push(ResultSymbol {
                    norm_id,
                    qualified_name: qualified_name.clone(),
                });
            }
            for nested in map.values() {
                if out.len() >= MAX_RESULT_SYMBOLS {
                    return;
                }
                collect_result_symbols(nested, out, seen);
            }
        }
        Value::Array(items) => {
            for item in items {
                if out.len() >= MAX_RESULT_SYMBOLS {
                    return;
                }
                collect_result_symbols(item, out, seen);
            }
        }
        _ => {}
    }
}

/// Builds one [`QueryEvent`] for `tool`'s call, given its (serializable)
/// params, wall-clock `elapsed` time, and outcome. The one place every field
/// above is actually computed -- see [`DaemonState::record_event`] for the
/// one place a failure from here is absorbed rather than propagated to the
/// tool's own caller.
///
/// # Errors
///
/// Returns [`McpError::Json`] if `params` cannot be serialized,
/// [`McpError::ClockUnavailable`] if [`now_ms`] fails, or
/// [`McpError::CountOverflow`] if [`extract_result_count`] does.
fn build_event<P: Serialize>(
    connection_id: u64,
    tool: &str,
    params: &P,
    elapsed: Duration,
    result: &Result<Value, McpError>,
) -> Result<QueryEvent, McpError> {
    let params_json = serde_json::to_value(params)?;
    let symbol_arg = extract_symbol_arg(&params_json);
    let timestamp_ms = now_ms()?;

    let (
        outcome,
        result_count,
        truncated,
        unresolved_frontier_len,
        empty_candidates_len,
        snapshot_id,
        result_symbols,
    ) = match result {
        Ok(value) => {
            let result_count = match value.get("results") {
                Some(results) => extract_result_count(results)?,
                None => 0,
            };
            let truncated = value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let unresolved_frontier_len = value
                .get("unresolved_frontier")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let empty_candidates_len = value
                .get("empty_candidates")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let snapshot_id = value.get("snapshot_id").and_then(Value::as_u64);
            let mut result_symbols = Vec::new();
            let mut seen = HashSet::new();
            collect_result_symbols(value, &mut result_symbols, &mut seen);
            (
                "ok".to_owned(),
                result_count,
                truncated,
                unresolved_frontier_len,
                empty_candidates_len,
                snapshot_id,
                result_symbols,
            )
        }
        Err(err) => (err.kind().to_owned(), 0, false, 0, 0, None, Vec::new()),
    };

    Ok(QueryEvent {
        // Assigned by `EventLog::push`, which is the only place a real `seq`
        // is handed out -- this placeholder is never observed by a reader.
        seq: 0,
        timestamp_ms,
        connection_id,
        tool: tool.to_owned(),
        params: params_json,
        duration_ms: duration_ms(elapsed),
        outcome,
        result_count,
        truncated,
        unresolved_frontier_len,
        empty_candidates_len,
        snapshot_id,
        result_symbols,
        symbol_arg,
    })
}

/// Clamps `requested` to [`DEFAULT_POLL_TIMEOUT`]/[`MAX_POLL_TIMEOUT`]
/// (`monitor_poll`'s `timeout_ms` parameter): `None` becomes the default,
/// anything larger than the maximum is capped down to it.
pub(crate) fn clamp_poll_timeout(requested: Option<u64>) -> Duration {
    match requested {
        None => DEFAULT_POLL_TIMEOUT,
        Some(ms) => Duration::from_millis(ms).min(MAX_POLL_TIMEOUT),
    }
}

/// The in-memory live-monitoring event ring (`codekb-viz`'s dashboard
/// rewrite): every recorded [`QueryEvent`], capped at [`EVENT_RING_CAPACITY`],
/// plus the bookkeeping `monitor_poll`/`monitor_status` answer from. Held
/// behind [`DaemonState`], one per daemon process (or per `serve_stdio`
/// session) -- memory-only, by design: it holds no reference to anything
/// durable and is simply dropped when the process exits.
struct EventLog {
    ring: Mutex<VecDeque<QueryEvent>>,
    next_seq: AtomicU64,
    notify: Notify,
    /// Diagnostic-only count of [`build_event`] failures absorbed by
    /// [`DaemonState::record_event`] instead of ever reaching a tool's own
    /// caller (this crate's one sanctioned failure-absorption point -- see
    /// that method's doc comment). Not currently surfaced through any tool;
    /// kept for `cfg(test)` assertions and future diagnostics.
    recording_errors: AtomicU64,
    connections_seen: AtomicU64,
    started_ms: u64,
}

impl EventLog {
    /// # Errors
    ///
    /// Returns [`McpError::ClockUnavailable`] if [`now_ms`] fails while
    /// recording this daemon's own start time.
    fn new() -> Result<Self, McpError> {
        Ok(Self {
            ring: Mutex::new(VecDeque::with_capacity(EVENT_RING_CAPACITY)),
            next_seq: AtomicU64::new(0),
            notify: Notify::new(),
            recording_errors: AtomicU64::new(0),
            connections_seen: AtomicU64::new(0),
            started_ms: now_ms()?,
        })
    }

    /// Assigns and returns the next connection id, also counting it toward
    /// `monitor_status`'s `connections_seen`.
    fn next_connection_id(&self) -> u64 {
        self.connections_seen.fetch_add(1, Ordering::SeqCst)
    }

    /// Appends `event` (assigning it the ring's next `seq`, overwriting
    /// whatever placeholder [`build_event`] left in that field), evicting
    /// the oldest entry first if the ring is already at
    /// [`EVENT_RING_CAPACITY`], then wakes every `monitor_poll` long-poller
    /// via [`Notify::notify_waiters`].
    ///
    /// A poisoned ring lock (only reachable if a previous accessor panicked
    /// while holding it, which no code in this module does) means this one
    /// event is silently not recorded -- never that the panic is escalated
    /// into failing the tool call whose result it was recording (this
    /// module's live-monitoring docs: recording must never break a query).
    fn push(&self, mut event: QueryEvent) {
        event.seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.ring.lock() {
            if guard.len() >= EVENT_RING_CAPACITY {
                guard.pop_front();
            }
            guard.push_back(event);
        }
        self.notify.notify_waiters();
    }

    /// The synchronous half of `monitor_poll`: every event with
    /// `seq >= cursor` currently held, the cursor to resume from, and how
    /// many events were dropped (evicted before this call could see them).
    /// A poisoned ring lock answers as if the ring were currently empty --
    /// the same "never fail the caller" policy as [`EventLog::push`].
    fn collect_since(&self, cursor: u64) -> PollResult {
        let next_seq = self.next_seq.load(Ordering::SeqCst);
        let Ok(guard) = self.ring.lock() else {
            return PollResult {
                events: Vec::new(),
                next_cursor: cursor,
                dropped: 0,
            };
        };
        let oldest_seq = guard.front().map_or(next_seq, |event| event.seq);
        let dropped = oldest_seq.saturating_sub(cursor);
        let events: Vec<QueryEvent> = guard
            .iter()
            .filter(|event| event.seq >= cursor)
            .cloned()
            .collect();
        // `max(cursor, next_seq)`: a normal cursor (at or behind everything
        // recorded so far) resumes from the very latest (`next_seq`); a
        // cursor already ahead of `next_seq` (nothing has reached it yet --
        // e.g. a fresh ring, or a timeout with no events at all) is left
        // unchanged rather than pulled backward, so the caller never skips
        // an event that has not happened yet.
        PollResult {
            events,
            next_cursor: cursor.max(next_seq),
            dropped,
        }
    }

    /// `monitor_poll`'s long-poll: returns immediately if
    /// [`EventLog::collect_since`] already has something to report, else
    /// waits on [`Notify::notified`] (racing a `timeout` sleep) and retries,
    /// until either a new event arrives or `timeout` elapses -- in which
    /// case an empty batch at the same `cursor` is returned (the caller's
    /// next poll simply resumes from where it left off).
    ///
    /// The `notified()` future is created *before* the state check on every
    /// iteration (the standard [`tokio::sync::Notify`] pattern): creating it
    /// after would leave a window in which a [`EventLog::push`] between the
    /// check and the `.await` is missed.
    async fn poll(&self, cursor: u64, timeout: Duration) -> PollResult {
        // Saturating: a pathologically large `timeout` (never one of this
        // module's own bounded constants) simply means "wait until the next
        // event, however long that takes" rather than a hard error a
        // long-poll tool has no good way to report.
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        loop {
            let notified = self.notify.notified();
            let result = self.collect_since(cursor);
            if !result.events.is_empty() {
                return result;
            }
            let now = Instant::now();
            if now >= deadline {
                return result;
            }
            let remaining = deadline.saturating_duration_since(now);
            tokio::select! {
                () = notified => {},
                () = tokio::time::sleep(remaining) => {},
            }
        }
    }

    fn status(&self) -> MonitorStatus {
        let ring_len = self.ring.lock().map_or(0, |guard| guard.len());
        MonitorStatus {
            ring_len,
            next_seq: self.next_seq.load(Ordering::SeqCst),
            connections_seen: self.connections_seen.load(Ordering::SeqCst),
            daemon_started_ms: self.started_ms,
        }
    }
}

/// Shared state behind every tool call: one [`Store`] handle, a cached
/// [`QueryService`] kept in sync with the active snapshot, the live-
/// monitoring event ring (`codekb-viz`'s dashboard rewrite), and (daemon mode
/// only) the update-job queue and the graceful-shutdown signal. See this
/// module's doc comment.
pub struct DaemonState {
    repo: RepoRoot,
    store: Arc<Store>,
    model_cache: Mutex<Option<(SnapshotId, Arc<QueryService>)>>,
    jobs: Option<Jobs>,
    shutdown: Arc<Notify>,
    events: EventLog,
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
            events: EventLog::new()?,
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

    /// Assigns the next connection id for the live-monitoring event ring
    /// (`crate::daemon::accept_loop` calls this once per accepted
    /// connection; `crate::serve_stdio` calls it once for its single
    /// session). See [`QueryEvent::connection_id`].
    pub(crate) fn next_connection_id(&self) -> u64 {
        self.events.next_connection_id()
    }

    /// Records one tool call's [`QueryEvent`] (`crate::server::CodekbServer::record`,
    /// this crate's one shared instrumentation point). `params` is the
    /// tool's already-typed parameters (or `&()` for a tool that takes
    /// none); `result` is exactly what the tool is about to return to its
    /// caller.
    ///
    /// # Failure is absorbed here, never propagated
    ///
    /// This is this crate's one sanctioned failure-absorption point (the
    /// rust-hardening skill's documented exception for event recording): a
    /// [`build_event`] failure (a params-serialization failure, an
    /// unreadable clock, a pathological result-count overflow) increments
    /// [`EventLog::recording_errors`] and is logged to stderr, but never
    /// propagates -- a monitoring side effect must not be able to fail the
    /// query it is merely observing.
    pub(crate) fn record_event<P: Serialize>(
        &self,
        connection_id: u64,
        tool: &str,
        params: &P,
        elapsed: Duration,
        result: &Result<Value, McpError>,
    ) {
        match build_event(connection_id, tool, params, elapsed, result) {
            Ok(event) => self.events.push(event),
            Err(err) => {
                self.events.recording_errors.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "codekb daemon: failed to record a '{tool}' event ({err}); diagnostic \
                     counter incremented, the query result itself is unaffected"
                );
            }
        }
    }

    /// `monitor_poll`'s long-poll (see [`EventLog::poll`]). Deliberately not
    /// itself recorded through [`DaemonState::record_event`] -- the
    /// dashboard observing its own polling would be noise, not signal.
    pub(crate) async fn monitor_poll(&self, cursor: u64, timeout: Duration) -> PollResult {
        self.events.poll(cursor, timeout).await
    }

    /// `monitor_status`'s answer (see [`EventLog::status`]).
    pub(crate) fn monitor_status(&self) -> MonitorStatus {
        self.events.status()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use codekb_core::{Config, RepoRoot, init_repository};
    use serde_json::json;

    use super::{
        DaemonState, EVENT_RING_CAPACITY, EventLog, JobId, JobState, JobStatus, QueryEvent,
        UpdateRunner, build_event,
    };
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

    /// Builds a minimal, distinguishable [`QueryEvent`] for the ring-buffer
    /// tests below (`seq` is always overwritten by [`super::EventLog::push`],
    /// so its placeholder value here is never observed).
    fn sample_event(tool: &str) -> QueryEvent {
        QueryEvent {
            seq: 0,
            timestamp_ms: 0,
            connection_id: 0,
            tool: tool.to_owned(),
            params: json!({}),
            duration_ms: 0,
            outcome: "ok".to_owned(),
            result_count: 0,
            truncated: false,
            unresolved_frontier_len: 0,
            empty_candidates_len: 0,
            snapshot_id: None,
            result_symbols: Vec::new(),
            symbol_arg: None,
        }
    }

    #[test]
    fn ring_buffer_assigns_increasing_seq_and_reports_next_cursor() {
        let log = EventLog::new().unwrap();
        log.push(sample_event("a"));
        log.push(sample_event("b"));
        log.push(sample_event("c"));

        let result = log.collect_since(0);
        assert_eq!(result.events.len(), 3);
        assert_eq!(
            result.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(result.next_cursor, 3);
        assert_eq!(result.dropped, 0);

        // A cursor part-way through only returns what's at or after it.
        let partial = log.collect_since(2);
        assert_eq!(partial.events.len(), 1);
        assert_eq!(partial.events[0].tool, "c");
    }

    #[test]
    fn ring_buffer_evicts_oldest_beyond_capacity_and_reports_dropped() {
        let log = EventLog::new().unwrap();
        // One more than the cap: the very first event (seq 0) must be
        // evicted once the `EVENT_RING_CAPACITY`-th one is pushed.
        for i in 0..=EVENT_RING_CAPACITY {
            log.push(sample_event(&i.to_string()));
        }

        let result = log.collect_since(0);
        assert_eq!(result.events.len(), EVENT_RING_CAPACITY);
        assert_eq!(
            result.events.first().unwrap().seq,
            1,
            "the oldest surviving event must be seq 1, not the evicted seq 0"
        );
        assert_eq!(
            result.next_cursor,
            u64::try_from(EVENT_RING_CAPACITY + 1).unwrap()
        );
        // Asking from cursor 0 (evicted) reports exactly one dropped event.
        assert_eq!(result.dropped, 1);

        // Asking from a still-held cursor reports no drops at all.
        let no_drop = log.collect_since(1);
        assert_eq!(no_drop.dropped, 0);
    }

    #[tokio::test]
    async fn poll_returns_immediately_when_events_are_already_present() {
        let log = EventLog::new().unwrap();
        log.push(sample_event("already-there"));

        let result =
            tokio::time::timeout(Duration::from_secs(2), log.poll(0, Duration::from_secs(10)))
                .await
                .expect("poll must not itself hang when events are already available");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].tool, "already-there");
    }

    /// The long-poll timeout test the spec calls for: a short timeout with
    /// no events arriving must return an empty batch at the *same* cursor,
    /// not hang or error, once the timeout elapses.
    #[tokio::test]
    async fn poll_times_out_with_empty_result_and_unchanged_cursor() {
        let log = EventLog::new().unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            log.poll(7, Duration::from_millis(50)),
        )
        .await
        .expect("poll must return once its own timeout elapses");
        assert!(result.events.is_empty());
        assert_eq!(result.next_cursor, 7);
        assert_eq!(result.dropped, 0);
    }

    #[tokio::test]
    async fn poll_wakes_up_as_soon_as_a_matching_event_is_pushed() {
        let log = Arc::new(EventLog::new().unwrap());
        let waiter = Arc::clone(&log);
        let handle = tokio::spawn(async move { waiter.poll(0, Duration::from_secs(5)).await });

        // Give the poll task a moment to start waiting on `Notify`, then
        // push an event; the poll must return well before its 5s timeout.
        tokio::time::sleep(Duration::from_millis(20)).await;
        log.push(sample_event("wakes-the-poller"));

        let result = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("push must wake the long-poller long before its own timeout")
            .expect("poll task must not panic");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].tool, "wakes-the-poller");
    }

    #[test]
    fn build_event_records_ok_outcome_and_extracts_envelope_fields() {
        #[derive(serde::Serialize)]
        struct Params {
            symbol: String,
        }
        let params = Params {
            symbol: "app::Foo".to_owned(),
        };
        let value = json!({
            "snapshot_id": 5,
            "semantic_coverage": {},
            "results": [
                { "norm_id": 1, "qualified_name": "app::Foo", "kind": "function" },
                { "norm_id": 2, "qualified_name": "app::Bar", "kind": "function" },
            ],
            "unresolved_frontier": [1, 2, 3],
            "empty_candidates": [],
            "truncated": true,
            "diagnostics": [],
        });
        let event = build_event(
            0,
            "search_symbols",
            &params,
            Duration::from_millis(12),
            &Ok(value),
        )
        .unwrap();

        assert_eq!(event.outcome, "ok");
        assert_eq!(event.result_count, 2);
        assert!(event.truncated);
        assert_eq!(event.unresolved_frontier_len, 3);
        assert_eq!(event.empty_candidates_len, 0);
        assert_eq!(event.snapshot_id, Some(5));
        assert_eq!(event.symbol_arg.as_deref(), Some("app::Foo"));
        assert_eq!(event.duration_ms, 12);
        let names: Vec<&str> = event
            .result_symbols
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(names, vec!["app::Foo", "app::Bar"]);
    }

    #[test]
    fn build_event_records_error_kind_as_outcome() {
        #[derive(serde::Serialize)]
        struct Params {
            symbol: String,
        }
        let params = Params {
            symbol: "app::Missing".to_owned(),
        };
        let event = build_event(
            3,
            "get_symbol",
            &params,
            Duration::from_millis(1),
            &Err(McpError::NoActiveSnapshot),
        )
        .unwrap();

        assert_eq!(event.outcome, "no_active_snapshot");
        assert_eq!(event.result_count, 0);
        assert_eq!(event.connection_id, 3);
        assert_eq!(event.symbol_arg.as_deref(), Some("app::Missing"));
    }
}
