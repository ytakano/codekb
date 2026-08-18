//! Spawns `codekb-ra-worker`, decodes its extractor-protocol session(s), and
//! enforces a wall-clock timeout (plan/codekb.md Phase 4:
//! "codekb-extract-rust lifecycle management"; Remaining-work #12: "one
//! process per (workspace, spec) emitting consecutive protocol sessions
//! from a single rust-analyzer load"). Mirrors `codekb-extract-cxx`'s
//! `run_driver` almost exactly: same timeout-without-unsound-cross-thread-
//! signaling design, same concurrent stderr draining, same
//! [`RaWorkerConfig::memory_limit_bytes`]/[`RaWorkerConfig::cpu_time_limit_secs`]
//! enforcement via a `pre_exec` `setrlimit` hook on Unix (plan/codekb.md
//! Phase 15 security requirement: "Extractor CPU, memory, and time limits";
//! a child killed by a limit surfaces as [`ExtractRustError::WorkerExit`],
//! the same path as any other worker crash). See that module's doc comments
//! for the full rationale; only the process's argument list and the
//! target-selection type differ here.
//!
//! [`run_worker`] (one crate instance, one process) and [`run_worker_batch`]
//! (many crate instances sharing one workspace load, one process) are both
//! thin wrappers over [`run_and_collect`], which owns the spawn/timeout/
//! reap machinery and reads however many consecutive protocol sessions the
//! caller expects from the worker's stdout.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use codekb_schema::{
    BuildContextId, ExtractorDiagnostic, ExtractorOutputHeader, ExtractorSession, ExtractorSummary,
    FactBatch, ProtocolError, SessionEvent,
};

use crate::config::{BatchEntry, RaWorkerConfig, RustTarget};
use crate::error::ExtractRustError;

/// Maximum number of trailing stderr bytes kept for
/// [`ExtractRustError::WorkerExit`].
const STDERR_TAIL_LEN: usize = 4096;

/// The base of [`run_worker_batch`]'s scaled timeout, in seconds: rust-
/// analyzer workspace loading dominates a batch's cost regardless of how
/// many crate instances it then extracts, so every batch call gets at least
/// this much (matching [`crate::config`]'s own `DEFAULT_TIMEOUT_SECS` for a
/// single-crate [`run_worker`] call).
const BATCH_BASE_TIMEOUT_SECS: u64 = 300;

/// Additional seconds [`run_worker_batch`]'s scaled timeout grants per batch
/// entry, on top of [`BATCH_BASE_TIMEOUT_SECS`].
const BATCH_PER_ENTRY_TIMEOUT_SECS: u64 = 30;

/// Upper bound on [`run_worker_batch`]'s scaled timeout, in seconds,
/// regardless of how large `entries` is.
const BATCH_MAX_TIMEOUT_SECS: u64 = 3600;

/// The decoded result of one `codekb-ra-worker` protocol session that
/// completed normally.
///
/// "Completed" means the worker sent a `Header`, any number of
/// `Facts`/`Diagnostic` messages, then `Done` -- `summary.failed` may still
/// be `true` if the crate instance itself could not be fully extracted.
/// That is data about the crate instance for the caller to record, not a
/// process error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustExtraction {
    pub header: ExtractorOutputHeader,
    pub batches: Vec<FactBatch>,
    pub diagnostics: Vec<ExtractorDiagnostic>,
    pub summary: ExtractorSummary,
}

impl From<PumpedSession> for RustExtraction {
    fn from(session: PumpedSession) -> Self {
        Self {
            header: session.header,
            batches: session.batches,
            diagnostics: session.diagnostics,
            summary: session.summary,
        }
    }
}

/// One protocol session read to completion by [`pump_sessions`], before it
/// is handed back to a caller as a [`RustExtraction`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct PumpedSession {
    header: ExtractorOutputHeader,
    batches: Vec<FactBatch>,
    diagnostics: Vec<ExtractorDiagnostic>,
    summary: ExtractorSummary,
}

/// What the reader thread sends back once it has read as many sessions as
/// requested, or the worker's stdout stream ends first, one way or another.
///
/// Neither failure variant carries whichever sessions were completed before
/// the failure: a batch's sessions are only meaningful together (mirroring
/// `run_worker`'s single-session all-or-nothing contract), so a protocol
/// violation partway through fails the whole call rather than handing back
/// a partial `Vec`.
enum ReaderOutcome {
    /// Every requested session was decoded completely.
    Sessions(Vec<PumpedSession>),
    /// The stream violated the protocol before the requested number of
    /// sessions could be decoded.
    ProtocolFailure { source: ProtocolError },
    /// The stream ended cleanly (`ExtractorSession::next_event` returned
    /// `Ok(None)`) without that session's `Done` ever being observed by
    /// this reader. Per `ExtractorSession`'s own contract this cannot
    /// happen (see `codekb-extract-cxx/src/driver.rs`'s identical variant
    /// for the full argument); modeled as data rather than `unreachable!()`
    /// per the no-panics hardening rule.
    ImpossibleCleanEndWithoutDone,
}

/// Runs `codekb-ra-worker` against `workspace_root` for `package`'s
/// `target` under `build_context`, and decodes its extractor-protocol
/// session.
///
/// `features`/`no_default_features`/`target_triple` are forwarded verbatim
/// as `--features`/`--no-default-features`/`--target-triple` (see
/// `codekb-ra-worker`'s `cli::Args` and `workspace::load`'s doc comments for
/// their exact semantics -- in particular, `target_triple: None` must reach
/// the worker as the absence of `--target-triple`, never as the resolved
/// host triple, since the two are not equivalent there). `selections` is
/// forwarded verbatim as repeated `--select` flags (empty forwards none);
/// see `codekb_build_rust::RustBuildContext::spec_packages`'s doc comment
/// for what a non-empty selection does.
///
/// # Errors
///
/// Returns [`ExtractRustError::Spawn`] if the worker cannot be started,
/// [`ExtractRustError::Timeout`] if it does not complete a protocol session
/// within `config.timeout`, [`ExtractRustError::Protocol`] if it exits
/// cleanly but its output violates the wire protocol,
/// [`ExtractRustError::WorkerExit`] if it exits (crashes) before completing
/// a protocol session, or [`ExtractRustError::Internal`] if an internal
/// invariant around process/thread lifecycle is violated. A worker that
/// completes a protocol session with `summary.failed = true` is `Ok`: that
/// failure is data about the crate instance, not a process error.
#[expect(
    clippy::too_many_arguments,
    reason = "threads per-context feature/target-triple configuration through the one call \
              that spawns the worker; mirrors codekb-cli's extract_cxx/extract_rust shape"
)]
pub fn run_worker(
    config: &RaWorkerConfig,
    workspace_root: &Path,
    build_context: BuildContextId,
    package: &str,
    target: &RustTarget,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
    selections: &[String],
) -> Result<RustExtraction, ExtractRustError> {
    let mut command = base_command(
        config,
        workspace_root,
        config.run_build_scripts,
        features,
        no_default_features,
        target_triple,
        selections,
    );
    command
        .arg("--build-context")
        .arg(build_context.0.to_string())
        .arg("--package")
        .arg(package)
        .arg("--target")
        .arg(target.to_cli_arg());

    let sessions = run_and_collect(command, config.timeout, 1)?;
    sessions.into_iter().next().ok_or_else(|| {
        ExtractRustError::Internal(
            "ra worker produced no session for a single-crate request".to_owned(),
        )
    })
}

/// Runs `codekb-ra-worker --batch` once against `workspace_root`, loading
/// the workspace a single time and extracting every crate instance named by
/// `entries` from that one load (plan/codekb.md Remaining-work #12): far
/// cheaper than one [`run_worker`] call per entry when, as is always the
/// case for one call here, every entry shares the same workspace, features,
/// `no_default_features`, target triple, and `run_build_scripts` (a batch
/// is built from crate instances that already share one
/// `[[rust.contexts]]` spec by construction; see `codekb-cli`'s per-spec
/// grouping).
///
/// The returned `Vec<RustExtraction>` has exactly `entries.len()` elements,
/// one per entry, in `entries`' order, each verified to carry that entry's
/// requested `build_context` in its header.
///
/// Ignores [`RaWorkerConfig::timeout`]: instead this scales with batch size
/// (base 300s, `+` 30s per entry, capped at 3600s) since a large batch's
/// wall-clock cost grows with how many crate instances it extracts, not
/// just with the one shared workspace load a fixed timeout was sized for.
///
/// # Errors
///
/// Returns [`ExtractRustError::Spawn`] if the worker cannot be started,
/// [`ExtractRustError::Timeout`] if it does not complete every requested
/// session within the scaled timeout, [`ExtractRustError::Protocol`] if it
/// exits cleanly but its output violates the wire protocol,
/// [`ExtractRustError::WorkerExit`] if it exits (crashes) before completing
/// every requested session, [`ExtractRustError::BatchHeaderMismatch`] if a
/// returned session's header does not carry the `build_context` its entry
/// requested, or [`ExtractRustError::Internal`] for any other violated
/// invariant. A session that completes with `summary.failed = true` is
/// still `Ok`: a per-entry failure (an unknown package/target, or an
/// extraction error) is reported that way by the worker rather than
/// aborting the rest of the batch, and is data about that crate instance,
/// not a process error.
#[expect(
    clippy::too_many_arguments,
    reason = "threads per-context feature/target-triple/selection configuration through the \
              one call that spawns the worker; mirrors run_worker's own shape"
)]
pub fn run_worker_batch(
    config: &RaWorkerConfig,
    workspace_root: &Path,
    entries: &[BatchEntry],
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
    run_build_scripts: bool,
    selections: &[String],
) -> Result<Vec<RustExtraction>, ExtractRustError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let spec_file = BatchSpecFile::write(entries)?;
    let mut command = base_command(
        config,
        workspace_root,
        run_build_scripts,
        features,
        no_default_features,
        target_triple,
        selections,
    );
    command.arg("--batch").arg(&spec_file.path);

    let timeout = batch_timeout(entries.len())?;
    let extractions = run_and_collect(command, timeout, entries.len())?;
    verify_batch_headers(entries, &extractions)?;
    Ok(extractions)
}

/// The scaled wall-clock budget [`run_worker_batch`] allows one batch
/// invocation: [`BATCH_BASE_TIMEOUT_SECS`] plus [`BATCH_PER_ENTRY_TIMEOUT_SECS`]
/// per entry, capped at [`BATCH_MAX_TIMEOUT_SECS`].
fn batch_timeout(entry_count: usize) -> Result<Duration, ExtractRustError> {
    let count = u64::try_from(entry_count).map_err(|_| {
        ExtractRustError::Internal("batch entry count does not fit a u64".to_owned())
    })?;
    let extra = count
        .checked_mul(BATCH_PER_ENTRY_TIMEOUT_SECS)
        .ok_or_else(|| {
            ExtractRustError::Internal("batch timeout calculation overflowed".to_owned())
        })?;
    let total = BATCH_BASE_TIMEOUT_SECS.checked_add(extra).ok_or_else(|| {
        ExtractRustError::Internal("batch timeout calculation overflowed".to_owned())
    })?;
    Ok(Duration::from_secs(total.min(BATCH_MAX_TIMEOUT_SECS)))
}

/// Checks that `extractions` (as returned by [`run_worker_batch`]) carries,
/// at each position, the `build_context` the matching entry of `entries`
/// requested.
///
/// # Errors
///
/// Returns [`ExtractRustError::Internal`] if the two slices have different
/// lengths (an invariant [`pump_sessions`] should already make impossible
/// on the success path), or [`ExtractRustError::BatchHeaderMismatch`] at
/// the first position whose header disagrees.
fn verify_batch_headers(
    entries: &[BatchEntry],
    extractions: &[RustExtraction],
) -> Result<(), ExtractRustError> {
    if entries.len() != extractions.len() {
        return Err(ExtractRustError::Internal(format!(
            "ra worker batch returned {} sessions for {} requested entries",
            extractions.len(),
            entries.len()
        )));
    }
    for (index, (entry, extraction)) in entries.iter().zip(extractions.iter()).enumerate() {
        if extraction.header.build_context != entry.build_context {
            return Err(ExtractRustError::BatchHeaderMismatch {
                index,
                requested: entry.build_context,
                reported: extraction.header.build_context,
            });
        }
    }
    Ok(())
}

/// A `codekb-ra-worker --batch` input file written to a unique path under
/// the system temp directory for one [`run_worker_batch`] call, removed
/// (best-effort) when dropped.
struct BatchSpecFile {
    path: PathBuf,
}

impl BatchSpecFile {
    /// Writes `entries` as the JSON-Lines format `codekb-ra-worker
    /// --batch` expects: one `{"build_context": u32, "package": "name",
    /// "target": "lib"|"bin:NAME"|"proc-macro"}` object per line, in
    /// `entries`' order.
    fn write(entries: &[BatchEntry]) -> Result<Self, ExtractRustError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "codekb-ra-worker-batch-{}-{unique}.jsonl",
            std::process::id()
        ));

        let mut contents = String::new();
        for entry in entries {
            let line = serde_json::json!({
                "build_context": entry.build_context.0,
                "package": entry.package,
                "target": entry.target.to_cli_arg(),
            })
            .to_string();
            contents.push_str(&line);
            contents.push('\n');
        }
        std::fs::write(&path, contents).map_err(|source| {
            ExtractRustError::Internal(format!(
                "failed to write ra worker batch spec file {}: {source}",
                path.display()
            ))
        })?;
        Ok(Self { path })
    }
}

impl Drop for BatchSpecFile {
    fn drop(&mut self) {
        if std::fs::remove_file(&self.path).is_err() {
            // Best-effort cleanup of scratch data written by `Self::write`;
            // there is nothing meaningful to propagate a failure to from
            // within `Drop`, and a leftover temp file is not a correctness
            // problem for any caller.
        }
    }
}

/// Builds the `codekb-ra-worker` [`Command`] shared by [`run_worker`] and
/// [`run_worker_batch`]: `--workspace-root` plus every process-level flag
/// (`--run-build-scripts`, `--features`, `--no-default-features`,
/// `--target-triple`, `--select`), stdio wiring, and resource limits. The
/// caller adds whichever selection arguments distinguish the two modes
/// (`--build-context`/`--package`/`--target` for one crate instance, or
/// `--batch` for many).
fn base_command(
    config: &RaWorkerConfig,
    workspace_root: &Path,
    run_build_scripts: bool,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
    selections: &[String],
) -> Command {
    let mut command = Command::new(&config.binary);
    command.arg("--workspace-root").arg(workspace_root);
    if run_build_scripts {
        command.arg("--run-build-scripts");
    }
    for feature in features {
        command.arg("--features").arg(feature);
    }
    if no_default_features {
        command.arg("--no-default-features");
    }
    if let Some(triple) = target_triple {
        command.arg("--target-triple").arg(triple);
    }
    for package in selections {
        command.arg("--select").arg(package);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_resource_limits(&mut command, config);
    command
}

/// Spawns `command`, reads exactly `expected_sessions` consecutive
/// extractor-protocol sessions from its stdout (via [`pump_sessions`]),
/// and enforces `timeout` on the whole run.
///
/// # Errors
///
/// See [`run_worker`]/[`run_worker_batch`]'s doc comments; this function is
/// the shared implementation behind both.
fn run_and_collect(
    mut command: Command,
    timeout: Duration,
    expected_sessions: usize,
) -> Result<Vec<RustExtraction>, ExtractRustError> {
    let binary = PathBuf::from(command.get_program());
    let mut child = command
        .spawn()
        .map_err(|source| ExtractRustError::Spawn { binary, source })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExtractRustError::Internal("ra worker stdout was not piped".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ExtractRustError::Internal("ra worker stderr was not piped".to_owned()))?;

    let (reader_tx, reader_rx) = mpsc::channel::<ReaderOutcome>();
    thread::spawn(move || {
        let outcome = pump_sessions(BufReader::new(stdout), expected_sessions);
        if reader_tx.send(outcome).is_err() {
            // The caller already returned (most likely its timeout fired
            // first); there is no one left to deliver this result to.
        }
    });

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let tail = read_stderr_tail(stderr);
        if stderr_tx.send(tail).is_err() {
            // Same rationale as the reader thread above.
        }
    });

    match reader_rx.recv_timeout(timeout) {
        Ok(ReaderOutcome::Sessions(sessions)) => {
            // Reap the child so it never becomes a zombie. Its exit status
            // is deliberately not consulted here: a completed protocol
            // session is success regardless of the process's own exit
            // code (see this function's doc comment).
            reap_child(&mut child)?;
            Ok(sessions.into_iter().map(RustExtraction::from).collect())
        }
        Ok(ReaderOutcome::ProtocolFailure { source }) => {
            let status = reap_child(&mut child)?;
            if status.success() {
                Err(ExtractRustError::Protocol { source })
            } else {
                Err(ExtractRustError::WorkerExit {
                    status,
                    stderr_tail: recv_stderr_tail(&stderr_rx),
                })
            }
        }
        Ok(ReaderOutcome::ImpossibleCleanEndWithoutDone) => {
            reap_child(&mut child)?;
            Err(ExtractRustError::Internal(
                "ra worker session ended cleanly without a Done message".to_owned(),
            ))
        }
        Err(RecvTimeoutError::Timeout) => {
            kill_child(&mut child)?;
            reap_child(&mut child)?;
            Err(ExtractRustError::Timeout {
                seconds: timeout.as_secs(),
            })
        }
        Err(RecvTimeoutError::Disconnected) => {
            reap_child(&mut child)?;
            Err(ExtractRustError::Internal(
                "ra worker reader thread ended without a result".to_owned(),
            ))
        }
    }
}

/// Probes the currently-installed `codekb-ra-worker`'s extractor version
/// (plan/codekb.md's live extractor-version staleness fix): locates it
/// ([`crate::locate_worker`]) and runs it with `--print-extractor-version`.
///
/// Returns `None` -- never an error -- whenever the version cannot be
/// determined: no worker is located at all, it fails to spawn, it exits with
/// a non-zero status, or its trimmed stdout is empty. A caller that gets
/// `None` must skip any extractor-version comparison entirely rather than
/// treat it as "the version is empty"; the existing missing-worker handling
/// elsewhere already covers "extraction is needed but the worker is
/// unavailable", so this probe deliberately does not duplicate that as an
/// error here. Intended to be called once per `codekb update`, not once per
/// crate instance -- the version cannot change mid-update. Mirrors
/// `codekb_extract_cxx::probe_extractor_version` exactly.
#[must_use]
pub fn probe_extractor_version(repo_root: Option<&Path>) -> Option<String> {
    let binary = crate::locate_worker(repo_root)?;
    let Ok(output) = Command::new(&binary)
        .arg("--print-extractor-version")
        .stdin(Stdio::null())
        .output()
    else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

/// Applies `config`'s [`RaWorkerConfig::memory_limit_bytes`]/
/// [`RaWorkerConfig::cpu_time_limit_secs`] to `command` before it is
/// spawned, via a `pre_exec` hook (`plan/codekb.md` Phase 15 security
/// requirement: "Extractor CPU, memory, and time limits"). Enforced only on
/// Unix; on other platforms this is a documented no-op, since `setrlimit`
/// has no portable equivalent there.
#[cfg(unix)]
fn apply_resource_limits(command: &mut Command, config: &RaWorkerConfig) {
    let memory_limit_bytes = config.memory_limit_bytes;
    let cpu_time_limit_secs = config.cpu_time_limit_secs;
    if memory_limit_bytes.is_none() && cpu_time_limit_secs.is_none() {
        return;
    }
    // SAFETY: `pre_exec`'s closure runs in the forked child, after `fork`
    // and before `exec`, when only async-signal-safe operations are sound
    // (the child shares the parent's address space copy-on-write but not
    // its threads, so allocating, taking locks, or touching other Rust
    // runtime state here can deadlock or corrupt state). This closure only
    // calls `set_rlimit`, which itself only calls `libc::setrlimit` --
    // async-signal-safe per POSIX -- and returns; it performs no
    // allocation, locking, or other unsafe-in-a-forked-child operation.
    #[allow(
        unsafe_code,
        reason = "pre_exec's contract requires unsafe; see SAFETY above"
    )]
    unsafe {
        command.pre_exec(move || {
            if let Some(bytes) = memory_limit_bytes {
                set_rlimit(libc::RLIMIT_AS, bytes)?;
            }
            if let Some(secs) = cpu_time_limit_secs {
                set_rlimit(libc::RLIMIT_CPU, secs)?;
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn apply_resource_limits(_command: &mut Command, _config: &RaWorkerConfig) {
    // `RaWorkerConfig::memory_limit_bytes`/`cpu_time_limit_secs` are not
    // enforced on non-Unix platforms: `setrlimit` has no portable
    // equivalent there. Documented limitation (`plan/codekb.md` Phase 15:
    // sandboxing beyond rlimits, and rlimits themselves on non-Unix, are
    // out of scope for this task).
}

/// Sets both the soft and hard limit of `resource` to `value`, for use from
/// within a `pre_exec` closure (see [`apply_resource_limits`]'s `SAFETY`
/// comment for why only this async-signal-safe call is made there).
#[cfg(unix)]
fn set_rlimit(resource: libc::__rlimit_resource_t, value: u64) -> io::Result<()> {
    let rlim_value =
        libc::rlim_t::try_from(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let limit = libc::rlimit {
        rlim_cur: rlim_value,
        rlim_max: rlim_value,
    };
    // SAFETY: `resource` is always one of the `libc::RLIMIT_*` constants
    // passed by `apply_resource_limits`, and `limit` is a fully initialized
    // `libc::rlimit` value; `setrlimit` only reads through the pointer it is
    // given. Async-signal-safe per POSIX, so sound to call from a
    // `pre_exec` closure running in the forked child before `exec`.
    #[allow(unsafe_code, reason = "FFI call to libc::setrlimit; see SAFETY above")]
    let rc = unsafe { libc::setrlimit(resource, &raw const limit) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reads `expected` consecutive extractor-protocol sessions from `reader`
/// to completion (or to the first failure), constructing a fresh
/// [`ExtractorSession`] over `&mut reader` for each one.
///
/// This relies on [`ExtractorSession`]/[`codekb_schema::read_frame`] never
/// reading past a frame's own boundary: each session reads exactly the
/// bytes its own `Header`..`Done` messages occupy and no further, so the
/// same underlying reader can be handed to a brand new `ExtractorSession`
/// immediately afterward and pick up exactly where the previous one left
/// off, with no buffered-but-unconsumed bytes lost between sessions. A
/// clean end-of-stream before a later session's header (the worker exiting
/// after fewer sessions than `expected`) surfaces as that session's
/// `MissingHeader` protocol error, not as a silent short read.
fn pump_sessions<R: Read>(mut reader: R, expected: usize) -> ReaderOutcome {
    let mut completed = Vec::with_capacity(expected);
    for _ in 0..expected {
        let mut session = ExtractorSession::new(&mut reader);
        let header = match session.header() {
            Ok(header) => header.clone(),
            Err(source) => return ReaderOutcome::ProtocolFailure { source },
        };

        let mut batches = Vec::new();
        let mut diagnostics = Vec::new();
        loop {
            match session.next_event() {
                Ok(Some(SessionEvent::Facts(batch))) => batches.push(batch),
                // `codekb-ra-worker` has no per-header-anchor grouping concept
                // (per-header-dedup plan Stage 2 is C++-only) and never sends
                // this message; seeing one here is a protocol violation, not
                // a shape this reader silently tolerates.
                Ok(Some(SessionEvent::FactsGroup(_))) => {
                    return ReaderOutcome::ProtocolFailure {
                        source: ProtocolError::UnexpectedMessage {
                            expected: "facts",
                            got: "facts_group",
                        },
                    };
                }
                Ok(Some(SessionEvent::Diagnostic(diagnostic))) => diagnostics.push(diagnostic),
                Ok(Some(SessionEvent::Done(summary))) => {
                    completed.push(PumpedSession {
                        header,
                        batches,
                        diagnostics,
                        summary,
                    });
                    break;
                }
                Ok(None) => return ReaderOutcome::ImpossibleCleanEndWithoutDone,
                Err(source) => return ReaderOutcome::ProtocolFailure { source },
            }
        }
    }
    ReaderOutcome::Sessions(completed)
}

/// Waits for `child` to exit, so it never becomes a zombie.
fn reap_child(child: &mut Child) -> Result<ExitStatus, ExtractRustError> {
    child.wait().map_err(|source| {
        ExtractRustError::Internal(format!(
            "failed to wait for the ra worker process: {source}"
        ))
    })
}

/// Kills `child` after a timeout. A kill that fails because the child had
/// already exited on its own (a benign race between the timeout firing and
/// the worker finishing) is not an error; any other failure is.
fn kill_child(child: &mut Child) -> Result<(), ExtractRustError> {
    match child.kill() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        Err(err) => Err(ExtractRustError::Internal(format!(
            "failed to kill the ra worker after a timeout: {err}"
        ))),
    }
}

/// Drains `stderr` to end-of-stream, keeping only the last
/// [`STDERR_TAIL_LEN`] bytes so an unbounded amount of worker output cannot
/// make this allocate without limit.
fn read_stderr_tail(mut stderr: ChildStderr) -> String {
    let mut ring: VecDeque<u8> = VecDeque::with_capacity(STDERR_TAIL_LEN);
    let mut chunk = [0_u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in chunk.iter().take(n) {
                    if ring.len() >= STDERR_TAIL_LEN {
                        ring.pop_front();
                    }
                    ring.push_back(byte);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let bytes: Vec<u8> = ring.into_iter().collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Blocks for the stderr tail the stderr-draining thread sends once
/// `stderr` reaches end-of-stream. By the time this is called, the child
/// has already been reaped, so its stderr pipe is closed and that thread
/// has already sent (or is immediately about to send) its final message.
fn recv_stderr_tail(rx: &mpsc::Receiver<String>) -> String {
    // The stderr-draining thread only ever ends after sending its final
    // message, so a disconnected channel here should not happen; if it
    // ever does, an empty tail is not a loss of authoritative data, since
    // this string is diagnostic context attached to a `WorkerExit`/
    // `Internal` error, not the error's identity.
    rx.recv().unwrap_or_default()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use codekb_schema::{
        BuildContextId, ExtractorCapability, ExtractorOutputHeader, ExtractorSummary, Language,
        PROTOCOL_VERSION,
    };

    use super::{ExtractRustError, RustExtraction, batch_timeout, verify_batch_headers};
    use crate::config::{BatchEntry, RustTarget};

    fn sample_header(build_context: u32) -> ExtractorOutputHeader {
        ExtractorOutputHeader {
            protocol_version: PROTOCOL_VERSION,
            schema_version: codekb_schema::SCHEMA_VERSION,
            extractor_name: "codekb-ra-worker".to_owned(),
            extractor_version: "test".to_owned(),
            language: Language::Rust,
            build_context: BuildContextId(build_context),
            capabilities: vec![ExtractorCapability::Symbols],
            active_cfgs: vec![],
        }
    }

    fn sample_extraction(build_context: u32) -> RustExtraction {
        RustExtraction {
            header: sample_header(build_context),
            batches: vec![],
            diagnostics: vec![],
            summary: ExtractorSummary {
                batches_sent: 0,
                facts_sent: 0,
                failed: false,
                failure_reason: None,
            },
        }
    }

    fn sample_entry(build_context: u32, package: &str) -> BatchEntry {
        BatchEntry {
            build_context: BuildContextId(build_context),
            package: package.to_owned(),
            target: RustTarget::Lib,
        }
    }

    #[test]
    fn verify_batch_headers_accepts_matching_build_contexts_in_order() {
        let entries = vec![sample_entry(0, "a"), sample_entry(1, "b")];
        let extractions = vec![sample_extraction(0), sample_extraction(1)];
        assert!(verify_batch_headers(&entries, &extractions).is_ok());
    }

    #[test]
    fn verify_batch_headers_rejects_a_mismatched_build_context() {
        let entries = vec![sample_entry(0, "a"), sample_entry(1, "b")];
        // Session 1 reports build_context 2, not the requested 1.
        let extractions = vec![sample_extraction(0), sample_extraction(2)];
        let err = verify_batch_headers(&entries, &extractions).expect_err("must reject");
        match err {
            ExtractRustError::BatchHeaderMismatch {
                index,
                requested,
                reported,
            } => {
                assert_eq!(index, 1);
                assert_eq!(requested, BuildContextId(1));
                assert_eq!(reported, BuildContextId(2));
            }
            other => panic!("expected BatchHeaderMismatch, got {other:?}"),
        }
    }

    #[test]
    fn verify_batch_headers_rejects_a_session_count_mismatch() {
        let entries = vec![sample_entry(0, "a"), sample_entry(1, "b")];
        let extractions = vec![sample_extraction(0)];
        assert!(verify_batch_headers(&entries, &extractions).is_err());
    }

    #[test]
    fn batch_timeout_scales_with_entry_count() {
        assert_eq!(batch_timeout(1).unwrap().as_secs(), 330);
        assert_eq!(batch_timeout(10).unwrap().as_secs(), 600);
    }

    #[test]
    fn batch_timeout_is_capped() {
        assert_eq!(batch_timeout(1_000).unwrap().as_secs(), 3600);
    }
}
