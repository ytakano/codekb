//! Spawns `codekb-clang-driver`, decodes its extractor-protocol session,
//! and enforces a wall-clock timeout (plan/codekb.md Phase 3:
//! "codekb-extract-cxx process lifecycle").

use std::collections::VecDeque;
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use codekb_schema::{
    BuildContextId, ExtractorDiagnostic, ExtractorOutputHeader, ExtractorSession, ExtractorSummary,
    FactBatch, ProtocolError, SessionEvent,
};

use crate::config::DriverConfig;
use crate::error::ExtractCxxError;

/// Maximum number of trailing stderr bytes kept for
/// [`ExtractCxxError::DriverExit`].
const STDERR_TAIL_LEN: usize = 4096;

/// The decoded result of one `codekb-clang-driver` run that completed a
/// well-formed protocol session.
///
/// "Completed" means the driver sent a `Header`, any number of
/// `Facts`/`Diagnostic` messages, then `Done` — `summary.failed` may still
/// be `true` if the translation unit itself failed to parse. That is data
/// about the translation unit for the caller to record, not a process
/// error (plan/codekb.md Phase 3: "Preserve diagnostics from failed
/// translation units").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CxxExtraction {
    pub header: ExtractorOutputHeader,
    pub batches: Vec<FactBatch>,
    pub diagnostics: Vec<ExtractorDiagnostic>,
    pub summary: ExtractorSummary,
}

/// What the reader thread sends back once the driver's stdout stream ends,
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
    /// `Ok(None)`) without a `Done` ever being observed by this reader.
    ///
    /// Per `ExtractorSession`'s own contract, `next_event` can only return
    /// `Ok(None)` after a *previous* call already yielded `Done` — and this
    /// reader returns immediately the first time it sees `Done`, so it
    /// never calls `next_event` again afterward. This case is therefore
    /// unreachable in practice; it is modeled as data instead of
    /// `unreachable!()` per the no-panics hardening rule, so a violation of
    /// that invariant (e.g. a future change to this reader loop) surfaces
    /// as a typed [`ExtractCxxError::Internal`] rather than a panic.
    ImpossibleCleanEndWithoutDone,
}

/// Runs `codekb-clang-driver` over `compile_commands` for `main_file` under
/// `build_context`, and decodes its extractor-protocol session.
///
/// # Design: timeout without unsound cross-thread signaling
///
/// The driver's stdout is read on a dedicated reader thread, not the
/// calling thread, so the calling thread can wait on that read with a
/// timeout via [`mpsc::Receiver::recv_timeout`]. A second thread drains
/// stderr concurrently (into a bounded tail buffer), which is required
/// regardless of the timeout: if nothing reads stderr while the calling
/// thread blocks on stdout, a driver that writes enough diagnostics to
/// fill the OS pipe buffer would deadlock against it.
///
/// The child process itself stays owned by the calling thread throughout
/// (only its `ChildStdout`/`ChildStderr` handles are moved into the reader
/// threads), so killing it on timeout needs no synchronization: the
/// calling thread simply calls `Child::kill`. That closes the child's
/// pipes, which unblocks both reader threads' blocking reads, so they
/// still terminate promptly even though this function does not wait for
/// them.
///
/// # Errors
///
/// Returns [`ExtractCxxError::Spawn`] if the driver cannot be started,
/// [`ExtractCxxError::Timeout`] if it does not complete a protocol session
/// within `config.timeout`, [`ExtractCxxError::Protocol`] if it exits
/// cleanly but its output violates the wire protocol,
/// [`ExtractCxxError::DriverExit`] if it exits (crashes) before completing
/// a protocol session, or [`ExtractCxxError::Internal`] if an internal
/// invariant around process/thread lifecycle is violated. A driver that
/// completes a protocol session with `summary.failed = true` is `Ok`: that
/// failure is data about the translation unit, not a process error.
pub fn run_driver(
    config: &DriverConfig,
    compile_commands: &Path,
    main_file: &Path,
    build_context: BuildContextId,
) -> Result<CxxExtraction, ExtractCxxError> {
    let mut child = Command::new(&config.binary)
        .arg("--compile-commands")
        .arg(compile_commands)
        .arg("--file")
        .arg(main_file)
        .arg("--build-context")
        .arg(build_context.0.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| ExtractCxxError::Spawn {
            binary: config.binary.clone(),
            source,
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExtractCxxError::Internal("clang driver stdout was not piped".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ExtractCxxError::Internal("clang driver stderr was not piped".to_owned()))?;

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
            Ok(CxxExtraction {
                header,
                batches,
                diagnostics,
                summary,
            })
        }
        Ok(ReaderMessage::ProtocolFailure(source)) => {
            let status = reap_child(&mut child)?;
            if status.success() {
                Err(ExtractCxxError::Protocol { source })
            } else {
                Err(ExtractCxxError::DriverExit {
                    status,
                    stderr_tail: recv_stderr_tail(&stderr_rx),
                })
            }
        }
        Ok(ReaderMessage::ImpossibleCleanEndWithoutDone) => {
            reap_child(&mut child)?;
            Err(ExtractCxxError::Internal(
                "clang driver session ended cleanly without a Done message".to_owned(),
            ))
        }
        Err(RecvTimeoutError::Timeout) => {
            kill_child(&mut child)?;
            reap_child(&mut child)?;
            Err(ExtractCxxError::Timeout {
                seconds: config.timeout.as_secs(),
            })
        }
        Err(RecvTimeoutError::Disconnected) => {
            reap_child(&mut child)?;
            Err(ExtractCxxError::Internal(
                "clang driver reader thread ended without a result".to_owned(),
            ))
        }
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
fn reap_child(child: &mut Child) -> Result<ExitStatus, ExtractCxxError> {
    child.wait().map_err(|source| {
        ExtractCxxError::Internal(format!(
            "failed to wait for the clang driver process: {source}"
        ))
    })
}

/// Kills `child` after a timeout. A kill that fails because the child had
/// already exited on its own (a benign race between the timeout firing and
/// the driver finishing) is not an error; any other failure is.
fn kill_child(child: &mut Child) -> Result<(), ExtractCxxError> {
    match child.kill() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        Err(err) => Err(ExtractCxxError::Internal(format!(
            "failed to kill the clang driver after a timeout: {err}"
        ))),
    }
}

/// Drains `stderr` to end-of-stream, keeping only the last
/// [`STDERR_TAIL_LEN`] bytes so an unbounded amount of driver output cannot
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
    // this string is diagnostic context attached to a `DriverExit`/
    // `Internal` error, not the error's identity.
    rx.recv().unwrap_or_default()
}
