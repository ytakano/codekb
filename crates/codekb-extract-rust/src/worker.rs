//! Spawns `codekb-ra-worker`, decodes its extractor-protocol session, and
//! enforces a wall-clock timeout (plan/codekb.md Phase 4:
//! "codekb-extract-rust lifecycle management"). Mirrors
//! `codekb-extract-cxx`'s `run_driver` almost exactly: same timeout-without-
//! unsound-cross-thread-signaling design, same concurrent stderr draining,
//! same [`RaWorkerConfig::memory_limit_bytes`]/
//! [`RaWorkerConfig::cpu_time_limit_secs`] enforcement via a `pre_exec`
//! `setrlimit` hook on Unix (plan/codekb.md Phase 15 security requirement:
//! "Extractor CPU, memory, and time limits"; a child killed by a limit
//! surfaces as [`ExtractRustError::WorkerExit`], the same path as any other
//! worker crash). See that module's doc comments for the full rationale;
//! only the process's argument list and the target-selection type differ
//! here.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use codekb_schema::{
    BuildContextId, ExtractorDiagnostic, ExtractorOutputHeader, ExtractorSession, ExtractorSummary,
    FactBatch, ProtocolError, SessionEvent,
};

use crate::config::{RaWorkerConfig, RustTarget};
use crate::error::ExtractRustError;

/// Maximum number of trailing stderr bytes kept for
/// [`ExtractRustError::WorkerExit`].
const STDERR_TAIL_LEN: usize = 4096;

/// The decoded result of one `codekb-ra-worker` run that completed a
/// well-formed protocol session.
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

/// What the reader thread sends back once the worker's stdout stream ends,
/// one way or another.
enum ReaderMessage {
    /// A complete protocol session was decoded.
    Session {
        header: ExtractorOutputHeader,
        batches: Vec<FactBatch>,
        diagnostics: Vec<ExtractorDiagnostic>,
        summary: ExtractorSummary,
    },
    /// The stream violated the protocol before a `Done` message was seen.
    ProtocolFailure(ProtocolError),
    /// The stream ended cleanly (`ExtractorSession::next_event` returned
    /// `Ok(None)`) without a `Done` ever being observed by this reader. Per
    /// `ExtractorSession`'s own contract this cannot happen (see
    /// `codekb-extract-cxx/src/driver.rs`'s identical variant for the full
    /// argument); modeled as data rather than `unreachable!()` per the
    /// no-panics hardening rule.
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
/// host triple, since the two are not equivalent there).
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
) -> Result<RustExtraction, ExtractRustError> {
    let mut command = Command::new(&config.binary);
    command
        .arg("--workspace-root")
        .arg(workspace_root)
        .arg("--build-context")
        .arg(build_context.0.to_string())
        .arg("--package")
        .arg(package)
        .arg("--target")
        .arg(target.to_cli_arg());
    if config.run_build_scripts {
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
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_resource_limits(&mut command, config);
    let mut child = command.spawn().map_err(|source| ExtractRustError::Spawn {
        binary: config.binary.clone(),
        source,
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExtractRustError::Internal("ra worker stdout was not piped".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ExtractRustError::Internal("ra worker stderr was not piped".to_owned()))?;

    let (reader_tx, reader_rx) = mpsc::channel::<ReaderMessage>();
    thread::spawn(move || {
        let message = pump_session(BufReader::new(stdout));
        if reader_tx.send(message).is_err() {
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

    match reader_rx.recv_timeout(config.timeout) {
        Ok(ReaderMessage::Session {
            header,
            batches,
            diagnostics,
            summary,
        }) => {
            // Reap the child so it never becomes a zombie. Its exit status
            // is deliberately not consulted here: a completed protocol
            // session is success regardless of the process's own exit
            // code (see this function's doc comment).
            reap_child(&mut child)?;
            Ok(RustExtraction {
                header,
                batches,
                diagnostics,
                summary,
            })
        }
        Ok(ReaderMessage::ProtocolFailure(source)) => {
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
        Ok(ReaderMessage::ImpossibleCleanEndWithoutDone) => {
            reap_child(&mut child)?;
            Err(ExtractRustError::Internal(
                "ra worker session ended cleanly without a Done message".to_owned(),
            ))
        }
        Err(RecvTimeoutError::Timeout) => {
            kill_child(&mut child)?;
            reap_child(&mut child)?;
            Err(ExtractRustError::Timeout {
                seconds: config.timeout.as_secs(),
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

/// Reads and decodes one extractor-protocol session from `reader` to
/// completion (or to its first failure).
fn pump_session<R: Read>(reader: R) -> ReaderMessage {
    let mut session = ExtractorSession::new(reader);
    let header = match session.header() {
        Ok(header) => header.clone(),
        Err(err) => return ReaderMessage::ProtocolFailure(err),
    };

    let mut batches = Vec::new();
    let mut diagnostics = Vec::new();
    loop {
        match session.next_event() {
            Ok(Some(SessionEvent::Facts(batch))) => batches.push(batch),
            Ok(Some(SessionEvent::Diagnostic(diagnostic))) => diagnostics.push(diagnostic),
            Ok(Some(SessionEvent::Done(summary))) => {
                return ReaderMessage::Session {
                    header,
                    batches,
                    diagnostics,
                    summary,
                };
            }
            Ok(None) => return ReaderMessage::ImpossibleCleanEndWithoutDone,
            Err(err) => return ReaderMessage::ProtocolFailure(err),
        }
    }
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
