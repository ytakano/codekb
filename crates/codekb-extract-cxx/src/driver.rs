//! Spawns `codekb-clang-driver`, decodes its extractor-protocol session,
//! and enforces a wall-clock timeout (plan/codekb.md Phase 3:
//! "codekb-extract-cxx process lifecycle").
//!
//! It also enforces [`DriverConfig::memory_limit_bytes`]/
//! [`DriverConfig::cpu_time_limit_secs`] on the child process, on Unix, via
//! `setrlimit` from a `pre_exec` hook (plan/codekb.md Phase 15 security
//! requirement: "Extractor CPU, memory, and time limits"). A child killed
//! by one of these limits (`SIGSEGV`/`SIGKILL` from the kernel enforcing
//! `RLIMIT_AS`, `SIGXCPU`/`SIGKILL` from `RLIMIT_CPU`) surfaces through the
//! same path as any other driver crash: a non-zero, signal-terminated exit
//! status decoded as [`ExtractCxxError::DriverExit`]. Full process
//! isolation (namespaces, seccomp) is not implemented here; it is
//! plan/codekb.md Phase 15 future work beyond these resource limits.

use std::collections::{HashSet, VecDeque};
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use codekb_schema::{
    BuildContextId, CallSiteFact, Evidence, ExtractorDiagnostic, ExtractorMessage,
    ExtractorOutputHeader, ExtractorSession, ExtractorSummary, FactBatch, FactsGroup, FileFact,
    ProtocolError, RelationFact, SessionEvent, SymbolFact, write_frame,
};
use sha2::{Digest, Sha256};

use crate::config::DriverConfig;
use crate::error::ExtractCxxError;

/// Shared registry of block content hashes already known to the calling
/// `codekb update` run, consulted by [`run_driver`]'s reader thread to
/// decide whether a BLOCK group's decoded batch is worth retaining in
/// memory (per-header-dedup plan Stage 3, plan/codekb.md item 43).
///
/// "Known" means either: recorded by a previous `codekb update` (seeded
/// once, from `codekb_store::Store::known_block_hashes`, by whichever
/// caller constructs this registry for a run), or ingested earlier in the
/// SAME run and already durably committed ([`Self::insert`] is called only
/// after that commit succeeds — see `codekb-cli`'s `ingest_cxx_extraction`).
/// A hash NOT in this set when a reader thread checks it is not
/// necessarily new content: it may simply not have been committed yet (a
/// sibling translation unit extracting the very same header concurrently,
/// within the same extraction window). That is an accepted, bounded cost
/// (this module's "Stage 3" doc note): the decoded batch is kept an extra
/// time within one window rather than dropped, but ingestion — which
/// checks this same registry again, strictly after every earlier entry's
/// ingestion has already committed — always recognizes and shares it,
/// never writes it twice.
///
/// Cheap to check and to update: this is a lookup/insert into a `HashSet`
/// under a `Mutex`, never a database round trip itself — the run-level
/// caller is responsible for keeping it in sync with the store.
#[derive(Debug, Default)]
pub struct KnownBlocks {
    hashes: Mutex<HashSet<String>>,
}

impl KnownBlocks {
    /// Creates a registry seeded with `initial` (typically every block
    /// hash already recorded by a previous `codekb update`,
    /// `codekb_store::Store::known_block_hashes`).
    #[must_use]
    pub fn new(initial: impl IntoIterator<Item = String>) -> Self {
        Self {
            hashes: Mutex::new(initial.into_iter().collect()),
        }
    }

    /// Whether `content_hash` is already known.
    ///
    /// A poisoned lock (some other thread panicked while holding it) is
    /// recovered rather than propagated: every mutation of this registry is
    /// a single, independent `HashSet` insert (see [`Self::insert`]), so a
    /// panic mid-insert leaves it merely missing that one entry, never
    /// internally inconsistent — mirroring `codekb-store`'s
    /// `lock_intern_cache` recovery for the same reason.
    #[must_use]
    pub fn contains(&self, content_hash: &str) -> bool {
        self.hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(content_hash)
    }

    /// Records `content_hash` as known. Callers must only call this after
    /// the transaction that ingested the corresponding block has committed
    /// (see this type's own doc comment) — publishing any earlier would let
    /// a concurrent reader treat a not-yet-durable block as already shared.
    pub fn insert(&self, content_hash: String) {
        self.hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(content_hash);
    }
}

/// Accumulated reader-thread CPU-time counters for the ingest-CPU
/// investigation (plan/codekb.md item 0's "ingest canonical-re-encode+sha256
/// CPU" follow-up): how much time [`run_driver`]'s reader threads spend
/// decoding frames, canonicalizing+re-encoding groups, and computing sha256
/// content hashes. Shared across every driver invocation of one
/// `codekb update` run via `Arc`, exactly like [`KnownBlocks`], so the
/// run-level caller can report one summed figure per bucket.
///
/// Because reader threads run in parallel (`--jobs`), these sums are
/// **threads-summed CPU time**, not wall-clock: they can legitimately exceed
/// the wall duration of the extraction phase, and the caller's report must
/// label them as such.
///
/// Counters saturate at `u64::MAX` nanoseconds instead of wrapping -- that
/// saturation is this type's documented overflow contract (a diagnostic
/// counter must never wrap into a small, plausible-looking lie; ~584 years
/// of summed nanoseconds is unreachable in practice).
#[derive(Debug, Default)]
pub struct ReaderTimings {
    decode_ns: AtomicU64,
    decoded_frames: AtomicU64,
    canonicalize_ns: AtomicU64,
    sha256_ns: AtomicU64,
    hashed_groups: AtomicU64,
}

/// One consistent-enough read of a [`ReaderTimings`] (each field is loaded
/// independently; the struct is a diagnostic aggregate, not a snapshot with
/// cross-field atomicity guarantees).
#[derive(Debug, Clone, Copy)]
pub struct ReaderTimingsSnapshot {
    /// Time spent inside `ExtractorSession::next_event_with_payload`
    /// (frame read + `MessagePack` decode), summed across reader threads.
    pub decode: Duration,
    /// Number of frames decoded (all `SessionEvent` kinds).
    pub decoded_frames: u64,
    /// Time spent cloning groups with `build_context` zeroed and re-encoding
    /// them to canonical bytes (`canonicalize_batch` + `write_frame`).
    pub canonicalize: Duration,
    /// Time spent computing sha256 over canonical (or legacy raw) bytes.
    pub sha256: Duration,
    /// Number of groups content-hashed (BLOCK, MAIN, and legacy `Facts`).
    pub hashed_groups: u64,
}

impl ReaderTimings {
    /// Saturating-adds `amount` into `counter` -- see this type's doc
    /// comment for why saturation is the documented contract.
    fn add(counter: &AtomicU64, amount: u64) {
        if counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(amount))
            })
            .is_err()
        {
            // Unreachable: the closure above never returns `None`, and
            // `fetch_update` only errors when it does.
        }
    }

    /// `elapsed` as saturating `u64` nanoseconds (> ~584 years saturates,
    /// per this type's documented overflow contract).
    fn as_ns(elapsed: Duration) -> u64 {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }

    fn record_decode(&self, elapsed: Duration) {
        Self::add(&self.decode_ns, Self::as_ns(elapsed));
        Self::add(&self.decoded_frames, 1);
    }

    fn record_canonicalize(&self, elapsed: Duration) {
        Self::add(&self.canonicalize_ns, Self::as_ns(elapsed));
    }

    fn record_sha256(&self, elapsed: Duration) {
        Self::add(&self.sha256_ns, Self::as_ns(elapsed));
        Self::add(&self.hashed_groups, 1);
    }

    /// The current accumulated totals.
    #[must_use]
    pub fn snapshot(&self) -> ReaderTimingsSnapshot {
        ReaderTimingsSnapshot {
            decode: Duration::from_nanos(self.decode_ns.load(Ordering::Relaxed)),
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            canonicalize: Duration::from_nanos(self.canonicalize_ns.load(Ordering::Relaxed)),
            sha256: Duration::from_nanos(self.sha256_ns.load(Ordering::Relaxed)),
            hashed_groups: self.hashed_groups.load(Ordering::Relaxed),
        }
    }
}

/// One [`codekb_schema::ExtractorMessage::FactsGroup`] as received by
/// [`run_driver`]'s reader thread, per-header-dedup plan Stage 3
/// (plan/codekb.md item 43).
///
/// `content_hash` is a `sha256`-derived hash of a *canonicalized*
/// re-encoding of this group (this crate's `canonical_group_content_hash`
/// helper) rather than of the group's literal raw wire bytes: a pure
/// function of the group's own facts (thanks to Stage 2's group-local dense
/// ids) and its `anchor_path`, independent of which translation unit
/// produced it -- see that helper's own doc comment for why the
/// canonicalization is necessary.
///
/// `batch` is `None` only for a BLOCK group (`anchor_path.is_some()`) whose
/// `content_hash` was already present in the `known_blocks` registry
/// [`run_driver`] was given at the moment this frame was read: the decoded
/// batch is dropped immediately rather than carried for the rest of this
/// window, since ingestion will recognize the hash and share the existing
/// shard instead of needing this copy's facts. **The MAIN group
/// (`anchor_path.is_none()`) is never dropped this way** — it is per
/// translation unit by construction, so there is nothing for it to share —
/// and `batch` is always `Some` for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsGroupReceived {
    /// `None` for the translation unit's own main-file group; `Some(path)`
    /// otherwise (see [`codekb_schema::FactsGroup::anchor_path`]).
    pub anchor_path: Option<String>,
    /// This group's content hash (see this struct's own doc comment).
    pub content_hash: String,
    /// The decoded batch, or `None` if it was dropped (see this struct's
    /// own doc comment).
    pub batch: Option<FactBatch>,
    /// The dropped batch's own input-file list, retained even when `batch`
    /// itself is streaming-dropped -- and ONLY then (`Vec::new()` whenever
    /// `batch` is `Some`, whose `files` field carries the same list). The
    /// caller must still record these files' `(path, content-hash)` rows
    /// into the snapshot it is building: a snapshot whose reused blocks
    /// leave no file rows behind mass-invalidates every shard on the NEXT
    /// update's decide pass (`file_hash == None` for the first
    /// block-tracked header), the block-reuse file-row gap plan/codekb.md
    /// item 48 discovered on the kernel index.
    pub dropped_files: Vec<FileFact>,
}

/// Maximum number of trailing stderr bytes kept for
/// [`ExtractCxxError::DriverExit`].
const STDERR_TAIL_LEN: usize = 4096;

/// The decoded result of one `codekb-clang-driver` run that completed a
/// well-formed protocol session.
///
/// "Completed" means the driver sent a `Header`, any number of
/// `Facts`/`FactsGroup`/`Diagnostic` messages, then `Done` —
/// `summary.failed` may still be `true` if the translation unit itself
/// failed to parse. That is data about the translation unit for the caller
/// to record, not a process error (plan/codekb.md Phase 3: "Preserve
/// diagnostics from failed translation units").
///
/// # `groups`: the ordered per-anchor-file group list
///
/// Per-header-dedup plan Stage 2 (plan/codekb.md item 43): `groups` holds
/// one entry per `FactsGroup` message the driver session sent, in the exact
/// order received — the driver itself sends the main-file group first, then
/// every other group sorted ascending by anchor path, and
/// [`crate::run_driver`]'s reader preserves that order (`Vec::push`, never
/// reordered). `codekb-cli`'s `ingest_cxx_extraction` relies on exactly this
/// order: it ingests each group as its own shard, in sequence, onto the same
/// build context, and `codekb-store`'s shard registration assigns each
/// successive shard's virtual-id offset from the snapshot's current tail —
/// so the main group ends up first and the rest ascending, matching Stage
/// 1's own ordered-shard-list contract, purely from insertion order.
///
/// Stage 3 wraps each entry as a [`FactsGroupReceived`] rather than a plain
/// `codekb_schema::FactsGroup`: every group now carries its own content
/// hash, and a BLOCK group already known to `run_driver`'s `known_blocks`
/// registry carries `batch: None` instead of the decoded facts (see that
/// struct's doc comment).
///
/// A plain, legacy-shaped `codekb_schema::SessionEvent::Facts` message
/// (never sent by `codekb-clang-driver` itself, but tolerated defensively by
/// this crate's session reader) is folded in here as a group with
/// `anchor_path: None`, indistinguishable from an explicit main group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CxxExtraction {
    pub header: ExtractorOutputHeader,
    pub groups: Vec<FactsGroupReceived>,
    pub diagnostics: Vec<ExtractorDiagnostic>,
    pub summary: ExtractorSummary,
}

/// What the reader thread sends back once the driver's stdout stream ends,
/// one way or another.
enum ReaderMessage {
    /// A complete protocol session was decoded.
    Session {
        header: ExtractorOutputHeader,
        groups: Vec<FactsGroupReceived>,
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
/// `repo_root`, when given, is forwarded as the driver's `--repo-root`: full
/// facts (definitions, relations, call sites) are then only emitted for
/// entities located under it, with anything outside emitted on demand as a
/// declaration-only stub (plan/codekb.md item 24, docs/semantic-model.md
/// section 9.1 -- the C++ "external-header volume bound", mirroring
/// codekb-ra-worker's sysroot bound). `None` omits the flag entirely,
/// preserving the driver's original behavior (only actual system headers
/// get that treatment) -- the default for library users/tests that have no
/// repository of their own.
///
/// `pch`, when given, is forwarded as the driver's `--pch`: a precompiled
/// header (built by [`crate::run_emit_pch`]) the driver includes to skip
/// re-parsing the headers it covers. PCH is a *pure parse accelerator*: it
/// never changes the facts this function returns. If the PCH is stale,
/// corrupt, or otherwise unusable, the driver transparently falls back to
/// re-parsing `main_file` from scratch without it (see
/// `codekb-clang-driver/src/main.cpp`'s `run` doc comment for the exact
/// fallback contract) -- the caller never needs to detect or react to that
/// fallback itself; `None` omits the flag entirely and is the only option
/// when no PCH has been built yet.
///
/// `known_blocks` is consulted by the reader thread to decide whether a
/// BLOCK group's decoded batch is worth keeping (see [`KnownBlocks`]'s and
/// [`FactsGroupReceived`]'s own doc comments, per-header-dedup plan Stage 3,
/// plan/codekb.md item 43) -- it never changes which facts this function
/// reports, only whether a group already known to the caller's run is
/// carried back as `Some(batch)` or `None`. A caller with no interest in
/// this at all (tests, `codekb-bench`) can pass `&Arc::new(KnownBlocks::default())`.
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
    repo_root: Option<&Path>,
    pch: Option<&Path>,
    known_blocks: &Arc<KnownBlocks>,
) -> Result<CxxExtraction, ExtractCxxError> {
    run_driver_with_timings(
        config,
        compile_commands,
        main_file,
        build_context,
        repo_root,
        pch,
        known_blocks,
        &Arc::new(ReaderTimings::default()),
    )
}

/// [`run_driver`] with a caller-supplied [`ReaderTimings`] the reader thread
/// accumulates its decode/canonicalize/sha256 time into (the ingest-CPU
/// investigation, plan/codekb.md item 0's follow-up). `codekb update`
/// passes one run-shared registry so its phase report can show the summed
/// reader-side cost; [`run_driver`] itself is the convenience wrapper that
/// discards the timings, for callers with no interest in them (tests,
/// `codekb-bench` accuracy fixtures).
///
/// # Errors
///
/// Exactly [`run_driver`]'s -- see its doc comment.
#[expect(
    clippy::too_many_arguments,
    reason = "run_driver's own argument set plus the timings registry it exists to thread; a \
              bundling struct would only move the same fields one level out for no clarity gain"
)]
pub fn run_driver_with_timings(
    config: &DriverConfig,
    compile_commands: &Path,
    main_file: &Path,
    build_context: BuildContextId,
    repo_root: Option<&Path>,
    pch: Option<&Path>,
    known_blocks: &Arc<KnownBlocks>,
    timings: &Arc<ReaderTimings>,
) -> Result<CxxExtraction, ExtractCxxError> {
    let mut command = Command::new(&config.binary);
    command
        .arg("--compile-commands")
        .arg(compile_commands)
        .arg("--file")
        .arg(main_file)
        .arg("--build-context")
        .arg(build_context.0.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = repo_root {
        command.arg("--repo-root").arg(root);
    }
    if let Some(pch) = pch {
        command.arg("--pch").arg(pch);
    }
    apply_resource_limits(&mut command, config);
    let mut child = command.spawn().map_err(|source| ExtractCxxError::Spawn {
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
    let known_blocks_for_reader = Arc::clone(known_blocks);
    let timings_for_reader = Arc::clone(timings);
    thread::spawn(move || {
        let message = pump_session(
            BufReader::new(stdout),
            &known_blocks_for_reader,
            &timings_for_reader,
        );
        if reader_tx.send(message).is_err() {
            // The caller already returned (most likely its timeout fired
            // first); there is no one left to deliver this result to.
        }
    });

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let tail = read_tail(stderr);
        if stderr_tx.send(tail).is_err() {
            // Same rationale as the reader thread above.
        }
    });

    match reader_rx.recv_timeout(config.timeout) {
        Ok(ReaderMessage::Session {
            header,
            groups,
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
                groups,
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

/// Runs `codekb-clang-driver` in `--emit-pch` mode: builds a precompiled
/// header from `prefix_header`, borrowing `representative_file`'s own
/// compile flags out of `compile_commands` (the translation unit whose
/// build context the resulting PCH is meant to accelerate), and writes the
/// result to `pch_out`.
///
/// Unlike [`run_driver`], this mode never produces a protocol session --
/// `codekb-clang-driver`'s `--emit-pch` writes no frames to stdout at all
/// (see its own top doc comment) -- so there is no session to decode here,
/// only the process's exit status and stderr to interpret. PCH is a pure
/// parse *accelerator*: [`run_driver`]'s own `pch` parameter falls back to
/// re-parsing without it on any failure, so a failure here just means the
/// caller proceeds without a PCH for `representative_file`'s build
/// context, not that extraction itself is impossible.
///
/// # Errors
///
/// Returns [`ExtractCxxError::Spawn`] if the driver cannot be started,
/// [`ExtractCxxError::Timeout`] if it does not exit within
/// `config.timeout`, or [`ExtractCxxError::PchEmitFailed`] if it exits
/// with a nonzero status (the prefix header failed to compile, or the
/// driver could not otherwise write `pch_out`) -- the error carries the
/// last bytes of its stderr output. [`ExtractCxxError::Internal`] signals
/// a violated process/thread lifecycle invariant, mirroring [`run_driver`].
pub fn run_emit_pch(
    config: &DriverConfig,
    compile_commands: &Path,
    representative_file: &Path,
    prefix_header: &Path,
    pch_out: &Path,
) -> Result<(), ExtractCxxError> {
    let mut command = Command::new(&config.binary);
    command
        .arg("--emit-pch")
        .arg("--compile-commands")
        .arg(compile_commands)
        .arg("--file")
        .arg(representative_file)
        .arg("--prefix-header")
        .arg(prefix_header)
        .arg("--pch-out")
        .arg(pch_out)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_resource_limits(&mut command, config);
    let mut child = command.spawn().map_err(|source| ExtractCxxError::Spawn {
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

    // `--emit-pch` never writes protocol frames (or anything else) to
    // stdout; this thread only drains it so the driver can never deadlock
    // writing to a full pipe buffer, mirroring the rationale for
    // `run_driver`'s own stderr-draining thread. Its content is discarded:
    // stderr, drained below, is where this mode's diagnostics go.
    thread::spawn(move || {
        read_tail(stdout);
    });

    // Unlike `run_driver`, there is no protocol stream to decode and race
    // the timeout against, so the stderr-draining thread itself is the
    // primary channel [`mpsc::Receiver::recv_timeout`] waits on here: its
    // completion (stderr reaching end-of-stream) closely tracks the
    // driver's own process lifetime.
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let tail = read_tail(stderr);
        if stderr_tx.send(tail).is_err() {
            // The caller already returned (most likely its timeout fired
            // first); there is no one left to deliver this result to.
        }
    });

    match stderr_rx.recv_timeout(config.timeout) {
        Ok(stderr_tail) => {
            let status = reap_child(&mut child)?;
            if status.success() {
                Ok(())
            } else {
                Err(ExtractCxxError::PchEmitFailed {
                    status,
                    stderr_tail,
                })
            }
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
                "clang driver stderr-draining thread ended without a result".to_owned(),
            ))
        }
    }
}

/// Probes the currently-installed `codekb-clang-driver`'s extractor version
/// (plan/codekb.md's live extractor-version staleness fix): locates it
/// ([`crate::locate_driver`]) and runs it with `--print-extractor-version`.
///
/// Returns `None` -- never an error -- whenever the version cannot be
/// determined: no driver is located at all, it fails to spawn, it exits with
/// a non-zero status, or its trimmed stdout is empty. A caller that gets
/// `None` must skip any extractor-version comparison entirely rather than
/// treat it as "the version is empty"; the existing missing-driver handling
/// elsewhere already covers "extraction is needed but the driver is
/// unavailable", so this probe deliberately does not duplicate that as an
/// error here. Intended to be called once per `codekb update`, not once per
/// translation unit -- the version cannot change mid-update.
#[must_use]
pub fn probe_extractor_version(repo_root: Option<&Path>) -> Option<String> {
    let binary = crate::locate_driver(repo_root)?;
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

/// Applies `config`'s [`DriverConfig::memory_limit_bytes`]/
/// [`DriverConfig::cpu_time_limit_secs`] to `command` before it is spawned,
/// via a `pre_exec` hook (`plan/codekb.md` Phase 15 security requirement:
/// "Extractor CPU, memory, and time limits"). Enforced only on Unix; on
/// other platforms this is a documented no-op, since `setrlimit` has no
/// portable equivalent there.
#[cfg(unix)]
fn apply_resource_limits(command: &mut Command, config: &DriverConfig) {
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
fn apply_resource_limits(_command: &mut Command, _config: &DriverConfig) {
    // `DriverConfig::memory_limit_bytes`/`cpu_time_limit_secs` are not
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
/// completion (or to its first failure), hashing and streaming-dropping
/// each `FactsGroup` frame against `known_blocks` (per-header-dedup plan
/// Stage 3, plan/codekb.md item 43 -- see [`FactsGroupReceived`]'s doc
/// comment).
fn pump_session<R: Read>(
    reader: R,
    known_blocks: &KnownBlocks,
    timings: &ReaderTimings,
) -> ReaderMessage {
    let mut session = ExtractorSession::new(reader);
    let header = match session.header() {
        Ok(header) => header.clone(),
        Err(err) => return ReaderMessage::ProtocolFailure(err),
    };

    let mut groups = Vec::new();
    let mut diagnostics = Vec::new();
    loop {
        let decode_started = Instant::now();
        let event = session.next_event_with_payload();
        timings.record_decode(decode_started.elapsed());
        match event {
            // A plain `Facts` message is folded in as an anchor-less group
            // (`CxxExtraction::groups`'s own doc comment): no production
            // `codekb-clang-driver` build sends this shape any more, but a
            // fake/legacy driver that does is treated exactly like an
            // explicit main group rather than rejected. It is never
            // streaming-dropped, mirroring an explicit main group, so its
            // content hash is never actually looked up -- computed anyway,
            // over the group's raw wire bytes (its `build_context` is
            // already unique per session, so canonicalizing it would buy
            // nothing here), purely for `FactsGroupReceived`'s field to be
            // uniformly present.
            Ok(Some((payload, SessionEvent::Facts(batch)))) => {
                let sha_started = Instant::now();
                let content_hash = hex_sha256(&payload);
                timings.record_sha256(sha_started.elapsed());
                groups.push(FactsGroupReceived {
                    anchor_path: None,
                    content_hash,
                    batch: Some(batch),
                    dropped_files: Vec::new(),
                });
            }
            Ok(Some((_, SessionEvent::FactsGroup(group)))) => {
                let canonicalize_started = Instant::now();
                let canonical_bytes = match canonical_group_bytes(&group) {
                    Ok(bytes) => bytes,
                    Err(err) => return ReaderMessage::ProtocolFailure(err),
                };
                timings.record_canonicalize(canonicalize_started.elapsed());
                let sha_started = Instant::now();
                let content_hash = hex_sha256(&canonical_bytes);
                timings.record_sha256(sha_started.elapsed());
                // MAIN groups (`anchor_path: None`) are per translation unit
                // by construction and never streaming-dropped; only a BLOCK
                // group already known to this run is (`FactsGroupReceived`'s
                // own doc comment). A dropped group's input-file list is
                // retained on its own (`FactsGroupReceived::dropped_files`):
                // the caller still records those files' snapshot rows, or
                // the next update's decide pass mass-invalidates
                // (plan/codekb.md item 48's block-reuse file-row gap).
                let (batch, dropped_files) =
                    if group.anchor_path.is_some() && known_blocks.contains(&content_hash) {
                        (None, group.batch.files)
                    } else {
                        (Some(group.batch), Vec::new())
                    };
                groups.push(FactsGroupReceived {
                    anchor_path: group.anchor_path,
                    content_hash,
                    batch,
                    dropped_files,
                });
            }
            Ok(Some((_, SessionEvent::Diagnostic(diagnostic)))) => diagnostics.push(diagnostic),
            Ok(Some((_, SessionEvent::Done(summary)))) => {
                return ReaderMessage::Session {
                    header,
                    groups,
                    diagnostics,
                    summary,
                };
            }
            Ok(None) => return ReaderMessage::ImpossibleCleanEndWithoutDone,
            Err(err) => return ReaderMessage::ProtocolFailure(err),
        }
    }
}

/// Lowercase hex-encoded `sha256` of `payload`.
fn hex_sha256(payload: &[u8]) -> String {
    hex::encode(Sha256::digest(payload))
}

/// `group`'s content hash: lowercase hex-encoded `sha256` of a
/// *canonicalized* re-encoding of `group`, not its literal raw wire bytes.
///
/// # Why not simply hash the raw frame bytes (a corrected design note)
///
/// The per-header-dedup plan's design record (plan/codekb.md item 43)
/// states the block hash is "`sha256` of raw group frame bytes (TU-
/// independent by construction)" -- reasoning that Stage 2's group-local
/// dense ids already make a header's own group byte-identical regardless of
/// which translation unit extracted it. That is true for every
/// session-local id (`SymbolId`, `FileId`, `TypeId`, `CallSiteId`,
/// `EvidenceId`) Stage 2 renumbers, but it overlooked one field every
/// [`SymbolFact`]/[`RelationFact`]/[`CallSiteFact`]/[`Evidence`] still
/// carries verbatim: `build_context`, stamped by `codekb-clang-driver` from
/// its own `--build-context` argument -- unique per translation unit by
/// construction, and therefore embedded in the raw wire bytes of every
/// group a session sends, MAIN or BLOCK alike. Hashing those raw bytes
/// literally would make two translation units' otherwise-identical BLOCK
/// group for the same header hash differently (proven empirically: an
/// early version of this function did exactly that, and the Stage 3
/// update-level tests in `codekb-cli`'s `update.rs` test module -- the
/// shared-header-block tests -- caught every registration coming back as
/// freshly interned, never reused). This function is the fix: it re-encodes
/// `group` with every fact's
/// `build_context` field zeroed to a fixed sentinel (`BuildContextId(0)`)
/// before hashing, restoring the TU-independence the design actually
/// depends on (`shards.identity_hash`'s own consumers never read
/// `build_context` back out of a block's facts -- only the shard's own
/// `snapshot_shards` registration does, and it always uses the caller's real
/// build context, never a fact's stored one -- so this canonicalization
/// changes nothing about what gets stored or how it is resolved, only the
/// hash a repeated encounter of the SAME header content is checked against).
///
/// This costs one extra clone-and-re-encode pass per group received --
/// unavoidable given the fields that must change live scattered across
/// every symbol/relation/call-site/evidence row, not concentrated in one
/// place a byte-level patch could target -- but it is the same order of
/// work [`ExtractorSession::next_event_with_payload`] already paid to
/// decode the group in the first place, and it is still paid once per
/// group RECEIVED regardless of hit or miss, not once per group RETAINED:
/// a BLOCK group recognized as already-known is still hashed here, but its
/// decoded `batch` is dropped immediately afterward
/// ([`FactsGroupReceived::batch`]), so this does not defeat Stage 0/3's
/// bounded-memory goal.
///
/// # Errors
///
/// Returns [`ProtocolError::Encode`]/[`ProtocolError::FrameTooLarge`] if the
/// canonicalized group cannot be re-encoded -- not expected in practice,
/// since the original group already arrived successfully over the wire at
/// essentially the same encoded size (zeroing a `BuildContextId` never
/// widens its `MessagePack` integer encoding).
///
/// `pub` (rather than the crate-private visibility this helper would
/// otherwise need) solely so `fuzz/fuzz_targets/message_decode.rs`
/// (plan/codekb.md item 43's DEFECT-D investigation) can drive the
/// canonicalize-and-re-encode path directly from a decoded, fuzzer-supplied
/// [`FactsGroup`] -- it is not otherwise part of this crate's intended
/// public API.
pub fn canonical_group_content_hash(group: &FactsGroup) -> Result<String, ProtocolError> {
    Ok(hex_sha256(&canonical_group_bytes(group)?))
}

/// The canonical (build-context-zeroed) frame encoding of `group` --
/// [`canonical_group_content_hash`]'s input bytes, split out so
/// [`pump_session`] can time the canonicalize+re-encode step separately from
/// the sha256 step ([`ReaderTimings`], the ingest-CPU investigation).
///
/// # Errors
///
/// See [`canonical_group_content_hash`].
fn canonical_group_bytes(group: &FactsGroup) -> Result<Vec<u8>, ProtocolError> {
    let canonical = FactsGroup {
        anchor_path: group.anchor_path.clone(),
        batch: canonicalize_batch(&group.batch),
    };
    let mut buf = Vec::new();
    write_frame(&mut buf, &ExtractorMessage::FactsGroup(canonical))?;
    Ok(buf)
}

/// Returns a copy of `batch` with every fact's `build_context` field set to
/// a fixed sentinel (`BuildContextId(0)`), for
/// [`canonical_group_content_hash`]'s use -- see that function's doc
/// comment. `files`/`types`/`call_targets` carry no `build_context` field
/// and are cloned verbatim.
fn canonicalize_batch(batch: &FactBatch) -> FactBatch {
    const SENTINEL: BuildContextId = BuildContextId(0);
    FactBatch {
        files: batch.files.clone(),
        types: batch.types.clone(),
        symbols: batch
            .symbols
            .iter()
            .map(|symbol| SymbolFact {
                build_context: SENTINEL,
                ..symbol.clone()
            })
            .collect(),
        relations: batch
            .relations
            .iter()
            .map(|relation| RelationFact {
                build_context: SENTINEL,
                ..*relation
            })
            .collect(),
        call_sites: batch
            .call_sites
            .iter()
            .map(|call_site| CallSiteFact {
                build_context: SENTINEL,
                ..call_site.clone()
            })
            .collect(),
        call_targets: batch.call_targets.clone(),
        evidence: batch
            .evidence
            .iter()
            .map(|evidence| Evidence {
                build_context: SENTINEL,
                ..evidence.clone()
            })
            .collect(),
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

/// Drains `reader` to end-of-stream, keeping only the last
/// [`STDERR_TAIL_LEN`] bytes so an unbounded amount of driver output cannot
/// make this allocate without limit. Generic over the stream type so it
/// can drain a `ChildStderr` (both [`run_driver`] and [`run_emit_pch`]) or
/// a `ChildStdout` ([`run_emit_pch`]'s own stdout-draining thread: `--emit-
/// pch` never writes protocol frames, so that stream is only drained to
/// prevent the driver deadlocking against a full pipe buffer, exactly like
/// this function's usual `ChildStderr` role).
fn read_tail<R: Read>(mut reader: R) -> String {
    let mut ring: VecDeque<u8> = VecDeque::with_capacity(STDERR_TAIL_LEN);
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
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
