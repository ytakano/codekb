//! `codekb update`: the orchestration entry point that drives the snapshot
//! lifecycle (`plan/codekb.md` Phase 1).
//!
//! [`run_update`] is the testable core: it takes an already-discovered
//! [`RepoRoot`], an already-loaded [`Config`], and an already-open [`Store`]
//! so tests can drive it without spawning a process or a real Cargo/Clang
//! toolchain invocation (beyond what the test itself chooses to enable).
//! [`run`] is the CLI-facing wrapper that discovers all three from `--dir`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use codekb_build_rust::{RustBuildContext, SystemRunner, TargetKind};
use codekb_core::{
    Config, PchMode, RepoRoot, UpdateLock, acquire_update_lock, try_acquire_update_lock,
};
use codekb_extract_cxx::{DriverConfig, KnownBlocks, ReaderTimings};
use codekb_extract_rust::{RaWorkerConfig, RustTarget};
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, ExtractorDiagnostic, FactBatch, FileFact, FileId, Language,
    SnapshotId, SnapshotState,
};
use codekb_scip::{FileResolver, ScipImportAbort};
use codekb_store::{ExtractorRunStatus, Store};
use sha2::{Digest, Sha256};

mod incremental;
mod pch;

/// Wall-clock budget given to one `codekb-clang-driver` invocation during
/// `codekb update` (plan/codekb.md Phase 3/6: "run it per context with a
/// 120s timeout"). Larger than [`DriverConfig::new`]'s own default: a real
/// translation unit (as opposed to the small fixtures the default timeout
/// was sized for) can legitimately take longer to parse.
const CXX_DRIVER_TIMEOUT: Duration = Duration::from_secs(120);

use super::resolve_dir;
use crate::error::CliError;

/// Summary of one `codekb update` run, returned by [`run_update`] and
/// printed by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent, non-exclusive coverage/outcome flag reported \
              straight from the pipeline (a skip reason, a degraded-extraction signal, the \
              O-1 no-change outcome); they are not a state machine, so folding them into an \
              enum would fragment this flat summary API for no clarity gain, and every field \
              is read independently by render_summary's helpers"
)]
pub struct UpdateSummary {
    /// The snapshot this update created and (on success) activated -- or,
    /// when [`Self::unchanged`] is `true`, the snapshot that was already
    /// active and remains so (plan/codekb.md Phase 11 O-1: the no-change
    /// short-circuit demotes the new, never-activated snapshot it created
    /// instead, so naming it here would point callers at a snapshot that no
    /// longer exists by the time this summary is returned -- see
    /// [`extract_into_snapshot`]'s "No-change short-circuit" doc section).
    pub snapshot: SnapshotId,
    /// True when this update found nothing to do and short-circuited before
    /// normalization, validation, or activation ever ran (plan/codekb.md
    /// Phase 11 O-1): every discovered build context reused its previous
    /// shard unchanged, the previous snapshot's context set was identical,
    /// and no SCIP indexes are configured. [`Self::snapshot`] is the
    /// previously active snapshot in this case, not a new one -- see
    /// [`extract_into_snapshot`]'s "No-change short-circuit" doc section.
    pub unchanged: bool,
    /// Number of C++ build contexts interned.
    pub cxx_contexts: usize,
    /// Number of Rust build contexts interned.
    pub rust_contexts: usize,
    /// Number of files successfully hashed and recorded.
    pub files_recorded: usize,
    /// Number of build-context main files that could not be found on disk.
    ///
    /// A missing main file does not abort the update: it is counted here
    /// instead, so degraded coverage is visible without discarding the rest
    /// of the snapshot (mirroring `plan/codekb.md`'s general policy of
    /// keeping unresolved/incomplete information explicit rather than
    /// silently dropping it).
    pub missing_files: usize,
    /// Number of previously superseded snapshots removed by the
    /// post-activation garbage collection pass.
    pub gc_removed: usize,
    /// Wall-clock time spent in each update phase, in execution order
    /// (label, duration). Rendered as the summary's "Phase timings" block
    /// so a slow update is diagnosable from its own output instead of
    /// requiring external profiling (plan/codekb.md item 13's residual
    /// analysis: normalization and validation are deliberately O(N) per
    /// snapshot -- this makes that cost visible per run). The label is
    /// `Cow<'static, str>` rather than a plain `&'static str` because the
    /// decide-phase hashing pre-pass (plan item 24, O-B) reports the `--jobs`
    /// value it ran with directly in its own label (e.g. "cxx input
    /// hashing (jobs=8)"), which needs a `format!`-built owned `String`;
    /// every other phase's label stays a borrowed literal.
    pub phase_timings: Vec<(Cow<'static, str>, std::time::Duration)>,
    /// Number of snapshots found in a mutable ("building") lifecycle state
    /// -- `Creating`/`Extracting`/`Normalizing`/`Validating` -- before this
    /// update began, and demoted to `Failed`.
    ///
    /// codekb is single-writer per repository, so a snapshot in one of
    /// those states when a new `codekb update` starts cannot belong to a
    /// concurrently running update: it can only be a leftover from a
    /// process that was killed before it could reach `Ready`/`Failed`
    /// itself (see [`demote_orphaned_snapshots`]). Always `0` in the
    /// common case where the previous update ran to completion.
    pub orphaned_snapshots: usize,
    /// True when Rust discovery was enabled by configuration default but
    /// skipped because `rust.workspace_root` contains no `Cargo.toml`.
    ///
    /// `rust.enabled = true` is the configuration default, not an explicit
    /// user statement that the repository contains Rust, so a repository
    /// without a Cargo manifest must not fail the whole update; the skip is
    /// reported here instead.
    pub rust_skipped_no_manifest: bool,
    /// Number of symbols imported from every configured SCIP index
    /// (`config.scip.indexes`).
    pub scip_symbols: usize,
    /// Number of relations imported from every configured SCIP index.
    pub scip_relations: usize,
    /// Number of documents in configured SCIP indexes whose language was
    /// not `cpp`/`c++`/`cxx`/`rust`, and so contributed nothing.
    pub scip_skipped_documents: usize,
    /// Total number of C++ facts ingested from `codekb-clang-driver` output
    /// (symbols, relations, and call sites summed across every batch of
    /// every translation unit; `plan/codekb.md` Phase 3/6).
    pub cxx_facts: usize,
    /// Number of C++ translation units whose driver invocation completed a
    /// protocol session but reported `summary.failed` (a parse/compile
    /// failure in that shard). Recorded as coverage, not an update failure:
    /// see [`materialize_cxx`]'s doc comment.
    pub cxx_failed_shards: usize,
    /// True when C++ build contexts were discovered but
    /// `codekb-clang-driver` could not be located, so no C++ semantic
    /// extraction ran at all this update (facts limited to whatever
    /// `[scip]`/build-context discovery itself produced). Harmless when
    /// nothing needed extraction (a pure-reuse or pure-Rust repository, see
    /// [`Self::cxx_extraction_unavailable_contexts`]), but when at least one
    /// `Extract`-decided context existed, that field is nonzero and each
    /// such context now gets a synthesized [`ExtractorRunStatus::Failed`]
    /// run (`plan/codekb.md` item 43's defect-resolution record) instead of
    /// silently vanishing from coverage.
    pub cxx_extraction_skipped: bool,
    /// Number of C++ compilation-database entries skipped because their
    /// main file lies outside the repository root (e.g. ament's vendored
    /// `gtest_main.cc`): nothing in such a TU survives the `--repo-root`
    /// external-fact policy, so no build context is interned for it.
    pub cxx_external_tus_skipped: usize,
    /// Number of C++ compilation-database entries excluded because their
    /// source is assembler, not C/C++ (`plan/codekb.md` item 43 DEFECT-A --
    /// `gen_compile_commands.py`-style tooling, notably the Linux kernel's,
    /// emits `compile_commands.json` entries for `.S`/`.s`/`.sx`/`.asm`
    /// sources alongside C/C++ ones). Never interned as a build context
    /// (`codekb_build_cxx::load_compilation_database` excludes them at
    /// discovery), and also recorded under the coverage-visible kind
    /// `"assembly"` via [`codekb_store::Store::record_excluded_target_kinds`]
    /// -- mirroring `docs/semantic-model.md` section 2.3's Rust
    /// `test`/`bench`/`example`/`custom-build` exclusion -- so this
    /// structural blind spot stays visible rather than silently vanishing.
    pub cxx_excluded_assembly: usize,
    /// Number of `Extract`-decided C++ build contexts
    /// [`ensure_cxx_extraction_visibility`]'s defense-in-depth pass found
    /// with no recorded extractor run at all after the main extraction loop
    /// finished, and for which it synthesized a `Failed` run itself
    /// (`plan/codekb.md` item 43 DEFECT-A's visibility invariant: "every
    /// build context an update's plan marks for extraction must end the
    /// update with a recorded extractor run"). Always `0` in normal
    /// operation -- every currently-known code path already records a run
    /// for each `Extract`-decided entry inline
    /// (`ingest_cxx_extraction::record_extractor_run`) -- so a non-zero
    /// value here means the primary mechanism regressed and this safety net
    /// caught it; report it as a codekb defect.
    pub cxx_missing_extraction_jobs: usize,
    /// Number of `Extract`-decided C++ build contexts for which
    /// [`ensure_cxx_extraction_visibility`] synthesized a `Failed` run
    /// because `codekb-clang-driver` itself could not be located
    /// ([`Self::cxx_extraction_skipped`]), not because of an internal
    /// codekb defect. Distinct from [`Self::cxx_missing_extraction_jobs`],
    /// which flags a regression in the primary extraction-job mechanism:
    /// this field is the *expected* count when the driver genuinely isn't
    /// installed and the repository has C++ code waiting to be extracted
    /// (`plan/codekb.md` item 43's defect-resolution record -- previously
    /// such a context got no extractor run at all and stayed invisible in
    /// coverage across every subsequent update). `0` whenever no
    /// `Extract`-decided C++ context existed while the driver was missing,
    /// which keeps the quiet [`Self::cxx_extraction_skipped`] message
    /// unchanged for pure-reuse and pure-Rust repositories.
    pub cxx_extraction_unavailable_contexts: usize,
    /// The effective `--jobs` value C++ extraction ran with (plan/codekb.md
    /// item 5's "parallel extraction" lever): how many
    /// `codekb-clang-driver` processes [`materialize_cxx`] ran at once.
    /// `0` when no C++ build contexts needed fresh extraction at all --
    /// either nothing was discovered, every shard was reused, or
    /// [`Self::cxx_extraction_skipped`] is `true` -- since no driver phase
    /// ever ran in that case.
    pub cxx_extraction_jobs: usize,
    /// Number of PCH acceleration Stage 2 (plan/codekb.md item 30) shared
    /// precompiled headers built successfully during this update's C++
    /// extraction phase (`commands::update::pch::PchScheduler`). `0` when
    /// `cxx.pch = "off"`, when no flag-compatibility class reached the
    /// `>=3`-member threshold, or when no eligible class's members had any
    /// angle-bracket include to build a prefix header from.
    pub cxx_pch_built: usize,
    /// Number of PCH builds Stage 2 attempted and that failed (the prefix
    /// header or representative translation unit itself failed to compile
    /// under the embedded Clang, or the run-scoped scratch directory could
    /// not be created/written to). Never a reason the update itself fails:
    /// every such class's members are simply extracted without a PCH (see
    /// [`materialize_cxx`]'s doc comment on PCH being a pure accelerator).
    pub cxx_pch_failed: usize,
    /// Number of per-header-dedup plan BLOCK shards (plan/codekb.md item 43
    /// Stage 3) ingested fresh this update -- a content hash never seen
    /// before, by any previous update or earlier in this one
    /// (`codekb_store::Store::ingest_block_shard`).
    pub cxx_blocks_interned: usize,
    /// Number of BLOCK shard REGISTRATIONS this update satisfied by sharing
    /// an already-known content hash (`codekb_store::Store::register_existing_block`)
    /// instead of re-ingesting its facts -- one per translation unit that
    /// includes an already-interned header, not one per distinct header.
    pub cxx_blocks_reused: usize,
    /// Total number of Rust facts ingested from `codekb-ra-worker` output
    /// (symbols, relations, and call sites summed across every batch of
    /// every crate instance; `plan/codekb.md` Phase 4/6).
    pub rust_facts: usize,
    /// Number of Rust crate instances whose worker invocation completed a
    /// protocol session but reported `summary.failed` (that crate instance
    /// could not be fully extracted). Recorded as coverage, not an update
    /// failure: see [`materialize_rust`]'s doc comment.
    pub rust_failed_shards: usize,
    /// True when Rust build contexts were discovered but
    /// `codekb-ra-worker` could not be located, so no Rust semantic
    /// extraction ran at all (facts limited to whatever
    /// `[scip]`/build-context discovery itself produced). Harmless when
    /// nothing needed extraction (a pure-reuse or pure-C++ repository, see
    /// [`Self::rust_extraction_unavailable_contexts`]), but when at least
    /// one `Extract`-decided context existed, that field is nonzero and each
    /// such context now gets a synthesized [`ExtractorRunStatus::Failed`]
    /// run (mirroring `plan/codekb.md` item 43's C++ defect-resolution
    /// record) instead of silently vanishing from coverage.
    pub rust_extraction_skipped: bool,
    /// Number of `Extract`-decided Rust build contexts
    /// [`ensure_rust_extraction_visibility`]'s defense-in-depth pass found
    /// with no recorded extractor run at all after the main extraction loop
    /// finished, and for which it synthesized a `Failed` run itself
    /// (mirroring [`Self::cxx_missing_extraction_jobs`]'s visibility
    /// invariant: "every build context an update's plan marks for
    /// extraction must end the update with a recorded extractor run").
    /// Always `0` in normal operation -- every currently-known code path
    /// already records a run for each `Extract`-decided entry inline
    /// (`ingest_rust_extraction`'s own `record_extractor_run` call) -- so a
    /// non-zero value here means the primary mechanism regressed and this
    /// safety net caught it; report it as a codekb defect.
    pub rust_missing_extraction_jobs: usize,
    /// Number of `Extract`-decided Rust build contexts for which
    /// [`ensure_rust_extraction_visibility`] synthesized a `Failed` run
    /// because `codekb-ra-worker` itself could not be located
    /// ([`Self::rust_extraction_skipped`]), not because of an internal
    /// codekb defect. Distinct from [`Self::rust_missing_extraction_jobs`],
    /// which flags a regression in the primary extraction-job mechanism:
    /// this field is the *expected* count when the worker genuinely isn't
    /// installed and the repository has Rust code waiting to be extracted
    /// (mirroring `plan/codekb.md` item 43's C++ defect-resolution record --
    /// previously such a context got no extractor run at all and stayed
    /// invisible in coverage across every subsequent update). `0` whenever
    /// no `Extract`-decided Rust context existed while the worker was
    /// missing, which keeps the quiet [`Self::rust_extraction_skipped`]
    /// message unchanged for pure-reuse and pure-C++ repositories.
    pub rust_extraction_unavailable_contexts: usize,
    /// The effective concurrency [`run_rust_batch_groups`]'s windowed
    /// execution ran `codekb-ra-worker` batch groups with (plan/codekb.md
    /// item O-C's "parallelize Rust extraction across batch groups" lever):
    /// `--jobs` clamped to [`MAX_RUST_GROUP_JOBS`], since each group
    /// invocation loads a full rust-analyzer workspace (1-2 GiB resident) --
    /// see that constant's doc comment for why Rust concurrency is clamped
    /// independently of C++'s `--jobs` value. `0` when fewer than two groups
    /// needed fresh extraction: with at most one group there is no
    /// concurrency dimension to report (mirrors
    /// [`Self::cxx_extraction_jobs`] staying `0` when no C++ context needed
    /// extraction at all), so [`write_extraction_summary`] only prints this
    /// when it is nonzero.
    pub rust_extraction_jobs: usize,
    /// Number of Rust crate-instance shards whose extractor-run header
    /// reported `active_cfgs` with no `target_arch` atom -- the signature of
    /// the cargo/rustc cfg-probe collapse a custom target-spec JSON
    /// `--target-triple` can trigger (see `codekb-ra-worker`'s
    /// `workspace::load` and its `lacks_target_arch` guardrail diagnostic).
    /// Facts from a shard counted here come from an impoverished cfg-empty
    /// skeleton rather than that crate instance's real configuration; `0`
    /// means every Rust shard's cfg evaluation looked complete.
    pub degraded_cfg_shards: usize,
    /// Number of session-local symbols Phase 5 normalization read from the
    /// snapshot's fact tables, before grouping
    /// (`codekb_normalize::NormalizeStats::session_symbols`;
    /// `plan/codekb.md` Phase 5).
    pub norm_session_symbols: usize,
    /// Number of normalized (stable-key) symbol identities normalization
    /// wrote.
    pub norm_symbols: usize,
    /// Number of normalized identities backed by more than one session
    /// symbol -- the same stable key observed from more than one build
    /// context or extractor.
    pub norm_cross_context_groups: usize,
    /// Number of normalized identities whose group contained a member with
    /// strictly lower semantic authority than the chosen canonical
    /// representative.
    pub norm_corroborated: usize,
    /// Number of extractor-local files matched to the snapshot's
    /// discovery-time file table by exact relative-path equality.
    pub norm_files_matched: usize,
    /// Number of extractor-local files that could not be matched.
    pub norm_files_unmatched: usize,
    /// Number of `candidate_set` call sites for which Part 3's merge-time
    /// candidate-set widening pass found at least one norm symbol beyond
    /// the call site's own base targets, reachable through the declared
    /// target's snapshot-wide `overrides` chain
    /// (`codekb_normalize::NormalizeStats::widened_call_sites`).
    pub norm_widened_call_sites: usize,
    /// Total number of `widened_call_targets` rows written across every
    /// widened call site.
    pub norm_widened_targets: usize,
    /// Number of `candidate_set` call sites whose effective completeness
    /// was degraded to `partial` because at least one extractor run in the
    /// snapshot failed.
    pub norm_degraded_call_sites: usize,
    /// Number of `candidate_set` call sites the widening pass skipped
    /// because their `declared_target` had no norm-id mapping -- a
    /// corruption guard that should always be `0` in practice; printed only
    /// when nonzero (mirrors [`UpdateSummary::degraded_cfg_shards`]).
    pub norm_widening_corrupt_declared_targets: usize,
    /// Number of Phase 6 validation violations found
    /// (`codekb_validate::validate_snapshot`; `plan/codekb.md` Phase 6).
    /// Always `0` by the time [`run`] prints it: any violation fails the
    /// update outright (see [`extract_into_snapshot`]'s doc comment), so a
    /// summary is only ever printed for a snapshot that passed validation
    /// cleanly.
    pub validation_violations: usize,
    /// Number of call sites with `Resolution::Exact`, from the same
    /// validation pass.
    pub validation_exact: usize,
    /// Number of call sites with `Resolution::CandidateSet(_)`.
    pub validation_candidate_set: usize,
    /// Number of call sites with `Resolution::Unresolved(_)`.
    pub validation_unresolved: usize,
    /// Number of build-context shards (plan/codekb.md Phase 11: one C++
    /// translation unit or one Rust crate instance) whose facts were reused
    /// verbatim from the previous active snapshot instead of being
    /// re-extracted.
    pub shards_reused: usize,
    /// Number of build-context shards that were extracted fresh -- either
    /// because no reusable previous shard existed, or because `--full` was
    /// requested.
    pub shards_extracted: usize,
    /// Why each extracted shard could not reuse a previous one, keyed by its
    /// new-snapshot [`BuildContextId::0`]. Empty entries mean every
    /// discovered shard was reused (or this is the first update, or `--full`
    /// forced everything, in which case every shard has an entry).
    pub invalidation_reasons: BTreeMap<u32, String>,
    /// Number of extractor session-local files (`FactBatch::files`, per
    /// shard) that could not be read and so could not be hashed and
    /// recorded against the snapshot's discovery-time file table. This
    /// counts only genuinely unreadable real files (repo-relative or
    /// absolute, in or out of the repository) -- a Clang scratch-buffer
    /// name like `<built-in>` (`is_pseudo_file_path`) is not a real file
    /// and is skipped without being counted here. Not fatal: see
    /// [`record_shard_files`]'s doc comment. A file counted here can never
    /// be verified unchanged on a later incremental update, so the shard
    /// that referenced it is always re-extracted.
    pub touched_files_unreadable: usize,
    /// Number of candidate input files whose current `stat(2)` identity
    /// (size, mtime, inode) matched a persistent stat-cache entry, so their
    /// content hash was reused without ever reading the file
    /// (plan/codekb.md's incremental-update performance work, Part A; see
    /// [`incremental::FileHashCache`]'s doc comment). `0` whenever
    /// `CODEKB_NO_STAT_CACHE=1` disables the cache.
    pub stat_cache_hits: usize,
    /// Number of candidate input files that needed a full read+hash despite
    /// the persistent stat cache being consulted: no entry existed for that
    /// path, its stat identity did not match, or its metadata could not be
    /// read at all. `0` whenever `CODEKB_NO_STAT_CACHE=1` disables the
    /// cache (every candidate is a plain read+hash in that case, and none of
    /// them is counted as a stat-cache miss).
    pub stat_cache_misses: usize,
}

/// Maximum number of invalidated-shard reasons [`run`] prints, per
/// `codekb update`'s summary (plan/codekb.md Phase 11: the invalidation
/// printout is capped so a repository with thousands of always-reextracted
/// shards does not flood the terminal).
const MAX_INVALIDATION_LINES: usize = 10;

/// Runs `codekb update --dir <dir> [--full]`.
///
/// `full` forces every discovered build context to be extracted fresh; see
/// [`run_update`]'s doc comment for the incremental decision it makes by
/// default.
///
/// # Thin-client dispatch (Phase B'-2, plan/codekb.md item 17)
///
/// Prefers the resident daemon's `run_update` job
/// (`commands::daemon::remote_run_update`) -- unlike `codekb query`'s
/// dispatch, a job-level failure here is a real update failure, not a
/// reason to silently redo the update through the direct path; only a
/// connection-level failure (no daemon reachable, none could be spawned)
/// falls back to running the update directly, with the Phase 0 flock
/// (`acquire_run_lock`) still protecting it against a concurrent daemon job.
///
/// `jobs`, when `Some`, is `codekb update --jobs`: the number of
/// `codekb-clang-driver` processes [`materialize_cxx`] runs concurrently
/// during C++ extraction (plan/codekb.md item 5's "parallel extraction"
/// lever). `None` (no flag given) uses [`default_cxx_jobs`].
///
/// An explicit `--jobs` always takes the direct path below, skipping the
/// daemon dispatch entirely: the daemon's `run_update` job
/// (`commands::daemon::CliUpdateRunner`) has no `jobs` parameter on its wire
/// protocol and always runs [`run_update_and_render`] (which uses
/// [`default_cxx_jobs`]), so honoring the flag would otherwise mean silently
/// ignoring it whenever a daemon happens to be reachable.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, configuration loading,
/// opening the snapshot database, or the update transaction itself
/// ([`run_update`]) fails, or [`CliError::RemoteUpdateFailed`] if the
/// daemon ran the update and it failed.
pub fn run(dir: Option<&Path>, full: bool, jobs: Option<usize>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;

    if jobs.is_none()
        && let Some(outcome) = super::daemon::remote_run_update(&repo, full)
    {
        return match outcome {
            Ok(rendered) => {
                print!("{rendered}");
                Ok(())
            }
            Err(message) => Err(CliError::RemoteUpdateFailed(message)),
        };
    }

    let rendered =
        run_update_and_render_with_jobs(&target, full, jobs.unwrap_or_else(default_cxx_jobs))?;
    print!("{rendered}");
    Ok(())
}

/// Upper clamp for [`default_cxx_jobs`]'s host-parallelism probe.
///
/// Each `codekb-clang-driver` invocation can use roughly 0.5-1.5 GiB of
/// resident memory on a large translation unit, so letting the default
/// scale unboundedly with a very wide machine's core count risks exhausting
/// memory well before more parallelism would help; 8 concurrent drivers
/// (4-12 GiB) is a reasonable ceiling for the default. `--jobs` overrides
/// this explicitly for anyone who wants more (or less).
const MAX_DEFAULT_CXX_JOBS: usize = 8;

/// The default `--jobs` value for `codekb update`'s C++ extraction phase
/// (plan/codekb.md item 5): the host's available parallelism, clamped to
/// `[1, MAX_DEFAULT_CXX_JOBS]`. Falls back to `1` if the host's parallelism
/// cannot be determined ([`std::thread::available_parallelism`]'s own
/// documented failure case) -- a sequential default is always a safe
/// (if unexciting) choice, unlike guessing a number the platform did not
/// report.
fn default_cxx_jobs() -> usize {
    std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .clamp(1, MAX_DEFAULT_CXX_JOBS)
}

/// The direct-path update orchestration, factored out of [`run`] so the
/// resident daemon's update-job worker thread
/// (`commands::daemon::CliUpdateRunner`, Phase B'-2, plan/codekb.md item 17)
/// can drive the exact same lock/extract/normalize/validate/activate
/// sequence and get back a rendered summary [`String`] instead of having it
/// printed to this process's own stdout -- the daemon's job then reports
/// that string back over the wire (`update_job_status`'s `summary` field)
/// rather than needing to instrument the update pipeline itself with
/// progress callbacks.
///
/// `target` must already be an absolute, resolved path (see
/// [`super::resolve_dir`]); unlike [`run`], this function does not resolve
/// `--dir`/the current directory itself, so it can be called from a context
/// (the daemon's job thread) that has no `--dir` flag of its own -- the
/// daemon already resolved its own repository root once, at startup.
///
/// Always runs C++ extraction with [`default_cxx_jobs`] -- neither the
/// daemon's `run_update` job nor the file-watcher path (both of which call
/// this function, never [`run_update_and_render_with_jobs`] directly) has a
/// way to ask for a different job count (see [`run`]'s doc comment for why
/// `--jobs` does not reach the daemon path at all).
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, configuration loading,
/// opening the snapshot database, the update transaction itself
/// ([`run_update`]), or rendering the summary fails.
pub(crate) fn run_update_and_render(target: &Path, full: bool) -> Result<String, CliError> {
    run_update_and_render_with_jobs(target, full, default_cxx_jobs())
}

/// [`run_update_and_render`], parameterized over the C++ extraction job
/// count -- split out so [`run`]'s direct path can pass an explicit
/// `--jobs` value while [`run_update_and_render`] itself keeps the
/// zero-argument-beyond-`full` signature the daemon/watcher paths already
/// depend on.
///
/// # Errors
///
/// See [`run_update_and_render`].
fn run_update_and_render_with_jobs(
    target: &Path,
    full: bool,
    jobs: usize,
) -> Result<String, CliError> {
    let repo = RepoRoot::discover(target)?;
    let config = Config::load(&repo.config_path())?;

    // Phase 0 (plan/codekb.md item 16): serialize concurrent `codekb
    // update` processes on this repository so orphan-snapshot recovery
    // below never races another live writer. Held for the rest of this
    // function -- through `Store::open`, the whole update transaction
    // (including activation and garbage collection inside `run_update`),
    // and this function's own summary rendering -- and released when
    // `_lock` drops at the end of this function. This also protects against
    // a non-daemon `codekb update` invocation racing a daemon update job:
    // the daemon's job runner calls this same function, so it takes the
    // same lock.
    let _lock = acquire_run_lock(&repo)?;

    let store = Store::open(&repo.db_path())?;
    let cxx_driver = locate_cxx_driver(&repo);
    let ra_worker = locate_ra_worker(&repo, &config);

    // Probed once per update (plan/codekb.md's live extractor-version
    // staleness fix): `None` when the corresponding extractor cannot even be
    // located, mirroring `cxx_driver`/`ra_worker` themselves -- see
    // `run_update`'s doc comment for how these two are used.
    let current_cxx_version = codekb_extract_cxx::probe_extractor_version(Some(repo.path()));
    let current_rust_version = codekb_extract_rust::probe_extractor_version(Some(repo.path()));

    let summary = run_update(
        &repo,
        &config,
        &store,
        cxx_driver.as_ref(),
        ra_worker.as_ref(),
        full,
        jobs,
        current_cxx_version.as_deref(),
        current_rust_version.as_deref(),
    )?;

    render_summary(&config, &summary)
}

/// Renders [`run_update_and_render`]'s summary exactly as [`run`] used to
/// print it directly, into a `String` instead (see [`run_update_and_render`]'s
/// doc comment for why). Every line ends with `\n`, so the caller can
/// `print!` the whole result without adding its own trailing newline.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`] if writing to the in-memory `String`
/// buffer fails -- not expected in practice ([`std::fmt::Write`] on a
/// `String` only fails if a `Display` impl involved returns
/// [`std::fmt::Error`], and every value rendered here is a plain integer,
/// string, or path), but propagated rather than assumed infallible, per
/// this project's hardening rules.
fn render_summary(config: &Config, summary: &UpdateSummary) -> Result<String, CliError> {
    let mut out = String::new();
    if summary.unchanged {
        write_unchanged_summary(&mut out, summary)?;
        return Ok(out);
    }
    write_summary_head(&mut out, summary)?;
    if !config.scip.indexes.is_empty() {
        writeln!(out, "  SCIP symbols imported: {}", summary.scip_symbols)
            .map_err(CliError::SummaryRender)?;
        writeln!(out, "  SCIP relations imported: {}", summary.scip_relations)
            .map_err(CliError::SummaryRender)?;
        writeln!(
            out,
            "  SCIP documents skipped (unsupported language): {}",
            summary.scip_skipped_documents
        )
        .map_err(CliError::SummaryRender)?;
    }
    write_extraction_summary(&mut out, config, summary)?;
    write_summary_tail(&mut out, summary)?;
    Ok(out)
}

/// [`render_summary`]'s short-form output for a no-change update
/// (plan/codekb.md Phase 11 O-1, [`UpdateSummary::unchanged`]): just the
/// still-active snapshot id, the (trivial) shards-reused/extracted line,
/// orphaned/gc lines when nonzero, and phase timings -- never the
/// extraction/normalization/validation sections, since none of those
/// stages ran.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`] -- see [`render_summary`]'s doc
/// comment.
fn write_unchanged_summary(out: &mut String, summary: &UpdateSummary) -> Result<(), CliError> {
    writeln!(
        out,
        "Snapshot {} remains active (no changes detected)",
        summary.snapshot.0
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Shards reused: {} extracted: {}",
        summary.shards_reused, summary.shards_extracted
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Stat cache: hits={} misses={}",
        summary.stat_cache_hits, summary.stat_cache_misses
    )
    .map_err(CliError::SummaryRender)?;
    if summary.orphaned_snapshots > 0 {
        writeln!(
            out,
            "  Orphaned snapshots demoted to failed: {}",
            summary.orphaned_snapshots
        )
        .map_err(CliError::SummaryRender)?;
    }
    if summary.gc_removed > 0 {
        writeln!(out, "  Garbage-collected snapshots: {}", summary.gc_removed)
            .map_err(CliError::SummaryRender)?;
    }
    if !summary.phase_timings.is_empty() {
        writeln!(out, "  Phase timings:").map_err(CliError::SummaryRender)?;
        for (label, duration) in &summary.phase_timings {
            writeln!(out, "    {label}: {:.2}s", duration.as_secs_f64())
                .map_err(CliError::SummaryRender)?;
        }
    }
    Ok(())
}

/// The first half of [`render_summary`]'s output (everything before the
/// C++/Rust extraction sub-sections). Split out purely to keep
/// `render_summary` under the workspace's function-length lint; see
/// [`write_summary_tail`] for the rest.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`]/[`CliError::CountOverflow`] -- see
/// [`render_summary`]'s doc comment.
fn write_summary_head(out: &mut String, summary: &UpdateSummary) -> Result<(), CliError> {
    writeln!(out, "Snapshot {} activated", summary.snapshot.0).map_err(CliError::SummaryRender)?;
    if summary.orphaned_snapshots > 0 {
        writeln!(
            out,
            "  Orphaned snapshots demoted to failed: {}",
            summary.orphaned_snapshots
        )
        .map_err(CliError::SummaryRender)?;
    }
    writeln!(
        out,
        "  C++ build contexts interned: {}",
        summary.cxx_contexts
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Rust build contexts interned: {}",
        summary.rust_contexts
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(out, "  Files recorded: {}", summary.files_recorded)
        .map_err(CliError::SummaryRender)?;
    writeln!(out, "  Missing files: {}", summary.missing_files).map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Touched files unreadable: {}",
        summary.touched_files_unreadable
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(out, "  Garbage-collected snapshots: {}", summary.gc_removed)
        .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Shards reused: {} extracted: {}",
        summary.shards_reused, summary.shards_extracted
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Stat cache: hits={} misses={}",
        summary.stat_cache_hits, summary.stat_cache_misses
    )
    .map_err(CliError::SummaryRender)?;
    if !summary.invalidation_reasons.is_empty() {
        writeln!(out, "  Invalidated shards:").map_err(CliError::SummaryRender)?;
        for (context_id, reason) in summary
            .invalidation_reasons
            .iter()
            .take(MAX_INVALIDATION_LINES)
        {
            writeln!(out, "    build_context {context_id}: {reason}")
                .map_err(CliError::SummaryRender)?;
        }
        if summary.invalidation_reasons.len() > MAX_INVALIDATION_LINES {
            let more = summary
                .invalidation_reasons
                .len()
                .checked_sub(MAX_INVALIDATION_LINES)
                .ok_or(CliError::CountOverflow)?;
            writeln!(out, "    ... and {more} more").map_err(CliError::SummaryRender)?;
        }
    }
    if summary.rust_skipped_no_manifest {
        writeln!(
            out,
            "  Rust discovery skipped: no Cargo.toml under rust.workspace_root"
        )
        .map_err(CliError::SummaryRender)?;
    }
    Ok(())
}

/// The second half of [`render_summary`]'s output: SCIP import counts (if
/// configured), the normalization/widening/validation sections. Split out
/// purely to keep `render_summary` under the workspace's function-length
/// lint; see [`write_summary_head`] for the rest.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`] -- see [`render_summary`]'s doc
/// comment.
fn write_summary_tail(out: &mut String, summary: &UpdateSummary) -> Result<(), CliError> {
    writeln!(
        out,
        "  Normalized: {} session symbols -> {} identities, {} cross-context, \
         files matched {}/{}",
        summary.norm_session_symbols,
        summary.norm_symbols,
        summary.norm_cross_context_groups,
        summary.norm_files_matched,
        summary.norm_files_unmatched
    )
    .map_err(CliError::SummaryRender)?;
    writeln!(
        out,
        "  Merge-time widening: {} call site(s) widened ({} target(s)); \
         degraded to partial: {} call site(s)",
        summary.norm_widened_call_sites,
        summary.norm_widened_targets,
        summary.norm_degraded_call_sites
    )
    .map_err(CliError::SummaryRender)?;
    if summary.norm_widening_corrupt_declared_targets > 0 {
        writeln!(
            out,
            "  Widening corruption guard: {} call site(s) had a declared_target with no \
             norm-id mapping and were skipped",
            summary.norm_widening_corrupt_declared_targets
        )
        .map_err(CliError::SummaryRender)?;
    }
    writeln!(
        out,
        "  Validation: {} violations; exact={} candidate={} unresolved={}",
        summary.validation_violations,
        summary.validation_exact,
        summary.validation_candidate_set,
        summary.validation_unresolved
    )
    .map_err(CliError::SummaryRender)?;
    if !summary.phase_timings.is_empty() {
        writeln!(out, "  Phase timings:").map_err(CliError::SummaryRender)?;
        for (label, duration) in &summary.phase_timings {
            writeln!(out, "    {label}: {:.2}s", duration.as_secs_f64())
                .map_err(CliError::SummaryRender)?;
        }
    }
    Ok(())
}

/// Acquires `repo`'s `.codekb/update.lock` for [`run`] (Phase 0,
/// plan/codekb.md item 16): tries the non-blocking path first, and only
/// prints the "waiting" line and falls back to a blocking acquire if
/// another process already holds it. Factored out of `run` to keep it
/// under the workspace's function-length lint.
///
/// # Errors
///
/// Propagates [`CoreError::UpdateLockIo`](codekb_core::CoreError::UpdateLockIo)
/// from either the non-blocking or the blocking acquisition attempt.
fn acquire_run_lock(repo: &RepoRoot) -> Result<UpdateLock, CliError> {
    if let Some(lock) = try_acquire_update_lock(repo)? {
        return Ok(lock);
    }
    println!("another update holds .codekb/update.lock; waiting...");
    Ok(acquire_update_lock(repo)?)
}

/// Renders [`write_extraction_summary`]'s C++ sub-section: fact/failed-shard
/// counts, whether extraction was skipped for lack of a driver binary, the
/// external-TU/assembly exclusion counts, the visibility-invariant fallback
/// warning, PCH tallies, and header-block interning/reuse counts. Factored
/// out of `write_extraction_summary` to keep it under the workspace's
/// function-length lint.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`] if writing to `out` fails (see
/// [`render_summary`]'s doc comment).
fn write_cxx_extraction_summary(out: &mut String, summary: &UpdateSummary) -> Result<(), CliError> {
    writeln!(out, "  C++ facts ingested: {}", summary.cxx_facts)
        .map_err(CliError::SummaryRender)?;
    writeln!(out, "  C++ failed shards: {}", summary.cxx_failed_shards)
        .map_err(CliError::SummaryRender)?;
    if summary.cxx_extraction_skipped {
        if summary.cxx_extraction_unavailable_contexts > 0 {
            writeln!(
                out,
                "  WARNING: {} C++ build context(s) needed extraction but codekb-clang-driver \
                 was not found -- recorded as failed runs (visible in `codekb query`'s \
                 coverage, and re-attempted on the next update)",
                summary.cxx_extraction_unavailable_contexts
            )
            .map_err(CliError::SummaryRender)?;
        } else {
            writeln!(
                out,
                "  C++ semantic extraction skipped: codekb-clang-driver not found \
                 (no build context needed extraction)"
            )
            .map_err(CliError::SummaryRender)?;
        }
    }
    if summary.cxx_extraction_jobs > 0 {
        writeln!(
            out,
            "  C++ extraction jobs: {}",
            summary.cxx_extraction_jobs
        )
        .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_external_tus_skipped > 0 {
        writeln!(
            out,
            "  C++ external-main-file TUs skipped: {}",
            summary.cxx_external_tus_skipped
        )
        .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_excluded_assembly > 0 {
        writeln!(
            out,
            "  C++ assembly sources excluded: {}",
            summary.cxx_excluded_assembly
        )
        .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_missing_extraction_jobs > 0 {
        writeln!(
            out,
            "  WARNING: {} planned C++ extraction job(s) could not be constructed and were \
             recorded as failed by the visibility-invariant fallback -- this is a codekb \
             defect, please report it",
            summary.cxx_missing_extraction_jobs
        )
        .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_pch_built > 0 {
        writeln!(out, "  C++ PCH built: {}", summary.cxx_pch_built)
            .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_pch_failed > 0 {
        writeln!(out, "  C++ PCH build failures: {}", summary.cxx_pch_failed)
            .map_err(CliError::SummaryRender)?;
    }
    if summary.cxx_blocks_interned > 0 || summary.cxx_blocks_reused > 0 {
        writeln!(
            out,
            "  C++ header blocks interned: {}",
            summary.cxx_blocks_interned
        )
        .map_err(CliError::SummaryRender)?;
        writeln!(
            out,
            "  C++ header blocks reused: {}",
            summary.cxx_blocks_reused
        )
        .map_err(CliError::SummaryRender)?;
    }
    Ok(())
}

/// Renders [`render_summary`]'s C++/Rust extraction sub-sections:
/// fact/failed-shard counts, whether extraction was skipped for lack of a
/// driver/worker binary (escalating to a WARNING naming how many build
/// contexts needed extraction when [`ensure_rust_extraction_visibility`]'s
/// worker-unavailable count is nonzero, mirroring
/// [`write_cxx_extraction_summary`]'s C++ treatment), the
/// visibility-invariant fallback warning, and (Rust only) how many shards
/// reported [`UpdateSummary::degraded_cfg_shards`]. Factored out of
/// `render_summary` to keep it under the workspace's function-length lint.
///
/// # Errors
///
/// Returns [`CliError::SummaryRender`] if writing to `out` fails (see
/// [`render_summary`]'s doc comment).
fn write_extraction_summary(
    out: &mut String,
    config: &Config,
    summary: &UpdateSummary,
) -> Result<(), CliError> {
    if !config.cxx.compile_commands.is_empty() {
        write_cxx_extraction_summary(out, summary)?;
    }
    if config.rust.enabled && !summary.rust_skipped_no_manifest {
        writeln!(out, "  Rust facts ingested: {}", summary.rust_facts)
            .map_err(CliError::SummaryRender)?;
        writeln!(out, "  Rust failed shards: {}", summary.rust_failed_shards)
            .map_err(CliError::SummaryRender)?;
        if summary.rust_extraction_skipped {
            if summary.rust_extraction_unavailable_contexts > 0 {
                writeln!(
                    out,
                    "  WARNING: {} Rust build context(s) needed extraction but \
                     codekb-ra-worker was not found -- recorded as failed runs (visible in \
                     `codekb query`'s coverage, and re-attempted on the next update)",
                    summary.rust_extraction_unavailable_contexts
                )
                .map_err(CliError::SummaryRender)?;
            } else {
                writeln!(
                    out,
                    "  Rust semantic extraction skipped: codekb-ra-worker not found \
                     (extraction is optional until the worker is packaged)"
                )
                .map_err(CliError::SummaryRender)?;
            }
        }
        if summary.rust_missing_extraction_jobs > 0 {
            writeln!(
                out,
                "  WARNING: {} planned Rust extraction job(s) could not be constructed and \
                 were recorded as failed by the visibility-invariant fallback -- this is a \
                 codekb defect, please report it",
                summary.rust_missing_extraction_jobs
            )
            .map_err(CliError::SummaryRender)?;
        }
        if summary.degraded_cfg_shards > 0 {
            writeln!(
                out,
                "  Degraded cfg evaluation: {} shard(s) reported no target_arch atom \
                 (facts from these shards come from a cfg-empty skeleton, not this \
                 crate instance's real configuration)",
                summary.degraded_cfg_shards
            )
            .map_err(CliError::SummaryRender)?;
        }
        if summary.rust_extraction_jobs > 0 {
            writeln!(
                out,
                "  Rust extraction jobs: {}",
                summary.rust_extraction_jobs
            )
            .map_err(CliError::SummaryRender)?;
        }
    }
    Ok(())
}

/// Resolves the [`DriverConfig`] `run` passes to [`run_update`], honoring
/// `$CODEKB_CLANG_DRIVER` (via [`codekb_extract_cxx::locate_driver`]) or the
/// default build-output location under `repo`, with the update-sized
/// [`CXX_DRIVER_TIMEOUT`] rather than [`DriverConfig::new`]'s smaller
/// default. Returns `None` when no driver binary can be found, which
/// [`run_update`] reports as [`UpdateSummary::cxx_extraction_skipped`]
/// rather than failing the update.
fn locate_cxx_driver(repo: &RepoRoot) -> Option<DriverConfig> {
    let binary = codekb_extract_cxx::locate_driver(Some(repo.path()))?;
    Some(DriverConfig {
        timeout: CXX_DRIVER_TIMEOUT,
        ..DriverConfig::new(binary)
    })
}

/// Resolves the [`RaWorkerConfig`] `run` passes to [`run_update`], honoring
/// `$CODEKB_RA_WORKER` or the sibling-of-current-exe/repo-root fallbacks
/// (via [`codekb_extract_rust::locate_worker`]), with
/// `config.rust.run_build_scripts` threaded through. `codekb-ra-worker` is
/// an ordinary workspace binary (unlike `codekb-clang-driver`), so it needs
/// no timeout override: [`RaWorkerConfig::new`]'s own default already
/// matches the 300s budget `plan/codekb.md` Phase 4/6 calls for ("larger
/// than one Clang translation unit's" -- see that constant's doc comment).
/// Returns `None` when no worker binary can be found, which [`run_update`]
/// reports as [`UpdateSummary::rust_extraction_skipped`] rather than
/// failing the update.
fn locate_ra_worker(repo: &RepoRoot, config: &Config) -> Option<RaWorkerConfig> {
    let binary = codekb_extract_rust::locate_worker(Some(repo.path()))?;
    let mut worker_config = RaWorkerConfig::new(binary);
    worker_config.run_build_scripts = config.rust.run_build_scripts;
    Some(worker_config)
}

/// Drives the Phase 1 update transaction against an already-open `store`:
/// creates a new snapshot, discovers and interns build contexts under
/// `repo` per `config`, records file hashes, and — on success — advances
/// the snapshot through `Extracting -> Normalizing -> Validating -> Ready`
/// and activates it.
///
/// # Incremental extraction (plan/codekb.md Phase 11)
///
/// Unless `full` is `true`, each discovered build context is checked
/// against the store's *current* active snapshot (read once, before this
/// snapshot activates, via [`Store::active_snapshot`]) for reuse: if a
/// context with the same identity hash existed there, its last extraction
/// succeeded, and every file its facts referenced still hashes the same on
/// disk, its facts are copied into this snapshot instead of re-running the
/// extractor (see the `incremental` submodule). `full = true` forces every
/// context to be extracted fresh regardless -- `codekb update --full`, and
/// the path the plan's Phase 6 full-vs-incremental equivalence gate needs
/// alongside the default incremental path.
///
/// # No-change short-circuit (plan/codekb.md Phase 11 O-1)
///
/// Every discovered context is interned and decided (reuse vs. extract) for
/// both languages *before* anything is materialized -- see
/// [`extract_into_snapshot`]'s own doc comment for the decide/materialize
/// split and the exact trigger conditions. When nothing changed at all
/// (every context reused, the context set identical to the previous
/// snapshot's, no SCIP indexes configured, and not `--full`), the new
/// snapshot this call created is demoted and discarded before
/// normalization, validation, or activation ever run, and
/// [`UpdateSummary::snapshot`] names the previous snapshot, which simply
/// remains active ([`UpdateSummary::unchanged`] is `true`). This is what
/// makes a repeated `codekb update` over an unmodified repository cheap: on
/// a large repository, copying every reused shard's facts into a snapshot
/// that (by definition) matches the one already active is pure waste.
///
/// # Failure semantics
///
/// If any step after [`Store::create_snapshot`] fails, the new snapshot is
/// best-effort demoted to `Failed` (or, if it had already reached `Ready`
/// when the failure happened — for example, if [`Store::activate_snapshot`]
/// itself failed — to `GarbageCollectable`, since `Ready -> Failed` is not a
/// legal transition) and the *original* error is returned. A failure from
/// that demotion is deliberately swallowed rather than surfaced: the store
/// already guarantees the previously active snapshot is left untouched by
/// anything short of a successful [`Store::activate_snapshot`] call
/// (`plan/codekb.md` Phase 1 acceptance criterion: "a failed update leaves
/// the active snapshot unchanged"), so replacing the real cause of the
/// failed update with a secondary bookkeeping error would only obscure it.
///
/// On success, [`Store::collect_garbage`] runs once, after activation, and
/// its result is reported in [`UpdateSummary::gc_removed`]; each removed
/// snapshot's on-disk `CallGraph` cache file is then deleted too (see
/// `remove_graph_caches`, plan/codekb.md item 18, Phase C-1) so a stale
/// cache entry never outlives the snapshot it was built from.
///
/// # Errors
///
/// `cxx_driver`, when `Some`, is used to run `codekb-clang-driver` once per
/// discovered C++ build context (plan/codekb.md Phase 3/6: "wire C++
/// extraction into `codekb update`"); when `None`, C++ semantic extraction
/// is skipped and reported via [`UpdateSummary::cxx_extraction_skipped`]
/// rather than failing the update — the driver is optional until it is
/// packaged with the `codekb` binary. [`run`] computes this from the
/// environment ([`codekb_extract_cxx::locate_driver`]); accepting it as a
/// parameter here (rather than resolving it internally) lets tests select a
/// specific driver binary, or force the driver-absent path, without
/// touching process environment.
///
/// # Errors
///
/// Returns [`CliError::PathEscapesRepo`] if `config.cxx.compile_commands`
/// or `config.rust.workspace_root` resolves outside `repo`, and otherwise
/// propagates any [`CliError`] produced by build discovery or the store. A
/// C++ driver-level error (it could not be spawned, its output violated the
/// wire protocol, or it timed out) fails the update the same way; a shard
/// that merely reports a parse/compile failure does not (see
/// [`materialize_cxx`]). `ra_worker`, when `Some`, is used to run
/// `codekb-ra-worker` once per discovered Rust build context, with the same
/// error-vs-failed-shard distinction (see [`materialize_rust`]).
/// `current_cxx_version`/`current_rust_version` are the currently-installed
/// C++/Rust extractors' probed versions (plan/codekb.md's live
/// extractor-version staleness fix -- [`codekb_extract_cxx::probe_extractor_version`]/
/// [`codekb_extract_rust::probe_extractor_version`]), threaded in as plain
/// parameters rather than probed internally so a test can inject an
/// arbitrary version string to exercise the invalidation without touching a
/// real driver/worker binary at all (plan/codekb.md's own "design for
/// testability" requirement for this fix). They are threaded into
/// [`decide_cxx`]/[`decide_rust`] (and, through them,
/// [`incremental::decide_shard`]/`incremental::find_reusable_shard`) and
/// into [`compute_unchanged_snapshot`]'s no-change short-circuit guard. Each
/// is compared only against previous runs of its OWN language -- a C++
/// context's previous `extractor_version` is never compared against
/// `current_rust_version`, and vice versa. `None` (the corresponding
/// extractor could not be probed, most commonly because it is not
/// installed/located at all) skips the comparison entirely for that
/// language -- the existing missing-extractor handling elsewhere already
/// covers "extraction is needed but the extractor is unavailable". [`run`]'s
/// production path probes both once per update and passes the results
/// through; every other caller in this module's own tests passes `(None,
/// None)`, preserving this function's pre-fix behavior.
#[expect(
    clippy::too_many_arguments,
    reason = "threads the update transaction's own dependency-injected inputs (repo/config/\
              store/snapshot/both extractors/full/jobs) plus the two probed extractor versions; \
              splitting further would need its own bundling struct for no real gain over the \
              existing IngestSink pattern"
)]
pub fn run_update(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    cxx_driver: Option<&DriverConfig>,
    ra_worker: Option<&RaWorkerConfig>,
    full: bool,
    jobs: usize,
    current_cxx_version: Option<&str>,
    current_rust_version: Option<&str>,
) -> Result<UpdateSummary, CliError> {
    let orphaned_snapshots = demote_orphaned_snapshots(store)?;
    let snapshot =
        store.create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))?;

    match extract_into_snapshot(
        repo,
        config,
        store,
        snapshot,
        cxx_driver,
        ra_worker,
        full,
        jobs,
        current_cxx_version,
        current_rust_version,
    ) {
        Ok(mut summary) => {
            summary.orphaned_snapshots = orphaned_snapshots;
            let gc_started = std::time::Instant::now();
            promote_stale_snapshots_to_gc(store)?;
            let removed = store.collect_garbage()?;
            summary.gc_removed = removed.len();
            remove_graph_caches(repo, &removed)?;
            summary
                .phase_timings
                .push(("garbage collection".into(), gc_started.elapsed()));
            Ok(summary)
        }
        Err(err) => {
            demote_failed_snapshot(store, snapshot);
            Err(err)
        }
    }
}

/// Demotes to `Failed` every snapshot found in a mutable ("building")
/// lifecycle state -- `Creating`/`Extracting`/`Normalizing`/`Validating` --
/// before a new update begins, and returns how many were demoted.
///
/// **Single-writer assumption**: codekb allows only one `codekb update`
/// process to operate on a given repository's `.codekb` store at a time.
/// Since Phase 0 (`plan/codekb.md` item 16), this is not just a documented
/// convention: [`run`] acquires `.codekb/update.lock`
/// ([`codekb_core::try_acquire_update_lock`]/
/// [`codekb_core::acquire_update_lock`]) before opening the store and holds
/// it for the whole update transaction, so a second `codekb update` process
/// blocks on that lock rather than running concurrently -- concurrent-process
/// demotion of another process's in-flight snapshot is impossible in normal
/// operation. What the lock cannot prevent is a process being killed
/// (SIGKILL, OOM, power loss) mid-update: the OS releases its flock
/// automatically (no stale-lock file to clean up), so the *next* update
/// acquires the lock immediately but can still find a snapshot wedged in one
/// of the four mutable states, left there by the killed process before it
/// could either demote its own snapshot to `Failed` on error
/// ([`demote_failed_snapshot`]) or advance it to `Ready`/`Active` on
/// success. This function's recovery exists for exactly that crash case,
/// not for concurrent-writer races. Left alone, such a snapshot would stay
/// stuck in a mutable state forever: [`Store::collect_garbage`] only removes
/// `GarbageCollectable` snapshots, and `Ready -> GarbageCollectable`/
/// `Failed -> GarbageCollectable` are the only paths that feed it, so a
/// snapshot wedged in `Extracting` (for example) would neither be queried
/// nor ever be cleaned up.
///
/// # Errors
///
/// Propagates any [`CliError::Store`] failure. Unlike
/// [`demote_failed_snapshot`] (whose own failure is deliberately
/// swallowed, since it runs on an already-failing path), a failure here
/// happens before this update has done anything else, so it is surfaced
/// rather than silently ignored: it indicates database trouble, not an
/// orphan-shaped condition to recover from.
fn demote_orphaned_snapshots(store: &Store) -> Result<usize, CliError> {
    let mut orphaned = 0usize;
    for (id, state) in store.list_snapshots()? {
        if matches!(
            state,
            SnapshotState::Creating
                | SnapshotState::Extracting
                | SnapshotState::Normalizing
                | SnapshotState::Validating
        ) {
            store.advance_snapshot(id, SnapshotState::Failed)?;
            orphaned = orphaned.checked_add(1).ok_or(CliError::CountOverflow)?;
        }
    }
    Ok(orphaned)
}

/// Promotes every `Failed` snapshot and every `Ready` snapshot to
/// `GarbageCollectable`, so the [`Store::collect_garbage`] pass that
/// follows removes them along with whatever snapshot `activate_snapshot`
/// itself already demoted.
///
/// A `Failed` snapshot is a previous failed update (including one just
/// demoted by [`demote_orphaned_snapshots`]). A `Ready` snapshot found
/// here is never the one this update just activated -- activation moves
/// it to `Active`, not `Ready` -- so it can only be a leftover from a
/// process that reached `Ready` but was killed before calling
/// [`Store::activate_snapshot`] (the same single-writer assumption
/// [`demote_orphaned_snapshots`] documents). Both `Failed ->
/// GarbageCollectable` and `Ready -> GarbageCollectable` are already legal
/// transitions ([`codekb_store`]'s `LEGAL_TRANSITIONS`), so nothing in the
/// store itself needs to change to allow this.
///
/// # Errors
///
/// Propagates any [`CliError::Store`] failure.
fn promote_stale_snapshots_to_gc(store: &Store) -> Result<(), CliError> {
    for (id, state) in store.list_snapshots()? {
        if matches!(state, SnapshotState::Failed | SnapshotState::Ready) {
            store.advance_snapshot(id, SnapshotState::GarbageCollectable)?;
        }
    }
    Ok(())
}

/// Removes each garbage-collected snapshot's on-disk `CallGraph` cache file
/// (`repo.graph_cache_dir()`'s `graph-<id>.rmp`, plan/codekb.md item 18,
/// Phase C-1), so a stale entry never lingers for a snapshot id
/// [`Store::collect_garbage`] has already deleted from the store.
///
/// A missing cache file is not an error: nothing was ever cached for that
/// snapshot, `codekb_graph::load_call_graph_cached` was never pointed at
/// `repo.graph_cache_dir()`, or a previous cleanup already removed it. Any
/// other I/O failure propagates.
///
/// # Errors
///
/// Returns [`CliError::GraphCacheCleanup`] if removing a cache file fails
/// for a reason other than the file already being absent.
fn remove_graph_caches(repo: &RepoRoot, removed: &[SnapshotId]) -> Result<(), CliError> {
    let cache_dir = repo.graph_cache_dir();
    for id in removed {
        let cache_file = cache_dir.join(format!("graph-{}.rmp", id.0));
        match fs::remove_file(&cache_file) {
            Ok(()) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(CliError::GraphCacheCleanup {
                    path: cache_file,
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Best-effort demotion of `snapshot` after a failed update; see
/// [`run_update`]'s "Failure semantics" section for why its own failure is
/// swallowed.
fn demote_failed_snapshot(store: &Store, snapshot: SnapshotId) {
    let target = match store.snapshot_state(snapshot) {
        Ok(
            SnapshotState::Creating
            | SnapshotState::Extracting
            | SnapshotState::Normalizing
            | SnapshotState::Validating,
        ) => SnapshotState::Failed,
        Ok(SnapshotState::Ready) => SnapshotState::GarbageCollectable,
        Ok(SnapshotState::Active | SnapshotState::Failed | SnapshotState::GarbageCollectable)
        | Err(_) => return,
    };
    if store.advance_snapshot(snapshot, target).is_err() {
        // Best-effort: see the doc comment on `run_update`.
    }
}

/// A same-thread-reentrant mutual-exclusion lock: [`ReentrantEnvLock::enter`]
/// blocks until no *other* thread holds it, but a thread that already holds
/// it may enter again without blocking on itself.
///
/// Exists solely for [`no_stat_cache_env_lock`] (plan/codekb.md's
/// incremental-update performance work, Part A): `CODEKB_NO_STAT_CACHE`'s
/// read site ([`extract_into_snapshot`]) is reached by every `codekb
/// update`, so a test that needs the variable to stay set across several
/// `run_update` calls (`tests::rust_stat_cache_can_be_disabled_via_env_var`)
/// must hold this lock for that *whole* sequence to keep any other,
/// concurrently-running test's `extract_into_snapshot` from observing the
/// variable mid-sequence -- but each of those nested `run_update` calls
/// reaches `extract_into_snapshot`'s own brief acquisition of the *same*
/// lock, on the *same* thread. A plain [`std::sync::Mutex`] is not
/// reentrant: a thread relocking one it already holds blocks forever on
/// itself (this was measured directly -- an earlier, non-reentrant version
/// of this lock hung the entire `codekb-cli` test binary the first time
/// `rust_stat_cache_can_be_disabled_via_env_var`'s outer guard and its own
/// first `run_update` call's inner acquisition landed on the same thread,
/// which is every time, since both run on the test's own thread). This type
/// makes that pattern safe instead of routing around it, using only
/// [`std::sync::Mutex`]/[`std::sync::Condvar`]/[`std::thread::ThreadId`].
struct ReentrantEnvLock {
    owner: std::sync::Mutex<Option<std::thread::ThreadId>>,
    released: std::sync::Condvar,
}

impl ReentrantEnvLock {
    const fn new() -> Self {
        Self {
            owner: std::sync::Mutex::new(None),
            released: std::sync::Condvar::new(),
        }
    }

    /// Blocks until this lock is free or already held by the calling
    /// thread, then returns a guard that releases it on drop -- except when
    /// this call found it already held by the calling thread, in which case
    /// the returned guard is a no-op (the *outer* guard, from the call that
    /// actually acquired it, is the one that releases it).
    fn enter(&self) -> ReentrantEnvGuard<'_> {
        let this_thread = std::thread::current().id();
        let mut owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match *owner {
                Some(holder) if holder == this_thread => {
                    return ReentrantEnvGuard {
                        lock: self,
                        releases: false,
                    };
                }
                None => {
                    *owner = Some(this_thread);
                    return ReentrantEnvGuard {
                        lock: self,
                        releases: true,
                    };
                }
                Some(_) => {
                    owner = self
                        .released
                        .wait(owner)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }
}

/// RAII guard returned by [`ReentrantEnvLock::enter`].
struct ReentrantEnvGuard<'a> {
    lock: &'a ReentrantEnvLock,
    /// Whether dropping this guard should actually release the lock (`true`
    /// for the outermost `enter` call on this thread) or is a no-op nested
    /// re-entry (`false`).
    releases: bool,
}

impl Drop for ReentrantEnvGuard<'_> {
    fn drop(&mut self) {
        if self.releases {
            let mut owner = self
                .lock
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *owner = None;
            drop(owner);
            self.lock.released.notify_all();
        }
    }
}

/// Serializes every read of `CODEKB_NO_STAT_CACHE` (plan/codekb.md's
/// incremental-update performance work, Part A): `std::env::var` is
/// process-global state, and [`extract_into_snapshot`] -- unlike a helper
/// only one test-support function calls (contrast
/// `tests::ra_worker_env_lock`, which only guards `real_ra_worker_config`'s
/// own brief `CODEKB_RA_WORKER` lookup) -- is reached by every `codekb
/// update`, so a caller that mutates this variable across more than one
/// update needs every *other* concurrently-running update's read of it
/// serialized against that mutation too, not merely serialized against
/// other writers. Production code enters and immediately leaves this lock
/// for the duration of one `std::env::var` call; a test that needs the
/// variable to stay set across several `run_update` calls
/// (`tests::rust_stat_cache_can_be_disabled_via_env_var`) holds it for that
/// whole sequence instead -- reentrant (see [`ReentrantEnvLock`]) so that
/// outer hold does not deadlock against the inner per-call acquisitions its
/// own `run_update` calls make on the same thread.
fn no_stat_cache_env_lock() -> &'static ReentrantEnvLock {
    static LOCK: ReentrantEnvLock = ReentrantEnvLock::new();
    &LOCK
}

/// The extraction-through-activation body of [`run_update`], factored out
/// so `run_update` can uniformly demote `snapshot` on any error this
/// function returns.
///
/// # Decide, then materialize (plan/codekb.md Phase 11 O-1)
///
/// Extraction happens in two passes per language, not one:
///
/// 1. **Decide** ([`decide_cxx`]/[`decide_rust`]): every discovered context
///    is interned into `snapshot` and run through
///    [`incremental::decide_shard`], in the same per-context order
///    discovery produced -- but nothing is copied or extracted yet. Both
///    languages' decisions are known before either one materializes
///    anything.
/// 2. **Short-circuit check**: with every decision in hand, [`run_update`]'s
///    "No-change short-circuit" doc section's conditions are evaluated
///    ([`compute_unchanged_snapshot`]). If they hold, `snapshot` (still
///    `Extracting`, holding only freshly interned build-context rows) is
///    demoted and this function returns early -- see below.
/// 3. **Materialize** ([`materialize_cxx`]/[`materialize_rust`]): only
///    reached when the short-circuit did not trigger. Each decision is
///    acted on -- a previous shard's facts are copied
///    ([`incremental::reuse_shards_batch`]) or the context is queued for/run
///    through fresh extraction -- in the *same* per-context order the
///    decide pass used. This ordering is required, not incidental: Rust's
///    reuse copies land in `snapshot` (via
///    [`codekb_store::Store::reuse_sessions_batch`]) inline while extract-bound
///    contexts are queued for batch extraction afterward, so preserving
///    the order preserves the exact id assignment the golden fixtures pin
///    (see [`materialize_rust`]'s doc comment) -- `ingest_session`/
///    `reuse_session` each derive their own offset from whatever `snapshot`
///    already holds at the moment they are called, so the id each fact
///    family lands on still depends on call order, just as it did when this
///    caller threaded a `codekb_store::FactOffsets` through that same order
///    itself.
///
/// Splitting the pass this way is what makes the short-circuit possible at
/// all: the decide pass alone is enough to know whether *anything* needs
/// materializing, across both languages, before either language's
/// (comparatively expensive) reuse-copy or extraction work begins.
///
/// # `CODEKB_NO_STAT_CACHE` and process-global environment state
///
/// This function reads `CODEKB_NO_STAT_CACHE` (plan/codekb.md's incremental-
/// update performance work, Part A) under [`no_stat_cache_env_lock`] rather
/// than with a bare `std::env::var`: `std::env::var` reads process-global
/// state, and this function is on every `codekb update`'s hot path, so any
/// test that mutates this variable across more than one `run_update` call
/// (`tests::rust_stat_cache_can_be_disabled_via_env_var`) needs every other
/// concurrently-running test's read of it serialized against that mutation,
/// not merely serialized against other *writers*. Production callers pay a
/// single uncontended lock/unlock for the duration of one `std::env::var`
/// call -- negligible next to the extraction work this function goes on to
/// do.
#[expect(
    clippy::too_many_arguments,
    reason = "threads the update transaction's own dependency-injected inputs \
              (repo/config/store/snapshot/both extractors/full/jobs/both probed extractor \
              versions) through the decide/materialize split; splitting further would need its \
              own bundling struct for no real gain over the existing IngestSink pattern"
)]
fn extract_into_snapshot(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    cxx_driver: Option<&DriverConfig>,
    ra_worker: Option<&RaWorkerConfig>,
    full: bool,
    jobs: usize,
    current_cxx_version: Option<&str>,
    current_rust_version: Option<&str>,
) -> Result<UpdateSummary, CliError> {
    store.advance_snapshot(snapshot, SnapshotState::Extracting)?;

    // The previous active snapshot, read once, up front: nothing before
    // this new snapshot's own (successful) activation demotes it, so this
    // stays a stable reuse baseline for every shard decision made below
    // (plan/codekb.md Phase 11 acceptance criterion: "previous active
    // snapshots remain available until activation succeeds").
    let prev_snapshot = store.active_snapshot()?;

    let mut summary = new_update_summary(snapshot);

    // The running tally of shard-level reuse/extraction decisions,
    // accumulated across both languages (plan/codekb.md Phase 11); folded
    // into `summary` once extraction finishes below.
    let mut plan = incremental::ShardPlan::default();

    // `CODEKB_NO_STAT_CACHE=1` bypasses both reads and writes of the
    // persistent stat cache (plan/codekb.md's incremental-update
    // performance work, Part A): checked exactly once, here, and threaded
    // through as a plain `bool` from this point on rather than re-reading
    // the environment at every call site (`FileHashCache::new`'s own doc
    // comment). Reading it under `no_stat_cache_env_lock()` matters for test
    // determinism: `std::env::var` is process-global, and this call site is
    // reached by every `extract_into_snapshot` invocation in the process
    // (unlike a helper only one test-support function calls), so a test
    // that mutates this variable across several `run_update` calls needs
    // every *other* concurrently-running test's read of it -- not just its
    // own -- serialized against that mutation, or an unrelated test can
    // transiently observe the variable set (see
    // `tests::rust_stat_cache_can_be_disabled_via_env_var`'s doc comment).
    let no_stat_cache = {
        let _guard = no_stat_cache_env_lock().enter();
        std::env::var("CODEKB_NO_STAT_CACHE").as_deref() == Ok("1")
    };

    // One file-hash cache, shared across every `decide_shard` call for
    // both languages this update makes (plan/codekb.md Phase 11 O-2): a
    // file referenced by more than one shard's file list is hashed from
    // disk at most once per update instead of once per shard that
    // references it (see [`incremental::FileHashCache`]'s doc comment). Also
    // owns the persistent stat cache loaded from `store` up front.
    let mut file_hash_cache = incremental::FileHashCache::new(store, no_stat_cache)?;

    // The previous active snapshot's whole-snapshot reuse index (plan/
    // codekb.md's incremental-update performance work, Part B), built once
    // here and shared by both `decide_cxx` and `decide_rust` below instead
    // of each language repeating the same whole-table reads for itself --
    // see [`incremental::PrevSnapshotIndex`]'s doc comment. `None` exactly
    // when neither language's decide pass has anything eligible for reuse
    // either (`full`, or no previous snapshot at all): [`incremental::decide_shard`]
    // already treats both cases identically.
    let prev_snapshot_index = load_prev_snapshot_index(store, prev_snapshot, full, &mut summary)?;
    let prev_ctx = prev_snapshot_index
        .as_ref()
        .map(|(prev, index)| (*prev, index));

    // --- Decide pass: intern + decide every context, both languages,
    // before anything is materialized (see this function's doc comment).
    let cxx_started = std::time::Instant::now();
    let cxx_decision = if config.cxx.compile_commands.is_empty() {
        None
    } else {
        let compile_commands = expand_compile_commands(repo, &config.cxx.compile_commands)?;
        Some(decide_cxx(
            repo,
            &compile_commands,
            store,
            snapshot,
            cxx_driver,
            &mut summary,
            prev_ctx,
            full,
            &mut plan,
            &mut file_hash_cache,
            jobs,
            current_cxx_version,
        )?)
    };

    let rust_started = std::time::Instant::now();
    let rust_decision = if config.rust.enabled {
        decide_rust(
            repo,
            config,
            store,
            snapshot,
            ra_worker,
            &mut summary,
            prev_ctx,
            full,
            &mut plan,
            &mut file_hash_cache,
            jobs,
            current_rust_version,
        )?
    } else {
        None
    };

    // Fold the persistent stat cache's hit/miss counts into `summary` and
    // write back every new/changed entry (plan/codekb.md's incremental-
    // update performance work, Part A) -- unconditionally, before the
    // short-circuit check below, so a no-change update still benefits on
    // its *next* run and still reports how much of this one the cache
    // covered.
    let (stat_cache_hits, stat_cache_misses) = file_hash_cache.stat_counts();
    summary.stat_cache_hits = stat_cache_hits;
    summary.stat_cache_misses = stat_cache_misses;
    file_hash_cache.flush_stat_cache(store)?;

    // --- Short-circuit check (see `run_update`'s "No-change short-circuit"
    // doc section for the exact trigger conditions).
    let unchanged_started = std::time::Instant::now();
    let unchanged_active = compute_unchanged_snapshot(
        store,
        config,
        prev_ctx,
        snapshot,
        full,
        &plan,
        current_cxx_version,
        current_rust_version,
    )?;
    summary
        .phase_timings
        .push(("no-change check".into(), unchanged_started.elapsed()));
    if let Some(prev) = unchanged_active {
        if cxx_decision.is_some() {
            summary
                .phase_timings
                .push(("cxx extraction".into(), cxx_started.elapsed()));
        }
        if rust_decision.is_some() {
            summary.phase_timings.push((
                "rust extraction (incl. discovery)".into(),
                rust_started.elapsed(),
            ));
        }
        return Ok(finish_unchanged(store, snapshot, prev, plan, summary));
    }

    materialize_and_activate(
        repo,
        config,
        store,
        snapshot,
        cxx_driver,
        ra_worker,
        &mut summary,
        plan,
        cxx_decision,
        cxx_started,
        rust_decision,
        rust_started,
        jobs,
    )?;

    Ok(summary)
}

/// Builds the all-zero [`UpdateSummary`] [`extract_into_snapshot`] starts
/// each update from. Factored out purely to keep that function under the
/// workspace's function-length lint; it carries no logic of its own beyond
/// the field-by-field literal.
fn new_update_summary(snapshot: SnapshotId) -> UpdateSummary {
    UpdateSummary {
        snapshot,
        unchanged: false,
        cxx_contexts: 0,
        rust_contexts: 0,
        files_recorded: 0,
        missing_files: 0,
        gc_removed: 0,
        phase_timings: Vec::new(),
        orphaned_snapshots: 0,
        rust_skipped_no_manifest: false,
        scip_symbols: 0,
        scip_relations: 0,
        scip_skipped_documents: 0,
        cxx_facts: 0,
        cxx_failed_shards: 0,
        cxx_extraction_skipped: false,
        cxx_external_tus_skipped: 0,
        cxx_excluded_assembly: 0,
        cxx_missing_extraction_jobs: 0,
        cxx_extraction_unavailable_contexts: 0,
        cxx_extraction_jobs: 0,
        cxx_pch_built: 0,
        cxx_pch_failed: 0,
        cxx_blocks_interned: 0,
        cxx_blocks_reused: 0,
        rust_facts: 0,
        rust_failed_shards: 0,
        rust_extraction_skipped: false,
        rust_missing_extraction_jobs: 0,
        rust_extraction_unavailable_contexts: 0,
        rust_extraction_jobs: 0,
        degraded_cfg_shards: 0,
        norm_session_symbols: 0,
        norm_symbols: 0,
        norm_cross_context_groups: 0,
        norm_corroborated: 0,
        norm_files_matched: 0,
        norm_files_unmatched: 0,
        norm_widened_call_sites: 0,
        norm_widened_targets: 0,
        norm_degraded_call_sites: 0,
        norm_widening_corrupt_declared_targets: 0,
        validation_violations: 0,
        validation_exact: 0,
        validation_candidate_set: 0,
        validation_unresolved: 0,
        shards_reused: 0,
        shards_extracted: 0,
        invalidation_reasons: BTreeMap::new(),
        touched_files_unreadable: 0,
        stat_cache_hits: 0,
        stat_cache_misses: 0,
    }
}

/// Finishes an [`extract_into_snapshot`] call whose decide pass triggered
/// the O-1 no-change short-circuit: `prev` (from
/// [`compute_unchanged_snapshot`]) is the previous active snapshot that
/// remains active. `snapshot` holds nothing but freshly interned
/// build-context rows (no facts, no recorded files) and is demoted exactly
/// as a failed update would be ([`demote_failed_snapshot`]); `run_update`'s
/// own `promote_stale_snapshots_to_gc` + `collect_garbage` +
/// `remove_graph_caches` tail -- run unconditionally on any `Ok` return
/// from `extract_into_snapshot` -- then removes it immediately, so it never
/// lingers as a visible `Failed` snapshot. Factored out purely to keep
/// `extract_into_snapshot` under the workspace's function-length lint.
fn finish_unchanged(
    store: &Store,
    snapshot: SnapshotId,
    prev: SnapshotId,
    plan: incremental::ShardPlan,
    mut summary: UpdateSummary,
) -> UpdateSummary {
    demote_failed_snapshot(store, snapshot);
    summary.unchanged = true;
    summary.snapshot = prev;
    summary.shards_reused = plan.reused.len();
    summary.shards_extracted = plan.extracted.len();
    summary.invalidation_reasons = plan.invalidation_reasons;
    summary
}

/// The non-short-circuited continuation of [`extract_into_snapshot`]:
/// materializes `cxx_decision`/`rust_decision` (in that order),
/// [`extract_scip`], folds `plan`'s tallies into `summary`, and drives
/// normalization, validation, and activation. `cxx_started`/`rust_started`
/// are the decide pass's own start times, so the "cxx extraction"/"rust
/// extraction (incl. discovery)" phase-timing entries this function
/// appends cover the *whole* decide-plus-materialize span for each
/// language, matching what they covered before the decide/materialize
/// split existed. Factored out purely to keep `extract_into_snapshot`
/// under the workspace's function-length lint.
///
/// # Errors
///
/// Propagates [`CliError`] from [`materialize_cxx`], [`materialize_rust`],
/// [`extract_scip`], or [`normalize_and_validate`].
#[expect(
    clippy::too_many_arguments,
    reason = "threads the decide pass's already-computed decisions/timers into the \
              materialize-and-activate tail; splitting further would need its own bundling \
              struct for no real gain over the existing IngestSink pattern"
)]
fn materialize_and_activate(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    cxx_driver: Option<&DriverConfig>,
    ra_worker: Option<&RaWorkerConfig>,
    summary: &mut UpdateSummary,
    plan: incremental::ShardPlan,
    cxx_decision: Option<CxxDecisionSet>,
    cxx_started: std::time::Instant,
    rust_decision: Option<RustDecisionSet>,
    rust_started: std::time::Instant,
    jobs: usize,
) -> Result<(), CliError> {
    if let Some(decision_set) = cxx_decision {
        materialize_cxx(
            repo,
            cxx_driver,
            store,
            snapshot,
            summary,
            decision_set,
            jobs,
            config.cxx.pch,
        )?;
        summary
            .phase_timings
            .push(("cxx extraction".into(), cxx_started.elapsed()));
    }
    if let Some(decision_set) = rust_decision {
        materialize_rust(
            repo,
            ra_worker,
            store,
            snapshot,
            summary,
            decision_set,
            jobs,
        )?;
        summary.phase_timings.push((
            "rust extraction (incl. discovery)".into(),
            rust_started.elapsed(),
        ));
    }

    let scip_started = std::time::Instant::now();
    extract_scip(repo, config, store, snapshot, summary)?;
    if !config.scip.indexes.is_empty() {
        summary
            .phase_timings
            .push(("scip import".into(), scip_started.elapsed()));
    }

    summary.shards_reused = plan.reused.len();
    summary.shards_extracted = plan.extracted.len();
    summary.invalidation_reasons = plan.invalidation_reasons;

    normalize_and_validate(store, snapshot, summary)?;

    store.advance_snapshot(snapshot, SnapshotState::Ready)?;
    store.activate_snapshot(snapshot)?;
    Ok(())
}

/// The O-1 no-change short-circuit's trigger check (plan/codekb.md Phase
/// 11; see [`run_update`]'s "No-change short-circuit" doc section):
/// `Some(prev)` -- naming the previous active snapshot that should remain
/// active -- when *all* of the following hold, `None` otherwise (meaning
/// [`extract_into_snapshot`] must materialize normally):
///
/// - not `--full` (which always forces at least one `Extract` decision
///   when there is anything to decide on, and must still produce a real
///   snapshot even over a context-free repository, so it is checked
///   directly rather than relying solely on `plan.extracted` staying
///   empty);
/// - `plan.extracted` is empty: zero `Extract` decisions across both
///   languages;
/// - `config.scip.indexes` is empty. SCIP indexes are imported
///   unconditionally on every update ([`extract_scip`]) and this update
///   never diffs a configured index's content against what was imported
///   before, so it cannot know whether one changed -- the short-circuit
///   simply never applies when one is configured (a documented limitation;
///   diffing SCIP imports the way shards are diffed is unimplemented, see
///   plan/codekb.md's remaining-work list);
/// - a previous active snapshot exists;
/// - none of that previous snapshot's contexts recorded a `Succeeded` run
///   whose `extractor_version` differs from the probed currently-installed
///   extractor's version for its language
///   ([`incremental::PrevSnapshotIndex::extractor_version_changed`],
///   `current_cxx_version`/`current_rust_version` -- plan/codekb.md's live
///   extractor-version staleness fix). A per-context mismatch already makes
///   [`incremental::decide_shard`] decide `Extract` for every context this
///   run actually discovers, which alone would already make `plan.extracted`
///   non-empty above; this is an explicit, independent check of the same
///   condition, as defense in depth;
/// - and that previous snapshot's interned `(language, identity_hash)`
///   multiset is identical to this snapshot's ([`context_sets_equal`]).
///   [`incremental::decide_shard`] alone cannot see a context that was
///   *removed* since the previous update (nothing discovers it, so nothing
///   ever calls `decide_shard` on it), so this direct set comparison is
///   the only way to catch that case.
///
/// # Errors
///
/// Propagates any [`CliError`] [`context_sets_equal`]'s store reads can
/// produce.
#[expect(
    clippy::too_many_arguments,
    reason = "threads the short-circuit's own inputs (store/config/prev/snapshot/full/plan) plus \
              the two probed current extractor versions through one trigger-check function; \
              splitting further would need its own bundling struct for no real gain over the \
              existing IngestSink pattern"
)]
fn compute_unchanged_snapshot(
    store: &Store,
    config: &Config,
    prev: Option<(SnapshotId, &incremental::PrevSnapshotIndex)>,
    snapshot: SnapshotId,
    full: bool,
    plan: &incremental::ShardPlan,
    current_cxx_version: Option<&str>,
    current_rust_version: Option<&str>,
) -> Result<Option<SnapshotId>, CliError> {
    if full || !plan.extracted.is_empty() || !config.scip.indexes.is_empty() {
        return Ok(None);
    }
    let Some((prev_snapshot, prev_index)) = prev else {
        return Ok(None);
    };
    if prev_index.extractor_version_changed(current_cxx_version, current_rust_version) {
        return Ok(None);
    }
    if context_sets_equal(store, prev_snapshot, snapshot)? {
        Ok(Some(prev_snapshot))
    } else {
        Ok(None)
    }
}

/// True when `left` and `right` interned exactly the same multiset of
/// `(language, identity_hash)` pairs -- the context-identity half of
/// [`compute_unchanged_snapshot`]'s trigger check.
///
/// # Errors
///
/// Propagates any [`CliError::Store`] failure from reading either
/// snapshot's build contexts.
fn context_sets_equal(
    store: &Store,
    left: SnapshotId,
    right: SnapshotId,
) -> Result<bool, CliError> {
    Ok(context_identity_multiset(store, left)? == context_identity_multiset(store, right)?)
}

/// Every build context interned into `snapshot`, counted by
/// `(language, identity_hash)` (a multiset, not a set: two contexts could
/// in principle share an identity hash within one snapshot, though nothing
/// else in this pipeline currently produces that). `language` is rendered
/// through [`scip_language_tag`] rather than used as a `Language` directly,
/// since `Language` has no `Ord` impl of its own to give this a `BTreeMap`
/// key.
fn context_identity_multiset(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<BTreeMap<(&'static str, String), usize>, CliError> {
    let mut counts: BTreeMap<(&'static str, String), usize> = BTreeMap::new();
    for (_, language, identity_hash) in store.build_contexts(snapshot)? {
        let counter = counts
            .entry((scip_language_tag(language), identity_hash))
            .or_insert(0usize);
        *counter = counter.checked_add(1).ok_or(CliError::CountOverflow)?;
    }
    Ok(counts)
}

/// The normalization and validation stages of [`extract_into_snapshot`],
/// factored out to keep that function under the workspace's
/// function-length lint.
///
/// Phase 5 normalization builds the snapshot-wide symbol identity overlay
/// (stable-key grouping, authority precedence, file-table reconciliation)
/// over every fact ingested before this call. A normalization failure
/// propagates with `?` and fails the update the same way any other
/// extraction failure does -- the new snapshot is demoted, the previously
/// active one is untouched (see [`extract_into_snapshot`]'s "Failure
/// semantics" doc comment).
///
/// Phase 6 semantic validation checks every base-fact invariant
/// docs/semantic-model.md promises over the snapshot just normalized. Any
/// violation fails the whole update -- an internally-inconsistent snapshot
/// must never be promoted to `Ready`/`Active` (plan/codekb.md Phase 1: "an
/// incomplete snapshot is never queryable as active", restated as a Phase 6
/// release gate). `validate_snapshot` runs to completion regardless of
/// outcome, so `summary`'s resolution counts are always populated, even on
/// the failure path -- but note the update returns `Err` before reaching
/// [`run`]'s print statements in that case, so [`run`]'s "Validation: N
/// violations" line is only ever seen with `N == 0`.
///
/// # Errors
///
/// Propagates store, normalization, and validation failures, and returns
/// Reports one [`codekb_normalize::NormalizeTimings`] as its own
/// phase-timing lines (plan/codekb.md item 53): normalization was one
/// opaque ~117s bucket on the kernel, and picking a target without knowing
/// which stage owns it is exactly the mistake item 48's instrumentation
/// exists to prevent.
fn push_normalize_timing_buckets(
    summary: &mut UpdateSummary,
    timings: &codekb_normalize::NormalizeTimings,
) {
    for (label, duration) in [
        ("normalize: shard symbol reads", timings.read_shard_symbols),
        ("normalize: aggregate", timings.aggregate),
        ("normalize: resolve norm rows", timings.resolve),
        ("normalize: reconcile files", timings.reconcile_files),
        ("normalize: write norm tables", timings.write_normalization),
        (
            "normalize: norm resolver build",
            timings.norm_resolver_build,
        ),
        ("normalize: widen candidate sets", timings.widen),
        ("normalize: write overlays", timings.write_overlays),
    ] {
        summary.phase_timings.push((label.into(), duration));
    }
}

/// Reports one [`codekb_validate::ValidateTimings`] as its own phase-timing
/// lines -- the validation half of [`push_normalize_timing_buckets`]'s
/// rationale. The per-shard read buckets are summed across every distinct
/// shard; the per-rule buckets each cover one whole pass over the
/// snapshot's registrations.
fn push_validate_timing_buckets(
    summary: &mut UpdateSummary,
    timings: &codekb_validate::ValidateTimings,
) {
    for (label, duration) in [
        ("validate: bulk reads", timings.bulk_reads),
        ("validate: read symbols", timings.read_symbols),
        ("validate: read evidence", timings.read_evidence),
        ("validate: read relations", timings.read_relations),
        ("validate: read call sites", timings.read_call_sites),
        ("validate: read call targets", timings.read_call_targets),
        ("validate: read stable keys", timings.read_stable_keys),
        ("validate: pass 1 scan", timings.pass1_scan),
        (
            "validate: registration flatten",
            timings.registration_flatten,
        ),
        (
            "validate: rule evidence_exists",
            timings.rule_evidence_exists,
        ),
        (
            "validate: rule relation_endpoints_exist",
            timings.rule_relation_endpoints_exist,
        ),
        (
            "validate: rule call_site_caller_exists",
            timings.rule_call_site_caller_exists,
        ),
        (
            "validate: rule call_target_refs_exist",
            timings.rule_call_target_refs_exist,
        ),
        (
            "validate: rule resolution_target_shapes",
            timings.rule_resolution_target_shapes,
        ),
        (
            "validate: rule span_files_declared",
            timings.rule_span_files_declared,
        ),
        (
            "validate: rule fact_context_exists",
            timings.rule_fact_context_exists,
        ),
        (
            "validate: rule norm_map_complete",
            timings.rule_norm_map_complete,
        ),
        ("validate: norm resolver build", timings.norm_resolver_build),
        (
            "validate: call site resolver build",
            timings.call_site_resolver_build,
        ),
        (
            "validate: rule effective_completeness",
            timings.rule_effective_completeness,
        ),
        (
            "validate: rule widened_targets",
            timings.rule_widened_targets,
        ),
    ] {
        summary.phase_timings.push((label.into(), duration));
    }
}

/// [`CliError::ValidationFailed`] if validation completes with violations.
fn normalize_and_validate(
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    store.advance_snapshot(snapshot, SnapshotState::Normalizing)?;
    let norm_started = std::time::Instant::now();
    let (norm_stats, norm_timings) = codekb_normalize::normalize_snapshot(store, snapshot)?;
    summary
        .phase_timings
        .push(("normalization".into(), norm_started.elapsed()));
    push_normalize_timing_buckets(summary, &norm_timings);
    apply_norm_stats(summary, &norm_stats);

    store.advance_snapshot(snapshot, SnapshotState::Validating)?;
    let validate_started = std::time::Instant::now();
    let validation = codekb_validate::validate_snapshot(store, snapshot)?;
    summary
        .phase_timings
        .push(("validation".into(), validate_started.elapsed()));
    push_validate_timing_buckets(summary, &validation.timings);
    summary.validation_violations = validation.violations.len();
    summary.validation_exact = validation.metrics.call_sites.exact;
    summary.validation_candidate_set = validation.metrics.call_sites.candidate_set;
    summary.validation_unresolved = validation.metrics.call_sites.unresolved;
    if !validation.violations.is_empty() {
        return Err(CliError::ValidationFailed {
            count: validation.violations.len(),
            details: summarize_violations(&validation.violations),
        });
    }
    Ok(())
}

/// Copies [`codekb_normalize::NormalizeStats`] into `summary`'s `norm_*`
/// fields. Factored out of [`extract_into_snapshot`] purely to keep that
/// function under the workspace's function-length lint; it carries no logic
/// of its own beyond the field-by-field copy.
fn apply_norm_stats(summary: &mut UpdateSummary, norm_stats: &codekb_normalize::NormalizeStats) {
    summary.norm_session_symbols = norm_stats.session_symbols;
    summary.norm_symbols = norm_stats.norm_symbols;
    summary.norm_cross_context_groups = norm_stats.cross_context_groups;
    summary.norm_corroborated = norm_stats.corroborated;
    summary.norm_files_matched = norm_stats.files_matched;
    summary.norm_files_unmatched = norm_stats.files_unmatched;
    summary.norm_widened_call_sites = norm_stats.widened_call_sites;
    summary.norm_widened_targets = norm_stats.widened_targets;
    summary.norm_degraded_call_sites = norm_stats.degraded_call_sites;
    summary.norm_widening_corrupt_declared_targets = norm_stats.widening_corrupt_declared_targets;
}

/// Maximum number of violations rendered in
/// [`CliError::ValidationFailed`]'s `details`.
const MAX_VIOLATIONS_IN_SUMMARY: usize = 3;

/// Summarizes `violations` for [`CliError::ValidationFailed`]: the rule id
/// *and* detail string of up to the first [`MAX_VIOLATIONS_IN_SUMMARY`]
/// violations, in the order they were found, each rendered as
/// `"<rule>: <detail>"` and joined by `"; "`, with a trailing `"; ..."` when
/// more violations were found than fit. Unlike the rule-id-only summary
/// this replaces, every rendered entry names the specific offending fact,
/// so the update's error message alone is enough to start debugging.
fn summarize_violations(violations: &[codekb_validate::Violation]) -> String {
    let rendered: Vec<String> = violations
        .iter()
        .take(MAX_VIOLATIONS_IN_SUMMARY)
        .map(|violation| format!("{}: {}", violation.rule, violation.detail))
        .collect();
    if violations.len() > rendered.len() {
        format!("{}; ...", rendered.join("; "))
    } else {
        rendered.join("; ")
    }
}

/// One discovered C++ context's shard decision from [`decide_cxx`],
/// carrying the [`BuildContextId`] it was already interned under (so
/// [`materialize_cxx`] never needs to intern or decide anything itself),
/// and the resolved `compile_commands.json` it came from (since
/// [`decide_cxx`] can now chain contexts from more than one database, each
/// context must remember its own source to run the driver against the
/// right one).
struct CxxDecisionEntry {
    build_context: BuildContextId,
    decision: incremental::ShardDecision,
    source: PathBuf,
}

/// [`decide_cxx`]'s result: every loaded context (kept alive so
/// [`materialize_cxx`] can read each context's `main_file` without
/// reloading it) and one [`CxxDecisionEntry`] per context, in discovery
/// order (database order, then each database's own entry order) --
/// `contexts[i]` and `entries[i]` describe the same context.
struct CxxDecisionSet {
    contexts: Vec<codekb_build_cxx::CxxBuildContext>,
    entries: Vec<CxxDecisionEntry>,
}

/// Loads every database in `compile_commands` (already resolved against
/// `repo` and glob-expanded by [`expand_compile_commands`]), interns each
/// resulting C++ build context, and decides -- without copying any facts or
/// recording any files yet (plan/codekb.md Phase 11 O-1; see
/// [`extract_into_snapshot`]'s doc comment) -- whether it reuses its shard
/// from `prev_snapshot` or needs fresh extraction
/// ([`incremental::decide_shard`]). Contexts from every database are
/// chained into one decision set, in `compile_commands` order: each
/// context's `identity_hash` is keyed on its own `working_directory` and
/// `main_file`, so contexts from different databases are naturally
/// distinct and the existing cross-database dedup (via that same hash)
/// still applies. [`materialize_cxx`] does the actual copying/extraction,
/// from this function's result, once the caller knows the update as a
/// whole is not short-circuiting.
///
/// # Discovery, then a parallel hashing pre-pass, then decide (plan item 24, O-B)
///
/// On a large repository, [`incremental::decide_shard`]'s own file-content
/// hashing (not the store reads around it) dominates this function's cost:
/// Autoware's 2,592 C++ contexts reference on the order of 80,000
/// `fact_files` rows over roughly 20,000-30,000 unique paths (many of them
/// large system headers), and hashing those from disk one at a time, on
/// one thread, took on the order of a minute and a half by itself. Every
/// context is discovered up front (this used to happen in the same loop as
/// interning/deciding) purely so its `identity_hash` is known before any
/// interning happens; those hashes feed
/// [`incremental::collect_hashable_paths`], which gathers the exact set of
/// paths [`incremental::decide_shard`] would read from disk for every
/// context whose previous shard is currently eligible for reuse, and
/// [`prehash_input_files`] reads and hashes that set in parallel, warming
/// `cache` before the sequential intern-then-decide loop below ever runs.
/// That loop is otherwise unchanged: it still calls
/// [`incremental::decide_shard`] once per context, in original discovery
/// order (required for build-context id determinism -- see this function's
/// existing ordering notes elsewhere in this module), and a cache hit
/// there is indistinguishable from a cache miss except in wall-clock time.
///
/// Skipped entirely when `full` is set or there is no `prev_snapshot`:
/// neither case has anything eligible for reuse (`decide_shard` returns
/// `Extract` unconditionally for both), so there is nothing worth
/// pre-hashing.
///
/// # Errors
///
/// Propagates [`CliError`] from loading a `compile_commands` database
/// (including [`codekb_build_cxx::CompileCommandsError::ExcludedAssemblyCountOverflow`]),
/// interning a build context, recording the assembly exclusion count
/// ([`codekb_store::Store::record_excluded_target_kinds`]), computing a
/// context's identity/payload, [`prehash_input_files`]'s worker threads, or
/// [`incremental::decide_shard`]'s own store reads.
/// [`incremental::collect_hashable_paths`] itself cannot fail: it only reads
/// the already-loaded [`incremental::PrevSnapshotIndex`] the caller passes
/// in (`prev`).
#[expect(
    clippy::too_many_arguments,
    reason = "threads the incremental-update plumbing (prev_snapshot/full/plan/jobs/the probed \
              current extractor version) through the existing per-context decision loop; \
              splitting further would need its own bundling struct for no real gain over the \
              existing IngestSink pattern"
)]
fn decide_cxx(
    repo: &RepoRoot,
    compile_commands: &[PathBuf],
    store: &Store,
    snapshot: SnapshotId,
    cxx_driver: Option<&DriverConfig>,
    summary: &mut UpdateSummary,
    prev: Option<(SnapshotId, &incremental::PrevSnapshotIndex)>,
    full: bool,
    plan: &mut incremental::ShardPlan,
    cache: &mut incremental::FileHashCache,
    jobs: usize,
    current_extractor_version: Option<&str>,
) -> Result<CxxDecisionSet, CliError> {
    if cxx_driver.is_none() {
        summary.cxx_extraction_skipped = true;
    }

    // Discover every non-external-TU context up front, in original order,
    // computing each one's identity hash exactly once here (used both by
    // the hashing pre-pass below and by the intern-then-decide loop that
    // follows) -- see this function's doc comment.
    let mut discovered: Vec<(PathBuf, codekb_build_cxx::CxxBuildContext, String)> = Vec::new();
    for resolved in compile_commands {
        let loaded = codekb_build_cxx::load_compilation_database(resolved)?;
        let excluded_assembly =
            usize::try_from(loaded.excluded_assembly).map_err(|_| CliError::CountOverflow)?;
        increment_by(&mut summary.cxx_excluded_assembly, excluded_assembly)?;
        for context in loaded.contexts {
            // A translation unit whose MAIN FILE lives outside the
            // repository (ament bakes the vendored
            // /opt/ros/.../gtest_main.cc into every test target) has
            // nothing to index under the C++ --repo-root policy: every
            // entity in it is external, the batch comes back empty, and no
            // shard gets registered -- so skip the context entirely
            // instead of interning a permanently shard-less context
            // (plan item 24's Autoware finding).
            if !context.main_file.starts_with(repo.path()) {
                increment(&mut summary.cxx_external_tus_skipped)?;
                continue;
            }
            let identity_hash = context.identity_hash();
            discovered.push((resolved.clone(), context, identity_hash));
        }
    }

    // plan/codekb.md item 43 DEFECT-A: persist the assembly-source blind
    // spot this discovery pass found (a C/C++ compilation database entry
    // whose source is assembler structurally never turns into a build
    // context) so `codekb query`'s coverage block can surface it later,
    // instead of leaving it invisible -- mirroring `decide_rust`'s own
    // `record_excluded_target_kinds` call for its
    // `test`/`bench`/`example`/`custom-build` exclusions. A no-op (via
    // `Store::record_excluded_target_kinds`'s own documented empty-slice
    // behavior) when nothing was excluded.
    if summary.cxx_excluded_assembly > 0 {
        let count =
            u32::try_from(summary.cxx_excluded_assembly).map_err(|_| CliError::CountOverflow)?;
        store.record_excluded_target_kinds(snapshot, &[("assembly".to_owned(), count)])?;
    }

    if let Some((_, prev_index)) = prev {
        let hash_started = std::time::Instant::now();
        let candidate_paths = incremental::collect_hashable_paths(
            prev_index,
            discovered
                .iter()
                .map(|(_, _, identity_hash)| (Language::Cxx, identity_hash.as_str())),
            current_extractor_version,
        );
        let effective_jobs = jobs.max(1);
        prehash_input_files(repo, &candidate_paths, effective_jobs, cache)?;
        summary.phase_timings.push((
            format!("cxx input hashing (jobs={effective_jobs})").into(),
            hash_started.elapsed(),
        ));
    }

    let mut contexts = Vec::new();
    let mut entries = Vec::new();
    for (resolved, context, identity_hash) in discovered {
        let payload = context.payload_json()?;
        let build_context =
            store.intern_build_context(snapshot, Language::Cxx, &identity_hash, &payload)?;
        increment(&mut summary.cxx_contexts)?;

        let decision = incremental::decide_shard(
            repo,
            prev,
            Language::Cxx,
            &identity_hash,
            full,
            cache,
            current_extractor_version,
        );
        match &decision {
            incremental::ShardDecision::Reuse { .. } => plan.reused.push(build_context),
            incremental::ShardDecision::Extract { reason } => {
                plan.extracted.push(build_context);
                plan.invalidation_reasons
                    .insert(build_context.0, reason.clone());
            }
        }
        entries.push(CxxDecisionEntry {
            build_context,
            decision,
            source: resolved,
        });
        contexts.push(context);
    }
    Ok(CxxDecisionSet { contexts, entries })
}

/// Expands every `cxx.compile_commands` config entry -- each either a
/// literal repository-relative path or a glob pattern (see
/// [`super::is_glob_pattern`]) -- into concrete `compile_commands.json`
/// paths [`decide_cxx`] can load, in entry order (a glob entry's own
/// matches are sorted lexicographically for determinism by
/// [`super::expand_glob_entry`]).
///
/// A literal entry is resolved via [`resolve_repo_relative`] but is *not*
/// checked for existence here: [`decide_cxx`]'s
/// [`codekb_build_cxx::load_compilation_database`] call already turns a
/// missing literal file into the existing hard [`CliError::CxxDiscovery`]
/// error, unchanged from before multiple entries were supported. A glob
/// entry that matches zero files is different -- it is only a warning
/// (printed to stdout), since a colcon/ROS 2 workspace before its first
/// build legitimately has none yet, and the update continues with whatever
/// the *other* entries contributed.
///
/// # Errors
///
/// Propagates [`CliError::PathEscapesRepo`] for a literal entry outside
/// `repo`, or [`CliError`] from [`super::expand_glob_entry`] for a glob
/// entry.
fn expand_compile_commands(repo: &RepoRoot, entries: &[PathBuf]) -> Result<Vec<PathBuf>, CliError> {
    let mut resolved = Vec::new();
    for entry in entries {
        if super::is_glob_pattern(entry) {
            let matches = super::expand_glob_entry(repo, entry)?;
            if matches.is_empty() {
                println!(
                    "warning: cxx.compile_commands pattern `{}` matched no files",
                    entry.display()
                );
                continue;
            }
            resolved.extend(matches);
        } else {
            resolved.push(resolve_repo_relative(repo, entry, "cxx.compile_commands")?);
        }
    }
    Ok(resolved)
}

/// Acts on every decision [`decide_cxx`] made, in the same per-context
/// order: copies every maximal contiguous run of reused shards' facts across
/// in one batch ([`incremental::reuse_shards_batch`]), or records the
/// context's main file content hash and -- when `cxx_driver` is `Some` --
/// runs [`run_cxx_driver_window`] for the next window of `Extract`-decided
/// contexts and ingests its results ([`ingest_cxx_extraction`]).
///
/// # Parallel extraction, sequential ingestion (plan/codekb.md item 5)
///
/// `codekb-clang-driver` runs are the dominant cost of `codekb update` on a
/// large C++ repository (Autoware: 774 translation units at roughly 2.7s
/// each, serially). This function runs every `Extract`-decided context's
/// driver invocation in parallel, in windows of up to `jobs` at once
/// ([`run_cxx_driver_window`]) -- but only the *driver* phase. Every store
/// write (this function's own loop, `record_main_file`, and everything
/// [`ingest_cxx_extraction`] does: `ingest_session`, `record_shard_files`,
/// `record_extractor_run`) still runs on this thread alone, in the exact
/// per-context order [`decide_cxx`] produced. `ingest_session`/
/// `reuse_session` each derive the ids they assign from whatever the
/// snapshot already holds at the moment they are called
/// (`plan/codekb.md` item 21's registration-order determinism), so
/// preserving that call order is what keeps every golden `--json` output
/// byte-identical to serial extraction for any `jobs` value -- parallelism
/// changes wall-clock time, never fact-id assignment.
///
/// # Extraction and ingestion interleave, one window at a time (per-header-
/// dedup plan, Stage 0)
///
/// Earlier, this loop first ran *every* window's driver invocations to
/// completion, buffering every `Extract`-decided context's full
/// [`codekb_extract_cxx::CxxExtraction`] (every batch's worth of facts) in
/// memory at once, and only then walked `entries` to ingest them
/// sequentially. On a repository whose translation units each emit on the
/// order of 10^5 symbols (a full in-repo `include/` tree with full facts,
/// e.g. the Linux kernel's roughly 3,089 translation units), that meant
/// *every* translation unit's extraction was alive simultaneously -- the
/// proximate cause of a 54 GB RSS orchestrator that was OOM-killed.
///
/// Instead, [`CxxExtractionPipeline`] (`pipeline` below) holds at most one
/// window's worth of `Extract`-decided results at a time: this loop asks it
/// for the next entry's result ([`CxxExtractionPipeline::result_for`]),
/// which pulls and runs the next window from [`run_cxx_driver_window`] only
/// once its own internal buffer is drained, ingests that window's entries
/// (interleaved with any `Reuse`-decided entries between them, exactly as
/// [`materialize_cxx_reuse_run`] always did) immediately, and only then
/// pulls the window after it. Peak memory for buffered extractions is
/// therefore bounded by one window's worth (`jobs` driver invocations),
/// never the whole run's. This changes wall-clock overlap slightly at a
/// window boundary (the next window's drivers do not start until this
/// window's entries are ingested) but preserves every ordering guarantee
/// below unchanged: the pipeline's results are only ever consumed in
/// ascending index order, so fact-id assignment is exactly as before.
///
/// One consequence of interleaving ingestion between windows: if an entry in
/// window *k* fails at the driver level (see "Errors" below), this loop
/// propagates that error via `?` and returns before ever requesting window
/// *k+1*'s driver invocations -- unlike the old buffer-everything design,
/// which ran every window's drivers regardless of an earlier one's outcome
/// as an accepted (and, since every result was already collected before any
/// ingestion, unavoidable) tradeoff for its simpler shape. The new shape
/// does strictly less wasted work on such a failure, and still satisfies the
/// same contract: the same entry fails at the same point, and every
/// earlier window's work is already durably ingested by the time it does.
///
/// A driver-level error ([`codekb_extract_cxx::ExtractCxxError`]: the
/// driver could not be spawned, its output violated the wire protocol, or
/// it timed out) is propagated with `?` exactly when this loop reaches the
/// entry it belongs to -- the same point serial (single-threaded)
/// extraction would have failed at -- which fails the whole update the same
/// way any other extraction failure does (the new snapshot is demoted, the
/// previously active one is untouched). A driver session that completes but
/// reports `summary.failed` (the translation unit itself failed to parse or
/// compile) is *not* an error: it is recorded as a
/// [`codekb_store::ExtractorRunStatus::Failed`] extractor run and counted
/// in [`UpdateSummary::cxx_failed_shards`], and extraction continues with
/// the next context, so one bad translation unit does not take down an
/// otherwise-successful update (`plan/codekb.md` Phase 3: "Preserve
/// diagnostics from failed translation units").
///
/// # PCH acceleration (plan/codekb.md item 30, Stage 2)
///
/// Before dispatching each window's driver invocations,
/// [`run_cxx_driver_window`] asks its [`pch::PchScheduler`] to build a
/// shared PCH for any not-yet-attempted flag-compatibility class the
/// window's members belong to (`pch_mode`'s `PchMode::Off` -- or a class
/// too small, or with no external includes to build a prefix header from --
/// makes the scheduler a no-op). PCH is a pure parse *accelerator*: with or
/// without it (or on a build failure, counted in
/// [`UpdateSummary::cxx_pch_failed`] and never propagated as an update
/// failure), the facts this function ingests are byte-identical -- see
/// `codekb_extract_cxx::run_driver`'s own doc comment and
/// `crates/codekb-extract-cxx/tests/pch.rs`. Once every member of a class
/// has been ingested (the loop below calling
/// [`pch::PchScheduler::note_ingested`]), that class's `.pch` file is
/// deleted eagerly rather than waiting for the whole run's scratch
/// directory to be removed, keeping this update's PCH disk high-water small
/// even when many classes are built across a full re-index. This lifecycle
/// is unaffected by the windows now interleaving with ingestion: each
/// class's build is still requested exactly once, right before the first
/// window containing one of its not-yet-attempted members
/// ([`pch::PchScheduler::classes_needing_build`] is itself idempotent per
/// class, independent of call order relative to other classes'
/// `note_ingested` calls), and `note_ingested` still fires exactly once per
/// member, immediately after that member's own ingestion.
///
/// # Errors
///
/// Propagates [`CliError`] from [`incremental::reuse_shards_batch`],
/// [`record_main_file`], a driver-level failure surfaced by
/// [`run_cxx_driver_window`], or [`ingest_cxx_extraction`].
#[expect(
    clippy::too_many_arguments,
    reason = "threads the decide pass's already-computed decision set plus the extraction-\
              controlling levers (jobs, pch_mode) through the materialize step; splitting \
              further would need its own bundling struct for no real gain over the existing \
              IngestSink pattern"
)]
fn materialize_cxx(
    repo: &RepoRoot,
    cxx_driver: Option<&DriverConfig>,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
    decision_set: CxxDecisionSet,
    jobs: usize,
    pch_mode: PchMode,
) -> Result<(), CliError> {
    let CxxDecisionSet { contexts, entries } = decision_set;

    let any_extract = entries
        .iter()
        .any(|entry| matches!(entry.decision, incremental::ShardDecision::Extract { .. }));
    if cxx_driver.is_some() && any_extract {
        summary.cxx_extraction_jobs = jobs.max(1);
    }

    let mut pch_scheduler = pch::PchScheduler::plan(pch_mode, &contexts, &entries);

    // The run-level shared registries: the already-known block-hash set
    // (grown in place by `ingest_cxx_extraction`, strictly after each new
    // block's commit) plus the ingest-CPU timing accumulators -- see
    // `cxx_run_registries`'s doc comment.
    let (known_blocks, reader_timings, mut ingest_state) = cxx_run_registries(cxx_driver, store)?;

    // Every `Extract`-decided entry's index, in ascending (decision) order;
    // `pipeline` below pulls one `window_size`-sized chunk of this list at a
    // time (this function's own doc comment, "Extraction and ingestion
    // interleave, one window at a time").
    let extract_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry.decision, incremental::ShardDecision::Extract { .. }))
        .map(|(index, _)| index)
        .collect();

    // `chunks` panics on a zero chunk size; `jobs` is user-controlled
    // (`codekb update --jobs`), so clamp defensively rather than trusting
    // the caller's validation (`--jobs 0` becomes `--jobs 1`, the most
    // conservative reading of "at most zero concurrent drivers").
    let window_size = jobs.max(1);
    let mut pipeline = CxxExtractionPipeline::new(&extract_indices, window_size);

    // Timed separately from the rest of this loop (mirroring
    // `materialize_rust`'s "rust shard reuse (registration)" bucket) so a
    // `codekb update --verbose`-style phase-timing report can show reuse
    // bookkeeping's own cost instead of it being invisibly lumped into the
    // overall "cxx extraction" bucket -- plan/codekb.md item 25, whose
    // dogfooding found this bookkeeping was in fact the dominant cost of
    // that bucket on Autoware before `incremental::reuse_shards_batch`'s
    // batched registration replaced a per-shard `Store::reuse_session`
    // transaction plus per-file `Store::file_hash` point queries; see that
    // function's doc comment.
    let mut reuse_total = std::time::Duration::ZERO;

    // Every reused context's previous file hash, preloaded once (plan/
    // codekb.md's incremental-update performance work, Part A): `None` when
    // nothing here is `Reuse`-decided (a first-ever update, or `--full`),
    // matching the laziness a per-shard `Store::file_hash` point query used
    // to have -- this whole-table read only happens when it will actually be
    // consulted. Every `Reuse` decision in one update shares the same
    // `prev_snapshot` (`decide_cxx`/`decide_rust` thread one shared
    // `PrevSnapshotIndex` through the whole decide pass), so the first one
    // found names the snapshot to preload.
    let reuse_prev_snapshot = entries.iter().find_map(|entry| match &entry.decision {
        incremental::ShardDecision::Reuse { prev_snapshot, .. } => Some(*prev_snapshot),
        incremental::ShardDecision::Extract { .. } => None,
    });
    let file_hashes = match reuse_prev_snapshot {
        Some(prev_snapshot) => store.file_hashes(prev_snapshot)?,
        None => HashMap::new(),
    };

    // A maximal contiguous run of `Reuse`-decided entries is batched in one
    // `incremental::reuse_shards_batch` call ([`materialize_cxx_reuse_run`]);
    // an `Extract`-decided entry is still ingested inline, exactly as
    // before. This preserves [`decide_cxx`]'s decision order byte-for-byte:
    // `register_shard`'s offset assignment depends on call order (see its
    // own doc comment), and `ingest_cxx_extraction`'s `ingest_session` call
    // below still registers an `Extract`-decided shard the moment this loop
    // reaches it -- batching every `Reuse` decision as one snapshot-wide
    // pre-pass instead would reorder its registrations ahead of/behind an
    // interleaved `Extract`'s, changing virtual-id assignment (see
    // [`codekb_store::Store::reuse_sessions_batch`]'s doc comment).
    let total_entries = entries.len();
    let mut index = 0usize;
    while index < total_entries {
        let is_reuse = matches!(
            entries.get(index).map(|entry| &entry.decision),
            Some(incremental::ShardDecision::Reuse { .. })
        );
        if is_reuse {
            let prev_snapshot = reuse_prev_snapshot.ok_or_else(|| {
                CliError::Internal("reuse run with no previous snapshot".to_owned())
            })?;
            let (run_end, elapsed) = materialize_cxx_reuse_run(
                &entries,
                index,
                prev_snapshot,
                &file_hashes,
                store,
                snapshot,
                summary,
            )?;
            reuse_total = reuse_total.saturating_add(elapsed);
            index = run_end;
        } else {
            let context = contexts
                .get(index)
                .ok_or_else(|| CliError::Internal("cxx context index out of range".to_owned()))?;
            let entry = entries
                .get(index)
                .ok_or_else(|| CliError::Internal("cxx decision index out of range".to_owned()))?;
            record_main_file(repo, &context.main_file, store, snapshot, summary)?;

            if let Some(driver) = cxx_driver {
                let extraction_result = pipeline.result_for(
                    repo,
                    driver,
                    &contexts,
                    &entries,
                    &mut pch_scheduler,
                    index,
                    &known_blocks,
                    &reader_timings,
                )?;
                let extraction = extraction_result?;
                ingest_cxx_extraction(
                    repo,
                    &extraction,
                    entry.build_context,
                    &context.identity_hash(),
                    &mut IngestSink {
                        store,
                        snapshot,
                        summary,
                    },
                    &known_blocks,
                    &mut ingest_state,
                )?;
                pch_scheduler.note_ingested(index);
            }
            index = index.checked_add(1).ok_or(CliError::CountOverflow)?;
        }
    }

    ensure_cxx_extraction_visibility(store, snapshot, &entries, cxx_driver.is_some(), summary)?;

    increment_by(&mut summary.cxx_pch_built, pch_scheduler.built_count())?;
    increment_by(&mut summary.cxx_pch_failed, pch_scheduler.failed_count())?;
    summary
        .phase_timings
        .push(("cxx pch (build)".into(), pch_scheduler.build_duration()));
    summary
        .phase_timings
        .push(("cxx shard reuse (registration)".into(), reuse_total));

    // Only reported when this update actually extracted something -- a
    // pure-reuse update has nothing to attribute.
    if cxx_driver.is_some() && any_extract {
        push_cxx_ingest_timing_buckets(summary, &reader_timings.snapshot(), &ingest_state.timings);
    }

    // Computed once, from the finished snapshot, deduped by physical shard
    // id -- not accumulated incrementally per registration -- so a header
    // BLOCK shard shared by many contexts (fresh or reused) is counted
    // exactly once, matching what a from-scratch extraction of the same
    // content would report (DEFECT-B; see
    // `incremental::reuse_shards_batch`'s doc comment).
    summary.cxx_facts = store.language_fact_total(snapshot, Language::Cxx)?;

    Ok(())
}

/// Builds [`materialize_cxx`]'s three run-level shared registries: the
/// already-known block-hash registry (per-header-dedup plan Stage 3, seeded
/// from every hash a PREVIOUS `codekb update` interned via
/// `Store::known_block_hashes`, then grown in place as this run's own new
/// blocks commit -- see `codekb_extract_cxx::KnownBlocks`'s doc comment for
/// the commit-ordering contract, and only actually seeded when a driver
/// exists to extract anything at all), plus the ingest-CPU investigation's
/// reader-thread and coordinator-side timing registries
/// ([`push_cxx_ingest_timing_buckets`]'s doc comment).
fn cxx_run_registries(
    cxx_driver: Option<&DriverConfig>,
    store: &Store,
) -> Result<(Arc<KnownBlocks>, Arc<ReaderTimings>, CxxIngestState), CliError> {
    let known_blocks = Arc::new(match cxx_driver {
        Some(_) => KnownBlocks::new(store.known_block_hashes()?),
        None => KnownBlocks::default(),
    });
    Ok((
        known_blocks,
        Arc::new(ReaderTimings::default()),
        CxxIngestState::default(),
    ))
}

/// Reports the ingest-CPU investigation's per-bucket timings (plan/codekb.md
/// item 0's "ingest canonical-re-encode+sha256 CPU" follow-up) as phase-
/// timing lines: `reader`'s buckets are CPU time summed across up to
/// `--jobs` parallel reader threads (labeled "threads-summed" -- they can
/// legitimately exceed any wall-clock phase); `ingest`'s buckets are the
/// sequential coordinator loop's wall time, split by store call site.
/// Together they decompose item 43's "single core pegged" observation.
fn push_cxx_ingest_timing_buckets(
    summary: &mut UpdateSummary,
    reader: &codekb_extract_cxx::ReaderTimingsSnapshot,
    ingest: &CxxIngestTimings,
) {
    summary.phase_timings.push((
        format!(
            "cxx reader decode (threads-summed, {} frames)",
            reader.decoded_frames
        )
        .into(),
        reader.decode,
    ));
    summary.phase_timings.push((
        "cxx reader canonical re-encode (threads-summed)".into(),
        reader.canonicalize,
    ));
    summary.phase_timings.push((
        format!(
            "cxx reader sha256 (threads-summed, {} groups)",
            reader.hashed_groups
        )
        .into(),
        reader.sha256,
    ));
    summary
        .phase_timings
        .push(("cxx ingest: main groups".into(), ingest.main_groups));
    summary
        .phase_timings
        .push(("cxx ingest: new block shards".into(), ingest.new_blocks));
    summary.phase_timings.push((
        "cxx ingest: known-block registration".into(),
        ingest.known_registration,
    ));
    summary
        .phase_timings
        .push(("cxx ingest: shard files".into(), ingest.shard_files));
    summary
        .phase_timings
        .push(("cxx ingest: extractor runs".into(), ingest.extractor_runs));
}

/// Plan/codekb.md item 43's visibility invariant: every `Extract`-decided
/// context [`materialize_cxx`]'s driver phase was asked to process must end
/// this update with a recorded extractor run. Called unconditionally, once,
/// after `materialize_cxx`'s main per-entry loop -- for two distinct gaps,
/// distinguished by `driver_available`:
///
/// - `driver_available: true` (DEFECT-A, the original safety net): some
///   future extraction-job construction step (a missing command, an
///   unclassifiable source, or any other mechanism) somehow failed to
///   produce a run for a planned context without returning an error. This is
///   always a codekb defect -- every currently-known code path already
///   records a run for each `Extract`-decided entry inline
///   (`ingest_cxx_extraction`'s own `record_extractor_run` call) -- and is
///   counted in [`UpdateSummary::cxx_missing_extraction_jobs`], which stays
///   `0` in normal operation.
/// - `driver_available: false`: `cxx_driver` was `None`
///   ([`UpdateSummary::cxx_extraction_skipped`]), so `materialize_cxx`'s loop
///   never even attempted these contexts. This is expected whenever
///   `codekb-clang-driver` genuinely is not installed, not a codekb defect,
///   and is counted separately in
///   [`UpdateSummary::cxx_extraction_unavailable_contexts`] -- previously
///   this case recorded no run at all, so such a context stayed invisible in
///   coverage and silently retried "previous shard failed" forever with no
///   trace (`plan/codekb.md` item 43's defect-resolution record).
///
/// Cross-checks every `Extract`-decided entry's [`BuildContextId`] against
/// [`Store::extractor_runs`]; any with no run recorded for it gets a
/// synthetic [`ExtractorRunStatus::Failed`] run here, with a diagnostic
/// naming the gap, instead of silently vanishing from coverage (`plan/
/// codekb.md`'s "unknowns stay visible" contract -- absence of a relation
/// must be distinguishable from incomplete analysis, and a snapshot missing
/// a run for a build context it interned is exactly that kind of hidden
/// incompleteness).
///
/// # Errors
///
/// Propagates [`CliError`] from [`Store::extractor_runs`] or
/// [`Store::record_extractor_run`].
fn ensure_cxx_extraction_visibility(
    store: &Store,
    snapshot: SnapshotId,
    entries: &[CxxDecisionEntry],
    driver_available: bool,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let recorded: HashSet<BuildContextId> = store
        .extractor_runs(snapshot)?
        .into_iter()
        .filter_map(|run| run.build_context)
        .collect();

    let diagnostic = if driver_available {
        "codekb internal: this build context was planned for extraction but the \
         extraction-job construction step produced no job and no run for it \
         (visibility-invariant fallback, plan/codekb.md item 43 DEFECT-A) -- this is a \
         codekb defect, please report it"
    } else {
        "codekb-clang-driver not found; extraction required but unavailable"
    };

    for entry in entries {
        if !matches!(entry.decision, incremental::ShardDecision::Extract { .. }) {
            continue;
        }
        if recorded.contains(&entry.build_context) {
            continue;
        }
        store.record_extractor_run(
            snapshot,
            Some(entry.build_context),
            "codekb-cli",
            env!("CARGO_PKG_VERSION"),
            None,
            ExtractorRunStatus::Failed,
            Some(diagnostic),
        )?;
        if driver_available {
            increment(&mut summary.cxx_missing_extraction_jobs)?;
        } else {
            increment(&mut summary.cxx_extraction_unavailable_contexts)?;
        }
    }
    Ok(())
}

/// Processes one maximal contiguous run of `Reuse`-decided entries in
/// `entries`, starting at `run_start` ([`materialize_cxx`]'s doc comment):
/// finds the run's end, batches the whole run into one
/// [`incremental::reuse_shards_batch`] call, and returns the index just past
/// the run (where [`materialize_cxx`]'s own loop should resume) plus how
/// long the batch call took. `summary.cxx_facts` is NOT folded here any more
/// (DEFECT-B) -- see [`incremental::reuse_shards_batch`]'s doc comment; it is
/// computed once, from the finished snapshot, after [`materialize_cxx`]
/// returns.
///
/// # Errors
///
/// Propagates [`CliError`] from [`incremental::reuse_shards_batch`], or
/// [`CliError::Internal`] if `entries[run_start]` is not actually
/// `Reuse`-decided (a caller bug: [`materialize_cxx`] only calls this after
/// checking that itself).
fn materialize_cxx_reuse_run(
    entries: &[CxxDecisionEntry],
    run_start: usize,
    prev_snapshot: SnapshotId,
    file_hashes: &HashMap<String, String>,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(usize, std::time::Duration), CliError> {
    let total_entries = entries.len();
    let mut run_end = run_start;
    while run_end < total_entries
        && matches!(
            entries.get(run_end).map(|entry| &entry.decision),
            Some(incremental::ShardDecision::Reuse { .. })
        )
    {
        run_end = run_end.checked_add(1).ok_or(CliError::CountOverflow)?;
    }
    let run = entries
        .get(run_start..run_end)
        .ok_or_else(|| CliError::Internal("cxx reuse run out of range".to_owned()))?;

    let mut batch_entries = Vec::with_capacity(run.len());
    for entry in run {
        let incremental::ShardDecision::Reuse {
            prev_context,
            extractor_version,
            protocol_version,
            ..
        } = &entry.decision
        else {
            return Err(CliError::Internal(
                "expected a Reuse decision inside a reuse run".to_owned(),
            ));
        };
        batch_entries.push(incremental::ReuseBatchEntry {
            prev_context: *prev_context,
            new_context: entry.build_context,
            extractor_version: extractor_version.clone(),
            protocol_version: *protocol_version,
        });
    }

    let reuse_started = std::time::Instant::now();
    incremental::reuse_shards_batch(
        prev_snapshot,
        &batch_entries,
        &mut IngestSink {
            store,
            snapshot,
            summary,
        },
        file_hashes,
    )?;
    let elapsed = reuse_started.elapsed();

    Ok((run_end, elapsed))
}

/// One `Extract`-decided entry's driver outcome, alongside the
/// [`CxxDecisionSet`] index it belongs to (`run_cxx_driver_window`'s results
/// are not necessarily consumed in the same order they're produced *within*
/// a call -- callers key on the index -- though in practice a window's
/// members are visited in ascending order both ways).
type CxxExtractionSlot = (usize, Result<codekb_extract_cxx::CxxExtraction, CliError>);

/// Lazily supplies each `Extract`-decided entry's driver outcome to
/// [`materialize_cxx`], one window at a time (its own doc comment,
/// "Extraction and ingestion interleave, one window at a time"):
/// [`Self::result_for`] only calls [`run_cxx_driver_window`] for the next
/// chunk of `extract_indices` once every result of the previous chunk has
/// been handed back, so at most one window's worth of completed-but-not-
/// yet-ingested extractions is ever buffered in `pending`.
struct CxxExtractionPipeline<'a> {
    windows: std::slice::Chunks<'a, usize>,
    window_size: usize,
    pending: VecDeque<CxxExtractionSlot>,
}

#[cfg(test)]
thread_local! {
    /// Test-only high-water mark of `pending`'s length across every
    /// [`CxxExtractionPipeline`] this process constructs (per-header-dedup
    /// plan, Stage 0's memory-shape gate): thread-local rather than a single
    /// shared `static`, since `pending` is only ever touched from the thread
    /// that owns the `CxxExtractionPipeline` in question (`materialize_cxx`'s
    /// calling thread -- see its own doc comment), and `cargo test`'s
    /// default harness runs each `#[test]` fn on its own thread, so
    /// concurrently-running tests never share -- or race on -- one instance
    /// of this counter. Compiled out entirely in a non-test build: this is a
    /// test probe, not a production counter (see this module's test
    /// `cxx_parallel_extraction_buffers_at_most_one_window`).
    static CXX_PIPELINE_MAX_PENDING_LEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> CxxExtractionPipeline<'a> {
    /// Prepares to hand out `extract_indices`' results in `window_size`-sized
    /// chunks; no driver runs until [`Self::result_for`] is first called.
    fn new(extract_indices: &'a [usize], window_size: usize) -> Self {
        Self {
            windows: extract_indices.chunks(window_size),
            window_size,
            pending: VecDeque::new(),
        }
    }

    /// Returns `index`'s own driver outcome (the inner `Result`: `Ok` for a
    /// successful driver session -- which may still record a *failed*
    /// translation unit inside it, see [`materialize_cxx`]'s doc comment --
    /// or `Err` for a driver-level failure), running the next window first
    /// if `pending` has been fully drained.
    ///
    /// # Errors
    ///
    /// The outer `Result` is [`CliError::Internal`] if `pending` runs out
    /// before every window has been requested, or if a window's next result
    /// does not belong to `index` -- both unreachable in practice, since
    /// [`materialize_cxx`] only calls this once per `Extract`-decided index
    /// in ascending order, matching `extract_indices`' own order exactly.
    /// Otherwise propagates whatever [`run_cxx_driver_window`] itself
    /// returns (a PCH-scheduler tally overflow).
    #[expect(
        clippy::too_many_arguments,
        reason = "threads the same window-execution inputs run_cxx_driver_window already needs \
                  (repo/driver/contexts/entries/pch_scheduler) plus the requested index, the \
                  Stage 3 known_blocks registry, and the reader-timings registry; a bundling \
                  struct would only move the same fields one level out for no clarity gain"
    )]
    fn result_for(
        &mut self,
        repo: &RepoRoot,
        driver: &DriverConfig,
        contexts: &[codekb_build_cxx::CxxBuildContext],
        entries: &[CxxDecisionEntry],
        pch_scheduler: &mut pch::PchScheduler,
        index: usize,
        known_blocks: &Arc<KnownBlocks>,
        reader_timings: &Arc<ReaderTimings>,
    ) -> Result<Result<codekb_extract_cxx::CxxExtraction, CliError>, CliError> {
        if self.pending.is_empty() {
            let window = self.windows.next().ok_or_else(|| {
                CliError::Internal(
                    "cxx driver windows exhausted before every Extract-decided entry was visited"
                        .to_owned(),
                )
            })?;
            let window_results = run_cxx_driver_window(
                repo,
                driver,
                contexts,
                entries,
                window,
                self.window_size,
                pch_scheduler,
                known_blocks,
                reader_timings,
            )?;
            self.pending.extend(window_results);
            #[cfg(test)]
            CXX_PIPELINE_MAX_PENDING_LEN.with(|watermark| {
                if self.pending.len() > watermark.get() {
                    watermark.set(self.pending.len());
                }
            });
        }
        let (result_index, extraction_result) = self.pending.pop_front().ok_or_else(|| {
            CliError::Internal("cxx driver window produced no result for this entry".to_owned())
        })?;
        if result_index != index {
            return Err(CliError::Internal(format!(
                "cxx driver window result out of order: expected entry {index}, got \
                 {result_index}"
            )));
        }
        Ok(extraction_result)
    }
}

/// Runs `codekb-clang-driver` once for every entry of `window` (a slice of
/// [`CxxDecisionSet`] indices, all `Extract`-decided -- one chunk of
/// [`materialize_cxx`]'s `extract_indices.chunks(window_size)`), in parallel
/// across up to `window_size` threads at once (plan/codekb.md item 5's
/// "parallel extraction" lever), and returns each member's outcome in
/// `window`'s own (ascending) order.
///
/// # Why only this phase leaves the calling thread
///
/// `codekb_extract_cxx::run_driver` is pure with respect to the store: it
/// spawns `codekb-clang-driver`, decodes its protocol session, and returns
/// owned data -- no `Store` handle, and no ordering-sensitive side effect,
/// crosses into a worker thread. See [`materialize_cxx`]'s doc comment for
/// why keeping every store write on the calling thread, in original
/// decision order, is required for fact-id determinism, not just a
/// convenient simplification.
///
/// # Errors are collected in-order, never short-circuited early -- within
/// this window
///
/// A driver-level failure for one entry does not stop this function from
/// joining every other handle in *this* window (every member's driver phase
/// runs regardless of any other member's outcome): the `Err` is stored in
/// that entry's slot for [`materialize_cxx`]'s sequential pass to propagate
/// with `?` exactly when it reaches that entry, matching the point serial
/// (single-threaded) extraction would have failed at. Whether a *later*
/// window is ever requested at all once this one contains a failing entry
/// is [`materialize_cxx`]'s call, not this function's -- see its own doc
/// comment's "Extraction and ingestion interleave" section.
///
/// `--jobs 1` runs one single-spawn-then-join window per entry, which is
/// behaviorally indistinguishable from calling `run_driver` directly in a
/// loop (no batching, no cross-entry concurrency) -- so it needs no special
/// case to match the pre-parallel serial path.
///
/// # PCH acceleration (plan/codekb.md item 30, Stage 2)
///
/// Before spawning `window`'s driver invocations, this function asks
/// `pch_scheduler` to build a shared PCH (in parallel, across the same
/// `window_size` budget) for every not-yet-attempted flag-compatibility
/// class `window`'s members belong to
/// ([`pch::PchScheduler::classes_needing_build`]/
/// [`pch::PchScheduler::build_missing`]), then passes
/// [`pch::PchScheduler::pch_path_for`] through to [`run_one_cxx_driver`] for
/// every member of a class whose PCH built successfully -- `None`
/// otherwise, exactly as before Stage 2 existed.
///
/// # Errors
///
/// Propagates [`CliError::CountOverflow`] if `pch_scheduler`'s own
/// built/failed tallies would overflow `usize` -- not expected in practice.
/// Every other failure here (a driver-level error, or a PCH build failure)
/// is captured per-entry/per-class instead of failing this function; see
/// this doc comment and [`materialize_cxx`]'s.
#[expect(
    clippy::too_many_arguments,
    reason = "threads the window-execution inputs (repo/driver/contexts/entries/window/\
              window_size/pch_scheduler) plus the Stage 3 known_blocks registry and the \
              reader-timings registry every run_one_cxx_driver call needs; a bundling struct \
              would only move the same fields one level out for no clarity gain"
)]
fn run_cxx_driver_window(
    repo: &RepoRoot,
    driver: &DriverConfig,
    contexts: &[codekb_build_cxx::CxxBuildContext],
    entries: &[CxxDecisionEntry],
    window: &[usize],
    window_size: usize,
    pch_scheduler: &mut pch::PchScheduler,
    known_blocks: &Arc<KnownBlocks>,
    reader_timings: &Arc<ReaderTimings>,
) -> Result<Vec<CxxExtractionSlot>, CliError> {
    let to_build = pch_scheduler.classes_needing_build(window);
    if !to_build.is_empty() {
        pch_scheduler.build_missing(repo, driver, contexts, entries, &to_build, window_size)?;
    }

    let mut results: Vec<CxxExtractionSlot> = Vec::with_capacity(window.len());
    thread::scope(|scope| {
        let handles: Vec<(usize, thread::ScopedJoinHandle<'_, _>)> = window
            .iter()
            .map(|&index| {
                let pch_path = pch_scheduler.pch_path_for(index).map(Path::to_path_buf);
                let handle = scope.spawn(move || {
                    run_one_cxx_driver(
                        repo,
                        driver,
                        contexts,
                        entries,
                        index,
                        pch_path.as_deref(),
                        known_blocks,
                        reader_timings,
                    )
                });
                (index, handle)
            })
            .collect();
        for (index, handle) in handles {
            let outcome = match handle.join() {
                Ok(result) => result,
                Err(payload) => Err(CliError::Internal(format!(
                    "cxx extraction worker thread panicked at decision index {index}: {}",
                    panic_message(payload.as_ref())
                ))),
            };
            results.push((index, outcome));
        }
    });

    Ok(results)
}

/// Runs `codekb-clang-driver` for the `Extract`-decided entry at `index` of
/// `entries`/`contexts` (`contexts[i]` and `entries[i]` describe the same
/// context, per [`CxxDecisionSet`]'s doc comment).
///
/// Always passes `repo`'s own path as the driver's `--repo-root`, so
/// production extraction is scoped to the "external-header volume bound"
/// (plan/codekb.md item 24, docs/semantic-model.md section 9.1): full facts
/// only for entities under the repository, declaration-only stubs for
/// anything outside it (e.g. `/usr`, `/opt/ros` headers) that repo code
/// still references.
///
/// `pch`, forwarded verbatim to [`codekb_extract_cxx::run_driver`], is
/// [`pch::PchScheduler::pch_path_for`]'s result for `index` (plan/codekb.md
/// item 30, Stage 2): `Some` when `index` belongs to a flag-compatibility
/// class whose shared PCH was already built successfully by
/// [`run_cxx_driver_window`], `None` otherwise -- including whenever PCH
/// acceleration is disabled entirely, matching this function's pre-Stage-2
/// behavior exactly.
///
/// # Errors
///
/// Returns [`CliError::Internal`] if `index` is out of bounds for either
/// slice -- unreachable in practice, since every caller draws `index` from
/// `entries.iter().enumerate()` itself, but modeled as a typed error rather
/// than an indexing panic per this project's hardening rules. Otherwise
/// propagates [`codekb_extract_cxx::run_driver`]'s own errors.
#[expect(
    clippy::too_many_arguments,
    reason = "run_driver_with_timings' own argument set resolved from one decision index; a \
              bundling struct would only move the same fields one level out for no clarity gain"
)]
fn run_one_cxx_driver(
    repo: &RepoRoot,
    driver: &DriverConfig,
    contexts: &[codekb_build_cxx::CxxBuildContext],
    entries: &[CxxDecisionEntry],
    index: usize,
    pch: Option<&Path>,
    known_blocks: &Arc<KnownBlocks>,
    reader_timings: &Arc<ReaderTimings>,
) -> Result<codekb_extract_cxx::CxxExtraction, CliError> {
    let context = contexts.get(index).ok_or_else(|| {
        CliError::Internal(format!(
            "cxx driver phase: no build context at decision index {index}"
        ))
    })?;
    let entry = entries.get(index).ok_or_else(|| {
        CliError::Internal(format!(
            "cxx driver phase: no decision entry at index {index}"
        ))
    })?;
    Ok(codekb_extract_cxx::run_driver_with_timings(
        driver,
        &entry.source,
        &context.main_file,
        entry.build_context,
        Some(repo.path()),
        pch,
        known_blocks,
        reader_timings,
    )?)
}

/// Recovers a human-readable message from a caught panic's payload
/// (`std::thread::Result`'s `Err` case), for
/// [`run_cxx_driver_window`]'s [`CliError::Internal`] report. `panic!`/
/// `assert!` payloads are always either `&'static str` or `String`; any
/// other payload type (from a custom `panic_any`) falls back to a fixed
/// placeholder rather than guessing.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// A candidate input file's `stat(2)` identity, computed fresh right before
/// deciding whether it can reuse a persistent [`codekb_store::StatCacheEntry`]
/// without ever being read (plan/codekb.md's incremental-update performance
/// work, Part A). Mirrors [`hash_input_file`]'s own repo-relative-vs-
/// absolute path resolution and its "follow symlinks" semantics
/// (`std::fs::metadata`, which follows symlinks, unlike
/// `std::fs::symlink_metadata`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStat {
    size: u64,
    mtime_ns: i64,
    inode: u64,
}

impl FileStat {
    /// Whether `self` describes exactly the same stat identity as a
    /// previously-cached `entry` -- the condition under which `entry.hash`
    /// can be reused without reading the file at all.
    fn matches(&self, entry: &codekb_store::StatCacheEntry) -> bool {
        self.size == entry.size && self.mtime_ns == entry.mtime_ns && self.inode == entry.inode
    }
}

/// Reads `path`'s current size, modification time (as whole nanoseconds
/// since the Unix epoch), and inode number -- the same identity triple
/// `file_stat_cache` stores -- or `None` if its metadata cannot be read at
/// all, or if its mtime cannot be represented in the cache's `i64` storage
/// width. Either `None` case simply means the persistent stat cache cannot
/// help with this path this run: [`prehash_input_files`] falls through to a
/// normal read+hash attempt exactly as if the cache did not exist, and
/// [`hash_input_file`] itself separately discovers (and reports) whether
/// the file is actually readable.
///
/// `mtime_ns` is computed with checked `i128` arithmetic
/// (`mtime * 1_000_000_000 + mtime_nsec`, per the workspace's hardening
/// rules) before narrowing to the `i64` [`codekb_store::StatCacheEntry`]
/// stores.
fn stat_candidate_file(repo: &RepoRoot, path: &str) -> Option<FileStat> {
    let candidate = Path::new(path);
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        repo.path().join(candidate)
    };
    let metadata = fs::metadata(&absolute).ok()?;
    let mtime_ns_wide = i128::from(metadata.mtime())
        .checked_mul(1_000_000_000)?
        .checked_add(i128::from(metadata.mtime_nsec()))?;
    Some(FileStat {
        size: metadata.len(),
        mtime_ns: i64::try_from(mtime_ns_wide).ok()?,
        inode: metadata.ino(),
    })
}

/// Determines the content hash of every path in `paths`, warming `cache`
/// ([`incremental::FileHashCache::warm`]) with every result before
/// returning -- plan/codekb.md item 24's O-B decide-phase hashing-parallelism
/// follow-up: [`decide_cxx`]/[`decide_rust`] call this once, up front,
/// against the set [`incremental::collect_hashable_paths`] gathered, so the
/// sequential [`incremental::decide_shard`] loop that follows hits a warm
/// cache instead of hashing tens of thousands of files itself, one at a
/// time, on a single thread.
///
/// # Stat pass, then parallel hashing for misses only (plan/codekb.md's
/// incremental-update performance work, Part A)
///
/// Before any file is read, every path is stat'd (sequentially -- `stat(2)`
/// on tens of thousands of files is fast enough on its own, measured with
/// this call's own "... input hashing" phase timing, that splitting it
/// across worker threads was not worth the extra bookkeeping the read+hash
/// phase below already has). A path whose current `(size, mtime_ns, inode)`
/// matches `cache`'s persistent stat cache reuses that entry's hash without
/// ever being read (a "hit", [`incremental::FileHashCache::record_stat_hit`]);
/// every other path -- a miss, a path the cache disabled by
/// `CODEKB_NO_STAT_CACHE=1` never even attempts to look up, or one whose
/// metadata could not be read at all -- still goes through the parallel
/// read+hash below, exactly as every candidate path did before this cache
/// existed. A miss whose metadata *was* readable has its fresh stat
/// identity queued ([`incremental::FileHashCache::queue_stat_upsert`]) once
/// its hash comes back, so [`extract_into_snapshot`]'s later
/// [`incremental::FileHashCache::flush_stat_cache`] call can persist it for
/// the *next* `codekb update`.
///
/// `to_hash` (the miss set) is divided into up to `jobs` contiguous chunks
/// (never more chunks than paths, and never fewer than one thread when
/// `to_hash` is non-empty), and one thread hashes each chunk sequentially --
/// unlike [`run_cxx_driver_window`]'s one-thread-per-invocation windowing
/// (apt there because spawning an external driver process is the expensive
/// part), hashing a single file is cheap enough that one thread per *path*
/// would spend more on thread-spawn overhead than the hashing itself for a
/// repository with tens of thousands of unique input files.
///
/// [`hash_input_file`] only reads a file and hashes its bytes: no shared
/// mutable state and no store handle cross into a worker thread, so
/// calling it concurrently is safe (mirrors [`run_one_cxx_driver`]'s own
/// no-shared-state argument for why *that* phase may run off the calling
/// thread). `cache.warm` itself runs single-threaded, back on the calling
/// thread, only after every worker has joined.
///
/// # Determinism
///
/// Hashing is a pure function of a file's content, so the order `paths`
/// (a [`HashSet`], with no defined iteration order) is stat'd and split
/// into chunks, the order those chunks finish in, and the order `warm`
/// inserts results in are all irrelevant to the resulting cache contents --
/// see [`incremental::FileHashCache`]'s and
/// [`incremental::collect_hashable_paths`]'s doc comments. This function
/// never writes to the *fact* store and never assigns a fact id -- the
/// persistent stat-cache upserts it queues are flushed later, by the
/// caller, and are themselves keyed by path rather than by any snapshot- or
/// shard-scoped id, so they cannot perturb one either.
///
/// # Errors
///
/// Returns [`CliError::Internal`] if a worker thread panics -- unexpected,
/// since [`hash_input_file`] itself never panics, but modeled as a typed
/// error rather than propagating the panic across the `join`, mirroring
/// [`run_cxx_driver_window`]'s own panic handling.
fn prehash_input_files(
    repo: &RepoRoot,
    paths: &HashSet<String>,
    jobs: usize,
    cache: &mut incremental::FileHashCache,
) -> Result<(), CliError> {
    if paths.is_empty() {
        return Ok(());
    }

    let ordered: Vec<&str> = paths.iter().map(String::as_str).collect();

    let mut hashed: Vec<(String, Option<String>)> = Vec::with_capacity(ordered.len());
    let mut to_hash: Vec<&str> = Vec::new();
    let mut fresh_stats: HashMap<String, FileStat> = HashMap::new();
    for &path in &ordered {
        if !cache.stat_cache_enabled() {
            to_hash.push(path);
            continue;
        }
        let Some(stat) = stat_candidate_file(repo, path) else {
            cache.record_stat_miss()?;
            to_hash.push(path);
            continue;
        };
        let hit_hash = match cache.stat_lookup(path) {
            Some(entry) if stat.matches(entry) => Some(entry.hash.clone()),
            _ => None,
        };
        if let Some(hash) = hit_hash {
            cache.record_stat_hit()?;
            hashed.push((path.to_owned(), Some(hash)));
        } else {
            cache.record_stat_miss()?;
            fresh_stats.insert(path.to_owned(), stat);
            to_hash.push(path);
        }
    }

    if !to_hash.is_empty() {
        // Never more worker threads than paths, and always at least one
        // (`to_hash` is non-empty here) -- `chunks` panics on a zero chunk
        // size, and `jobs` is user-controlled (`codekb update --jobs`), so
        // this clamps defensively rather than trusting the caller's
        // validation.
        let worker_count = jobs.max(1).min(to_hash.len());
        let chunk_size = to_hash.len().div_ceil(worker_count).max(1);

        let mut miss_results: Vec<(String, Option<String>)> = Vec::with_capacity(to_hash.len());
        thread::scope(|scope| -> Result<(), CliError> {
            let handles = to_hash
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|&path| (path.to_owned(), hash_input_file(repo, path)))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            for handle in handles {
                match handle.join() {
                    Ok(chunk_results) => miss_results.extend(chunk_results),
                    Err(payload) => {
                        return Err(CliError::Internal(format!(
                            "input hashing worker thread panicked: {}",
                            panic_message(payload.as_ref())
                        )));
                    }
                }
            }
            Ok(())
        })?;

        for (path, hash) in &miss_results {
            if let (Some(hash), Some(stat)) = (hash, fresh_stats.get(path)) {
                cache.queue_stat_upsert(
                    path.clone(),
                    codekb_store::StatCacheEntry {
                        size: stat.size,
                        mtime_ns: stat.mtime_ns,
                        inode: stat.inode,
                        hash: hash.clone(),
                    },
                );
            }
        }
        hashed.extend(miss_results);
    }

    cache.warm(hashed);
    Ok(())
}

/// Bundles the per-snapshot state one extractor shard's ingestion updates:
/// the store to ingest into, which snapshot, and the [`UpdateSummary`]
/// counters to update. Exists only to keep
/// [`ingest_cxx_extraction`]/[`ingest_rust_extraction`] under clippy's
/// too-many-arguments limit; it carries no state of its own beyond what its
/// caller already owns.
///
/// Used to carry the running per-fact-family id offsets
/// (`codekb_store::FactOffsets`) too, before `plan/codekb.md`'s O-3
/// shard-sharing redesign, commit 1 moved that bookkeeping into
/// [`codekb_store::Store::ingest_session`]/[`codekb_store::Store::reuse_session`]:
/// every ingestion this sink is passed to now calls one of those instead of
/// threading an offset through this struct.
struct IngestSink<'a> {
    store: &'a Store,
    snapshot: SnapshotId,
    summary: &'a mut UpdateSummary,
}

/// Accumulated coordinator-side (sequential ingest loop) wall time, split by
/// store call site, for the ingest-CPU investigation (plan/codekb.md item
/// 0's "ingest canonical-re-encode+sha256 CPU" follow-up): together with
/// [`codekb_extract_cxx::ReaderTimings`]'s reader-side buckets, this splits
/// item 43's "single core pegged" observation into its components.
/// Accumulated across every [`ingest_cxx_extraction`] call of one update by
/// [`materialize_cxx`], which reports each bucket as its own phase-timing
/// line.
#[derive(Debug, Default)]
struct CxxIngestTimings {
    /// `Store::ingest_session` on MAIN groups.
    main_groups: std::time::Duration,
    /// `Store::ingest_block_shard` on not-yet-known BLOCK groups.
    new_blocks: std::time::Duration,
    /// Batched `Store::register_existing_blocks` on known BLOCK groups
    /// ([`flush_known_blocks`]).
    known_registration: std::time::Duration,
    /// [`record_input_files`] after each ingested batch (and for each
    /// reused block's dropped file list).
    shard_files: std::time::Duration,
    /// `Store::record_extractor_run` per session.
    extractor_runs: std::time::Duration,
}

/// Per-update mutable state [`materialize_cxx`] threads through every
/// [`ingest_cxx_extraction`] call: the ingest-CPU timing accumulators
/// ([`CxxIngestTimings`]) plus the set of file paths already recorded into
/// the snapshot being built. The latter exists for the block-reuse file-row
/// fix (plan/codekb.md item 48): every reused block's dropped file list is
/// recorded via [`record_input_files`], and on the kernel that is ~2M group
/// receipts naming the same ~tens-of-thousands of headers -- without the
/// memo each repeat would re-hash the same file from disk.
#[derive(Debug, Default)]
struct CxxIngestState {
    timings: CxxIngestTimings,
    recorded_paths: HashSet<String>,
}

/// Ingests every anchor-file group one already-completed `codekb-clang-driver`
/// session (`extraction`, produced by [`run_one_cxx_driver`] as part of
/// [`run_cxx_driver_window`]'s parallel driver phase) carries, each as its
/// own shard on `build_context` ([`codekb_store::Store::ingest_session`]
/// shifts its ids past whatever `sink.snapshot` already holds for each fact
/// family, so it cannot collide with a group already ingested into it),
/// records every file each group's batch referenced ([`record_shard_files`]),
/// and records the run's outcome. Per-header-dedup plan Stage 2
/// (plan/codekb.md item 43): `extraction.groups` is ingested in order (the
/// driver sends the main group first, then every other group sorted
/// ascending by anchor path -- see [`codekb_extract_cxx::CxxExtraction`]'s
/// own doc comment), and `codekb-store`'s existing shard-registration
/// machinery (Stage 1: one build context can own N ordered shards) already
/// assigns each successive call's shard the next slice of the snapshot's
/// virtual-id space, so this loop needs no new store API: calling
/// `ingest_session` once per group, in order, is sufficient. See
/// [`materialize_cxx`]'s doc comment for the driver-error-vs-failed-shard
/// distinction, and for why this ingestion always runs on the calling thread
/// even though the driver invocation that produced `extraction` may not
/// have.
///
/// # Empty-but-succeeded extractions register an empty shard
///
/// A translation unit that parses successfully but yields zero facts in
/// every family (a literally empty source file, as opposed to the
/// already-handled external-main-file case where nothing under `--repo-root`
/// is emitted) leaves `extraction.groups` empty -- the driver never sends a
/// `FactsGroup` message at all -- so the loop above never calls
/// `ingest_session` and no `shards` row for `build_context` is ever written.
/// [`codekb_store::Store::has_registered_shard`] is checked once the loop
/// finishes (after any batch that *did* carry facts has already registered
/// its shard) and, for a `Succeeded` run that still registered nothing,
/// [`codekb_store::Store::register_empty_shard`] registers a bare, all-zero
/// shard. Without this, `find_reusable_shard`'s defensive "previous run
/// registered no shard" downgrade (`incremental.rs`) forces this context
/// back to `Extract` on every subsequent `codekb update` forever -- a
/// permanent one-context flap that also disables the whole update's
/// no-change short-circuit, since an `Extract` decision anywhere defeats it.
///
/// # Content-hash interning of BLOCK groups (per-header-dedup plan Stage 3,
/// plan/codekb.md item 43)
///
/// The MAIN group (`group.anchor_path.is_none()`) is always ingested fresh,
/// exactly as before this stage -- it is per translation unit by
/// construction, so there is nothing for it to share. Every BLOCK group
/// (`group.anchor_path.is_some()`) is instead routed by its own
/// `content_hash` through `known_blocks`:
///
/// - **known** (already interned, by a previous `codekb update` or earlier
///   in this one): [`codekb_store::Store::register_existing_block`] attaches
///   the existing shard to `build_context` -- a single `snapshot_shards`
///   row, never a re-ingestion of its facts. `group.batch` may be `None`
///   here (streaming-dropped by the driver's reader thread, per
///   [`codekb_extract_cxx::FactsGroupReceived`]'s doc comment) or `Some`
///   (a same-window sibling translation unit extracted it before this run's
///   own publication caught up) -- either way it is simply not needed.
/// - **unknown**: [`codekb_store::Store::ingest_block_shard`] writes it as a
///   brand-new shard, keyed by its content hash rather than `build_context`'s
///   own identity hash, and `known_blocks` is updated (`KnownBlocks::insert`)
///   only AFTER that call returns successfully (its own internal transaction
///   has therefore already committed) -- publishing a hash before its block
///   is durable would let a concurrent reader thread treat a not-yet-real
///   shard as already shared. `group.batch` must be `Some` here: an unknown
///   hash is never streaming-dropped (see `FactsGroupReceived`'s own doc
///   comment), so its absence is an internal-invariant violation, not a
///   valid input to recover from.
///
/// Both branches still call [`record_shard_files`] on the ingested batch, so
/// a header's block shard's own files remain part of the union
/// `decide_shard` hashes for every context that references it (Stage 1's
/// tracked-file union already covers a context's whole shard list, not just
/// its main shard).
///
/// # Errors
///
/// Propagates [`codekb_store::StoreError`] from `ingest_session`,
/// `ingest_block_shard`, `register_existing_block`, `record_shard_files`,
/// `record_extractor_run`, `has_registered_shard`, or `register_empty_shard`,
/// [`CliError::CountOverflow`] if a fact tally would overflow, and
/// [`CliError::Internal`] if the MAIN group or an unknown BLOCK group's
/// batch was unexpectedly absent (both unreachable in practice --
/// `codekb_extract_cxx`'s reader only ever drops an already-known BLOCK
/// group's batch).
/// Registers `pending`'s accumulated run of already-known block hashes as
/// ONE batched store call (see `ingest_cxx_extraction`'s accumulation
/// comment) and counts them as reused, leaving `pending` empty. A no-op on
/// an empty run, so callers flush unconditionally at every boundary.
fn flush_known_blocks(
    sink: &mut IngestSink<'_>,
    build_context: BuildContextId,
    pending: &mut Vec<String>,
    timings: &mut CxxIngestTimings,
) -> Result<(), CliError> {
    if pending.is_empty() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    sink.store
        .register_existing_blocks(sink.snapshot, build_context, pending)?;
    timings.known_registration = timings.known_registration.saturating_add(started.elapsed());
    for _ in pending.iter() {
        increment(&mut sink.summary.cxx_blocks_reused)?;
    }
    pending.clear();
    Ok(())
}

/// Loads the previous active snapshot's whole-snapshot reuse index (see
/// [`incremental::PrevSnapshotIndex`]'s doc comment; `None` on `--full` or
/// with no previous snapshot), reporting each of its three whole-snapshot
/// reads as its own phase-timing line -- on the kernel this load walks ~2M
/// `snapshot_shards` registrations and was previously invisible in every
/// phase bucket (item 48's measurement surface, extended).
fn load_prev_snapshot_index(
    store: &Store,
    prev_snapshot: Option<SnapshotId>,
    full: bool,
    summary: &mut UpdateSummary,
) -> Result<Option<(SnapshotId, incremental::PrevSnapshotIndex)>, CliError> {
    let Some(prev) = prev_snapshot.filter(|_| !full) else {
        return Ok(None);
    };
    let (index, load_timings) = incremental::PrevSnapshotIndex::load_timed(store, prev)?;
    summary.phase_timings.push((
        "prev snapshot index (contexts)".into(),
        load_timings.contexts,
    ));
    summary
        .phase_timings
        .push(("prev snapshot index (runs)".into(), load_timings.runs));
    summary.phase_timings.push((
        "prev snapshot index (shard files)".into(),
        load_timings.shard_files,
    ));
    summary.phase_timings.push((
        "prev snapshot index (file hashes)".into(),
        load_timings.file_hashes,
    ));
    Ok(Some((prev, index)))
}

/// A received group's input-file list: the batch's own when retained, the
/// dropped list otherwise ([`codekb_extract_cxx::FactsGroupReceived`]'s
/// `dropped_files` doc comment).
fn group_input_files(group: &codekb_extract_cxx::FactsGroupReceived) -> &[FileFact] {
    group
        .batch
        .as_ref()
        .map_or(group.dropped_files.as_slice(), |batch| {
            batch.files.as_slice()
        })
}

/// The C++ ingest loop's per-group file recording: [`record_input_files`]
/// with `state`'s per-update memo, timed into the `shard_files` bucket.
fn record_group_files(
    repo: &RepoRoot,
    files: &[FileFact],
    sink: &mut IngestSink<'_>,
    state: &mut CxxIngestState,
) -> Result<(), CliError> {
    let started = std::time::Instant::now();
    record_input_files(
        repo,
        files,
        sink.store,
        sink.snapshot,
        sink.summary,
        &mut state.recorded_paths,
    )?;
    state.timings.shard_files = state.timings.shard_files.saturating_add(started.elapsed());
    Ok(())
}

fn ingest_cxx_extraction(
    repo: &RepoRoot,
    extraction: &codekb_extract_cxx::CxxExtraction,
    build_context: BuildContextId,
    identity_hash: &str,
    sink: &mut IngestSink<'_>,
    known_blocks: &Arc<KnownBlocks>,
    state: &mut CxxIngestState,
) -> Result<(), CliError> {
    // Consecutive KNOWN blocks are accumulated and registered as one batch
    // (one transaction, one offset read) instead of one store call each:
    // plan/codekb.md item 43 Stage 7's kernel run measured ~520 known-block
    // registrations per translation unit, and the per-block-call shape
    // throttled ingest to ~4 TUs/minute. Flushing at every non-known group
    // boundary preserves the exact registration (= virtual-id assignment)
    // order the per-block calls produced.
    let mut pending_known: Vec<String> = Vec::new();
    for group in &extraction.groups {
        if group.anchor_path.is_none() {
            flush_known_blocks(sink, build_context, &mut pending_known, &mut state.timings)?;
            // MAIN group: always ingested fresh, exactly as before Stage 3.
            let batch = group.batch.as_ref().ok_or_else(|| {
                CliError::Internal(
                    "cxx extraction: the main group carried no batch (it must never be \
                     streaming-dropped)"
                        .to_owned(),
                )
            })?;
            // The resulting `IngestStats` is not consulted for fact counts
            // here any more -- `summary.cxx_facts` is computed once, from
            // the finished snapshot, deduped by physical shard id (DEFECT-B;
            // see `incremental::reuse_shards_batch`'s doc comment).
            let ingest_started = std::time::Instant::now();
            sink.store.ingest_session(
                sink.snapshot,
                batch,
                &extraction.header.extractor_version,
                Some(extraction.header.protocol_version),
            )?;
            state.timings.main_groups = state
                .timings
                .main_groups
                .saturating_add(ingest_started.elapsed());
            record_group_files(repo, &batch.files, sink, state)?;
        } else if known_blocks.contains(&group.content_hash) {
            // Reused block: registered below (batched), but its input
            // files must STILL land in this snapshot's file table -- the
            // block-reuse file-row gap (plan/codekb.md item 48) otherwise
            // mass-invalidates every shard on the next update's decide
            // pass. A reader-dropped group carries them in `dropped_files`;
            // an ingest-time-recognized duplicate (same-window sibling)
            // still carries its full batch.
            record_group_files(repo, group_input_files(group), sink, state)?;
            pending_known.push(group.content_hash.clone());
        } else {
            flush_known_blocks(sink, build_context, &mut pending_known, &mut state.timings)?;
            let batch = group.batch.as_ref().ok_or_else(|| {
                CliError::Internal(
                    "cxx extraction: an unknown block group carried no batch".to_owned(),
                )
            })?;
            let ingest_started = std::time::Instant::now();
            sink.store.ingest_block_shard(
                sink.snapshot,
                build_context,
                batch,
                &group.content_hash,
                &extraction.header.extractor_version,
                Some(extraction.header.protocol_version),
                Language::Cxx,
            )?;
            state.timings.new_blocks = state
                .timings
                .new_blocks
                .saturating_add(ingest_started.elapsed());
            record_group_files(repo, &batch.files, sink, state)?;
            known_blocks.insert(group.content_hash.clone());
            increment(&mut sink.summary.cxx_blocks_interned)?;
        }
    }
    flush_known_blocks(sink, build_context, &mut pending_known, &mut state.timings)?;

    let status = if extraction.summary.failed {
        increment(&mut sink.summary.cxx_failed_shards)?;
        ExtractorRunStatus::Failed
    } else {
        ExtractorRunStatus::Succeeded
    };
    let diagnostics = extraction.summary.failed.then(|| {
        summarize_error_diagnostics(
            &extraction.diagnostics,
            extraction.summary.failure_reason.as_deref(),
            "translation unit failed with no diagnostic detail",
        )
    });

    let run_started = std::time::Instant::now();
    sink.store.record_extractor_run(
        sink.snapshot,
        Some(build_context),
        &extraction.header.extractor_name,
        &extraction.header.extractor_version,
        Some(extraction.header.protocol_version),
        status,
        diagnostics.as_deref(),
    )?;
    state.timings.extractor_runs = state
        .timings
        .extractor_runs
        .saturating_add(run_started.elapsed());

    if status == ExtractorRunStatus::Succeeded
        && !sink
            .store
            .has_registered_shard(sink.snapshot, build_context)?
    {
        sink.store.register_empty_shard(
            sink.snapshot,
            build_context,
            Language::Cxx,
            identity_hash,
            &extraction.header.extractor_version,
            Some(extraction.header.protocol_version),
        )?;
    }
    Ok(())
}

/// A short, human-readable summary of why an extractor shard failed: every
/// error-severity diagnostic's message, joined; or, if the extractor
/// reported none (a failure with no accompanying diagnostic), `reason` (its
/// own `summary.failure_reason`), or `fallback` if that is also absent.
/// Recorded as [`codekb_store::ExtractorRun::diagnostics`]. Shared between
/// [`ingest_cxx_extraction`] and [`ingest_rust_extraction`], since both extractors'
/// protocol sessions report failures the same way
/// ([`codekb_schema::ExtractorDiagnostic`]/[`codekb_schema::ExtractorSummary`]).
fn summarize_error_diagnostics(
    diagnostics: &[ExtractorDiagnostic],
    reason: Option<&str>,
    fallback: &str,
) -> String {
    let joined = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    if !joined.is_empty() {
        return joined;
    }
    reason.unwrap_or(fallback).to_owned()
}

/// Which `codekb-ra-worker` invocation (workspace, spec) a
/// [`RustBuildContext`]'s shard must be extracted through (plan/codekb.md
/// Remaining-work #12: "one process per (workspace, spec) emitting
/// consecutive protocol sessions from a single rust-analyzer load").
/// Contexts that share every field here differ only in which package/
/// target they select within the SAME rust-analyzer workspace load (every
/// field is copied verbatim from the originating `[[rust.contexts]]` spec
/// by `codekb_build_rust::discover_contexts`, so every context produced
/// from one spec shares one key by construction), and so can be extracted
/// together via one [`codekb_extract_rust::run_worker_batch`] call instead
/// of spawning one worker process -- and paying for one rust-analyzer
/// workspace load -- per context.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RustBatchGroupKey {
    context_spec_name: String,
    spec_features: Vec<String>,
    spec_no_default_features: bool,
    explicit_target: Option<String>,
    run_build_scripts: bool,
    spec_packages: Vec<String>,
}

impl RustBatchGroupKey {
    fn for_context(context: &RustBuildContext) -> Self {
        Self {
            context_spec_name: context.context_spec_name.clone(),
            spec_features: context.spec_features.clone(),
            spec_no_default_features: context.spec_no_default_features,
            explicit_target: context.explicit_target.clone(),
            run_build_scripts: context.run_build_scripts,
            spec_packages: context.spec_packages.clone(),
        }
    }
}

/// One [`RustBuildContext`] queued for extraction as part of a
/// [`RustBatchGroupKey`] group, carrying the [`BuildContextId`] it was
/// already interned under (assigned before grouping, in discovery order,
/// exactly as it always was) alongside a reference to the context itself.
struct PendingRustExtraction<'a> {
    build_context: BuildContextId,
    context: &'a RustBuildContext,
}

/// Maps the configuration's `[[rust.contexts]]` entries into
/// `codekb-build-rust`'s spec type. Factored out of [`decide_rust`] purely
/// to keep that function under the workspace's function-length lint.
fn rust_context_specs(config: &Config) -> Vec<codekb_build_rust::RustContextSpec> {
    config
        .rust
        .contexts
        .iter()
        .map(|spec| codekb_build_rust::RustContextSpec {
            name: spec.name.clone(),
            features: spec.features.clone(),
            no_default_features: spec.no_default_features,
            target: spec.target.clone(),
            packages: spec.packages.clone(),
        })
        .collect()
}

/// One discovered Rust context's shard decision from [`decide_rust`],
/// carrying the [`BuildContextId`] it was already interned under (assigned
/// during the decide pass, in discovery order, exactly as it always was).
struct RustDecisionEntry {
    build_context: BuildContextId,
    decision: incremental::ShardDecision,
}

/// [`decide_rust`]'s result: the resolved workspace root (needed again to
/// run the worker), the discovered contexts (kept alive so
/// [`materialize_rust`] can read each context's fields without
/// rediscovering them), and one [`RustDecisionEntry`] per context, in
/// discovery order.
struct RustDecisionSet {
    workspace_root: PathBuf,
    contexts: Vec<RustBuildContext>,
    entries: Vec<RustDecisionEntry>,
}

/// Probes the Rust toolchain, discovers this workspace's default build
/// contexts, interns each, and decides -- without copying any facts or
/// recording any files yet (plan/codekb.md Phase 11 O-1; see
/// [`extract_into_snapshot`]'s doc comment) -- whether it reuses its shard
/// from `prev_snapshot` or needs fresh extraction
/// ([`incremental::decide_shard`]). [`materialize_rust`] does the actual
/// copying/extraction, from this function's result, once the caller knows
/// the update as a whole is not short-circuiting.
///
/// Returns `Ok(None)` (rather than an empty [`RustDecisionSet`]) when
/// `rust.workspace_root` has no `Cargo.toml`
/// ([`UpdateSummary::rust_skipped_no_manifest`]): there is nothing to
/// decide, and no toolchain probe or discovery ever runs.
///
/// Runs the same parallel hashing pre-pass [`decide_cxx`] does (plan item
/// 24, O-B), between discovery and the per-context decide loop: every
/// context's identity hash is computed once, right after discovery, into
/// `identity_hashes` (reused by the loop below instead of being
/// recomputed per context), [`incremental::collect_hashable_paths`]
/// gathers the file paths every currently-reusable shard would need
/// hashed, and [`prehash_input_files`] hashes them in parallel to warm
/// `cache` before the loop runs. Rust shard decide time was not the
/// measured bottleneck this plan item was written for (Autoware: C++'s
/// 2,592 contexts dominate; see [`decide_cxx`]'s doc comment), but the
/// same pre-pass applies here for the same reason and at negligible extra
/// cost, and keeping both languages' decide passes on one code path
/// avoids a second, language-specific hashing strategy to maintain.
///
/// # Errors
///
/// Propagates [`CliError`] from resolving `rust.workspace_root`, probing
/// the toolchain, discovering contexts, interning a build context,
/// computing a context's identity/payload,
/// [`prehash_input_files`]'s worker threads, or
/// [`incremental::decide_shard`]'s own store reads.
/// [`incremental::collect_hashable_paths`] itself cannot fail: it only reads
/// the already-loaded [`incremental::PrevSnapshotIndex`] the caller passes
/// in (`prev`).
#[expect(
    clippy::too_many_arguments,
    reason = "threads the incremental-update plumbing (prev_snapshot/full/plan/jobs/the probed \
              current extractor version) through the existing per-context decision loop; \
              mirrors decide_cxx"
)]
fn decide_rust(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    ra_worker: Option<&RaWorkerConfig>,
    summary: &mut UpdateSummary,
    prev: Option<(SnapshotId, &incremental::PrevSnapshotIndex)>,
    full: bool,
    plan: &mut incremental::ShardPlan,
    cache: &mut incremental::FileHashCache,
    jobs: usize,
    current_extractor_version: Option<&str>,
) -> Result<Option<RustDecisionSet>, CliError> {
    let workspace_root =
        resolve_repo_relative(repo, &config.rust.workspace_root, "rust.workspace_root")?;
    if !workspace_root.join("Cargo.toml").is_file() {
        summary.rust_skipped_no_manifest = true;
        return Ok(None);
    }
    let discovery_started = std::time::Instant::now();
    let toolchain = codekb_build_rust::probe_toolchain(&SystemRunner)?;
    let specs = rust_context_specs(config);
    let discovery = codekb_build_rust::discover_contexts(
        &workspace_root,
        &toolchain,
        config.rust.run_build_scripts,
        &specs,
        &SystemRunner,
    )?;
    let contexts = discovery.contexts;
    // plan/codekb.md item 29: persist the target-kind blind spot this
    // discovery pass found (`test`/`bench`/`example`/`custom-build`
    // targets discovery structurally never turns into build contexts) so
    // `codekb query`'s coverage block can surface it later, instead of
    // leaving it invisible. `decide_cxx` records its own analogous
    // exclusion (assembler sources, kind `"assembly"`, plan/codekb.md item
    // 43 DEFECT-A) via the same mechanism.
    store.record_excluded_target_kinds(snapshot, &discovery.excluded_targets)?;
    summary
        .phase_timings
        .push(("rust context discovery".into(), discovery_started.elapsed()));

    if ra_worker.is_none() {
        summary.rust_extraction_skipped = true;
    }

    let identity_hashes: Vec<String> = contexts
        .iter()
        .map(RustBuildContext::identity_hash)
        .collect();

    if let Some((_, prev_index)) = prev {
        let hash_started = std::time::Instant::now();
        let candidate_paths = incremental::collect_hashable_paths(
            prev_index,
            identity_hashes
                .iter()
                .map(|identity_hash| (Language::Rust, identity_hash.as_str())),
            current_extractor_version,
        );
        let effective_jobs = jobs.max(1);
        prehash_input_files(repo, &candidate_paths, effective_jobs, cache)?;
        summary.phase_timings.push((
            format!("rust input hashing (jobs={effective_jobs})").into(),
            hash_started.elapsed(),
        ));
    }

    let mut entries = Vec::with_capacity(contexts.len());
    let mut decide_total = std::time::Duration::ZERO;
    for (context, identity_hash) in contexts.iter().zip(identity_hashes.iter()) {
        let payload = context.payload_json()?;
        let build_context =
            store.intern_build_context(snapshot, Language::Rust, identity_hash, &payload)?;
        increment(&mut summary.rust_contexts)?;

        let decide_started = std::time::Instant::now();
        let decision = incremental::decide_shard(
            repo,
            prev,
            Language::Rust,
            identity_hash,
            full,
            cache,
            current_extractor_version,
        );
        decide_total = decide_total.saturating_add(decide_started.elapsed());
        match &decision {
            incremental::ShardDecision::Reuse { .. } => plan.reused.push(build_context),
            incremental::ShardDecision::Extract { reason } => {
                plan.extracted.push(build_context);
                plan.invalidation_reasons
                    .insert(build_context.0, reason.clone());
            }
        }
        entries.push(RustDecisionEntry {
            build_context,
            decision,
        });
    }
    summary
        .phase_timings
        .push(("rust shard decide (file hashing)".into(), decide_total));

    Ok(Some(RustDecisionSet {
        workspace_root,
        contexts,
        entries,
    }))
}

/// Acts on every decision [`decide_rust`] made, in the same per-context
/// order: copies every reused shard's facts across in one batch
/// ([`incremental::reuse_shards_batch`]), or records the context's
/// crate-root content hash and queues it for fresh extraction, grouping
/// every context that needs it by [`RustBatchGroupKey`] and running one
/// [`codekb_extract_rust::run_worker_batch`] call per group (plan/codekb.md
/// Remaining-work #12) once every context has been visited, ingesting the
/// resulting facts.
///
/// Preserving [`decide_rust`]'s per-context order when collecting which
/// entries are `Reuse`-decided (rather than, say, sorting them) matters for
/// id assignment: an extract-bound shard's ids are assigned later, when its
/// group's batch is ingested by [`run_rust_batch_groups`] -- strictly AFTER
/// this whole per-context loop finishes, for every group -- while every
/// `Reuse`-decided entry's ids are assigned by the ONE
/// [`incremental::reuse_shards_batch`] call below, in the relative order its
/// entries were visited. Since no extract-bound registration ever happens
/// during this loop, batching every `Reuse` decision into one call
/// (regardless of how many `Extract` decisions are interleaved between them
/// in `entries`) reproduces exactly the same registration order the old
/// per-context `reuse_rust_shard` loop produced -- unlike `materialize_cxx`,
/// which must batch only maximal contiguous runs because its `Extract`
/// branch registers inline.
///
/// A worker-level error ([`codekb_extract_rust::ExtractRustError`]: the
/// worker could not be spawned, its output violated the wire protocol, or
/// it timed out) is propagated with `?`, which fails the whole update the
/// same way any other extraction failure does. A worker session that
/// completes but reports `summary.failed` (the crate instance itself could
/// not be fully extracted) is *not* an error: it is recorded as a
/// [`codekb_store::ExtractorRunStatus::Failed`] extractor run and counted
/// in [`UpdateSummary::rust_failed_shards`], and extraction continues with
/// the next context, so one bad crate instance does not take down an
/// otherwise-successful update (mirrors [`materialize_cxx`]'s treatment of
/// a failed translation unit).
///
/// `jobs` is the same `--jobs` lever [`materialize_cxx`] uses for C++
/// extraction concurrency; [`run_rust_batch_groups`] clamps it further
/// (see [`MAX_RUST_GROUP_JOBS`]) before running Rust batch groups in
/// parallel.
///
/// # Errors
///
/// Propagates [`CliError`] from [`incremental::reuse_shards_batch`],
/// [`record_main_file`], or [`run_rust_batch_groups`].
fn materialize_rust(
    repo: &RepoRoot,
    ra_worker: Option<&RaWorkerConfig>,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
    decision_set: RustDecisionSet,
    jobs: usize,
) -> Result<(), CliError> {
    let RustDecisionSet {
        workspace_root,
        contexts,
        entries,
    } = decision_set;

    // Contexts needing fresh extraction are grouped by which
    // `codekb-ra-worker` invocation their shard belongs to; only populated
    // when `ra_worker` is `Some`, since nothing is queued to run through it
    // otherwise. Iterated in key order below (a `BTreeMap`), which is
    // simply *a* deterministic order -- not one this update's correctness
    // depends on, since every context's `build_context` was already
    // assigned during the decide pass, before grouping.
    let mut groups: BTreeMap<RustBatchGroupKey, Vec<PendingRustExtraction<'_>>> = BTreeMap::new();
    let mut reuse_batch_entries: Vec<incremental::ReuseBatchEntry> = Vec::new();
    let mut reuse_prev_snapshot: Option<SnapshotId> = None;

    for (context, entry) in contexts.iter().zip(&entries) {
        match &entry.decision {
            incremental::ShardDecision::Reuse {
                prev_snapshot,
                prev_context,
                extractor_version,
                protocol_version,
            } => {
                reuse_prev_snapshot = Some(*prev_snapshot);
                reuse_batch_entries.push(incremental::ReuseBatchEntry {
                    prev_context: *prev_context,
                    new_context: entry.build_context,
                    extractor_version: extractor_version.clone(),
                    protocol_version: *protocol_version,
                });
            }
            incremental::ShardDecision::Extract { .. } => {
                record_main_file(repo, &context.crate_root, store, snapshot, summary)?;

                if ra_worker.is_some() {
                    groups
                        .entry(RustBatchGroupKey::for_context(context))
                        .or_default()
                        .push(PendingRustExtraction {
                            build_context: entry.build_context,
                            context,
                        });
                }
            }
        }
    }

    // Every `Reuse`-decided context, batched in ONE call -- see this
    // function's doc comment for why that is safe here (unlike
    // `materialize_cxx`): no `Extract`-decided context registers a shard
    // until `run_rust_batch_groups` below, strictly after this loop.
    let reuse_started = std::time::Instant::now();
    let mut reuse_total = std::time::Duration::ZERO;
    if let Some(prev_snapshot) = reuse_prev_snapshot {
        let file_hashes = store.file_hashes(prev_snapshot)?;
        incremental::reuse_shards_batch(
            prev_snapshot,
            &reuse_batch_entries,
            &mut IngestSink {
                store,
                snapshot,
                summary,
            },
            &file_hashes,
        )?;
        reuse_total = reuse_started.elapsed();
    }

    summary
        .phase_timings
        .push(("rust shard reuse (registration)".into(), reuse_total));

    if groups.len() > 1 {
        summary.rust_extraction_jobs = jobs.clamp(1, MAX_RUST_GROUP_JOBS);
    }

    if let Some(worker) = ra_worker {
        run_rust_batch_groups(
            repo,
            worker,
            &workspace_root,
            groups,
            &mut IngestSink {
                store,
                snapshot,
                summary,
            },
            jobs,
        )?;
    }

    ensure_rust_extraction_visibility(store, snapshot, &entries, ra_worker.is_some(), summary)?;

    // Computed once, from the finished snapshot, deduped by physical shard
    // id -- see `materialize_cxx`'s matching `cxx_facts` computation and
    // `incremental::reuse_shards_batch`'s doc comment (DEFECT-B).
    summary.rust_facts = store.language_fact_total(snapshot, Language::Rust)?;

    Ok(())
}

/// Mirrors [`ensure_cxx_extraction_visibility`]'s visibility invariant
/// (plan/codekb.md item 43) for the Rust side: every `Extract`-decided
/// context [`materialize_rust`]'s extraction phase was asked to process must
/// end this update with a recorded extractor run. Called unconditionally,
/// once, after `materialize_rust`'s worker-batch phase -- for two distinct
/// gaps, distinguished by `worker_available`:
///
/// - `worker_available: true` (the internal-defect half, mirroring C++'s
///   DEFECT-A): some future extraction-job construction step somehow failed
///   to produce a run for a planned context without returning an error.
///   This is always a codekb defect -- every currently-known code path
///   already records a run for each `Extract`-decided entry inline
///   (`ingest_rust_extraction`'s own `record_extractor_run` call) -- and is
///   counted in [`UpdateSummary::rust_missing_extraction_jobs`], which stays
///   `0` in normal operation.
/// - `worker_available: false`: `ra_worker` was `None`
///   ([`UpdateSummary::rust_extraction_skipped`]), so `materialize_rust`'s
///   loop never even queued these contexts into a batch group. This is
///   expected whenever `codekb-ra-worker` genuinely is not installed, not a
///   codekb defect, and is counted separately in
///   [`UpdateSummary::rust_extraction_unavailable_contexts`] -- previously
///   this case recorded no run at all, so such a context stayed invisible in
///   coverage and silently retried "previous shard failed" forever with no
///   trace, exactly the C++-side defect plan/codekb.md item 43 resolved.
///
/// Cross-checks every `Extract`-decided entry's [`BuildContextId`] against
/// [`Store::extractor_runs`]; any with no run recorded for it gets a
/// synthetic [`ExtractorRunStatus::Failed`] run here, with a diagnostic
/// naming the gap, instead of silently vanishing from coverage (`plan/
/// codekb.md`'s "unknowns stay visible" contract -- absence of a relation
/// must be distinguishable from incomplete analysis, and a snapshot missing
/// a run for a build context it interned is exactly that kind of hidden
/// incompleteness).
///
/// # Errors
///
/// Propagates [`CliError`] from [`Store::extractor_runs`] or
/// [`Store::record_extractor_run`].
fn ensure_rust_extraction_visibility(
    store: &Store,
    snapshot: SnapshotId,
    entries: &[RustDecisionEntry],
    worker_available: bool,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let recorded: HashSet<BuildContextId> = store
        .extractor_runs(snapshot)?
        .into_iter()
        .filter_map(|run| run.build_context)
        .collect();

    let diagnostic = if worker_available {
        "codekb internal: this build context was planned for extraction but the \
         extraction-job construction step produced no job and no run for it \
         (visibility-invariant fallback, mirroring plan/codekb.md item 43 DEFECT-A) -- this is \
         a codekb defect, please report it"
    } else {
        "codekb-ra-worker not found; extraction required but unavailable"
    };

    for entry in entries {
        if !matches!(entry.decision, incremental::ShardDecision::Extract { .. }) {
            continue;
        }
        if recorded.contains(&entry.build_context) {
            continue;
        }
        store.record_extractor_run(
            snapshot,
            Some(entry.build_context),
            "codekb-cli",
            env!("CARGO_PKG_VERSION"),
            None,
            ExtractorRunStatus::Failed,
            Some(diagnostic),
        )?;
        if worker_available {
            increment(&mut summary.rust_missing_extraction_jobs)?;
        } else {
            increment(&mut summary.rust_extraction_unavailable_contexts)?;
        }
    }
    Ok(())
}

/// Upper clamp on how many `codekb-ra-worker` batch-group processes
/// [`run_rust_batch_groups`] runs concurrently, regardless of `--jobs`.
///
/// Each batch-group invocation loads a full rust-analyzer workspace, which
/// this project has measured at roughly 1-2 GiB of resident memory per load
/// (unlike a single `codekb-clang-driver` translation unit, whose 0.5-1.5
/// GiB [`MAX_DEFAULT_CXX_JOBS`]'s doc comment cites). The development
/// machine this clamp was sized on has 62 GiB of RAM but only 2 GiB of
/// swap, and has previously hit a kernel OOM kill from over-parallel
/// extraction -- so unlike C++'s `--jobs` (which can scale up to
/// [`MAX_DEFAULT_CXX_JOBS`] concurrent drivers by default, and further via
/// an explicit `--jobs` override), Rust batch-group concurrency is clamped
/// here independently of whatever `--jobs` value the C++ side is using,
/// and this clamp is never bypassed by a larger `--jobs`: at most 3
/// concurrent `codekb-ra-worker` processes, ever.
const MAX_RUST_GROUP_JOBS: usize = 3;

/// Runs every entry of `groups`' worker invocation in parallel, in windows
/// of up to `jobs.clamp(1, `[`MAX_RUST_GROUP_JOBS`]`)` at once
/// ([`run_rust_worker_phase`]), then ingests every resulting extraction
/// sequentially, in `groups`' `BTreeMap` order. Factored out of
/// [`materialize_rust`] purely to keep that function under the workspace's
/// function-length lint.
///
/// # Parallel extraction, sequential ingestion (mirrors [`materialize_cxx`])
///
/// Only the worker *process* phase runs off the calling thread
/// ([`run_rust_worker_phase`]/[`run_one_rust_group`] touch no `Store`
/// handle and have no ordering-sensitive side effect). Every store write --
/// this function's own [`ingest_rust_extraction`] calls -- still runs on
/// this thread alone, in `groups`' exact `BTreeMap` order, which is what
/// keeps every golden `--json` output byte-identical to serial extraction
/// for any `--jobs` value: `ingest_session` derives the ids it assigns from
/// whatever the snapshot already holds at the moment it is called
/// (`plan/codekb.md` item 21's registration-order determinism), so
/// parallelizing the worker *processes* changes wall-clock time only, never
/// fact-id assignment, exactly as [`materialize_cxx`]'s doc comment argues
/// for C++.
///
/// # Errors
///
/// A group-level worker error ([`codekb_extract_rust::ExtractRustError`])
/// is surfaced with `?` exactly when this function's sequential ingest pass
/// reaches that group's position -- the same point serial (single-group-
/// at-a-time) extraction would have failed at -- even though, because the
/// worker phase runs every group's process regardless of any other group's
/// outcome (this function's own accepted tradeoff, unlike C++ extraction's
/// windowed interleaving -- see [`materialize_cxx`]'s doc comment), a group
/// *after* the failing one in `BTreeMap` order may already have finished
/// running its own worker process by the time this happens. Also propagates
/// [`CliError`] from [`ingest_rust_extraction`], or
/// [`CliError::Internal`] if [`run_rust_worker_phase`] did not fill a
/// group's result slot (unreachable in practice: every group index in
/// `groups` is visited by exactly one window).
fn run_rust_batch_groups(
    repo: &RepoRoot,
    worker: &RaWorkerConfig,
    workspace_root: &Path,
    groups: BTreeMap<RustBatchGroupKey, Vec<PendingRustExtraction<'_>>>,
    sink: &mut IngestSink<'_>,
    jobs: usize,
) -> Result<(), CliError> {
    // `BTreeMap::into_iter` yields entries in key order, same as iterating
    // the map by reference -- collecting into a `Vec` here just gives the
    // worker phase below indexable, position-stable storage to run windows
    // over and write results back into.
    let ordered: Vec<(RustBatchGroupKey, Vec<PendingRustExtraction<'_>>)> =
        groups.into_iter().collect();
    let keys: Vec<RustBatchGroupKey> = ordered.iter().map(|(key, _)| key.clone()).collect();
    let batch_entries: Vec<Vec<codekb_extract_rust::BatchEntry>> = ordered
        .iter()
        .map(|(_, pending)| {
            pending
                .iter()
                .map(|entry| codekb_extract_rust::BatchEntry {
                    build_context: entry.build_context,
                    package: entry.context.package_name.clone(),
                    target: rust_target_for(entry.context),
                })
                .collect()
        })
        .collect();

    let mut group_results =
        run_rust_worker_phase(worker, workspace_root, &keys, &batch_entries, jobs);

    for (index, (_, pending)) in ordered.into_iter().enumerate() {
        let slot = group_results
            .get_mut(index)
            .and_then(Option::take)
            .ok_or_else(|| {
                CliError::Internal(format!(
                    "rust batch group worker phase: no result at group index {index}"
                ))
            })?;
        let extractions = slot?;
        for (extraction, entry) in extractions.into_iter().zip(pending.iter()) {
            ingest_rust_extraction(repo, workspace_root, entry.build_context, extraction, sink)?;
        }
    }
    Ok(())
}

/// Runs `codekb-ra-worker` once per entry of `keys`/`batch_entries` (same
/// index into both, one entry per batch group [`run_rust_batch_groups`]
/// built), in parallel windows of up to `jobs.clamp(1, `
/// [`MAX_RUST_GROUP_JOBS`]`)` at once -- the Rust-specific memory-bound
/// sibling of [`run_cxx_driver_window`]'s own `--jobs`-sized windowing.
///
/// Touches no `Store` handle: [`run_one_rust_group`] only spawns
/// `codekb-ra-worker` and decodes its protocol sessions, exactly as
/// [`run_one_cxx_driver`] does for the C++ driver, so running it from a
/// worker thread carries no ordering-sensitive side effect. Unlike the C++
/// extraction phase (which now interleaves each window's ingestion between
/// driver windows -- see [`materialize_cxx`]'s doc comment, "Extraction and
/// ingestion interleave, one window at a time"), this function still runs
/// every window here to completion before [`run_rust_batch_groups`]'s
/// sequential ingest pass consumes any of them, so every completed group's
/// full extraction result is held in memory at once. Accepted here because
/// Rust batch-group counts stay small relative to C++ translation units
/// (`MAX_RUST_GROUP_JOBS`-bounded windows over a handful of feature/cfg
/// batch groups per crate, not one entry per translation unit).
///
/// Returns one slot per `keys`/`batch_entries` index, always `Some` once
/// every window has run: every entry passed in here already needs fresh
/// extraction, by construction of [`run_rust_batch_groups`]'s `ordered` list
/// -- `None` would mean a window failed to visit that index at all, which
/// cannot happen since `indices.chunks(window_size)` partitions the whole
/// `0..keys.len()` range.
///
/// A group-level failure does not stop this function from running every
/// other window (this function's own accepted tradeoff, matching its
/// run-every-window-then-ingest shape): the `Err` is stored in that group's
/// slot for [`run_rust_batch_groups`]'s sequential pass to propagate with
/// `?` when it reaches that group, matching the point serial extraction
/// would have failed at.
fn run_rust_worker_phase(
    worker: &RaWorkerConfig,
    workspace_root: &Path,
    keys: &[RustBatchGroupKey],
    batch_entries: &[Vec<codekb_extract_rust::BatchEntry>],
    jobs: usize,
) -> Vec<Option<Result<Vec<codekb_extract_rust::RustExtraction>, CliError>>> {
    let mut results: Vec<Option<Result<Vec<codekb_extract_rust::RustExtraction>, CliError>>> =
        keys.iter().map(|_| None).collect();

    // `chunks` panics on a zero chunk size; `jobs` is user-controlled
    // (`codekb update --jobs`), so `.max(1)` clamps defensively rather than
    // trusting the caller's validation, mirroring
    // `run_cxx_driver_window`'s own `window_size`. `.min(MAX_RUST_GROUP_JOBS)`
    // is the memory-bound clamp this function exists to enforce.
    let window_size = jobs.clamp(1, MAX_RUST_GROUP_JOBS);
    let indices: Vec<usize> = (0..keys.len()).collect();

    for window in indices.chunks(window_size) {
        thread::scope(|scope| {
            let handles: Vec<(usize, thread::ScopedJoinHandle<'_, _>)> = window
                .iter()
                .map(|&index| {
                    let handle = scope.spawn(move || {
                        run_one_rust_group(worker, workspace_root, keys, batch_entries, index)
                    });
                    (index, handle)
                })
                .collect();
            for (index, handle) in handles {
                let outcome = match handle.join() {
                    Ok(result) => result,
                    Err(payload) => Err(CliError::Internal(format!(
                        "rust extraction worker thread panicked at group index {index}: {}",
                        panic_message(payload.as_ref())
                    ))),
                };
                if let Some(slot) = results.get_mut(index) {
                    *slot = Some(outcome);
                }
            }
        });
    }

    results
}

/// Runs `codekb-ra-worker` for the batch group at `index` of
/// `keys`/`batch_entries` (same index into both -- [`run_rust_worker_phase`]
/// builds them in lockstep).
///
/// # Errors
///
/// Returns [`CliError::Internal`] if `index` is out of bounds for either
/// slice -- unreachable in practice, since every caller draws `index` from
/// `0..keys.len()` itself, but modeled as a typed error rather than an
/// indexing panic per this project's hardening rules (mirrors
/// [`run_one_cxx_driver`]'s own bounds check). Otherwise propagates
/// [`codekb_extract_rust::run_worker_batch`]'s own errors.
fn run_one_rust_group(
    worker: &RaWorkerConfig,
    workspace_root: &Path,
    keys: &[RustBatchGroupKey],
    batch_entries: &[Vec<codekb_extract_rust::BatchEntry>],
    index: usize,
) -> Result<Vec<codekb_extract_rust::RustExtraction>, CliError> {
    let key = keys.get(index).ok_or_else(|| {
        CliError::Internal(format!(
            "rust worker phase: no batch group key at index {index}"
        ))
    })?;
    let entries = batch_entries.get(index).ok_or_else(|| {
        CliError::Internal(format!(
            "rust worker phase: no batch entries at index {index}"
        ))
    })?;
    Ok(codekb_extract_rust::run_worker_batch(
        worker,
        workspace_root,
        entries,
        &key.spec_features,
        key.spec_no_default_features,
        key.explicit_target.as_deref(),
        key.run_build_scripts,
        &key.spec_packages,
    )?)
}

/// Rewrites every file `batch` references from
/// `codekb-ra-worker`'s own workspace-root-relative form (or, for a file
/// outside the workspace, an absolute path -- see that crate's
/// `emit::Emitter::intern_file`) into repo-root-relative form, matching
/// every other file path this pipeline stores
/// ([`record_main_file`]/[`resolve_repo_relative`] already relativize
/// against `repo`, never against a crate's own workspace root).
///
/// Without this, [`record_shard_files`]/[`incremental::decide_shard`]
/// would resolve a workspace-relative path like `"src/lib.rs"` against
/// `repo`'s root instead of `workspace_root`'s -- silently missing the file
/// on disk (`repo.path().join("src/lib.rs")` is not
/// `workspace_root.join("src/lib.rs")` whenever `rust.workspace_root` is a
/// subdirectory of the repository, which is the common case; this
/// repository's own `workspace_root = "."` configuration happened to mask
/// the mismatch) -- forcing every Rust shard to a spurious `"unreadable
/// file"` [`incremental::ShardDecision::Extract`] on every update, and
/// leaving [`codekb_normalize`]'s file-table reconciliation permanently
/// unable to match a Rust extractor's files against the snapshot's
/// discovery-time file table.
///
/// `Path::join` on an already-absolute `relative_path` argument replaces
/// the receiver entirely (a documented `PathBuf::join`
/// property), so this same expression is correct for both cases without
/// having to detect which one applies: joining `workspace_root` onto a
/// workspace-relative path resolves it, and joining onto an already-
/// absolute path is a no-op before [`repo_relative_string`] relativizes it
/// (or falls back to the absolute string) exactly as [`record_main_file`]
/// already does for a context's own crate root.
fn rebase_rust_file_paths(repo: &RepoRoot, workspace_root: &Path, batch: &mut FactBatch) {
    for file in &mut batch.files {
        let absolute = workspace_root.join(&file.relative_path);
        file.relative_path = repo_relative_string(repo, &absolute);
    }
}

/// Ingests one already-obtained `codekb-ra-worker` extraction result for
/// `build_context`: every fact batch it carries (after rebasing its file
/// paths onto `repo`'s root -- [`rebase_rust_file_paths`] --
/// [`codekb_store::Store::ingest_session`] shifts its ids past whatever
/// `sink.snapshot` already holds for each fact family, so it cannot collide
/// with a batch already ingested into it), records every file its session
/// referenced ([`record_shard_files`]), and records the run's outcome. See
/// [`materialize_rust`]'s doc comment for the worker-error-vs-failed-shard
/// distinction.
///
/// Factored out of what used to be one "run the worker, then ingest its
/// result" function so the two can happen in separate passes: every
/// context needing fresh extraction is grouped first, `run_worker_batch`
/// runs once per group, and only then does each context's result get
/// ingested here.
///
/// # Unlike the C++ side, this never needs [`codekb_store::Store::register_empty_shard`]
///
/// [`ingest_cxx_extraction`]'s doc comment explains why a genuinely empty
/// but `Succeeded` extraction needs an empty-shard registration to avoid a
/// permanent reuse flap. `codekb-ra-worker` cannot produce that shape for a
/// crate instance: `emit::extract` unconditionally pushes the crate-root
/// module as a `Crate`-kind symbol (with its own evidence) before it walks
/// anything else, and fails the whole extraction (`Failed`, never
/// `Succeeded` with an empty batch) if that push itself fails. So every
/// `Succeeded` Rust crate-instance extraction carries at least one symbol
/// and one evidence record -- even for a literally empty `lib.rs` -- and
/// `ingest_session` always registers a shard for it.
fn ingest_rust_extraction(
    repo: &RepoRoot,
    workspace_root: &Path,
    build_context: BuildContextId,
    mut extraction: codekb_extract_rust::RustExtraction,
    sink: &mut IngestSink<'_>,
) -> Result<(), CliError> {
    let extractor_version = extraction.header.extractor_version.clone();
    let protocol_version = extraction.header.protocol_version;
    for batch in &mut extraction.batches {
        rebase_rust_file_paths(repo, workspace_root, batch);
        // The resulting `IngestStats` is not consulted for fact counts here
        // any more -- `summary.rust_facts` is computed once, from the
        // finished snapshot, deduped by physical shard id (DEFECT-B; see
        // `incremental::reuse_shards_batch`'s doc comment).
        sink.store.ingest_session(
            sink.snapshot,
            batch,
            &extractor_version,
            Some(protocol_version),
        )?;
        record_shard_files(repo, batch, sink.store, sink.snapshot, sink.summary)?;
    }

    let status = if extraction.summary.failed {
        increment(&mut sink.summary.rust_failed_shards)?;
        ExtractorRunStatus::Failed
    } else {
        ExtractorRunStatus::Succeeded
    };
    if lacks_target_arch(&extraction.header.active_cfgs) {
        increment(&mut sink.summary.degraded_cfg_shards)?;
    }
    // Unlike the C++ side, a Rust shard's diagnostics are always recorded --
    // even on success -- so `active_cfgs` (the cfg atoms rust-analyzer
    // actually applied to this crate instance; Remaining-work item 11) is
    // never lost, not just the failure detail `summarize_error_diagnostics`
    // captures on the failure path.
    let diagnostics_value = if extraction.summary.failed {
        let failure = summarize_error_diagnostics(
            &extraction.diagnostics,
            extraction.summary.failure_reason.as_deref(),
            "crate instance failed with no diagnostic detail",
        );
        serde_json::json!({ "active_cfgs": extraction.header.active_cfgs, "failure": failure })
    } else {
        serde_json::json!({ "active_cfgs": extraction.header.active_cfgs })
    };
    let diagnostics =
        serde_json::to_string(&diagnostics_value).map_err(CliError::RustDiagnosticsPayload)?;

    sink.store.record_extractor_run(
        sink.snapshot,
        Some(build_context),
        &extraction.header.extractor_name,
        &extraction.header.extractor_version,
        Some(extraction.header.protocol_version),
        status,
        Some(&diagnostics),
    )?;
    Ok(())
}

/// Maps a [`RustBuildContext`]'s target kind and name to the
/// [`RustTarget`] `codekb-ra-worker`'s `--target` argument expects (see
/// [`RustTarget::to_cli_arg`]).
fn rust_target_for(context: &RustBuildContext) -> RustTarget {
    match context.target_kind {
        TargetKind::Lib => RustTarget::Lib,
        TargetKind::Bin => RustTarget::Bin(context.target_name.clone()),
        TargetKind::ProcMacro => RustTarget::ProcMacro,
    }
}

/// Loads every configured SCIP index (`config.scip.indexes`), interns one
/// build context per (index, language) pair it contains, and ingests the
/// resulting facts (`plan/codekb.md` Phase 2: "Import SCIP symbols,
/// definitions, references, and implementation relations").
///
/// A configured index path is explicit user configuration, so a missing or
/// unreadable index file is a hard error (propagated from
/// [`codekb_scip::load_index`]) rather than a countable, non-fatal
/// condition like [`UpdateSummary::missing_files`].
fn extract_scip(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    for configured_path in &config.scip.indexes {
        let index_path = resolve_repo_relative(repo, configured_path, "scip.indexes")?;
        let index = codekb_scip::load_index(&index_path)?;
        let tool_identity = index.tool_identity();
        let index_rel = repo_relative_string(repo, &index_path);

        let mut skipped_documents_recorded = false;
        for language in index.languages() {
            let language_tag = scip_language_tag(language);
            let identity_hash = hex::encode(Sha256::digest(
                format!("scip\0{tool_identity}\0{index_rel}\0{language_tag}").as_bytes(),
            ));
            let payload = serde_json::to_string(&serde_json::json!({
                "kind": "scip",
                "index": index_rel,
                "tool": tool_identity,
                "language": language_tag,
            }))
            .map_err(CliError::ScipContextPayload)?;
            let build_context =
                store.intern_build_context(snapshot, language, &identity_hash, &payload)?;

            let mut resolver = SnapshotFileResolver {
                repo,
                store,
                snapshot,
            };
            let import = index.import(language, build_context, &mut resolver)?;

            if !skipped_documents_recorded {
                summary.scip_skipped_documents = summary
                    .scip_skipped_documents
                    .checked_add(import.skipped_documents)
                    .ok_or(CliError::CountOverflow)?;
                skipped_documents_recorded = true;
            }

            // `ingest_session`, exactly like the C++/Rust extraction paths
            // (`ingest_cxx_extraction`/`ingest_rust_extraction`): `import.batch`
            // now declares its own `fact_files` table (batch-local, dense
            // 0-based ids -- `codekb_scip::import`'s doc comment) and every
            // span it emits references one of those local ids, not a
            // discovery-time `files` id. `SnapshotFileResolver` still
            // records each resolved document into the snapshot's discovery
            // `files` table (for later reconciliation against `fact_files`
            // by path), but its returned `FileId` never flows into a span.
            let stats = store.ingest_session(snapshot, &import.batch, &tool_identity, None)?;
            summary.scip_symbols = summary
                .scip_symbols
                .checked_add(stats.symbols)
                .ok_or(CliError::CountOverflow)?;
            summary.scip_relations = summary
                .scip_relations
                .checked_add(stats.relations)
                .ok_or(CliError::CountOverflow)?;
        }
    }
    Ok(())
}

/// The `language` string stored in a SCIP build context's identity hash
/// input and JSON payload.
fn scip_language_tag(language: Language) -> &'static str {
    match language {
        Language::Cxx => "cxx",
        Language::Rust => "rust",
        // SCIP indexes never carry a distinct C language (see
        // `codekb_scip::import`'s own `Language::C` handling); this arm
        // exists only to keep the match exhaustive.
        Language::C => "c",
    }
}

/// Resolves a SCIP document's `relative_path` against `repo`'s root,
/// hashing and recording the file when it exists there.
///
/// Mirrors [`record_main_file`]'s missing-file tolerance, but returns the
/// [`FileId`] directly (as [`codekb_scip::FileResolver`] requires) instead
/// of updating an [`UpdateSummary`] counter:
/// [`codekb_scip::ScipImport`]'s `unresolved_files` field
/// already reports this count back to
/// the caller.
struct SnapshotFileResolver<'a> {
    repo: &'a RepoRoot,
    store: &'a Store,
    snapshot: SnapshotId,
}

impl FileResolver for SnapshotFileResolver<'_> {
    fn resolve(&mut self, relative_path: &str) -> Result<Option<FileId>, ScipImportAbort> {
        let absolute = self.repo.path().join(relative_path);
        if !self.repo.contains(&absolute) {
            // A SCIP document path that lexically escapes the repository
            // root cannot be recorded against this snapshot; treat it the
            // same as "missing on disk" rather than aborting the whole
            // import over one untrustworthy path.
            return Ok(None);
        }
        match fs::read(&absolute) {
            Ok(bytes) => {
                let content_hash = hex::encode(Sha256::digest(&bytes));
                self.store
                    .record_file(self.snapshot, relative_path, &content_hash)
                    .map(Some)
                    .map_err(|source| ScipImportAbort::new(CliError::Store(source)))
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(ScipImportAbort::new(CliError::ReadFile {
                path: absolute,
                source,
            })),
        }
    }
}

/// Hashes `path`'s contents with SHA-256 and records it in `snapshot` under
/// its path relative to `repo` (or its absolute path, if it is not under
/// `repo`).
///
/// A missing file increments [`UpdateSummary::missing_files`] instead of
/// failing the update; any other read failure is a genuine error.
///
/// This does *not* go through [`incremental::FileHashCache`] (plan/codekb.md
/// Phase 11 O-2), unlike [`incremental::decide_shard`]'s own file-hash
/// reads: this call happens during the *materialize* pass, for a context
/// that is already known to need fresh extraction, so its main file's hash
/// is being *recorded* (a write, always needed) rather than *compared*
/// against a previous value (the cache's actual use case, and the decide
/// pass's alone). Its hit rate against the decide pass's cache would in any
/// case be low: `decide_shard` only ever populates the cache with a
/// *previously reused-or-considered* shard's tracked files, which rarely
/// coincides with a brand-new `Extract`-decided context's own main file
/// -- and this function's distinct NotFound-vs-other-I/O-error handling
/// doesn't fit `hash_input_file`'s tolerant `Option`-returning contract
/// that the cache is built on, so wiring this in would blur two different
/// error-handling contracts for a narrow benefit.
fn record_main_file(
    repo: &RepoRoot,
    path: &Path,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    match fs::read(path) {
        Ok(bytes) => {
            let content_hash = hex::encode(Sha256::digest(&bytes));
            let path_str = repo_relative_string(repo, path);
            store.record_file(snapshot, &path_str, &content_hash)?;
            increment(&mut summary.files_recorded)
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            increment(&mut summary.missing_files)
        }
        Err(source) => Err(CliError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Reads and SHA-256-hashes an extraction *input*: either a path relative
/// to `repo`'s root (`repo.path().join(path)`), or an absolute path outside
/// it. Returns `None` if the resolved path cannot be read.
///
/// Extraction inputs legitimately live outside the repository --
/// `FileFact::relative_path`'s documented contract (codekb-schema
/// `protocol.rs`) is "path relative to the repository root (or absolute
/// when the file lies outside it, e.g. a system header)" -- so, unlike
/// [`resolve_repo_relative`] and other *configuration*-path validation,
/// this function does **not** reject a path that lexically escapes `repo`.
/// That containment rejection exists to validate paths this repository's
/// own `.codekb/config.toml` names (a `compile_commands.json` entry, a
/// header search path, ...), which have no legitimate reason to point
/// outside the repo; a real C++ translation unit routinely includes
/// `/usr/include/...` or `/opt/.../...` system headers, and treating that
/// as untrusted input to reject (this function's old behavior, under the
/// name `hash_repo_relative_file`) made [`incremental::decide_shard`]
/// invalidate every C++ shard that ever touched a system header on every
/// single `codekb update` -- plan/codekb.md item O-A, the defect this
/// repo/absolute split fixes.
///
/// Does not itself recognize a Clang scratch-buffer name like `<built-in>`
/// as a non-path -- callers must check [`is_pseudo_file_path`] first, since
/// this function would otherwise (correctly, but uninformatively) just
/// report it unreadable.
///
/// Shared by [`record_shard_files`] (hashing to *record* a fresh value) and
/// [`incremental::decide_shard`] (hashing to *compare against* a previously
/// recorded value): both need exactly this tolerant, no-error-propagated
/// read, for the same reason -- see [`record_shard_files`]'s doc comment.
pub(super) fn hash_input_file(repo: &RepoRoot, path: &str) -> Option<String> {
    let candidate = Path::new(path);
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        repo.path().join(candidate)
    };
    fs::read(&absolute)
        .ok()
        .map(|bytes| hex::encode(Sha256::digest(&bytes)))
}

/// True when `path` is not a filesystem path at all but a Clang
/// scratch-buffer name such as `<built-in>` or `<command line>` --
/// `clang::SourceManager::getFilename`'s fallback (codekb-clang-driver's
/// `facts.cpp` `FactBuilder::intern_file`) when a `FileID` has no backing
/// `FileEntry`. Such a name has no content identity to hash, record, or
/// compare across updates; recognized by Clang's own convention of wrapping
/// it in angle brackets, which no real repo-relative or absolute file path
/// ever starts with.
///
/// Shared by [`record_shard_files`] (must not record it into the
/// discovery-time file table) and [`incremental::decide_shard`] (must not
/// treat it as an "unreadable file", which would invalidate the shard on
/// every update forever -- the same bug class [`hash_input_file`] fixes for
/// external absolute paths).
pub(super) fn is_pseudo_file_path(path: &str) -> bool {
    // The empty string is the third member of this class: clang's
    // SourceManager returns an empty filename for some scratch buffers,
    // and an empty path can never name a hashable input (measured on
    // Autoware: 1,092 of 2,592 shards carried one and re-extracted on
    // every update until this arm existed).
    path.is_empty() || path.starts_with('<')
}

/// Hashes and records every file `batch`'s extractor session referenced
/// (`batch.files`) into `snapshot`'s discovery-time file table, in addition
/// to the shard's own main file [`record_main_file`] already recorded
/// before extraction ran.
///
/// This is what Phase 11 incremental updates key invalidation on
/// (`plan/codekb.md` Phase 11): [`incremental::decide_shard`] compares a
/// shard's recorded file hashes against a fresh read of the same paths to
/// decide whether the shard can be reused on the next update. A Clang
/// scratch-buffer name like `<built-in>` ([`is_pseudo_file_path`]) has no
/// backing file at all and is skipped entirely -- not recorded, not counted
/// as unreadable -- since it is not a real file whose absence is
/// noteworthy. A file this loop *can* attempt to read but genuinely
/// cannot (permissions, deletion between discovery and this call, ...) is
/// skipped and counted in [`UpdateSummary::touched_files_unreadable`]
/// rather than failing the update: it can never be verified unchanged on a
/// later update, so the shard that referenced it is always re-extracted.
///
/// A file this loop *can* read but whose hash conflicts with an
/// already-recorded hash for the same path is a genuine error
/// ([`codekb_store::StoreError::FileHashMismatch`], propagated through
/// [`CliError::Store`]): every file in one `codekb update` snapshot must
/// have exactly one content hash, so a path whose content changed
/// mid-update must be surfaced, not silently ignored.
///
/// Every successfully-hashed file is recorded through one
/// [`codekb_store::Store::record_files`] call rather than one
/// [`codekb_store::Store::record_file`] call per file (plan/codekb.md item
/// 25): this function is called once per freshly-extracted shard, so
/// batching collapses the per-shard-file transaction/lock overhead the
/// same way [`incremental::reuse_shards_batch`] batches its own per-file
/// recording -- see that function's doc comment for the measurement this
/// mirrors.
fn record_shard_files(
    repo: &RepoRoot,
    batch: &FactBatch,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    record_input_files(
        repo,
        &batch.files,
        store,
        snapshot,
        summary,
        &mut HashSet::new(),
    )
}

/// [`record_shard_files`]' core, over a bare file list and with a
/// caller-owned memo: a path already in `recorded_paths` is skipped without
/// touching the disk. The memo exists for the block-reuse file-row fix
/// (plan/codekb.md item 48): the C++ ingest loop records EVERY group's input
/// files -- including each reused block's `dropped_files` list, ~2M group
/// receipts naming the same headers on the kernel -- so each unique path
/// must be hashed once per update, not once per receipt. Paths enter the
/// memo only after `Store::record_files` committed them, preserving its
/// all-or-nothing hash-mismatch rollback; a same-path duplicate *within one
/// call's list* is still handled by `record_files`' own dedup, exactly as
/// before.
fn record_input_files(
    repo: &RepoRoot,
    files: &[FileFact],
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
    recorded_paths: &mut HashSet<String>,
) -> Result<(), CliError> {
    let mut entries = Vec::new();
    for file in files {
        if is_pseudo_file_path(&file.relative_path) || recorded_paths.contains(&file.relative_path)
        {
            continue;
        }
        match hash_input_file(repo, &file.relative_path) {
            Some(content_hash) => entries.push((file.relative_path.clone(), content_hash)),
            None => increment(&mut summary.touched_files_unreadable)?,
        }
    }
    let recorded = entries.len();
    store.record_files(snapshot, &entries)?;
    for _ in 0..recorded {
        increment(&mut summary.files_recorded)?;
    }
    for (path, _) in entries {
        recorded_paths.insert(path);
    }
    Ok(())
}

/// Resolves `relative` (a configuration path, expected to be relative to
/// `repo`) against `repo`'s root, rejecting the result if it lexically
/// escapes the root.
///
/// This rejection is deliberately **not** shared with [`hash_input_file`]:
/// `relative` here comes from `.codekb/config.toml` (a
/// `compile_commands.json` entry, a header search path, ...), which has no
/// legitimate reason to name a path outside the repo, whereas an extraction
/// *input* (a `FactBatch::files` entry) legitimately does -- see
/// [`hash_input_file`]'s doc comment for the split.
fn resolve_repo_relative(
    repo: &RepoRoot,
    relative: &Path,
    field: &'static str,
) -> Result<PathBuf, CliError> {
    let resolved = repo.path().join(relative);
    if repo.contains(&resolved) {
        Ok(resolved)
    } else {
        Err(CliError::PathEscapesRepo {
            field,
            path: resolved,
        })
    }
}

/// Renders `path` relative to `repo`'s root when possible, falling back to
/// `path` itself (as a lossily-decoded string) when it is not under `repo`.
fn repo_relative_string(repo: &RepoRoot, path: &Path) -> String {
    match path.strip_prefix(repo.path()) {
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// True when `active_cfgs` (a [`codekb_extract_rust::RustExtraction`]
/// header's `active_cfgs`) carries no `target_arch="..."` atom -- the
/// signature of the cargo/rustc cfg-probe collapse a custom target-spec
/// JSON `--target-triple` can trigger in `codekb-ra-worker` (see that
/// crate's `workspace::load` and its own copy of this predicate, guarding
/// its `ExtractorDiagnostic` warning). Every crate instance has a target
/// architecture, so a complete cfg evaluation always contributes one.
fn lacks_target_arch(active_cfgs: &[String]) -> bool {
    !active_cfgs
        .iter()
        .any(|cfg| cfg.starts_with("target_arch="))
}

/// Increments `*counter` by one, propagating a [`CliError::CountOverflow`]
/// instead of wrapping.
fn increment(counter: &mut usize) -> Result<(), CliError> {
    *counter = counter.checked_add(1).ok_or(CliError::CountOverflow)?;
    Ok(())
}

/// Like [`increment`], but by an arbitrary `delta` rather than always `1` --
/// used to fold a [`pch::PchScheduler`]'s own built/failed tallies into
/// [`UpdateSummary`] without a manual `checked_add`/`ok_or` at each call
/// site.
fn increment_by(counter: &mut usize, delta: usize) -> Result<(), CliError> {
    *counter = counter.checked_add(delta).ok_or(CliError::CountOverflow)?;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::collections::{BTreeSet, HashMap, HashSet};

    use codekb_core::{
        CONFIG_VERSION, CxxSection, DaemonSection, RepositorySection, RustContextSpec, RustSection,
        ScipSection, init_repository,
    };
    use codekb_schema::{
        CandidateCompleteness, DispatchKind, EdgeProvenance, RelationKind, Resolution,
        SnapshotState, StableSymbolKey, SymbolId,
    };
    use serde_json::json;

    use super::*;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-update-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        init_repository(&root, &Config::default_for(tag)).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    /// Writes a minimal `compile_commands.json` (one entry) plus the dummy
    /// `.cpp` file it references, both under `repo`, and returns a `Config`
    /// pointing at it with Rust disabled.
    fn config_with_cxx_fixture(repo: &RepoRoot) -> Config {
        let source_rel = "src/dummy.cpp";
        let source_abs = repo.path().join(source_rel);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, "int main() { return 0; }\n").unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source_rel,
                "arguments": ["clang++", "-std=c++17", "-c", source_rel],
            }
        ]);
        let compile_commands_path = repo.path().join("compile_commands.json");
        fs::write(
            &compile_commands_path,
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// Writes a minimal single-document, single-symbol SCIP index to
    /// `path`: one Rust document `src/lib.rs` defining `MyStruct`.
    fn write_minimal_scip_index(path: &Path) {
        use scip::types::symbol_information::Kind as ScipKind;
        use scip::types::{Document, Index, Metadata, Occurrence, SymbolInformation, ToolInfo};

        // `scip::types::SymbolRole::Definition`'s bit value; spelled out as
        // a constant so this test does not need `protobuf::Enum` in scope
        // just to call `.value()`.
        const DEFINITION_ROLE: i32 = 1;

        let document = Document {
            language: "rust".to_owned(),
            relative_path: "src/lib.rs".to_owned(),
            symbols: vec![SymbolInformation {
                symbol: "rust-analyzer cargo demo 0.1.0 MyStruct#".to_owned(),
                kind: ScipKind::Struct.into(),
                display_name: "MyStruct".to_owned(),
                ..Default::default()
            }],
            occurrences: vec![Occurrence {
                range: vec![0, 7, 15],
                symbol: "rust-analyzer cargo demo 0.1.0 MyStruct#".to_owned(),
                symbol_roles: DEFINITION_ROLE,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            metadata: Some(Metadata {
                tool_info: Some(ToolInfo {
                    name: "test-indexer".to_owned(),
                    version: "0.1.0".to_owned(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .into(),
            documents: vec![document],
            ..Default::default()
        };
        scip::write_message_to_file(path, index).unwrap();
    }

    #[test]
    fn happy_path_activates_snapshot_with_one_cxx_context() {
        let repo = temp_repo("happy-path");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert_eq!(summary.cxx_contexts, 1);
        assert_eq!(summary.rust_contexts, 0);
        assert_eq!(summary.files_recorded, 1);
        assert_eq!(summary.missing_files, 0);

        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
        let meta = store.snapshot_meta(summary.snapshot).unwrap();
        assert_eq!(meta.state, SnapshotState::Active);

        let contexts = store.build_contexts(summary.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].1, Language::Cxx);

        // Phase 6 validation ran as part of the `Validating` stage and
        // found the snapshot clean: no C++ semantic extraction happened
        // here (`cxx_driver` is `None`), so there are no call sites at all,
        // and the resolution-count metrics it carried into the summary must
        // reflect that.
        assert_eq!(summary.validation_violations, 0);
        assert_eq!(summary.validation_exact, 0);
        assert_eq!(summary.validation_candidate_set, 0);
        assert_eq!(summary.validation_unresolved, 0);
    }

    #[test]
    fn rust_enabled_without_manifest_is_skipped_not_fatal() {
        let repo = temp_repo("rust-skip");
        let mut config = config_with_cxx_fixture(&repo);
        config.rust = RustSection::default();
        assert!(config.rust.enabled);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert!(summary.rust_skipped_no_manifest);
        assert_eq!(summary.rust_contexts, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
    }

    #[test]
    fn failed_update_leaves_previously_active_snapshot_unchanged() {
        let repo = temp_repo("failed-update");
        let good_config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &good_config,
            &store,
            None,
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.cxx.compile_commands = vec![PathBuf::from("does/not/exist.json")];

        let before = store.list_snapshots().unwrap();
        let err =
            run_update(&repo, &bad_config, &store, None, None, false, 1, None, None).unwrap_err();
        assert!(matches!(err, CliError::CxxDiscovery(_)));

        // Phase 1 acceptance criterion: a failed update leaves the active
        // snapshot unchanged.
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let after = store.list_snapshots().unwrap();
        let new_snapshot = after
            .iter()
            .find(|entry| !before.contains(entry))
            .expect("run_update creates a new snapshot even when it fails");
        assert_eq!(new_snapshot.1, SnapshotState::Failed);
    }

    #[test]
    fn escaping_compile_commands_path_is_rejected() {
        let repo = temp_repo("path-escape");
        let mut config = config_with_cxx_fixture(&repo);
        config.cxx.compile_commands = vec![PathBuf::from("../outside.json")];
        let store = Store::open(&repo.db_path()).unwrap();

        let err = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap_err();
        assert!(matches!(
            err,
            CliError::PathEscapesRepo {
                field: "cxx.compile_commands",
                ..
            }
        ));

        // The snapshot created for this attempt is demoted, not left
        // dangling in a mutable state.
        let snapshots = store.list_snapshots().unwrap();
        assert!(
            snapshots
                .iter()
                .all(|(_, state)| *state == SnapshotState::Failed)
        );
    }

    #[test]
    fn two_compile_commands_databases_are_both_interned_in_one_snapshot() {
        let repo = temp_repo("two-cxx-databases");
        write_two_cxx_sources(&repo, 1);
        write_compile_commands_at(&repo, "build/a/compile_commands.json", &["src/shard_a.cpp"]);
        write_compile_commands_at(&repo, "build/b/compile_commands.json", &["src/shard_b.cpp"]);
        let mut config = config_with_cxx_compile_commands();
        config.cxx.compile_commands = vec![
            PathBuf::from("build/a/compile_commands.json"),
            PathBuf::from("build/b/compile_commands.json"),
        ];
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        // Both databases' single entry got interned as its own build
        // context, into the same snapshot -- the point of chaining
        // multiple `cxx.compile_commands` entries in one `decide_cxx` call.
        assert_eq!(summary.cxx_contexts, 2);
        assert_eq!(summary.files_recorded, 2);
        let contexts = store.build_contexts(summary.snapshot).unwrap();
        assert_eq!(contexts.len(), 2);
        assert!(
            contexts
                .iter()
                .all(|(_, language, _)| *language == Language::Cxx)
        );
    }

    #[test]
    fn glob_compile_commands_pattern_matches_multiple_databases_in_sorted_order() {
        let repo = temp_repo("glob-compile-commands-sorted");
        // Written out of lexicographic order, so a passing assertion below
        // actually exercises the sort in `expand_compile_commands`/
        // `super::expand_glob_entry`, not incidental filesystem order.
        write_compile_commands_at(&repo, "build/b/compile_commands.json", &[]);
        write_compile_commands_at(&repo, "build/a/compile_commands.json", &[]);

        let entries = vec![PathBuf::from("build/*/compile_commands.json")];
        let resolved = expand_compile_commands(&repo, &entries).unwrap();

        assert_eq!(
            resolved,
            vec![
                repo.path().join("build/a/compile_commands.json"),
                repo.path().join("build/b/compile_commands.json"),
            ]
        );
    }

    #[test]
    fn glob_compile_commands_pattern_drives_a_real_update() {
        let repo = temp_repo("glob-compile-commands-update");
        write_two_cxx_sources(&repo, 1);
        write_compile_commands_at(&repo, "build/a/compile_commands.json", &["src/shard_a.cpp"]);
        write_compile_commands_at(&repo, "build/b/compile_commands.json", &["src/shard_b.cpp"]);
        let mut config = config_with_cxx_compile_commands();
        config.cxx.compile_commands = vec![PathBuf::from("build/*/compile_commands.json")];
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert_eq!(summary.cxx_contexts, 2);
        assert_eq!(summary.files_recorded, 2);
    }

    #[test]
    fn expand_compile_commands_zero_match_glob_is_skipped_not_an_error() {
        let repo = temp_repo("expand-glob-zero-match");
        // `build/` does not exist at all yet -- a colcon/ROS 2 workspace
        // before its first build.
        let entries = vec![PathBuf::from("build/*/compile_commands.json")];

        let resolved = expand_compile_commands(&repo, &entries).unwrap();

        assert!(resolved.is_empty());
    }

    #[test]
    fn zero_match_glob_entry_does_not_fail_an_otherwise_valid_update() {
        let repo = temp_repo("zero-match-glob-update");
        let mut config = config_with_cxx_fixture(&repo);
        // A second, glob entry that matches nothing (`build/` does not
        // exist): only a warning, not a hard error -- the update still
        // succeeds off the first (literal) entry alone.
        config
            .cxx
            .compile_commands
            .push(PathBuf::from("build/*/compile_commands.json"));
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert_eq!(summary.cxx_contexts, 1);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
    }

    /// A repo with SCIP indexing configured, C++ disabled and Rust disabled
    /// (so the SCIP import is the only source of facts), and a real
    /// `src/lib.rs` under the repo root so the importer's [`FileResolver`]
    /// resolves it.
    fn config_with_scip_fixture(repo: &RepoRoot) -> Config {
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join("src/lib.rs"), "struct MyStruct;\n").unwrap();
        write_minimal_scip_index(&repo.path().join("index.scip"));

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection {
                indexes: vec![PathBuf::from("index.scip")],
            },
            daemon: DaemonSection::default(),
        }
    }

    #[test]
    fn scip_index_is_imported_into_the_active_snapshot() {
        let repo = temp_repo("scip-happy-path");
        let config = config_with_scip_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        // One File symbol (src/lib.rs, resolved) plus MyStruct.
        assert_eq!(summary.scip_symbols, 2);
        // One Defines edge from the file to MyStruct.
        assert_eq!(summary.scip_relations, 1);
        assert_eq!(summary.scip_skipped_documents, 0);

        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
        let counts = store.fact_counts(summary.snapshot).unwrap();
        assert_eq!(counts.symbols, 2);
        assert_eq!(counts.relations, 1);

        let contexts = store.build_contexts(summary.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].1, Language::Rust);
    }

    #[test]
    fn missing_scip_index_fails_the_update_and_leaves_previous_snapshot_active() {
        let repo = temp_repo("scip-missing-index");
        let good_config = config_with_scip_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &good_config,
            &store,
            None,
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.scip.indexes = vec![PathBuf::from("does/not/exist.scip")];

        let before = store.list_snapshots().unwrap();
        let err =
            run_update(&repo, &bad_config, &store, None, None, false, 1, None, None).unwrap_err();
        assert!(matches!(err, CliError::Scip(_)));

        // A missing configured SCIP index is a hard error: it must not
        // touch the previously active snapshot.
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let after = store.list_snapshots().unwrap();
        let new_snapshot = after
            .iter()
            .find(|entry| !before.contains(entry))
            .expect("run_update creates a new snapshot even when it fails");
        assert_eq!(new_snapshot.1, SnapshotState::Failed);
    }

    // --- C++ semantic extraction wiring (plan/codekb.md Phase 3/6) ---

    /// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
    /// through a shared `Once` so concurrently running tests share one
    /// build rather than racing to build it multiple times. Duplicated
    /// (rather than factored into a shared helper crate) from
    /// `codekb-extract-cxx/tests/driver_integration.rs`'s own copy of this
    /// same ~20-line bootstrap.
    fn build_cxx_driver_once() {
        static BUILD_ONCE: std::sync::Once = std::sync::Once::new();
        BUILD_ONCE.call_once(|| {
            let repo_root = codekb_fixtures::repo_root();
            let script = repo_root.join("tools").join("build-clang-driver.sh");
            let status = std::process::Command::new("bash")
                .arg(&script)
                .status()
                .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
            assert!(
                status.success(),
                "{} exited with {status}",
                script.display()
            );
        });
    }

    /// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`,
    /// building it first (via [`build_cxx_driver_once`]) if neither
    /// `$CODEKB_CLANG_DRIVER` nor an already-built binary at the default
    /// location is available.
    fn real_cxx_driver_config() -> DriverConfig {
        let repo_root = codekb_fixtures::repo_root();
        let env_is_set = std::env::var(codekb_extract_cxx::DRIVER_ENV_VAR).is_ok();
        if !env_is_set && codekb_extract_cxx::locate_driver(Some(&repo_root)).is_none() {
            build_cxx_driver_once();
        }
        let binary = codekb_extract_cxx::locate_driver(Some(&repo_root)).unwrap_or_else(|| {
            panic!(
                "codekb-clang-driver not found after running tools/build-clang-driver.sh, \
                 and {} is unset",
                codekb_extract_cxx::DRIVER_ENV_VAR
            )
        });
        DriverConfig::new(binary)
    }

    /// Returns the `extractor_version` of `snapshot`'s one `Succeeded`
    /// extractor run -- for tests that inject an arbitrary
    /// `current_cxx_version`/`current_rust_version` into [`run_update`] and
    /// need to know what a real driver/worker actually recorded, without
    /// hardcoding a version literal that a future extractor bump would
    /// silently make stale.
    fn succeeded_extractor_version(store: &Store, snapshot: SnapshotId) -> String {
        store
            .extractor_runs(snapshot)
            .unwrap()
            .into_iter()
            .find(|run| run.status == ExtractorRunStatus::Succeeded)
            .expect("this snapshot must record at least one succeeded extractor run")
            .extractor_version
    }

    /// Writes a copy of `fixtures/cxx/member_calls`'s source file plus a
    /// `compile_commands.json` pointing at it under `repo`, and returns a
    /// `Config` pointing at that database with Rust disabled.
    fn config_with_member_calls_fixture(repo: &RepoRoot) -> Config {
        let fixture_source =
            codekb_fixtures::repo_root().join("fixtures/cxx/member_calls/src/member_calls.cpp");
        let source_text = fs::read_to_string(&fixture_source).unwrap();

        let source_rel = "src/member_calls.cpp";
        let source_abs = repo.path().join(source_rel);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, source_text).unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source_rel,
                "arguments": ["clang++", "-std=c++17", "-c", source_rel],
            }
        ]);
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// As [`config_with_member_calls_fixture`], but the `.cpp` file has a
    /// deliberate syntax error, so its driver invocation completes a
    /// protocol session with `summary.failed = true` rather than failing to
    /// spawn or run at all.
    fn config_with_broken_cxx_fixture(repo: &RepoRoot) -> Config {
        let source_rel = "src/broken.cpp";
        let source_abs = repo.path().join(source_rel);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, "int broken( {\n").unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source_rel,
                "arguments": ["clang++", "-std=c++17", "-c", source_rel],
            }
        ]);
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// As [`config_with_member_calls_fixture`], but the `.cpp` file is
    /// literally empty -- Autoware's `autoware_system_design_examples/src/
    /// empty.cpp` case (plan/codekb.md's "register empty shards" fix): the
    /// translation unit parses successfully but the driver emits zero
    /// facts of any family.
    fn config_with_empty_cxx_fixture(repo: &RepoRoot) -> Config {
        let source_rel = "src/empty.cpp";
        let source_abs = repo.path().join(source_rel);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, "").unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source_rel,
                "arguments": ["clang++", "-std=c++17", "-c", source_rel],
            }
        ]);
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// A repo with one valid `.c`-style C++ TU (`src/good.cpp`) and one
    /// `.S` assembler entry (`src/bad.S`) in the same `compile_commands.json`
    /// -- the Linux kernel's `gen_compile_commands.py` shape (plan/codekb.md
    /// item 43 DEFECT-A). The `.S` entry's own compile command is
    /// deliberately never a valid Clang invocation (`gcc -c src/bad.S`, no
    /// `-x`/language override): `codekb_build_cxx::load_compilation_
    /// database` must exclude it at discovery, before it is ever normalized
    /// or handed to the driver, so this fixture would fail loudly (a
    /// `CompileCommandsError`, or a permanently-failing shard) if that
    /// exclusion regressed.
    fn config_with_cxx_and_assembly_fixture(repo: &RepoRoot) -> Config {
        let good_rel = "src/good.cpp";
        let good_abs = repo.path().join(good_rel);
        fs::create_dir_all(good_abs.parent().unwrap()).unwrap();
        fs::write(&good_abs, "int add(int a, int b) { return a + b; }\n").unwrap();

        let asm_rel = "src/bad.S";
        let asm_abs = repo.path().join(asm_rel);
        fs::write(&asm_abs, ".globl bioscall\nbioscall:\n\tret\n").unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": good_rel,
                "arguments": ["clang++", "-std=c++17", "-c", good_rel],
            },
            {
                "directory": repo.path().to_string_lossy(),
                "file": asm_rel,
                "arguments": ["gcc", "-c", asm_rel],
            }
        ]);
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// Writes the two-TU shape of `fixtures/cxx/c_ops_struct_cross_tu`
    /// inline under `repo` (plan/codekb.md item 43 Stage FP-1's cross-TU
    /// seed for C ops-struct function-pointer resolution): a shared
    /// `ops.h` declaring `struct ops { int (*read)(int); int
    /// (*write)(int); int (*close)(int); }`, `provider.c` binding `read`/
    /// `write` to concrete functions via a designated-initializer table
    /// (the Linux kernel's `struct file_operations` shape), and `caller.c`
    /// calling through both `read` (bound) and `close` (Stage FP-2's
    /// negative control: no `binds_function_pointer` relation for `close`
    /// exists anywhere in this fixture) via a parameter, without either
    /// call ever seeing `provider.c`'s table. Returns a `Config` pointing
    /// at both translation units with Rust disabled.
    fn config_with_ops_struct_cross_tu_fixture(repo: &RepoRoot) -> Config {
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(
            repo.path().join("src/ops.h"),
            "struct ops {\n    int (*read)(int);\n    int (*write)(int);\n    \
             int (*close)(int);\n};\n",
        )
        .unwrap();

        let provider_rel = "src/provider.c";
        fs::write(
            repo.path().join(provider_rel),
            "#include \"ops.h\"\n\
             int read_impl(int x) { return x + 1; }\n\
             int write_impl(int x) { return x - 1; }\n\
             const struct ops table = {\n    .read = read_impl,\n    .write = write_impl,\n};\n",
        )
        .unwrap();

        let caller_rel = "src/caller.c";
        fs::write(
            repo.path().join(caller_rel),
            "#include \"ops.h\"\n\
             int call_read(struct ops *o, int x) { return o->read(x); }\n\
             int call_close(struct ops *o, int x) { return o->close(x); }\n",
        )
        .unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": provider_rel,
                "arguments": ["cc", "-x", "c", "-std=c11", "-c", provider_rel],
            },
            {
                "directory": repo.path().to_string_lossy(),
                "file": caller_rel,
                "arguments": ["cc", "-x", "c", "-std=c11", "-c", caller_rel],
            }
        ]);
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// plan/codekb.md item 43 Stage FP-1: the C ops-struct cross-TU seed.
    /// `ops::read`/`ops::write` are declared once, in a header shared by
    /// `provider.c` (which binds both fields to concrete functions via a
    /// designated-initializer table) and `caller.c` (which calls through
    /// one field via a parameter, never seeing `provider.c`'s table at
    /// all). Their two per-TU session symbols must normalize to ONE norm
    /// id each, so that `provider.c`'s `binds_function_pointer` relations
    /// and `caller.c`'s call-site `declared_target` -- reached from
    /// different shards -- name the SAME identity once pooled into one
    /// snapshot: exactly the fact shape a later widening stage will derive
    /// `may` candidates from. Resolution itself stays `Unresolved` in this
    /// stage (checked at the driver level by
    /// `crates/codekb-extract-cxx/tests/golden.rs`'s
    /// `c_ops_struct_cross_tu` fixture); this test's own job is the
    /// store-level, post-normalize identity claim the driver-level fixture
    /// cannot make on its own.
    #[test]
    fn c_ops_struct_cross_tu_field_norm_id_unifies_bindings_and_declared_target() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-ops-struct-cross-tu");
        let config = config_with_ops_struct_cross_tu_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(summary.cxx_failed_shards, 0);
        let snapshot = summary.snapshot;

        let symbols_by_id: HashMap<SymbolId, _> = store
            .all_symbols(snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| (symbol.id, symbol))
            .collect();

        // The field's norm id: several per-TU session symbols (the FIELD's
        // own home copy in ops.h's group, PLUS a declaration-only stub in
        // each TU's own main-file group -- one per group that references
        // the field from a fact anchored in that TU itself, per
        // `grouping.cpp`'s endpoint rule: `binds_function_pointer`'s
        // evidence anchors to the initializer/assignment in provider.c, and
        // the call site's declared_target anchors to caller.c, so each TU
        // contributes both a home-group copy and a stub) all unifying to
        // ONE identity.
        let field_norm_id = |qualified_name: &str| -> u32 {
            let sessions = store
                .symbol_by_qualified_name(snapshot, qualified_name)
                .unwrap();
            assert!(
                sessions.len() >= 2,
                "{qualified_name} should have at least one session symbol per TU: {sessions:?}"
            );
            let norm_ids: HashSet<u32> = sessions
                .iter()
                .map(|symbol| {
                    store
                        .norm_id_of(snapshot, symbol.id)
                        .unwrap()
                        .expect("every session symbol must be mapped to a norm id")
                })
                .collect();
            assert_eq!(
                norm_ids.len(),
                1,
                "{qualified_name}'s per-TU session symbols must unify to one norm id: \
                 {norm_ids:?}"
            );
            let norm_id = *norm_ids.iter().next().unwrap();
            let members = store.session_symbols_of(snapshot, norm_id).unwrap();
            for symbol in &sessions {
                assert!(
                    members.contains(&symbol.id),
                    "session_symbols_of must include every session symbol it was derived from"
                );
            }
            norm_id
        };
        let read_norm_id = field_norm_id("ops::read");
        let write_norm_id = field_norm_id("ops::write");

        // provider.c's binding relations: subject normalizes to the
        // field's norm id, object is the concrete function.
        let has_binding = |field_norm_id: u32, function_name: &str| -> bool {
            store
                .all_relations(snapshot)
                .unwrap()
                .into_iter()
                .filter(|relation| relation.kind == RelationKind::BindsFunctionPointer)
                .any(|relation| {
                    let subject_norm_id = store.norm_id_of(snapshot, relation.subject).unwrap();
                    let object_name = symbols_by_id
                        .get(&relation.object)
                        .map(|symbol| symbol.qualified_name.as_str());
                    subject_norm_id == Some(field_norm_id) && object_name == Some(function_name)
                })
        };
        assert!(
            has_binding(read_norm_id, "read_impl"),
            "expected a binds_function_pointer relation from ops::read's norm id to read_impl"
        );
        assert!(
            has_binding(write_norm_id, "write_impl"),
            "expected a binds_function_pointer relation from ops::write's norm id to write_impl"
        );

        // caller.c's call site: declared_target must resolve to the SAME
        // norm id as ops::read, even though it comes from a different
        // shard (caller.c) than the binding relation above (provider.c).
        let call_read_declared_target_norm_id = store
            .all_call_sites(snapshot)
            .unwrap()
            .into_iter()
            .find(|site| {
                symbols_by_id
                    .get(&site.caller)
                    .is_some_and(|caller| caller.qualified_name == "call_read")
            })
            .and_then(|site| site.declared_target)
            .and_then(|target| store.norm_id_of(snapshot, target).unwrap());
        assert_eq!(
            call_read_declared_target_norm_id,
            Some(read_norm_id),
            "call_read's call site declared_target must resolve to ops::read's norm id"
        );
    }

    /// Stage FP-2 (plan/codekb.md item 43): merge-time function-pointer-
    /// binding widening over the same `c_ops_struct_cross_tu` shape as
    /// [`c_ops_struct_cross_tu_field_norm_id_unifies_bindings_and_declared_target`],
    /// which already proved `ops::read`'s field norm id unifies
    /// `provider.c`'s `binds_function_pointer` relation with `caller.c`'s
    /// `declared_target` -- this test's own job is the DERIVED overlay that
    /// unification feeds: `call_read`'s call site (still base `Unresolved`,
    /// unresolved has no targets per rule 6) gains exactly one widened
    /// target (`read_impl`, the only function `provider.c` binds to
    /// `ops::read`) with provenance `function_pointer_binding` and
    /// effective completeness `unknown`; a `QueryService` query for
    /// `read_impl`'s callers shows `call_read` with a `may` edge of that
    /// same provenance/completeness; `call_read`'s call site leaves the
    /// unresolved frontier; and the fixture's negative control --
    /// `call_close`, calling through `ops::close`, a field NO
    /// `binds_function_pointer` relation anywhere in this fixture ever
    /// binds -- stays a pure `Unresolved` frontier site with zero widened
    /// targets.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "test code: one end-to-end scenario covering the overlay tables and both the \
                  positive (call_read) and negative (call_close) query-layer views"
    )]
    fn c_ops_struct_cross_tu_widens_function_pointer_bindings_across_tus() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-ops-struct-cross-tu-fp-widening");
        let config = config_with_ops_struct_cross_tu_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(summary.cxx_failed_shards, 0);
        let snapshot = summary.snapshot;

        let symbols_by_id: HashMap<SymbolId, _> = store
            .all_symbols(snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| (symbol.id, symbol))
            .collect();
        let all_call_sites = store.all_call_sites(snapshot).unwrap();
        let call_site_of = |caller_name: &str| {
            all_call_sites
                .iter()
                .find(|site| {
                    symbols_by_id
                        .get(&site.caller)
                        .is_some_and(|caller| caller.qualified_name == caller_name)
                })
                .unwrap_or_else(|| panic!("expected a call site whose caller is {caller_name}"))
        };

        // Both call sites stay base `Unresolved` (rule 6: unresolved has no
        // targets) -- Stage FP-2 never touches the base fact, only the
        // overlay tables.
        let call_read_site = call_site_of("call_read");
        let call_close_site = call_site_of("call_close");
        assert!(
            call_read_site.resolution.is_unresolved(),
            "{call_read_site:?}"
        );
        assert!(
            call_close_site.resolution.is_unresolved(),
            "{call_close_site:?}"
        );

        let read_impl_norm_id = store
            .norm_symbols(snapshot)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.qualified_name == "read_impl")
            .unwrap_or_else(|| panic!("expected a norm symbol named read_impl"))
            .id;

        // `call_read`'s widened targets = exactly the provider.c function(s)
        // bound to `ops::read` (only `read_impl` in this fixture), with
        // provenance `function_pointer_binding` and effective completeness
        // `Unknown` (Stage FP-2's documented, always-open-world value).
        let widened = store.all_widened_call_targets(snapshot).unwrap();
        let call_read_widened: Vec<_> = widened
            .iter()
            .filter(|(call_site, _, _)| *call_site == call_read_site.id)
            .collect();
        assert_eq!(
            call_read_widened,
            vec![&(
                call_read_site.id,
                read_impl_norm_id,
                EdgeProvenance::FunctionPointerBinding
            )],
            "{widened:#?}"
        );
        let call_close_widened: Vec<_> = widened
            .iter()
            .filter(|(call_site, _, _)| *call_site == call_close_site.id)
            .collect();
        assert!(
            call_close_widened.is_empty(),
            "call_close's field (ops::close) has no binds_function_pointer relation anywhere \
             in this fixture, so it must gain no widened targets: {call_close_widened:#?}"
        );

        let effective = store.all_effective_completeness(snapshot).unwrap();
        assert!(
            effective.contains(&(call_read_site.id, CandidateCompleteness::Unknown)),
            "{effective:#?}"
        );
        assert!(
            !effective
                .iter()
                .any(|(call_site, _)| *call_site == call_close_site.id),
            "{effective:#?}"
        );

        let call_read_norm_id = store
            .norm_symbols(snapshot)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.qualified_name == "call_read")
            .unwrap_or_else(|| panic!("expected a norm symbol named call_read"))
            .id;
        let call_close_norm_id = store
            .norm_symbols(snapshot)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.qualified_name == "call_close")
            .unwrap_or_else(|| panic!("expected a norm symbol named call_close"))
            .id;

        // Query-layer view, through the same `QueryService` `codekb query`
        // itself uses: `read_impl`'s callers must show `call_read` with a
        // `may` edge of this same provenance/completeness, and
        // `call_read`'s own unresolved frontier (found via its callees,
        // which is where `call_read`'s OWN call site is attached) must now
        // be empty, while `call_close`'s remains non-empty.
        let query = codekb_query::QueryService::open(Arc::new(store), snapshot).unwrap();
        let limits = codekb_query::QueryLimits::default();

        let callers = query
            .find_callers(read_impl_norm_id, true, &limits)
            .unwrap();
        assert_eq!(callers.results.len(), 1, "{callers:#?}");
        let call_read_edge = &callers.results[0];
        assert_eq!(call_read_edge.from.qualified_name, "call_read");
        assert_eq!(call_read_edge.modality, codekb_schema::EdgeModality::May);
        assert_eq!(
            call_read_edge.provenance,
            EdgeProvenance::FunctionPointerBinding
        );
        assert_eq!(
            call_read_edge.completeness,
            Some(CandidateCompleteness::Unknown)
        );
        assert!(
            callers.unresolved_frontier.is_empty(),
            "call_read's call site widened, so it must not appear as an unresolved frontier \
             site attached to read_impl's own callers: {callers:#?}"
        );

        let call_read_callees = query
            .find_callees(call_read_norm_id, true, &limits)
            .unwrap();
        assert!(
            call_read_callees.unresolved_frontier.is_empty(),
            "call_read itself must have left the unresolved frontier: {call_read_callees:#?}"
        );
        let call_close_callees = query
            .find_callees(call_close_norm_id, true, &limits)
            .unwrap();
        assert_eq!(
            call_close_callees.unresolved_frontier.len(),
            1,
            "the negative control (call_close, through the never-bound ops::close field) must \
             remain in the unresolved frontier: {call_close_callees:#?}"
        );
    }

    /// Fix 1 regression test (plan/codekb.md item 43 DEFECT-A): the `.S`
    /// entry must never be interned as a build context, so the first update
    /// records exactly one succeeded run, zero failed runs, and the
    /// exclusion is coverage-visible via `Store::excluded_target_kinds`
    /// under the `"assembly"` kind. A second, no-change update must
    /// SHORT-CIRCUIT: unlike the pre-fix behavior (where the `.S` entry was
    /// interned and perpetually retried/failed, permanently defeating the
    /// O-1 short-circuit -- DEFECT-C), excluding it at discovery leaves
    /// nothing to force an `Extract` decision on the second, unchanged
    /// update.
    #[test]
    fn cxx_assembly_source_is_excluded_and_the_second_update_short_circuits() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-assembly-excluded");
        let config = config_with_cxx_and_assembly_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            first.cxx_contexts, 1,
            "the .S entry must not be interned as a build context"
        );
        assert_eq!(first.cxx_excluded_assembly, 1);
        assert_eq!(first.cxx_failed_shards, 0);
        assert_eq!(first.cxx_missing_extraction_jobs, 0);

        let first_runs = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(
            first_runs.len(),
            1,
            "only the .c entry gets a run: {first_runs:#?}"
        );
        assert_eq!(first_runs[0].status, ExtractorRunStatus::Succeeded);

        let excluded = store.excluded_target_kinds(first.snapshot).unwrap();
        assert_eq!(excluded, vec![("assembly".to_owned(), 1)]);

        // Second update: no files changed at all. With the assembly entry
        // excluded rather than perpetually re-extracted and re-failing,
        // this must reach the O-1 no-change short-circuit (DEFECT-C's
        // payoff).
        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "with the assembly entry excluded at discovery, a no-change update must \
             short-circuit -- DEFECT-C"
        );
        assert_eq!(second.snapshot, first.snapshot);
    }

    /// plan/codekb.md's live extractor-version staleness fix, regression:
    /// before this fix, `codekb update`'s decide loop reused a build
    /// context's shard whenever its tracked files hashed unchanged, WITHOUT
    /// ever comparing the previous succeeded run's `extractor_version`
    /// against the currently-installed extractor's version -- so an
    /// upgraded `codekb-clang-driver` could never refresh an existing
    /// index (observed live on the Linux kernel index after the driver's
    /// emission semantics changed and its version was bumped, `codekb
    /// update` still reported "no changes detected" and reused every
    /// shard). `current_cxx_version` is injected as a plain parameter here
    /// (rather than probed from a real second driver binary) precisely so
    /// this test can exercise the invalidation deterministically -- see
    /// `run_update`'s own doc comment for why that parameter exists.
    #[test]
    fn cxx_extractor_version_change_forces_reextraction_then_short_circuits() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-extractor-version-invalidation");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        // First update: no previous snapshot exists yet, so there is
        // nothing to compare `current_cxx_version` against regardless of
        // its value -- `None` mirrors a real first run before anything is
        // even probed.
        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.cxx_contexts, 1);
        assert_eq!(first.cxx_failed_shards, 0);
        let recorded_version = succeeded_extractor_version(&store, first.snapshot);

        // Second update: nothing on disk changed, but the injected
        // "currently-installed" driver version differs from what the first
        // update recorded -- every C++ context must re-extract, never
        // reuse, and the invalidation reason must name the version change.
        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            Some("9.9.9-does-not-exist"),
            None,
        )
        .unwrap();
        assert!(
            !second.unchanged,
            "an extractor version bump must never short-circuit as unchanged"
        );
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_extracted, 1);
        assert_eq!(second.shards_reused, 0);
        let reason = second
            .invalidation_reasons
            .values()
            .next()
            .expect("the one context must carry an invalidation reason");
        assert!(
            reason.contains("extractor version changed"),
            "expected an extractor-version-changed reason, got: {reason}"
        );

        // The re-extraction still runs the SAME real driver binary, so it
        // records that driver's own real version again -- the injected
        // `current_cxx_version` only ever affects the decide-time
        // comparison, never what gets recorded as evidence.
        let second_recorded_version = succeeded_extractor_version(&store, second.snapshot);
        assert_eq!(second_recorded_version, recorded_version);

        // Third update: the injected version now matches what was just
        // recorded, and nothing else changed -- must short-circuit exactly
        // like an update with no version comparison at all would.
        let third = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            Some(second_recorded_version.as_str()),
            None,
        )
        .unwrap();
        assert!(
            third.unchanged,
            "a probed version matching what was recorded, with nothing else changed, must still \
             short-circuit"
        );
        assert_eq!(third.snapshot, second.snapshot);
    }

    /// Regression guard for [`cxx_extractor_version_change_forces_reextraction_then_short_circuits`]:
    /// the version comparison itself must not over-invalidate. A SECOND
    /// update (not merely a third, post-invalidation one) whose injected
    /// current version matches exactly what the first update recorded must
    /// still short-circuit, precisely as it did before this fix existed.
    #[test]
    fn cxx_matching_extractor_version_second_update_still_short_circuits() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-extractor-version-matching");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        let recorded_version = succeeded_extractor_version(&store, first.snapshot);

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            Some(recorded_version.as_str()),
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "a probed version matching what was recorded must not over-invalidate an otherwise \
             unchanged update"
        );
        assert_eq!(second.snapshot, first.snapshot);
    }

    #[test]
    fn cxx_extraction_happy_path_ingests_facts_and_records_a_succeeded_run() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-happy-path");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();

        assert!(!summary.cxx_extraction_skipped);
        assert_eq!(summary.cxx_failed_shards, 0);
        assert!(
            summary.cxx_facts > 0,
            "member_calls.cpp must contribute at least one fact"
        );
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let counts = store.fact_counts(summary.snapshot).unwrap();
        assert!(counts.symbols > 0);

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].extractor_name, "codekb-clang-driver");
        assert_eq!(runs[0].status, ExtractorRunStatus::Succeeded);
        assert_eq!(
            runs[0].protocol_version,
            Some(codekb_schema::PROTOCOL_VERSION)
        );
        assert!(runs[0].diagnostics.is_none());

        // Phase 5 normalization ran inside `update`: every session symbol
        // this one-TU snapshot ingested must have been grouped (no
        // duplicate stable keys within a single translation unit, so norm
        // symbol count equals session symbol count) and mapped to a norm
        // id, and the driver's own `fact_files` table must have been fully
        // accounted for by file reconciliation.
        assert_eq!(summary.norm_session_symbols, counts.symbols);
        assert_eq!(summary.norm_symbols, counts.symbols);
        assert_eq!(summary.norm_cross_context_groups, 0);
        assert_eq!(summary.norm_corroborated, 0);
        let fact_file_count = store.fact_files(summary.snapshot).unwrap().len();
        assert_eq!(
            summary
                .norm_files_matched
                .checked_add(summary.norm_files_unmatched)
                .unwrap(),
            fact_file_count
        );

        let norm_symbols = store.norm_symbols(summary.snapshot).unwrap();
        assert_eq!(norm_symbols.len(), summary.norm_symbols);
        for symbol in store.all_symbols(summary.snapshot).unwrap() {
            let norm_id = store.norm_id_of(summary.snapshot, symbol.id).unwrap();
            assert!(
                norm_id.is_some(),
                "every session symbol must be mapped to a norm id: {symbol:?}"
            );
            let members = store
                .session_symbols_of(summary.snapshot, norm_id.unwrap())
                .unwrap();
            assert!(members.contains(&symbol.id));
        }
    }

    #[test]
    fn cxx_extraction_failed_shard_does_not_fail_the_update() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-failed-shard");
        let config = config_with_broken_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();

        assert!(!summary.cxx_extraction_skipped);
        assert_eq!(summary.cxx_failed_shards, 1);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert!(
            runs[0]
                .diagnostics
                .as_deref()
                .is_some_and(|text| !text.is_empty()),
            "a failed shard must record a non-empty diagnostics summary"
        );
    }

    // --- DEFECT-D liveness regression tests (plan/codekb.md item 43): a
    // `codekb update` process was once observed busy-spinning at 100%
    // single-threaded CPU for hours, on a machine where `perf`/`ptrace` are
    // both blocked, so the spin itself could not be attributed. A code audit
    // found no spin loops (every channel/IO wait blocks; the delegated-path
    // poll loop sleeps). These two tests instead pin the *known*
    // driver-death shapes `run_update` must already survive without
    // hanging, so a future regression in either one is caught here rather
    // than rediscovered live.

    /// Writes a `codekb-clang-driver` stand-in that exits immediately with a
    /// nonzero status, without ever writing a byte of protocol output to
    /// stdout, and returns a [`DriverConfig`] pointing at it.
    ///
    /// This is deliberately different from
    /// [`config_with_broken_cxx_fixture`]: that fixture is a real driver
    /// invocation that completes its protocol session normally with
    /// `summary.failed = true`, because the *translation unit* fails to
    /// parse -- `codekb_extract_cxx::run_driver`'s `Ok` path. This fixture
    /// makes the *driver process itself* crash before ever starting a
    /// session -- `run_driver`'s `Err(ExtractCxxError::DriverExit)` path.
    /// `codekb-extract-cxx/tests/driver_integration.rs`'s
    /// `default_resource_limits_do_not_break_normal_extraction_but_a_tiny_memory_limit_fails`
    /// already exercises `DriverExit` at the `run_driver` level (via a 1-byte
    /// memory rlimit); this repository's own orchestration level
    /// (`run_update`) had no equivalent regression test before this one.
    fn instant_failure_cxx_driver_config(repo: &RepoRoot) -> DriverConfig {
        use std::os::unix::fs::PermissionsExt;

        let script = repo.path().join("fake-cxx-driver-exit1.sh");
        fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        DriverConfig::new(script)
    }

    /// A driver process that crashes outright (as opposed to completing a
    /// protocol session that merely reports a failed translation unit) is a
    /// per-shard [`codekb_extract_cxx::ExtractCxxError::DriverExit`], which
    /// [`materialize_cxx`]'s sequential pass propagates with `?` rather than
    /// recording a per-context `Failed` run and continuing -- deliberately,
    /// per [`run_cxx_driver_window`]'s own doc comment ("matching the point
    /// serial extraction would have failed at"): a driver crash is treated
    /// as a systemic failure of this update, not a per-translation-unit
    /// diagnostic. The liveness property this test actually pins is
    /// narrower than that design choice: whatever `run_update` decides to
    /// return, it must return **promptly** (this whole test easily finishes
    /// well inside the surrounding test harness's own timeout) rather than
    /// hang, and the snapshot must not be left `Active` -- i.e. a crashed
    /// driver can never look like "the update was fine".
    #[test]
    fn cxx_driver_exits_immediately_with_failure_fails_the_update_promptly() {
        let repo = temp_repo("cxx-driver-exit1");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();
        let driver = instant_failure_cxx_driver_config(&repo);

        let started = std::time::Instant::now();
        let result = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(15),
            "run_update took {elapsed:?} for a driver that exits in milliseconds"
        );
        match result {
            Err(CliError::ExtractCxx(codekb_extract_cxx::ExtractCxxError::DriverExit {
                ..
            })) => {}
            other => {
                panic!("expected Err(CliError::ExtractCxx(DriverExit {{ .. }})), got {other:?}")
            }
        }
        assert_eq!(
            store.active_snapshot().unwrap(),
            None,
            "a crashed driver must never leave a snapshot Active -- this is the repository's \
             very first update, so there was no previous active snapshot for it to fall back to"
        );
    }

    /// Writes a `codekb-clang-driver` stand-in that ignores every argument
    /// and stdin entirely and sleeps forever, first recording its own pid to
    /// `<repo>/driver.pid`, and returns a [`DriverConfig`] with a short
    /// (2s) timeout pointing at it.
    ///
    /// `exec`s straight into `sleep` rather than leaving it as a grandchild
    /// of the shell, so the fake driver has the same single-process shape
    /// as the real `codekb-clang-driver`: `Child::kill`ing the pid
    /// `run_driver` itself spawned is then guaranteed to kill the process
    /// actually sleeping, with no process-group plumbing required (and this
    /// test's "no child left running" assertion actually proves something
    /// about `run_driver`'s own kill-on-timeout path, not about `sh`/`sleep`
    /// parent-child mechanics).
    fn hanging_cxx_driver_config(repo: &RepoRoot) -> (DriverConfig, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let script = repo.path().join("fake-cxx-driver-hang.sh");
        let pidfile = repo.path().join("driver.pid");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 10000\n",
                pidfile.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        let driver = DriverConfig {
            timeout: Duration::from_secs(2),
            ..DriverConfig::new(script)
        };
        (driver, pidfile)
    }

    /// The HANG half of the DEFECT-D liveness pair: a driver that never
    /// writes a single protocol frame and never exits on its own. Pins two
    /// things at once -- `run_driver`'s wall-clock timeout actually fires
    /// (`codekb update` does not block forever on a wedged driver) and its
    /// kill-on-timeout path actually terminates the child process it spawned
    /// (no orphaned `codekb-clang-driver`-shaped process left running after
    /// `run_update` returns).
    #[test]
    fn cxx_driver_hang_is_killed_on_timeout_and_the_update_finishes_promptly() {
        let repo = temp_repo("cxx-driver-hang");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();
        let (driver, pidfile) = hanging_cxx_driver_config(&repo);

        let started = std::time::Instant::now();
        let result = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(15),
            "run_update took {elapsed:?} -- the 2s driver timeout must make it return promptly, \
             not hang for anywhere near the fake driver's sleep(10000)"
        );
        match result {
            Err(CliError::ExtractCxx(codekb_extract_cxx::ExtractCxxError::Timeout { seconds })) => {
                assert_eq!(seconds, 2);
            }
            other => panic!("expected Err(CliError::ExtractCxx(Timeout {{ .. }})), got {other:?}"),
        }

        // By the time `run_driver` returns a `Timeout` error it has already
        // called `Child::kill` followed by a blocking `Child::wait` (see
        // `driver.rs`'s `run_driver` doc comment, "Design: timeout without
        // unsound cross-thread signaling"), so the fake driver's pid must no
        // longer exist at all -- not merely be unresponsive.
        let pid_text = fs::read_to_string(&pidfile)
            .unwrap_or_else(|err| panic!("fake driver never wrote its pidfile: {err}"));
        let pid: u32 = pid_text.trim().parse().unwrap_or_else(|err| {
            panic!("fake driver wrote a non-numeric pidfile {pid_text:?}: {err}")
        });
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the timed-out fake driver process (pid {pid}) must have been killed on timeout, \
             not left running"
        );
    }

    /// DEFECT-A reproduction (plan/codekb.md item 43's incremental/reuse
    /// accounting record): a repository with ONE valid and ONE permanently
    /// broken C++ context. The first update must record one succeeded and
    /// one failed extractor run, both coverage-visible. A second,
    /// no-change update must retry the failed context (`decide_shard`'s
    /// "previous shard failed" `Extract` decision) and -- since it fails
    /// the same way again -- record its `Failed` run in the NEW snapshot
    /// too, so `store.extractor_runs(new_snapshot)` still contains both the
    /// carried-forward succeeded run and the freshly-recorded failed one.
    #[test]
    fn cxx_second_update_retries_and_still_records_a_failed_shard() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-retry-failed-shard");
        let config = config_with_many_cxx_sources(&repo, 6, Some(3));
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            3,
            None,
            None,
        )
        .unwrap();

        assert_eq!(first.cxx_failed_shards, 1);
        let first_runs = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(
            first_runs.len(),
            6,
            "first update: five succeeded + one failed run"
        );
        assert_eq!(
            first_runs
                .iter()
                .filter(|run| run.status == ExtractorRunStatus::Succeeded)
                .count(),
            5
        );
        assert_eq!(
            first_runs
                .iter()
                .filter(|run| run.status == ExtractorRunStatus::Failed)
                .count(),
            1
        );

        // Second update: no files changed at all.
        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            3,
            None,
            None,
        )
        .unwrap();

        assert!(
            !second.unchanged,
            "a repo with a permanently-failing shard must never short-circuit as unchanged"
        );
        assert_eq!(
            second.cxx_failed_shards, 1,
            "the failed context must be retried and fail again on the second update"
        );

        let second_runs = store.extractor_runs(second.snapshot).unwrap();
        assert_eq!(
            second_runs.len(),
            6,
            "the NEW snapshot must carry both the reused succeeded runs and a freshly \
             recorded failed run for the retried context -- DEFECT-A; got: {second_runs:#?}"
        );
        assert_eq!(
            second_runs
                .iter()
                .filter(|run| run.status == ExtractorRunStatus::Succeeded)
                .count(),
            5
        );
        assert_eq!(
            second_runs
                .iter()
                .filter(|run| run.status == ExtractorRunStatus::Failed)
                .count(),
            1,
            "the failed context's retry must record a Failed run in the new snapshot -- DEFECT-A"
        );
    }

    /// Fix 2 regression test (plan/codekb.md item 43 DEFECT-A's visibility
    /// invariant, defense in depth): construct a build context that was
    /// planned for extraction (`ShardDecision::Extract`) but for which no
    /// run was ever recorded -- simulating an extraction-job construction
    /// step that produced no job for it, the mechanism Fix 1's discovery
    /// exclusion prevents for assembly sources specifically, but which this
    /// invariant must catch regardless of cause. Directly exercises
    /// [`ensure_cxx_extraction_visibility`] at unit level (bypassing
    /// `decide_cxx`/`materialize_cxx`'s driver plumbing entirely, since
    /// Fix 1 makes the assembly case itself unreachable through the normal
    /// update path): the missing run must be synthesized as `Failed` with a
    /// non-empty diagnostic, not silently left absent.
    #[test]
    fn ensure_cxx_extraction_visibility_records_a_failed_run_for_a_planned_context_with_no_job() {
        let repo = temp_repo("cxx-visibility-invariant");
        let store = Store::open(&repo.db_path()).unwrap();
        let snapshot = store
            .create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))
            .unwrap();
        store
            .advance_snapshot(snapshot, SnapshotState::Extracting)
            .unwrap();

        let build_context = store
            .intern_build_context(snapshot, Language::Cxx, "fake-identity-hash", "{}")
            .unwrap();
        let entries = vec![CxxDecisionEntry {
            build_context,
            decision: incremental::ShardDecision::Extract {
                reason: "new context".to_owned(),
            },
            source: PathBuf::from("compile_commands.json"),
        }];

        // Deliberately never call `store.record_extractor_run` for
        // `build_context` here: this is exactly the gap the invariant must
        // catch -- a planned-for-extraction context with no run of any
        // kind.
        let mut summary = new_update_summary(snapshot);
        ensure_cxx_extraction_visibility(&store, snapshot, &entries, true, &mut summary).unwrap();

        assert_eq!(summary.cxx_missing_extraction_jobs, 1);
        assert_eq!(summary.cxx_extraction_unavailable_contexts, 0);
        let runs = store.extractor_runs(snapshot).unwrap();
        assert_eq!(runs.len(), 1, "a synthetic run must be recorded: {runs:#?}");
        assert_eq!(runs[0].build_context, Some(build_context));
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert!(
            runs[0]
                .diagnostics
                .as_deref()
                .is_some_and(|text| !text.is_empty()),
            "the synthesized run must carry a non-empty diagnostic explaining the gap"
        );

        // A second pass over the same entries must not double-record: the
        // gap is now visible, so it is a no-op from here on.
        let mut summary_again = new_update_summary(snapshot);
        ensure_cxx_extraction_visibility(&store, snapshot, &entries, true, &mut summary_again)
            .unwrap();
        assert_eq!(summary_again.cxx_missing_extraction_jobs, 0);
        assert_eq!(store.extractor_runs(snapshot).unwrap().len(), 1);
    }

    /// Rust mirror of
    /// `ensure_cxx_extraction_visibility_records_a_failed_run_for_a_planned_context_with_no_job`:
    /// construct a Rust build context that was planned for extraction
    /// (`ShardDecision::Extract`) but for which no run was ever recorded --
    /// simulating an extraction-job construction step that produced no job
    /// for it. Directly exercises [`ensure_rust_extraction_visibility`] at
    /// unit level (bypassing `decide_rust`/`materialize_rust`'s worker
    /// plumbing entirely): the missing run must be synthesized as `Failed`
    /// with a non-empty diagnostic, not silently left absent.
    #[test]
    fn ensure_rust_extraction_visibility_records_a_failed_run_for_a_planned_context_with_no_job() {
        let repo = temp_repo("rust-visibility-invariant");
        let store = Store::open(&repo.db_path()).unwrap();
        let snapshot = store
            .create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))
            .unwrap();
        store
            .advance_snapshot(snapshot, SnapshotState::Extracting)
            .unwrap();

        let build_context = store
            .intern_build_context(snapshot, Language::Rust, "fake-identity-hash", "{}")
            .unwrap();
        let entries = vec![RustDecisionEntry {
            build_context,
            decision: incremental::ShardDecision::Extract {
                reason: "new context".to_owned(),
            },
        }];

        // Deliberately never call `store.record_extractor_run` for
        // `build_context` here: this is exactly the gap the invariant must
        // catch -- a planned-for-extraction context with no run of any
        // kind.
        let mut summary = new_update_summary(snapshot);
        ensure_rust_extraction_visibility(&store, snapshot, &entries, true, &mut summary).unwrap();

        assert_eq!(summary.rust_missing_extraction_jobs, 1);
        assert_eq!(summary.rust_extraction_unavailable_contexts, 0);
        let runs = store.extractor_runs(snapshot).unwrap();
        assert_eq!(runs.len(), 1, "a synthetic run must be recorded: {runs:#?}");
        assert_eq!(runs[0].build_context, Some(build_context));
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert!(
            runs[0]
                .diagnostics
                .as_deref()
                .is_some_and(|text| !text.is_empty()),
            "the synthesized run must carry a non-empty diagnostic explaining the gap"
        );

        // A second pass over the same entries must not double-record: the
        // gap is now visible, so it is a no-op from here on.
        let mut summary_again = new_update_summary(snapshot);
        ensure_rust_extraction_visibility(&store, snapshot, &entries, true, &mut summary_again)
            .unwrap();
        assert_eq!(summary_again.rust_missing_extraction_jobs, 0);
        assert_eq!(store.extractor_runs(snapshot).unwrap().len(), 1);
    }

    /// plan/codekb.md's "register empty shards" fix, end to end through the
    /// real driver: a `Succeeded` extraction of a literally empty `.cpp`
    /// registers an empty shard, so a second, unmodified `codekb update`
    /// reuses it (and, since it is the repository's only context, the
    /// whole update short-circuits as unchanged) instead of re-extracting
    /// forever. Before this fix, `has_registered_shard` stayed `false`
    /// after the first update, `find_reusable_shard`'s defensive downgrade
    /// forced `Extract` again on the second, and the no-change
    /// short-circuit could never trigger.
    #[test]
    fn cxx_empty_source_file_reuses_instead_of_flapping_on_the_second_update() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-empty-source-reuse");
        let config = config_with_empty_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.unchanged);
        assert_eq!(first.cxx_failed_shards, 0);
        assert_eq!(first.shards_extracted, 1);
        let runs = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, ExtractorRunStatus::Succeeded);
        let counts = store.fact_counts(first.snapshot).unwrap();
        assert_eq!(
            counts.symbols, 0,
            "an empty source file contributes no facts"
        );

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "an unmodified empty-source-file repository must short-circuit on the second \
             update instead of re-extracting"
        );
        assert_eq!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_reused, 1);
        assert_eq!(second.shards_extracted, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));
    }

    /// plan/codekb.md item 43's defect-resolution record: an `Extract`-
    /// decided C++ build context whose driver is unavailable must no longer
    /// vanish from the update with no trace. Renamed and updated from the
    /// prior contract (`cxx_extraction_absent_driver_is_skipped_not_fatal`),
    /// which asserted `runs.is_empty()` here -- that quiet-skip behavior
    /// was exactly the defect: this repository has one `Extract`-decided
    /// C++ context, so the update must now still complete, but must record
    /// a synthetic `Failed` run for it (coverage-visible, and retried on the
    /// next update) instead of leaving it with no run at all.
    #[test]
    fn cxx_extraction_absent_driver_records_a_failed_run_for_each_planned_context() {
        // No `DriverConfig` is even constructed here: `run_update` takes
        // `cxx_driver: Option<&DriverConfig>` directly (rather than
        // resolving it from `$CODEKB_CLANG_DRIVER`/the default build
        // location itself), so the driver-absent path is exercised simply
        // by passing `None` -- no process environment to fight with.
        let repo = temp_repo("cxx-driver-absent");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert!(summary.cxx_extraction_skipped);
        assert_eq!(summary.cxx_facts, 0);
        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        assert_eq!(
            summary.cxx_extraction_unavailable_contexts, 1,
            "the one Extract-decided context must be counted as unavailable, not silently \
             dropped"
        );
        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "a Failed run must be recorded for the context needing extraction: {runs:#?}"
        );
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert_eq!(
            runs[0].diagnostics.as_deref(),
            Some("codekb-clang-driver not found; extraction required but unavailable")
        );

        // The summary line escalates from a soft skip notice to a WARNING
        // naming how many contexts could not be extracted.
        let rendered = render_summary(&config, &summary).unwrap();
        assert!(
            rendered.contains("WARNING: 1 C++ build context(s) needed extraction"),
            "rendered summary: {rendered}"
        );
    }

    /// plan/codekb.md item 43's defect-resolution record, end to end across
    /// two real updates: a context successfully extracted once, then edited
    /// while the driver becomes unavailable, must not silently fall back to
    /// reuse-only with no trace. Before the fix, the second update recorded
    /// no extractor run at all for this context, so it stayed in a
    /// "previous shard failed"-style limbo across every subsequent update
    /// with nothing in `codekb query`'s coverage or the update summary
    /// pointing at it -- exactly the live Linux-kernel-repo symptom the
    /// defect-resolution record describes.
    #[test]
    fn cxx_driver_missing_on_second_update_after_edit_records_failed_run_with_warning() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-driver-missing-after-edit");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        // First update, with the driver present: succeeds normally.
        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.cxx_extraction_skipped);
        assert_eq!(first.cxx_extraction_unavailable_contexts, 0);
        let first_runs = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(first_runs.len(), 1);
        assert_eq!(first_runs[0].status, ExtractorRunStatus::Succeeded);

        // Touch the source so the second update's incremental decision
        // needs `Extract`, not `Reuse` -- then run it with no driver
        // configured at all (unlike `$CODEKB_CLANG_DRIVER` pointing at a
        // nonexistent path, `run_update` takes `cxx_driver: Option<&
        // DriverConfig>` directly, so passing `None` exercises the
        // driver-absent path with no process environment to fight with,
        // exactly as `cxx_extraction_absent_driver_records_a_failed_run_for_each_planned_context`
        // does for a first update).
        fs::write(
            repo.path().join("src/dummy.cpp"),
            "int main() { return 1; }\n",
        )
        .unwrap();

        let second = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert!(second.cxx_extraction_skipped);
        assert_eq!(
            second.cxx_extraction_unavailable_contexts, 1,
            "the edited context needed extraction and must be counted, not silently skipped"
        );
        assert_eq!(store.active_snapshot().unwrap(), Some(second.snapshot));

        let runs = store.extractor_runs(second.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "a Failed run must be recorded for the context needing extraction: {runs:#?}"
        );
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert_eq!(
            runs[0].diagnostics.as_deref(),
            Some("codekb-clang-driver not found; extraction required but unavailable")
        );

        // Coverage-style failed accounting sees it: `codekb_query::service`'s
        // `compute_coverage` counts exactly this shape (a build context with
        // a `Failed` run and no `Succeeded` run) as `failed_contexts`, the
        // same condition asserted here directly against the store.
        let contexts = store.build_contexts(second.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            runs[0].build_context,
            Some(contexts[0].0),
            "the failed run must be recorded against the one build context this snapshot has"
        );

        // The summary carries the WARNING, not the old soft "skipped ...
        // optional" wording.
        let rendered = render_summary(&config, &second).unwrap();
        assert!(
            rendered.contains("WARNING: 1 C++ build context(s) needed extraction"),
            "rendered summary: {rendered}"
        );
        assert!(
            !rendered.contains("optional until the driver is packaged"),
            "rendered summary: {rendered}"
        );
    }

    // --- Parallel C++ extraction (plan/codekb.md item 5's "parallel
    // extraction" lever, `--jobs`) ---

    /// Writes `n` standalone `.cpp` sources under `repo` (`src/shard_0.cpp`
    /// .. `src/shard_{n-1}.cpp`), each defining a distinct pair of functions
    /// so every shard contributes symbols/relations no other shard does,
    /// and returns their repo-relative paths in the order they were
    /// written -- the same order [`write_compile_commands`] then lists them
    /// in, matching `decide_cxx`'s decision order for a single database.
    ///
    /// When `broken_index` is `Some(i)`, source `i` is a deliberate syntax
    /// error (mirroring [`config_with_broken_cxx_fixture`]) instead of
    /// valid C++: its driver invocation completes a protocol session with
    /// `summary.failed = true` rather than failing to spawn or run at all,
    /// letting a test mix a failing shard in among parallel successes.
    fn write_n_cxx_sources(repo: &RepoRoot, n: usize, broken_index: Option<usize>) -> Vec<String> {
        let mut sources = Vec::with_capacity(n);
        for index in 0..n {
            let rel = format!("src/shard_{index}.cpp");
            let abs = repo.path().join(&rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            let contents = if broken_index == Some(index) {
                "int broken( {\n".to_owned()
            } else {
                format!(
                    "int helper_{index}() {{ return {index}; }}\n\
                     int compute_{index}() {{ return helper_{index}(); }}\n"
                )
            };
            fs::write(&abs, contents).unwrap();
            sources.push(rel);
        }
        sources
    }

    /// Writes `n` sources ([`write_n_cxx_sources`]) plus the
    /// `compile_commands.json` chaining all of them
    /// ([`write_compile_commands`]), and returns a `Config` pointing at it
    /// with Rust disabled.
    fn config_with_many_cxx_sources(
        repo: &RepoRoot,
        n: usize,
        broken_index: Option<usize>,
    ) -> Config {
        let sources = write_n_cxx_sources(repo, n, broken_index);
        let source_refs: Vec<&str> = sources.iter().map(String::as_str).collect();
        write_compile_commands(repo, &source_refs);
        config_with_cxx_compile_commands()
    }

    /// Sorts `items` by `id` -- the same defensive canonical ordering
    /// `tests/determinism.rs`'s `sorted_by` applies before comparing two
    /// independently built fact vectors, duplicated here (rather than
    /// shared) since this module's own test helpers are already
    /// `#[cfg(test)]`-private and not reachable from an integration test
    /// crate.
    fn sorted_by_id<T, K: Ord, F: Fn(&T) -> K>(mut items: Vec<T>, key: F) -> Vec<T> {
        items.sort_by_key(key);
        items
    }

    /// Runs [`run_update`] with `jobs` C++ extraction workers and returns
    /// the resulting `(Store, UpdateSummary)`, over a fresh repository
    /// vendoring `n` standalone sources ([`config_with_many_cxx_sources`]),
    /// `broken_index` of which (if any) is a deliberate syntax error.
    fn run_cxx_update_with_jobs(
        tag: &str,
        n: usize,
        broken_index: Option<usize>,
        jobs: usize,
    ) -> (Store, UpdateSummary) {
        let driver = real_cxx_driver_config();
        let repo = temp_repo(tag);
        let config = config_with_many_cxx_sources(&repo, n, broken_index);
        let store = Store::open(&repo.db_path()).unwrap();
        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            jobs,
            None,
            None,
        )
        .unwrap();
        (store, summary)
    }

    /// Asserts every fact table `left`/`right` hold for their respective
    /// snapshots is byte-for-byte identical -- the same comparison
    /// `tests/determinism.rs`'s full-rebuild determinism gate makes, reused
    /// here to check the *other* invariant this project's `--jobs` lever
    /// must never break: fact-id assignment must be independent of how many
    /// worker threads ran the C++ drivers that produced those facts (plan
    /// item 5's "parallel extraction" lever, `plan/codekb.md` item 21's
    /// registration-order determinism).
    fn assert_fact_tables_identical(
        left: &Store,
        left_snapshot: SnapshotId,
        right: &Store,
        right_snapshot: SnapshotId,
    ) {
        assert_eq!(
            left.fact_counts(left_snapshot).unwrap(),
            right.fact_counts(right_snapshot).unwrap(),
            "fact counts must match regardless of --jobs"
        );

        let symbols_left = sorted_by_id(left.all_symbols(left_snapshot).unwrap(), |s| s.id);
        let symbols_right = sorted_by_id(right.all_symbols(right_snapshot).unwrap(), |s| s.id);
        assert_eq!(
            symbols_left, symbols_right,
            "symbols must be byte-identical regardless of --jobs"
        );

        // `relations`/`call_targets` are already returned in a fully
        // deterministic order by the store's own `ORDER BY` clauses over
        // their (unique) composite primary keys (mirrors
        // `tests/determinism.rs`).
        assert_eq!(
            left.all_relations(left_snapshot).unwrap(),
            right.all_relations(right_snapshot).unwrap(),
            "relations must be byte-identical regardless of --jobs"
        );

        let call_sites_left = sorted_by_id(left.all_call_sites(left_snapshot).unwrap(), |c| c.id);
        let call_sites_right =
            sorted_by_id(right.all_call_sites(right_snapshot).unwrap(), |c| c.id);
        assert_eq!(
            call_sites_left, call_sites_right,
            "call sites must be byte-identical regardless of --jobs"
        );

        assert_eq!(
            left.all_call_targets(left_snapshot).unwrap(),
            right.all_call_targets(right_snapshot).unwrap(),
            "call targets must be byte-identical regardless of --jobs"
        );

        let evidence_left = sorted_by_id(left.all_evidence(left_snapshot).unwrap(), |e| e.id);
        let evidence_right = sorted_by_id(right.all_evidence(right_snapshot).unwrap(), |e| e.id);
        assert_eq!(
            evidence_left, evidence_right,
            "evidence (including extractor_version strings) must be byte-identical \
             regardless of --jobs"
        );
    }

    #[test]
    fn cxx_parallel_extraction_matches_serial_byte_for_byte() {
        // 6 independent translation units, `--jobs 1` (fully serial) vs.
        // `--jobs 4` (two windows of `[4, 2]`): the invariant this task
        // exists to protect is that fact-id assignment never depends on how
        // many driver processes ran concurrently, only on the per-context
        // decision order `decide_cxx` produced -- which is identical here,
        // since both runs vendor byte-identical sources into their own
        // fresh repository.
        let (store_serial, summary_serial) =
            run_cxx_update_with_jobs("cxx-parallel-serial", 6, None, 1);
        let (store_parallel, summary_parallel) =
            run_cxx_update_with_jobs("cxx-parallel-jobs4", 6, None, 4);

        assert_eq!(summary_serial.cxx_failed_shards, 0);
        assert_eq!(summary_parallel.cxx_failed_shards, 0);
        assert_eq!(summary_serial.cxx_facts, summary_parallel.cxx_facts);
        assert!(summary_serial.cxx_facts > 0);
        assert_eq!(summary_serial.cxx_extraction_jobs, 1);
        assert_eq!(summary_parallel.cxx_extraction_jobs, 4);

        assert_fact_tables_identical(
            &store_serial,
            summary_serial.snapshot,
            &store_parallel,
            summary_parallel.snapshot,
        );
    }

    #[test]
    fn cxx_parallel_extraction_running_jobs4_twice_is_deterministic() {
        // The same `--jobs 4` update, run twice over independently vendored
        // (but byte-identical) repositories, must produce byte-identical
        // facts -- parallel extraction must not introduce its own
        // nondeterminism (thread scheduling, window completion order) on
        // top of matching the serial baseline the previous test checks.
        let (store_first, summary_first) =
            run_cxx_update_with_jobs("cxx-parallel-jobs4-det-a", 6, None, 4);
        let (store_second, summary_second) =
            run_cxx_update_with_jobs("cxx-parallel-jobs4-det-b", 6, None, 4);

        assert!(summary_first.cxx_facts > 0);
        assert_eq!(summary_first.cxx_facts, summary_second.cxx_facts);
        assert_fact_tables_identical(
            &store_first,
            summary_first.snapshot,
            &store_second,
            summary_second.snapshot,
        );
    }

    #[test]
    fn cxx_parallel_extraction_window_wrap_extracts_every_shard() {
        // 7 translation units with `--jobs 2` needs four windows
        // (`[2, 2, 2, 1]`): the last window is smaller than `jobs`, and the
        // decision list itself does not divide evenly by the window size,
        // exercising `materialize_cxx`'s `extract_indices.chunks(window_size)`
        // wrap.
        let (store, summary) = run_cxx_update_with_jobs("cxx-parallel-window-wrap", 7, None, 2);

        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(summary.cxx_extraction_jobs, 2);
        assert_eq!(summary.shards_extracted, 7);
        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            7,
            "every shard across every window must have run and recorded an extractor run"
        );
        assert!(
            runs.iter()
                .all(|run| run.status == ExtractorRunStatus::Succeeded)
        );

        // Every shard's distinct symbol pair must be present -- confirming
        // no shard was silently dropped or overwritten across window
        // boundaries.
        let symbol_names: HashSet<String> = store
            .all_symbols(summary.snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.qualified_name)
            .collect();
        for index in 0..7 {
            assert!(
                symbol_names.contains(&format!("helper_{index}")),
                "helper_{index} must be present: {symbol_names:?}"
            );
            assert!(
                symbol_names.contains(&format!("compute_{index}")),
                "compute_{index} must be present: {symbol_names:?}"
            );
        }
    }

    #[test]
    fn cxx_parallel_extraction_with_a_failing_shard_preserves_accounting_and_ordering() {
        // 6 translation units, `--jobs 3` (two windows of 3), with shard 3
        // (inside the first window, alongside two successes) a deliberate
        // syntax error. The failure must be recorded as a failed extractor
        // run -- not a `run_update` error -- and every other shard's facts
        // must still be ingested, matching serial extraction's
        // one-bad-translation-unit-does-not-take-down-the-update contract
        // (`materialize_cxx`'s doc comment) even though the failing shard's
        // driver ran concurrently with two succeeding ones.
        let (store, summary) =
            run_cxx_update_with_jobs("cxx-parallel-failing-shard", 6, Some(3), 3);

        assert_eq!(summary.cxx_extraction_jobs, 3);
        assert_eq!(summary.cxx_failed_shards, 1);
        assert_eq!(summary.shards_extracted, 6);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(runs.len(), 6);
        let failed = runs
            .iter()
            .filter(|run| run.status == ExtractorRunStatus::Failed)
            .count();
        assert_eq!(failed, 1);
        let succeeded = runs
            .iter()
            .filter(|run| run.status == ExtractorRunStatus::Succeeded)
            .count();
        assert_eq!(succeeded, 5);

        // The five successful shards' symbols must all be present -- the
        // one failure did not poison or block ingestion of its
        // concurrently-run window-mates or any later window.
        let symbol_names: HashSet<String> = store
            .all_symbols(summary.snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.qualified_name)
            .collect();
        for index in 0..6 {
            if index == 3 {
                continue;
            }
            assert!(
                symbol_names.contains(&format!("helper_{index}")),
                "helper_{index} must be present: {symbol_names:?}"
            );
        }
    }

    #[test]
    fn cxx_parallel_extraction_buffers_at_most_one_window() {
        // Per-header-dedup plan, Stage 0: `materialize_cxx` used to run
        // *every* window's driver invocations to completion before ingesting
        // any of them, buffering every `Extract`-decided context's full
        // `CxxExtraction` in memory at once -- the proximate cause of a
        // 54 GB RSS orchestrator OOM-killed while indexing the Linux kernel
        // (3,089 translation units, each with ~10^5 symbols). 9 translation
        // units with `--jobs 2` needs 5 windows (`[2, 2, 2, 2, 1]`), well
        // over the ">= 3 windows' worth" this test exists to exercise.
        //
        // `CXX_PIPELINE_MAX_PENDING_LEN` is `CxxExtractionPipeline`'s
        // test-only high-water mark of how many completed-but-not-yet-
        // ingested `Extract` results were ever buffered at once (its own doc
        // comment): this run's own materialize pass runs entirely on this
        // test's thread, so reading it immediately after `run_update`
        // returns observes exactly this run's peak, uncontaminated by any
        // other concurrently-running test.
        CXX_PIPELINE_MAX_PENDING_LEN.with(|watermark| watermark.set(0));

        let (store, summary) = run_cxx_update_with_jobs("cxx-parallel-memory-shape", 9, None, 2);

        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(summary.shards_extracted, 9);
        assert_eq!(
            store.extractor_runs(summary.snapshot).unwrap().len(),
            9,
            "every shard across every one of the 5 windows must have run"
        );

        let peak_pending = CXX_PIPELINE_MAX_PENDING_LEN.with(std::cell::Cell::get);
        assert!(
            peak_pending >= 1,
            "the probe itself must have observed at least one window's results \
             (peak_pending = {peak_pending}); a 0 here would mean the pipeline was never \
             exercised, not that it stayed empty"
        );
        assert!(
            peak_pending <= 2,
            "at most one window's worth of Extract results (--jobs 2 here) should ever be \
             buffered at once, not the whole 9-shard run's worth: peak_pending = {peak_pending}"
        );
    }

    // --- Rust semantic extraction wiring (plan/codekb.md Phase 4/6) ---

    /// Writes a small vendored Cargo lib project (no dependencies, so
    /// `cargo metadata` never touches the network) under `repo`, and
    /// returns a `Config` pointing `rust.workspace_root` at it with C++ and
    /// SCIP disabled.
    fn config_with_rust_fixture(repo: &RepoRoot) -> Config {
        let crate_dir = repo.path().join("rustproj");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"rustproj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("src").join("lib.rs"),
            "pub fn f() -> i32 { g() }\npub fn g() -> i32 { 1 }\n",
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                enabled: true,
                workspace_root: PathBuf::from("rustproj"),
                run_build_scripts: false,
                contexts: Vec::new(),
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// Invokes `cargo build -p codekb-ra-worker`, panicking if it fails.
    /// Called through a shared `Once` so concurrently running tests share
    /// one build rather than racing to build it multiple times. Mirrors
    /// `build_cxx_driver_once` above; `codekb-ra-worker` is an ordinary
    /// workspace binary (plain `cargo build`, not
    /// `tools/build-clang-driver.sh`'s `CMake` invocation).
    fn build_ra_worker_once(release: bool, target_dir: &std::path::Path) {
        static BUILD_ONCE: std::sync::Once = std::sync::Once::new();
        BUILD_ONCE.call_once(|| {
            let mut command = std::process::Command::new("cargo");
            command
                .args(["build", "-p", "codekb-ra-worker", "--target-dir"])
                .arg(target_dir);
            if release {
                command.arg("--release");
            }
            let status = command.status().unwrap_or_else(|err| {
                panic!("failed to spawn cargo build -p codekb-ra-worker: {err}")
            });
            assert!(
                status.success(),
                "cargo build -p codekb-ra-worker exited with {status}"
            );
        });
    }

    /// Serializes tests that touch `CODEKB_RA_WORKER`: `std::env::var` is
    /// process-global state, so parallel tests mutating it would race
    /// (mirrors `codekb_extract_rust::config`'s own private `env_lock`,
    /// which this crate cannot reach into).
    fn ra_worker_env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// The `codekb-ra-worker` binary a sibling `cargo build` places next to
    /// this test binary's own `target/{debug,release}/` directory, building
    /// it first (via [`build_ra_worker_once`]) if it is not already there.
    ///
    /// Passes `--target-dir` explicitly (derived from this test binary's own
    /// `current_exe()`, rather than leaving it to `cargo build`'s ambient
    /// default) so the built binary lands exactly where this function looks
    /// for it even when the outer test run itself used a non-default target
    /// directory -- `cargo llvm-cov` runs tests under `target/llvm-cov-
    /// target/`, and without this, the sibling `cargo build` would place the
    /// binary under the workspace's plain `target/` instead, and this
    /// function would report it missing.
    fn built_ra_worker_binary() -> PathBuf {
        let current_exe = std::env::current_exe().unwrap();
        let profile_dir = current_exe
            .parent() // target/{debug,release}/deps
            .unwrap()
            .parent() // target/{debug,release}
            .unwrap()
            .to_path_buf();
        let target_dir = profile_dir
            .parent() // target/ (or the active --target-dir root)
            .unwrap()
            .to_path_buf();
        let release = profile_dir.file_name().and_then(|name| name.to_str()) == Some("release");
        let candidate = profile_dir.join("codekb-ra-worker");
        if !candidate.is_file() {
            build_ra_worker_once(release, &target_dir);
        }
        assert!(
            candidate.is_file(),
            "codekb-ra-worker not found at {} after cargo build -p codekb-ra-worker",
            candidate.display()
        );
        candidate
    }

    /// Resolves an [`RaWorkerConfig`] for the real `codekb-ra-worker`,
    /// building it first if needed (see [`built_ra_worker_binary`]).
    ///
    /// `env!("CARGO_BIN_EXE_codekb-ra-worker")` is not usable here -- that
    /// macro only resolves binaries within the *same* Cargo package as the
    /// test, and `codekb-ra-worker` is a separate package (its own
    /// `tests/integration.rs` uses that macro for itself). Instead this
    /// computes the sibling-build path directly and confirms
    /// `codekb_extract_rust::locate_worker` actually finds it there via
    /// `$CODEKB_RA_WORKER`, mutating the environment only inside
    /// [`ra_worker_env_lock`]'s guard and only for the duration of that one
    /// lookup.
    #[allow(
        unsafe_code,
        reason = "test code: std::env::set_var/remove_var are unsafe in edition 2024; \
                  guarded by ra_worker_env_lock() against concurrent mutation from other tests"
    )]
    fn real_ra_worker_config() -> RaWorkerConfig {
        let candidate = built_ra_worker_binary();
        let binary = {
            let _guard = ra_worker_env_lock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: not FFI; guarded by `ra_worker_env_lock` against
            // concurrent mutation from other tests in this process.
            unsafe {
                std::env::set_var(codekb_extract_rust::WORKER_ENV_VAR, &candidate);
            }
            let found = codekb_extract_rust::locate_worker(None);
            // SAFETY: see above.
            unsafe {
                std::env::remove_var(codekb_extract_rust::WORKER_ENV_VAR);
            }
            found.unwrap_or_else(|| {
                panic!(
                    "locate_worker(None) should find {} via CODEKB_RA_WORKER",
                    candidate.display()
                )
            })
        };
        RaWorkerConfig::new(binary)
    }

    #[test]
    fn rust_extraction_happy_path_ingests_facts_and_records_a_succeeded_run() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-happy-path");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();

        assert!(!summary.rust_extraction_skipped);
        assert_eq!(summary.rust_failed_shards, 0);
        assert!(
            summary.rust_facts > 0,
            "rustproj must contribute at least one fact"
        );
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let counts = store.fact_counts(summary.snapshot).unwrap();
        assert!(counts.symbols > 0);

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].extractor_name, "codekb-ra-worker");
        assert_eq!(runs[0].status, ExtractorRunStatus::Succeeded);
        assert_eq!(
            runs[0].protocol_version,
            Some(codekb_schema::PROTOCOL_VERSION)
        );
        // A Rust shard's diagnostics are always recorded now (even on
        // success), so `active_cfgs` -- the cfg atoms rust-analyzer
        // actually applied -- is never lost.
        let diagnostics = runs[0]
            .diagnostics
            .as_deref()
            .expect("a Rust extractor run always carries diagnostics now");
        assert!(
            diagnostics.contains("active_cfgs"),
            "diagnostics: {diagnostics}"
        );
    }

    /// Rust mirror of plan/codekb.md item 43's C++ defect-resolution record:
    /// an `Extract`-decided Rust build context whose worker is unavailable
    /// must no longer vanish from the update with no trace. Renamed and
    /// updated from the prior contract
    /// (`rust_extraction_absent_worker_is_skipped_not_fatal`), which
    /// asserted `runs.is_empty()` here -- that quiet-skip behavior was
    /// exactly the defect, unaddressed on the Rust side while
    /// `ensure_cxx_extraction_visibility` closed it for C++: this repository
    /// has one `Extract`-decided Rust context, so the update must now still
    /// complete, but must record a synthetic `Failed` run for it
    /// (coverage-visible, and retried on the next update) instead of leaving
    /// it with no run at all.
    ///
    /// Before this fix, this test's old body asserted
    /// `assert!(runs.is_empty(), ...)`, which is exactly what a pre-fix
    /// `materialize_rust` (calling no `ensure_rust_extraction_visibility`)
    /// still produces -- this new body would fail against that old code with
    /// `assertion failed: runs.is_empty()` (the run is now non-empty) and
    /// then, after fixing that assertion, with
    /// `assertion `left == right` failed` on
    /// `summary.rust_extraction_unavailable_contexts` (old code never
    /// populates that field, so it stays `0`).
    #[test]
    fn rust_extraction_absent_worker_records_a_failed_run_for_each_planned_context() {
        // No `RaWorkerConfig` is even constructed here: `run_update` takes
        // `ra_worker: Option<&RaWorkerConfig>` directly, so the
        // worker-absent path is exercised simply by passing `None` -- no
        // process environment to fight with (mirrors
        // `cxx_extraction_absent_driver_records_a_failed_run_for_each_planned_context`
        // above).
        let repo = temp_repo("rust-worker-absent");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert!(summary.rust_extraction_skipped);
        assert_eq!(summary.rust_facts, 0);
        assert_eq!(summary.rust_failed_shards, 0);
        assert_eq!(summary.rust_contexts, 1);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        assert_eq!(
            summary.rust_extraction_unavailable_contexts, 1,
            "the one Extract-decided context must be counted as unavailable, not silently \
             dropped"
        );
        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "a Failed run must be recorded for the context needing extraction: {runs:#?}"
        );
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert_eq!(
            runs[0].diagnostics.as_deref(),
            Some("codekb-ra-worker not found; extraction required but unavailable")
        );

        // The summary line escalates from a soft skip notice to a WARNING
        // naming how many contexts could not be extracted.
        let rendered = render_summary(&config, &summary).unwrap();
        assert!(
            rendered.contains("WARNING: 1 Rust build context(s) needed extraction"),
            "rendered summary: {rendered}"
        );
    }

    /// Rust mirror of
    /// `cxx_driver_missing_on_second_update_after_edit_records_failed_run_with_warning`,
    /// end to end across two real updates: a context successfully extracted
    /// once, then edited while the worker becomes unavailable, must not
    /// silently fall back to reuse-only with no trace. Before the fix, the
    /// second update recorded no extractor run at all for this context, so
    /// it stayed in a "previous shard failed"-style limbo across every
    /// subsequent update with nothing in `codekb query`'s coverage or the
    /// update summary pointing at it.
    #[test]
    fn rust_worker_missing_on_second_update_after_edit_records_failed_run_with_warning() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-worker-missing-after-edit");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        // First update, with the worker present: succeeds normally.
        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.rust_extraction_skipped);
        assert_eq!(first.rust_extraction_unavailable_contexts, 0);
        let first_runs = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(first_runs.len(), 1);
        assert_eq!(first_runs[0].status, ExtractorRunStatus::Succeeded);

        // Touch the source so the second update's incremental decision needs
        // `Extract`, not `Reuse` -- then run it with no worker configured at
        // all (mirrors the C++-side test above: `run_update` takes
        // `ra_worker: Option<&RaWorkerConfig>` directly, so passing `None`
        // exercises the worker-absent path with no process environment to
        // fight with).
        fs::write(
            repo.path().join("rustproj").join("src").join("lib.rs"),
            "pub fn f() -> i32 { g() }\npub fn g() -> i32 { 2 }\n",
        )
        .unwrap();

        let second = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();

        assert!(second.rust_extraction_skipped);
        assert_eq!(
            second.rust_extraction_unavailable_contexts, 1,
            "the edited context needed extraction and must be counted, not silently skipped"
        );
        assert_eq!(store.active_snapshot().unwrap(), Some(second.snapshot));

        let runs = store.extractor_runs(second.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            1,
            "a Failed run must be recorded for the context needing extraction: {runs:#?}"
        );
        assert_eq!(runs[0].status, ExtractorRunStatus::Failed);
        assert_eq!(
            runs[0].diagnostics.as_deref(),
            Some("codekb-ra-worker not found; extraction required but unavailable")
        );

        let rendered = render_summary(&config, &second).unwrap();
        assert!(
            rendered.contains("WARNING: 1 Rust build context(s) needed extraction"),
            "rendered summary: {rendered}"
        );
    }

    // --- Rust batch-group parallel extraction (plan/codekb.md item O-C:
    // "parallelize Rust extraction across batch groups, mirroring the
    // established C++ pattern") ---

    /// Writes a small vendored Cargo lib project (no dependencies) under
    /// `repo` with a `[features]` table providing `f0..f{n-1}`, one
    /// `#[cfg(feature = "fK")]`-gated function `only_fK` per feature, and
    /// returns a `Config` with `n` `[[rust.contexts]]` specs -- each
    /// activating exactly one of those features, generalizing
    /// `tests/rust_contexts_golden.rs`'s two-spec `"alt"`-feature fixture to
    /// `n` specs.
    ///
    /// Every spec shares identical `no_default_features`/`target`/`packages`
    /// values, so [`RustBatchGroupKey`] separates them purely by
    /// `context_spec_name` -- `decide_rust`/`materialize_rust` produce `n`
    /// build contexts, each its own batch group (one `codekb-ra-worker`
    /// process, one workspace load), rather than `n` contexts sharing one
    /// group the way [`config_with_rust_fixture_two_targets`]'s lib+bin pair
    /// does. Each group's own `only_fK` symbol is only present in that
    /// group's facts, so a test can confirm no group's shard was silently
    /// dropped, overwritten, or run under another group's configuration.
    fn config_with_rust_fixture_n_groups(repo: &RepoRoot, n: usize) -> Config {
        let crate_dir = repo.path().join("rustproj");
        fs::create_dir_all(crate_dir.join("src")).unwrap();

        let mut cargo_toml = String::from(
            "[package]\nname = \"rustproj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [features]\n",
        );
        let mut lib_rs = String::from("pub fn f() -> i32 { g() }\npub fn g() -> i32 { 1 }\n");
        for index in 0..n {
            writeln!(cargo_toml, "f{index} = []").unwrap();
            write!(
                lib_rs,
                "\n#[cfg(feature = \"f{index}\")]\npub fn only_f{index}() -> i32 {{ {index} }}\n"
            )
            .unwrap();
        }
        fs::write(crate_dir.join("Cargo.toml"), cargo_toml).unwrap();
        fs::write(crate_dir.join("src").join("lib.rs"), lib_rs).unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                enabled: true,
                workspace_root: PathBuf::from("rustproj"),
                run_build_scripts: false,
                contexts: (0..n)
                    .map(|index| RustContextSpec {
                        name: format!("group-{index}"),
                        features: vec![format!("f{index}")],
                        no_default_features: false,
                        target: None,
                        packages: Vec::new(),
                    })
                    .collect(),
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// Runs [`run_update`] with `jobs` Rust batch-group workers and returns
    /// the resulting `(Store, UpdateSummary)`, over a fresh repository
    /// vendoring `n_groups` `[[rust.contexts]]` specs
    /// ([`config_with_rust_fixture_n_groups`]). Mirrors
    /// [`run_cxx_update_with_jobs`] for the Rust side.
    fn run_rust_update_with_jobs(
        tag: &str,
        n_groups: usize,
        jobs: usize,
    ) -> (Store, UpdateSummary) {
        let worker = real_ra_worker_config();
        let repo = temp_repo(tag);
        let config = config_with_rust_fixture_n_groups(&repo, n_groups);
        let store = Store::open(&repo.db_path()).unwrap();
        let summary = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            jobs,
            None,
            None,
        )
        .unwrap();
        (store, summary)
    }

    #[test]
    fn rust_parallel_extraction_matches_serial_byte_for_byte() {
        // 4 distinct `[[rust.contexts]]` specs over the same crate -- 4
        // batch groups (`RustBatchGroupKey::context_spec_name` differs per
        // spec) -- `--jobs 1` (fully serial, one `codekb-ra-worker` process
        // at a time) vs. `--jobs 3` (one window of 3, one window of 1): the
        // invariant this task exists to protect is that fact-id assignment
        // never depends on how many worker processes ran concurrently, only
        // on `decide_rust`'s per-context decision order -- which is
        // identical here, since both runs vendor byte-identical sources
        // into their own fresh repository.
        let (store_serial, summary_serial) =
            run_rust_update_with_jobs("rust-parallel-serial", 4, 1);
        let (store_parallel, summary_parallel) =
            run_rust_update_with_jobs("rust-parallel-jobs3", 4, 3);

        assert_eq!(summary_serial.rust_failed_shards, 0);
        assert_eq!(summary_parallel.rust_failed_shards, 0);
        assert_eq!(summary_serial.rust_facts, summary_parallel.rust_facts);
        assert!(summary_serial.rust_facts > 0);
        assert_eq!(summary_serial.rust_extraction_jobs, 1);
        assert_eq!(summary_parallel.rust_extraction_jobs, 3);

        assert_fact_tables_identical(
            &store_serial,
            summary_serial.snapshot,
            &store_parallel,
            summary_parallel.snapshot,
        );
    }

    #[test]
    fn rust_parallel_extraction_running_jobs3_twice_is_deterministic() {
        // The same `--jobs 3` update, run twice over independently vendored
        // (but byte-identical) repositories, must produce byte-identical
        // facts -- parallel extraction must not introduce its own
        // nondeterminism (thread scheduling, window completion order) on
        // top of matching the serial baseline the previous test checks.
        let (store_first, summary_first) =
            run_rust_update_with_jobs("rust-parallel-jobs3-det-a", 4, 3);
        let (store_second, summary_second) =
            run_rust_update_with_jobs("rust-parallel-jobs3-det-b", 4, 3);

        assert!(summary_first.rust_facts > 0);
        assert_eq!(summary_first.rust_facts, summary_second.rust_facts);
        assert_fact_tables_identical(
            &store_first,
            summary_first.snapshot,
            &store_second,
            summary_second.snapshot,
        );
    }

    #[test]
    fn rust_parallel_extraction_clamps_to_three_regardless_of_jobs() {
        // 4 batch groups with `--jobs 8`: `MAX_RUST_GROUP_JOBS` clamps the
        // *effective* window to 3 (one window of 3, one window of 1)
        // regardless of the much larger `--jobs` value a wide C++
        // `compile_commands.json` might justify -- the memory-bound
        // rationale `MAX_RUST_GROUP_JOBS`'s doc comment gives. Also
        // exercises the window-wrap case: 4 groups do not divide evenly by
        // a window size of 3.
        let (store, summary) = run_rust_update_with_jobs("rust-parallel-clamped-jobs8", 4, 8);

        assert_eq!(summary.rust_failed_shards, 0);
        assert_eq!(
            summary.rust_extraction_jobs, 3,
            "effective Rust extraction concurrency must never exceed MAX_RUST_GROUP_JOBS"
        );
        assert_eq!(summary.shards_extracted, 4);
        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert_eq!(
            runs.len(),
            4,
            "every group across every window must have run and recorded an extractor run"
        );
        assert!(
            runs.iter()
                .all(|run| run.status == ExtractorRunStatus::Succeeded)
        );

        // Every group's distinct feature-gated symbol must be present --
        // confirming no group was silently dropped, overwritten, or run
        // under another group's feature configuration across window
        // boundaries.
        let symbol_names: HashSet<String> = store
            .all_symbols(summary.snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.qualified_name)
            .collect();
        for index in 0..4 {
            assert!(
                symbol_names.contains(&format!("rustproj::only_f{index}")),
                "rustproj::only_f{index} must be present: {symbol_names:?}"
            );
        }
    }

    #[test]
    fn rust_parallel_extraction_with_a_failing_group_preserves_accounting_and_ordering() {
        // 4 batch groups, `--jobs 3` (one window of 3, one window of 1).
        // Group index 2's only context has its `package_name` overwritten
        // to a nonexistent package after `decide_rust` already interned it
        // -- the same "unknown package" pattern
        // `codekb-ra-worker/tests/batch.rs`'s
        // `a_bad_entry_fails_its_own_session_without_sinking_the_batch`
        // uses -- so `codekb-ra-worker` reports that one session
        // `summary.failed` instead of the whole `run_worker_batch` call
        // erroring. The failure must be recorded as a failed extractor run
        // -- not a `materialize_rust` error -- and every other group's
        // facts must still be ingested, matching serial extraction's
        // one-bad-crate-instance-does-not-take-down-the-update contract
        // (`materialize_rust`'s doc comment) even though the failing
        // group's worker process ran concurrently with two succeeding ones.
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-parallel-failing-group");
        let config = config_with_rust_fixture_n_groups(&repo, 4);
        let store = Store::open(&repo.db_path()).unwrap();

        let snapshot = store
            .create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))
            .unwrap();
        let mut summary = new_update_summary(snapshot);
        let mut plan = incremental::ShardPlan::default();
        let mut cache = incremental::FileHashCache::default();

        let mut decision_set = decide_rust(
            &repo,
            &config,
            &store,
            snapshot,
            Some(&worker),
            &mut summary,
            None,
            false,
            &mut plan,
            &mut cache,
            3,
            None,
        )
        .unwrap()
        .expect("rustproj has a Cargo.toml");
        assert_eq!(decision_set.contexts.len(), 4);

        match decision_set.contexts.get_mut(2) {
            Some(context) => context.package_name = "does_not_exist".to_owned(),
            None => panic!("expected a context at index 2"),
        }

        materialize_rust(
            &repo,
            Some(&worker),
            &store,
            snapshot,
            &mut summary,
            decision_set,
            3,
        )
        .unwrap();

        assert_eq!(summary.rust_contexts, 4);
        assert_eq!(summary.rust_failed_shards, 1);

        let runs = store.extractor_runs(snapshot).unwrap();
        assert_eq!(
            runs.len(),
            4,
            "every group, including the failing one, must have recorded an extractor run"
        );
        let failed = runs
            .iter()
            .filter(|run| run.status == ExtractorRunStatus::Failed)
            .count();
        assert_eq!(failed, 1);
        let succeeded = runs
            .iter()
            .filter(|run| run.status == ExtractorRunStatus::Succeeded)
            .count();
        assert_eq!(succeeded, 3);

        // The three successful groups' feature-gated symbols must all still
        // be present -- the failing group did not silently take any
        // sibling group down with it.
        let symbol_names: HashSet<String> = store
            .all_symbols(snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.qualified_name)
            .collect();
        for index in [0, 1, 3] {
            assert!(
                symbol_names.contains(&format!("rustproj::only_f{index}")),
                "rustproj::only_f{index} must be present: {symbol_names:?}"
            );
        }
        assert!(
            !symbol_names.contains("rustproj::only_f2"),
            "the failing group's own feature-gated symbol must not appear: {symbol_names:?}"
        );
    }

    // --- Phase 11: incremental semantic updates (plan/codekb.md Phase 11) ---

    /// Writes `src/shard_a.cpp`/`src/shard_b.cpp` under `repo`, each defining
    /// an independent `helper_*`/`compute_*` pair where `compute_*` directly
    /// calls `helper_*` (so each shard contributes at least one symbol and
    /// one exact call site). `a_return` is `helper_a`'s return value: calling
    /// this again with a different value is how these tests touch exactly
    /// `shard_a.cpp` without touching `shard_b.cpp`.
    fn write_two_cxx_sources(repo: &RepoRoot, a_return: i32) {
        let a = format!(
            "int helper_a() {{ return {a_return}; }}\nint compute_a() {{ return helper_a(); }}\n"
        );
        let b = "int helper_b() { return 2; }\nint compute_b() { return helper_b(); }\n";
        for (rel, contents) in [("src/shard_a.cpp", a.as_str()), ("src/shard_b.cpp", b)] {
            let abs = repo.path().join(rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(&abs, contents).unwrap();
        }
    }

    /// Writes a `compile_commands.json` with one entry per `sources`, all
    /// using `repo.path()` as their working directory.
    fn write_compile_commands(repo: &RepoRoot, sources: &[&str]) {
        let entries: Vec<_> = sources
            .iter()
            .map(|source| {
                json!({
                    "directory": repo.path().to_string_lossy(),
                    "file": source,
                    "arguments": ["clang++", "-std=c++17", "-c", source],
                })
            })
            .collect();
        fs::write(
            repo.path().join("compile_commands.json"),
            serde_json::to_string_pretty(&entries).unwrap(),
        )
        .unwrap();
    }

    /// Like [`write_compile_commands`], but writes to `repo`-relative `rel`
    /// instead of always the repo root, creating parent directories as
    /// needed. Lets multi-database tests place more than one
    /// `compile_commands.json` under distinct paths (e.g.
    /// `build/a/compile_commands.json`, `build/b/compile_commands.json`,
    /// mirroring a colcon/ROS 2 workspace's one-database-per-package
    /// layout).
    fn write_compile_commands_at(repo: &RepoRoot, rel: &str, sources: &[&str]) {
        let entries: Vec<_> = sources
            .iter()
            .map(|source| {
                json!({
                    "directory": repo.path().to_string_lossy(),
                    "file": source,
                    "arguments": ["clang++", "-std=c++17", "-c", source],
                })
            })
            .collect();
        let path = repo.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, serde_json::to_string_pretty(&entries).unwrap()).unwrap();
    }

    /// A `Config` pointing `cxx.compile_commands` at `compile_commands.json`
    /// (written by [`write_compile_commands`]), Rust disabled.
    /// Regression (plan item 24, Autoware): a compilation-database entry
    /// whose MAIN FILE lies outside the repository root (ament bakes the
    /// vendored /opt/ros `gtest_main.cc` into every test target) must be
    /// skipped at decision time -- interning it produces a permanently
    /// shard-less context under the --repo-root external-fact policy, and
    /// the next update's Reuse decision then fails hard with
    /// `ShardNotFound`.
    #[test]
    fn external_main_file_entries_are_skipped_not_interned() {
        let repo = temp_repo("cxx-external-main-skip");
        // A sibling directory OUTSIDE the repository root plays the role
        // of /opt/ros.
        let outside =
            std::env::temp_dir().join(format!("codekb-cli-external-main-{}", std::process::id()));
        fs::create_dir_all(&outside).unwrap();
        let external_source = outside.join("gtest_main.cc");
        fs::write(&external_source, "int main() { return 0; }\n").unwrap();

        write_compile_commands_at(
            &repo,
            "compile_commands.json",
            &[&external_source.to_string_lossy()],
        );
        let config = config_with_cxx_compile_commands();
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();
        assert_eq!(
            summary.cxx_external_tus_skipped, 1,
            "the external-main-file entry must be counted as skipped"
        );
        assert_eq!(
            summary.cxx_contexts, 0,
            "no build context may be interned for an external main file"
        );
        fs::remove_dir_all(&outside).unwrap();
    }

    fn config_with_cxx_compile_commands() -> Config {
        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: vec![PathBuf::from("compile_commands.json")],
                ..CxxSection::default()
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    /// Every symbol's [`StableSymbolKey`] in `snapshot` -- the identity that
    /// survives across independently built snapshots even though dense ids
    /// do not (`plan/codekb.md` Phase 11's full-vs-incremental equivalence
    /// gate compares snapshots this way).
    fn stable_symbol_keys(store: &Store, snapshot: SnapshotId) -> HashSet<StableSymbolKey> {
        store
            .all_symbols(snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.stable_key)
            .collect()
    }

    /// Maps every symbol id in `snapshot` to its [`StableSymbolKey`], for
    /// projecting relations/call sites onto stable identity below.
    fn stable_key_index(store: &Store, snapshot: SnapshotId) -> HashMap<SymbolId, StableSymbolKey> {
        store
            .all_symbols(snapshot)
            .unwrap()
            .into_iter()
            .map(|symbol| (symbol.id, symbol.stable_key))
            .collect()
    }

    /// Every relation in `snapshot`, projected to `(subject stable key,
    /// kind, object stable key)`: the shape the Phase 11 full-vs-incremental
    /// equivalence test compares, since raw subject/object ids are not
    /// expected to match between two independently built snapshots.
    fn relation_stable_projection(
        store: &Store,
        snapshot: SnapshotId,
    ) -> HashSet<(StableSymbolKey, RelationKind, StableSymbolKey)> {
        let keys = stable_key_index(store, snapshot);
        store
            .all_relations(snapshot)
            .unwrap()
            .into_iter()
            .filter_map(|relation| {
                let subject = keys.get(&relation.subject)?.clone();
                let object = keys.get(&relation.object)?.clone();
                Some((subject, relation.kind, object))
            })
            .collect()
    }

    /// Every call site in `snapshot`, projected to `(caller stable key,
    /// dispatch, resolution)` and counted: the shape the Phase 11
    /// full-vs-incremental equivalence test compares.
    fn call_site_stable_counts(
        store: &Store,
        snapshot: SnapshotId,
    ) -> HashMap<(StableSymbolKey, DispatchKind, Resolution), usize> {
        let keys = stable_key_index(store, snapshot);
        let mut counts = HashMap::new();
        for call_site in store.all_call_sites(snapshot).unwrap() {
            let Some(caller) = keys.get(&call_site.caller) else {
                continue;
            };
            let key = (caller.clone(), call_site.dispatch, call_site.resolution);
            let counter = counts.entry(key).or_insert(0_usize);
            *counter = counter.checked_add(1).expect("call site count overflow");
        }
        counts
    }

    /// `(start_line, start_col, end_line, end_col)` of the single symbol
    /// named `qualified_name` in `snapshot`'s definition span, ignoring its
    /// `FileId` (which is not expected to be stable across snapshots even
    /// when the file's content is unchanged, since file ids are assigned by
    /// intern order).
    fn definition_span(
        store: &Store,
        snapshot: SnapshotId,
        qualified_name: &str,
    ) -> (u32, u32, u32, u32) {
        let symbols = store
            .symbol_by_qualified_name(snapshot, qualified_name)
            .unwrap();
        assert_eq!(
            symbols.len(),
            1,
            "expected exactly one symbol named {qualified_name}, got {symbols:?}"
        );
        let span = symbols[0]
            .definition
            .unwrap_or_else(|| panic!("{qualified_name} has no definition span"));
        (span.start_line, span.start_col, span.end_line, span.end_col)
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "test code: one lifecycle test intentionally walks steps (a)-(d) over a \
                  single driver-backed repo, sharing its setup and the driver build Once"
    )]
    fn incremental_update_reuses_unchanged_shards_and_full_matches_incremental() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("incremental-lifecycle");
        write_two_cxx_sources(&repo, 1);
        write_compile_commands(&repo, &["src/shard_a.cpp", "src/shard_b.cpp"]);
        let config = config_with_cxx_compile_commands();
        let store = Store::open(&repo.db_path()).unwrap();

        // (a) First update: no previous active snapshot, so both shards are
        // extracted fresh.
        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.cxx_contexts, 2);
        assert_eq!(first.shards_reused, 0);
        assert_eq!(first.shards_extracted, 2);
        assert_eq!(first.invalidation_reasons.len(), 2);
        assert!(
            first
                .invalidation_reasons
                .values()
                .all(|reason| reason == "new context")
        );
        let runs_first = store.extractor_runs(first.snapshot).unwrap();
        assert_eq!(runs_first.len(), 2);
        assert!(
            runs_first
                .iter()
                .all(|run| run.extractor_name == "codekb-clang-driver"
                    && run.status == ExtractorRunStatus::Succeeded)
        );

        // Captured now, as owned values: `codekb update` garbage-collects a
        // demoted previous snapshot as soon as the next one activates (Phase
        // 1 behavior, unrelated to Phase 11), so `first.snapshot`'s rows
        // will be gone once `second`'s update below succeeds.
        let keys_first = stable_symbol_keys(&store, first.snapshot);
        let counts_first = store.fact_counts(first.snapshot).unwrap();
        let changed_shard_span_before = definition_span(&store, first.snapshot, "helper_a");
        let reused_shard_span_before = definition_span(&store, first.snapshot, "helper_b");

        // (b) Second update, nothing changed on disk: every shard would
        // reuse its previous facts and nothing would be extracted, so the
        // O-1 no-change short-circuit (plan/codekb.md Phase 11) triggers
        // instead of materializing anything at all -- the previously
        // active snapshot simply remains active.
        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "a genuinely unchanged repo must short-circuit"
        );
        assert_eq!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_reused, 2);
        assert_eq!(second.shards_extracted, 0);
        assert!(second.invalidation_reasons.is_empty());
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        // Nothing materialized: `first`'s own extractor runs, fact counts,
        // and stable-key set are exactly as they were, and the aborted
        // snapshot the short-circuit demoted was garbage-collected away
        // immediately -- only the still-active `first.snapshot` remains.
        assert_eq!(store.extractor_runs(first.snapshot).unwrap(), runs_first);
        assert_eq!(store.fact_counts(first.snapshot).unwrap(), counts_first);
        assert_eq!(stable_symbol_keys(&store, first.snapshot), keys_first);
        assert_eq!(
            store.list_snapshots().unwrap(),
            vec![(first.snapshot, SnapshotState::Active)],
            "the short-circuited snapshot must be gc'd away immediately"
        );

        // (c) Third update: `shard_a.cpp`'s body changes. Exactly one shard
        // is extracted (the changed one), the other reused.
        write_two_cxx_sources(&repo, 42);
        let third = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(third.shards_reused, 1);
        assert_eq!(third.shards_extracted, 1);
        assert_eq!(third.invalidation_reasons.len(), 1);
        let reason = third.invalidation_reasons.values().next().unwrap();
        assert!(
            reason.starts_with("changed file"),
            "expected a changed-file reason, got {reason:?}"
        );

        let runs_third = store.extractor_runs(third.snapshot).unwrap();
        assert_eq!(
            runs_third
                .iter()
                .filter(|run| run.extractor_name == "shard-reuse")
                .count(),
            1
        );
        assert_eq!(
            runs_third
                .iter()
                .filter(|run| run.extractor_name == "codekb-clang-driver")
                .count(),
            1
        );

        // The changed TU's own facts differ (the extra digit in `42` shifts
        // `helper_a`'s definition span); the reused TU's facts are
        // byte-identical (mod ids) to what was ingested the very first time.
        assert_ne!(
            definition_span(&store, third.snapshot, "helper_a"),
            changed_shard_span_before,
            "shard_a's definition span should shift when its source changes"
        );
        assert_eq!(
            definition_span(&store, third.snapshot, "helper_b"),
            reused_shard_span_before,
            "shard_b's definition span must be identical: it was reused, not re-extracted"
        );

        // (d) `--full` re-extracts both shards even though nothing further
        // changed on disk -- and the plan's Phase 6 acceptance criterion is
        // that this from-scratch snapshot and the incremental one built in
        // step (c) are semantically equivalent. Capture (c)'s projections
        // now: `run_update` below will garbage-collect `third.snapshot` as
        // soon as its own successor activates.
        let counts_third = store.fact_counts(third.snapshot).unwrap();
        let symbols_third = stable_symbol_keys(&store, third.snapshot);
        let relations_third = relation_stable_projection(&store, third.snapshot);
        let call_sites_third = call_site_stable_counts(&store, third.snapshot);

        let fourth = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            true,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(fourth.shards_reused, 0);
        assert_eq!(fourth.shards_extracted, 2);
        assert!(
            fourth
                .invalidation_reasons
                .values()
                .all(|reason| reason == "full update requested")
        );

        assert_eq!(store.fact_counts(fourth.snapshot).unwrap(), counts_third);
        assert_eq!(stable_symbol_keys(&store, fourth.snapshot), symbols_third);
        assert_eq!(
            relation_stable_projection(&store, fourth.snapshot),
            relations_third
        );
        assert_eq!(
            call_site_stable_counts(&store, fourth.snapshot),
            call_sites_third
        );
    }

    #[test]
    fn deleted_shard_and_its_symbols_are_absent_from_the_new_snapshot() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("incremental-deletion");
        write_two_cxx_sources(&repo, 1);
        write_compile_commands(&repo, &["src/shard_a.cpp", "src/shard_b.cpp"]);
        let config = config_with_cxx_compile_commands();
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.cxx_contexts, 2);
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        // Delete `shard_b.cpp` and its `compile_commands.json` entry: the
        // context it produced no longer exists to discover at all.
        fs::remove_file(repo.path().join("src/shard_b.cpp")).unwrap();
        write_compile_commands(&repo, &["src/shard_a.cpp"]);

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(second.cxx_contexts, 1);
        assert_eq!(second.shards_reused, 1);
        assert_eq!(store.active_snapshot().unwrap(), Some(second.snapshot));

        let contexts = store.build_contexts(second.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);

        // Deleted facts cannot survive: `helper_b`/`compute_b`'s stable keys
        // are gone from the new snapshot; `shard_a`'s survive (reused).
        let remaining_paths: HashSet<_> = stable_symbol_keys(&store, second.snapshot)
            .into_iter()
            .map(|key| key.semantic_path)
            .collect();
        assert!(!remaining_paths.contains("helper_b"));
        assert!(!remaining_paths.contains("compute_b"));
        assert!(remaining_paths.contains("helper_a"));
        assert!(remaining_paths.contains("compute_a"));
    }

    #[test]
    fn status_stale_contexts_detects_a_file_modified_after_activation() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("incremental-stale-status");
        write_two_cxx_sources(&repo, 1);
        write_compile_commands(&repo, &["src/shard_a.cpp", "src/shard_b.cpp"]);
        let config = config_with_cxx_compile_commands();
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        let active = store.active_snapshot().unwrap().unwrap();
        assert_eq!(active, summary.snapshot);

        match super::super::status::compute_stale_contexts(&store, &repo, active).unwrap() {
            super::super::status::StaleReport::Checked(stale) => {
                assert!(
                    stale.is_empty(),
                    "freshly activated snapshot must not be stale"
                );
            }
            super::super::status::StaleReport::Skipped { .. } => {
                panic!("this snapshot's file count must be well under the bound")
            }
        }

        // Modify `shard_a.cpp` *after* activation: `codekb update` never ran
        // again, so the active snapshot's own facts are untouched, but the
        // file on disk no longer matches what was recorded for it.
        write_two_cxx_sources(&repo, 99);

        match super::super::status::compute_stale_contexts(&store, &repo, active).unwrap() {
            super::super::status::StaleReport::Checked(stale) => {
                assert_eq!(stale.len(), 1, "exactly the shard_a context is now stale");
            }
            super::super::status::StaleReport::Skipped { .. } => {
                panic!("this snapshot's file count must be well under the bound")
            }
        }
    }

    // --- Phase 11 O-1: the no-change short-circuit (plan/codekb.md Phase
    // 11) over a real Rust fixture ---

    #[test]
    fn rust_two_consecutive_updates_short_circuit_on_the_second() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-unchanged-short-circuit");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.unchanged);
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "an unmodified rust fixture must short-circuit on the second update"
        );
        assert_eq!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_reused, first.rust_contexts);
        assert_eq!(second.shards_extracted, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));
        assert_eq!(
            store.list_snapshots().unwrap(),
            vec![(first.snapshot, SnapshotState::Active)],
            "the short-circuited snapshot must be gc'd away immediately, \
             leaving only the still-active first snapshot"
        );
    }

    /// Rust-side equivalent of
    /// [`cxx_extractor_version_change_forces_reextraction_then_short_circuits`]:
    /// plan/codekb.md's live extractor-version staleness fix applies
    /// identically to `codekb-ra-worker`.
    #[test]
    fn rust_extractor_version_change_forces_reextraction_then_short_circuits() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-extractor-version-invalidation");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.unchanged);
        let recorded_version = succeeded_extractor_version(&store, first.snapshot);

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            Some("9.9.9-does-not-exist"),
        )
        .unwrap();
        assert!(
            !second.unchanged,
            "an extractor version bump must never short-circuit as unchanged"
        );
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_extracted, first.rust_contexts);
        assert_eq!(second.shards_reused, 0);
        let reason = second
            .invalidation_reasons
            .values()
            .next()
            .expect("every rust context must carry an invalidation reason");
        assert!(
            reason.contains("extractor version changed"),
            "expected an extractor-version-changed reason, got: {reason}"
        );

        let second_recorded_version = succeeded_extractor_version(&store, second.snapshot);
        assert_eq!(second_recorded_version, recorded_version);

        let third = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            Some(second_recorded_version.as_str()),
        )
        .unwrap();
        assert!(
            third.unchanged,
            "a probed version matching what was recorded, with nothing else changed, must still \
             short-circuit"
        );
        assert_eq!(third.snapshot, second.snapshot);
    }

    /// Rust-side equivalent of
    /// [`cxx_matching_extractor_version_second_update_still_short_circuits`]:
    /// regression guard that the comparison itself does not over-invalidate.
    #[test]
    fn rust_matching_extractor_version_second_update_still_short_circuits() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-extractor-version-matching");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        let recorded_version = succeeded_extractor_version(&store, first.snapshot);

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            Some(recorded_version.as_str()),
        )
        .unwrap();
        assert!(
            second.unchanged,
            "a probed version matching what was recorded must not over-invalidate an otherwise \
             unchanged update"
        );
        assert_eq!(second.snapshot, first.snapshot);
    }

    #[test]
    fn rust_editing_a_source_file_prevents_the_short_circuit() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-edit-prevents-short-circuit");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();

        fs::write(
            repo.path().join("rustproj").join("src").join("lib.rs"),
            "pub fn f() -> i32 { g() }\npub fn g() -> i32 { 2 }\n",
        )
        .unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            !second.unchanged,
            "an edited source file must prevent the short-circuit"
        );
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(store.active_snapshot().unwrap(), Some(second.snapshot));
    }

    /// Plan/codekb.md's incremental-update performance work, Part A: the
    /// persistent stat cache only has anything to compare against starting
    /// from the SECOND update that has a previous snapshot to reuse from
    /// (the very first update has no `prev_snapshot` at all, so
    /// `prehash_input_files` -- and therefore the stat cache -- never runs;
    /// see [`incremental::PrevSnapshotIndex`]'s doc comment). So: the first
    /// update bootstraps, the second update populates `file_stat_cache` for
    /// the first time (every candidate path is necessarily a miss), and only
    /// the THIRD, still-unmodified update can actually hit it.
    #[test]
    fn rust_third_no_change_update_hits_the_persistent_stat_cache() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-stat-cache-hits");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            first.stat_cache_hits, 0,
            "the first update has no previous snapshot, so the stat cache never runs"
        );

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "an unmodified rust fixture must still short-circuit while the stat cache warms up"
        );
        assert_eq!(
            second.stat_cache_hits, 0,
            "the persistent cache is empty until this update's own prehash pass populates it"
        );
        assert!(
            second.stat_cache_misses > 0,
            "every candidate path is a miss the first time the persistent cache is consulted"
        );

        let third = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            third.unchanged,
            "still-unmodified facts must short-circuit even once the stat cache is warm"
        );
        assert!(
            third.stat_cache_hits > 0,
            "every candidate path must reuse the entry the second update just persisted"
        );
        assert_eq!(
            third.stat_cache_misses, 0,
            "nothing changed since the second update, so nothing should miss the warm cache"
        );
    }

    /// Plan/codekb.md's incremental-update performance work, Part A: editing
    /// a file's CONTENT must still be detected -- and still prevent the
    /// no-change short-circuit -- even once the persistent stat cache is
    /// warm from a previous update. Writes both different bytes AND a
    /// different length (not just a content edit that happens to keep the
    /// same size) so this regression cannot pass merely by chance on a
    /// filesystem whose mtime granularity is too coarse to distinguish two
    /// back-to-back writes.
    #[test]
    fn rust_editing_a_source_file_invalidates_through_the_warm_stat_cache() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-stat-cache-invalidates");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        // First update bootstraps; second update (still unmodified) is the
        // one that actually populates `file_stat_cache` -- see
        // `rust_third_no_change_update_hits_the_persistent_stat_cache`'s doc
        // comment for why the first update alone is not enough to warm it.
        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(second.unchanged);
        assert!(
            second.stat_cache_misses > 0,
            "the cache must have been warmed"
        );

        let lib_rs = repo.path().join("rustproj").join("src").join("lib.rs");
        fs::write(
            &lib_rs,
            "pub fn f() -> i32 { g() }\npub fn g() -> i32 { 2 }\npub fn h() -> i32 { 3 }\n",
        )
        .unwrap();

        let third = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            !third.unchanged,
            "a changed file's content must prevent the short-circuit even with a warm stat cache"
        );
        assert_ne!(third.snapshot, second.snapshot);
        assert_ne!(third.snapshot, first.snapshot);
        assert_eq!(store.active_snapshot().unwrap(), Some(third.snapshot));
    }

    /// Plan/codekb.md's incremental-update performance work, Part A:
    /// `CODEKB_NO_STAT_CACHE=1` bypasses both reads and writes of the
    /// persistent stat cache end to end -- `stat_cache_hits` stays `0` no
    /// matter how many unmodified updates run in a row -- without breaking
    /// the update itself (the no-change short-circuit still triggers, since
    /// that decision does not depend on the persistent cache at all).
    ///
    /// Holds [`super::no_stat_cache_env_lock`] -- the SAME lock
    /// [`super::extract_into_snapshot`] itself takes for every read of this
    /// variable, not a test-only lock -- for this whole multi-update
    /// sequence: `std::env::var` is process-global, and this crate's test
    /// binary runs tests in parallel by default, so any OTHER test's
    /// `run_update` call (reached through `extract_into_snapshot`) must be
    /// blocked from reading `CODEKB_NO_STAT_CACHE` while it is transiently
    /// set here, not merely serialized against a second test that also
    /// mutates it. A test-local lock that only `extract_into_snapshot`
    /// itself did not also honor would not prevent that -- an earlier
    /// version of this test used exactly such a lock and was observed
    /// flaking two unrelated stat-cache tests under `cargo test`'s default
    /// parallelism (their `run_update` calls saw this variable set for a
    /// window this test's own lock did nothing to close off).
    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::set_var/remove_var are unsafe in edition 2024; \
                  guarded by no_stat_cache_env_lock() against concurrent mutation from \
                  and observation by other tests"
    )]
    fn rust_stat_cache_can_be_disabled_via_env_var() {
        let _guard = super::no_stat_cache_env_lock().enter();
        // SAFETY: not FFI; guarded by `no_stat_cache_env_lock` against
        // concurrent mutation from and observation by other tests in this
        // process, and cleared before this guard is dropped (even on an
        // early return via `?`, since every fallible call below is
        // `.unwrap()`ed instead).
        unsafe {
            std::env::set_var("CODEKB_NO_STAT_CACHE", "1");
        }

        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-stat-cache-disabled");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.stat_cache_hits, 0);

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "the no-change short-circuit must still work with the stat cache disabled"
        );
        assert_eq!(second.stat_cache_hits, 0);

        let third = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(third.unchanged);
        assert_eq!(
            third.stat_cache_hits, 0,
            "hits must stay 0 across every update while CODEKB_NO_STAT_CACHE=1 is set"
        );

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("CODEKB_NO_STAT_CACHE");
        }
    }

    /// As [`config_with_rust_fixture`], but the crate also has a
    /// `src/bin/tool.rs` binary target alongside its library, so discovery
    /// produces two build contexts (Cargo's autobin discovery turns any
    /// `.rs` file directly under `src/bin/` into its own binary target).
    fn config_with_rust_fixture_two_targets(repo: &RepoRoot) -> Config {
        let crate_dir = repo.path().join("rustproj");
        fs::create_dir_all(crate_dir.join("src").join("bin")).unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"rustproj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("src").join("lib.rs"),
            "pub fn f() -> i32 { g() }\npub fn g() -> i32 { 1 }\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("src").join("bin").join("tool.rs"),
            "fn main() {}\n",
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                enabled: true,
                workspace_root: PathBuf::from("rustproj"),
                run_build_scripts: false,
                contexts: Vec::new(),
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        }
    }

    #[test]
    fn rust_removing_a_context_prevents_the_short_circuit() {
        let worker = real_ra_worker_config();
        let repo = temp_repo("rust-remove-context-prevents-short-circuit");
        let config = config_with_rust_fixture_two_targets(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.rust_contexts, 2);

        fs::remove_file(
            repo.path()
                .join("rustproj")
                .join("src")
                .join("bin")
                .join("tool.rs"),
        )
        .unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            None,
            Some(&worker),
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            !second.unchanged,
            "removing a context must prevent the short-circuit even though the \
             remaining context is itself unchanged"
        );
        assert_eq!(second.rust_contexts, 1);
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(store.active_snapshot().unwrap(), Some(second.snapshot));
    }

    // --- Dogfooding fixes: orphaned building snapshots, stale-snapshot GC,
    // and the validation-failure error message (this file's four defects
    // found by running `codekb update` on this repository) ---

    #[test]
    fn demote_orphaned_snapshots_demotes_every_building_state() {
        let repo = temp_repo("orphan-demote-unit");
        let store = Store::open(&repo.db_path()).unwrap();

        let creating = store.create_snapshot(1, "test").unwrap();
        let extracting = store.create_snapshot(1, "test").unwrap();
        store
            .advance_snapshot(extracting, SnapshotState::Extracting)
            .unwrap();
        let normalizing = store.create_snapshot(1, "test").unwrap();
        store
            .advance_snapshot(normalizing, SnapshotState::Extracting)
            .unwrap();
        store
            .advance_snapshot(normalizing, SnapshotState::Normalizing)
            .unwrap();
        let validating = store.create_snapshot(1, "test").unwrap();
        store
            .advance_snapshot(validating, SnapshotState::Extracting)
            .unwrap();
        store
            .advance_snapshot(validating, SnapshotState::Normalizing)
            .unwrap();
        store
            .advance_snapshot(validating, SnapshotState::Validating)
            .unwrap();

        let orphaned = demote_orphaned_snapshots(&store).unwrap();
        assert_eq!(orphaned, 4);
        for id in [creating, extracting, normalizing, validating] {
            assert_eq!(store.snapshot_state(id).unwrap(), SnapshotState::Failed);
        }
    }

    #[test]
    fn promote_stale_snapshots_to_gc_promotes_failed_and_ready_only() {
        let repo = temp_repo("promote-stale-unit");
        let store = Store::open(&repo.db_path()).unwrap();

        let failed = store.create_snapshot(1, "test").unwrap();
        store
            .advance_snapshot(failed, SnapshotState::Failed)
            .unwrap();

        let ready = store.create_snapshot(1, "test").unwrap();
        store
            .advance_snapshot(ready, SnapshotState::Extracting)
            .unwrap();
        store
            .advance_snapshot(ready, SnapshotState::Normalizing)
            .unwrap();
        store
            .advance_snapshot(ready, SnapshotState::Validating)
            .unwrap();
        store.advance_snapshot(ready, SnapshotState::Ready).unwrap();

        // Left untouched: not `Failed` or `Ready`.
        let creating = store.create_snapshot(1, "test").unwrap();

        promote_stale_snapshots_to_gc(&store).unwrap();

        assert_eq!(
            store.snapshot_state(failed).unwrap(),
            SnapshotState::GarbageCollectable
        );
        assert_eq!(
            store.snapshot_state(ready).unwrap(),
            SnapshotState::GarbageCollectable
        );
        assert_eq!(
            store.snapshot_state(creating).unwrap(),
            SnapshotState::Creating
        );
    }

    #[test]
    fn orphaned_building_snapshot_is_demoted_and_gc_d_by_the_next_update() {
        // Simulates a `codekb update` process killed mid-extraction: a
        // snapshot is left behind in `Extracting`, with nothing left to
        // ever advance it. A fresh `run_update` call must notice it, demote
        // it to `Failed`, succeed on its own snapshot, and garbage-collect
        // the orphan away -- leaving exactly one snapshot behind: the newly
        // active one.
        let repo = temp_repo("orphan-flow");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let orphan = store
            .create_snapshot(codekb_schema::SCHEMA_VERSION, "test")
            .unwrap();
        store
            .advance_snapshot(orphan, SnapshotState::Extracting)
            .unwrap();

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();
        assert_eq!(summary.orphaned_snapshots, 1);
        assert_eq!(
            summary.gc_removed, 1,
            "the demoted orphan must be gc'd away"
        );

        let snapshots = store.list_snapshots().unwrap();
        assert_eq!(
            snapshots,
            vec![(summary.snapshot, SnapshotState::Active)],
            "only the newly activated snapshot should remain"
        );
    }

    #[test]
    fn failed_update_then_successful_update_leaves_only_the_active_snapshot() {
        let repo = temp_repo("gc-failed-then-success");
        let good_config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let mut bad_config = good_config.clone();
        bad_config.cxx.compile_commands = vec![PathBuf::from("does/not/exist.json")];
        let err =
            run_update(&repo, &bad_config, &store, None, None, false, 1, None, None).unwrap_err();
        assert!(matches!(err, CliError::CxxDiscovery(_)));

        let after_failure = store.list_snapshots().unwrap();
        assert_eq!(after_failure.len(), 1);
        assert_eq!(after_failure[0].1, SnapshotState::Failed);

        let summary = run_update(
            &repo,
            &good_config,
            &store,
            None,
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        let snapshots = store.list_snapshots().unwrap();
        assert_eq!(
            snapshots,
            vec![(summary.snapshot, SnapshotState::Active)],
            "the earlier Failed snapshot must be gc'd away by the successful update"
        );
    }

    /// A snapshot garbage-collected by `run_update` must also lose its
    /// on-disk `CallGraph` cache file, if it had one (plan/codekb.md item
    /// 18, Phase C-1): `remove_graph_caches` must delete
    /// `graph-<gcd-id>.rmp` from `repo.graph_cache_dir()` once
    /// `Store::collect_garbage` has removed the snapshot itself, so a
    /// future reader can never mistake a stale cache file for a live one.
    #[test]
    fn gc_d_snapshot_loses_its_graph_cache_file() {
        let repo = temp_repo("gc-removes-graph-cache");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        // An orphaned `Extracting` snapshot: the next `run_update` demotes
        // it to `Failed` and garbage-collects it away (same setup as
        // `orphaned_building_snapshot_is_demoted_and_gc_d_by_the_next_update`).
        let orphan = store
            .create_snapshot(codekb_schema::SCHEMA_VERSION, "test")
            .unwrap();
        store
            .advance_snapshot(orphan, SnapshotState::Extracting)
            .unwrap();

        // Plant a fake cache file for the orphan snapshot, as if a query
        // had cached its graph before the process was killed.
        let cache_dir = repo.graph_cache_dir();
        fs::create_dir_all(&cache_dir).unwrap();
        let orphan_cache_file = cache_dir.join(format!("graph-{}.rmp", orphan.0));
        fs::write(
            &orphan_cache_file,
            b"not a real cache payload, just a marker",
        )
        .unwrap();
        assert!(orphan_cache_file.is_file());

        let summary = run_update(&repo, &config, &store, None, None, false, 1, None, None).unwrap();
        assert_eq!(summary.gc_removed, 1, "the orphan must be gc'd away");

        assert!(
            !orphan_cache_file.exists(),
            "the gc'd snapshot's graph cache file must be removed too"
        );
    }

    #[test]
    fn summarize_violations_includes_rule_and_detail_and_caps_at_three() {
        let violations = vec![
            codekb_validate::Violation {
                rule: "rule_a",
                detail: "detail a".to_owned(),
            },
            codekb_validate::Violation {
                rule: "rule_b",
                detail: "detail b".to_owned(),
            },
            codekb_validate::Violation {
                rule: "rule_c",
                detail: "detail c".to_owned(),
            },
            codekb_validate::Violation {
                rule: "rule_d",
                detail: "detail d".to_owned(),
            },
        ];

        let summary = summarize_violations(&violations);
        assert_eq!(
            summary,
            "rule_a: detail a; rule_b: detail b; rule_c: detail c; ..."
        );
    }

    #[test]
    fn summarize_violations_does_not_append_ellipsis_when_everything_fits() {
        let violations = vec![codekb_validate::Violation {
            rule: "rule_a",
            detail: "detail a".to_owned(),
        }];
        assert_eq!(summarize_violations(&violations), "rule_a: detail a");
    }

    #[test]
    fn lacks_target_arch_flags_the_cfg_empty_skeleton() {
        let degraded = vec!["rust_analyzer".to_owned(), "true".to_owned()];
        assert!(lacks_target_arch(&degraded));
        assert!(lacks_target_arch(&[]));
    }

    #[test]
    fn lacks_target_arch_is_false_once_the_atom_is_present() {
        let healthy = vec![
            "rust_analyzer".to_owned(),
            "target_arch=\"aarch64\"".to_owned(),
            "true".to_owned(),
        ];
        assert!(!lacks_target_arch(&healthy));
    }

    // --- Per-header-dedup plan Stage 3 (plan/codekb.md item 43):
    // content-hash interning of shared header blocks. ---

    /// Writes `n_headers` in-repo headers under `src/`, each declaring one
    /// distinct `inline` free function, plus `n_tus` `.cpp` files that each
    /// `#include` EVERY header and call every header's function once from
    /// their own `tu_<i>_entry` function. Every translation unit's own
    /// BLOCK group for a given header is byte-identical (Stage 2's
    /// group-local dense ids), so a correct Stage 3 must intern each
    /// header's block exactly once regardless of how many TUs reference it.
    /// Returns the `.cpp` files' repo-relative paths, in TU order.
    fn write_shared_header_cxx_sources(
        repo: &RepoRoot,
        n_tus: usize,
        n_headers: usize,
    ) -> Vec<String> {
        for header_index in 0..n_headers {
            let rel = format!("src/header_{header_index}.hpp");
            let abs = repo.path().join(&rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(
                &abs,
                format!(
                    "#pragma once\n\
                     inline int header_{header_index}_value() {{ return {header_index}; }}\n"
                ),
            )
            .unwrap();
        }

        let mut sources = Vec::with_capacity(n_tus);
        for tu_index in 0..n_tus {
            let rel = format!("src/tu_{tu_index}.cpp");
            let abs = repo.path().join(&rel);
            let mut contents = String::new();
            for header_index in 0..n_headers {
                writeln!(contents, "#include \"header_{header_index}.hpp\"").unwrap();
            }
            writeln!(contents, "int tu_{tu_index}_entry() {{\n    int total = 0;").unwrap();
            for header_index in 0..n_headers {
                writeln!(contents, "    total += header_{header_index}_value();").unwrap();
            }
            contents.push_str("    return total;\n}\n");
            fs::write(&abs, contents).unwrap();
            sources.push(rel);
        }
        sources
    }

    /// [`write_shared_header_cxx_sources`] plus the `compile_commands.json`
    /// chaining every TU, as a `Config` pointing at it with Rust disabled.
    fn config_with_shared_header_cxx_sources(
        repo: &RepoRoot,
        n_tus: usize,
        n_headers: usize,
    ) -> Config {
        let sources = write_shared_header_cxx_sources(repo, n_tus, n_headers);
        let source_refs: Vec<&str> = sources.iter().map(String::as_str).collect();
        write_compile_commands(repo, &source_refs);
        config_with_cxx_compile_commands()
    }

    #[test]
    fn shared_header_blocks_are_interned_once_and_shared_across_translation_units() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-blocks");
        let config = config_with_shared_header_cxx_sources(&repo, 3, 2);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();

        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(summary.cxx_contexts, 3);
        assert_eq!(summary.shards_extracted, 3);

        // (c) new Stage 3 counters: the first TU to be INGESTED (decide
        // order, not driver-completion order) interns each header fresh;
        // the other two TUs' registrations of the same 2 headers reuse the
        // already-known blocks: 3 TUs * 2 headers = 6 registrations total,
        // 2 of them fresh, 4 shared.
        assert_eq!(summary.cxx_blocks_interned, 2, "{summary:#?}");
        assert_eq!(summary.cxx_blocks_reused, 4, "{summary:#?}");

        // (b) physical sharing: 3 main shards (one per TU) + 2 block shards
        // (one per header) = 5 distinct physical shards -- never
        // 3 * (1 main + 2 blocks) = 9, which is what re-ingesting every
        // header per TU would have produced.
        assert_eq!(
            store.distinct_shard_count(summary.snapshot).unwrap(),
            5,
            "3 TUs sharing 2 headers must leave exactly 5 physical shards, summary: {summary:#?}"
        );

        // (a) logical correctness, asserted directly through the same
        // query layer `codekb query callers` uses: normalization must
        // still unify the shared header's real definition with every
        // translation unit's own cross-group stub of it (same stable_key,
        // Stage 2) into ONE norm identity, so every translation unit shows
        // up as a caller of it despite living in three separate shards.
        let norm_symbols = store.norm_symbols(summary.snapshot).unwrap();
        let snapshot = summary.snapshot;
        let query = codekb_query::QueryService::open(Arc::new(store), snapshot).unwrap();
        let limits = codekb_query::QueryLimits::default();
        for header_index in 0..2 {
            let target_name = format!("header_{header_index}_value");
            let norm = norm_symbols
                .iter()
                .find(|symbol| symbol.qualified_name == target_name)
                .unwrap_or_else(|| panic!("expected exactly one norm symbol named {target_name}"));
            let callers = query.find_callers(norm.id, false, &limits).unwrap();
            let caller_names: BTreeSet<String> = callers
                .results
                .iter()
                .map(|call| call.from.qualified_name.clone())
                .collect();
            let expected_callers: BTreeSet<String> = (0..3)
                .map(|tu_index| format!("tu_{tu_index}_entry"))
                .collect();
            assert_eq!(
                caller_names, expected_callers,
                "{target_name} must show all 3 translation units as callers"
            );
        }
    }

    /// Same-window duplicate: two TUs extracted concurrently in ONE window
    /// (`--jobs 2`) both include the same not-yet-known header. Neither
    /// reader thread can streaming-drop it (nothing has been committed
    /// yet), so both keep their own decoded copy in memory -- but
    /// ingestion is always sequential (`materialize_cxx`'s doc comment), so
    /// by the time the second TU is ingested, the first's block is already
    /// committed and published to `known_blocks`: the second is recognized
    /// at ingest time (the store-lookup path, `register_existing_block`)
    /// and shares it rather than writing a second physical copy.
    #[test]
    fn same_window_duplicate_header_is_recognized_at_ingest_time() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-same-window");
        let config = config_with_shared_header_cxx_sources(&repo, 2, 1);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            2,
            None,
            None,
        )
        .unwrap();

        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(summary.cxx_extraction_jobs, 2);
        assert_eq!(
            summary.cxx_blocks_interned, 1,
            "both TUs run in the same window, but only one physical block must ever be \
             interned: {summary:#?}"
        );
        assert_eq!(summary.cxx_blocks_reused, 1, "{summary:#?}");
        assert_eq!(
            store.distinct_shard_count(summary.snapshot).unwrap(),
            3,
            "2 main shards + 1 shared block shard"
        );
    }

    /// plan/codekb.md item 48's block-reuse file-row gap, end to end: a
    /// snapshot built with REUSED (streaming-dropped) header blocks must
    /// still record those headers' `(path, hash)` file rows, or the NEXT
    /// update's decide pass finds no hash to compare against and
    /// re-extracts everything ("no recorded hash for file ..." -- on the
    /// kernel index this invalidated all 3,018 shards, every update).
    /// Three updates over one TU including two headers: (1) fresh index
    /// interns both blocks; (2) an edit to the TU's main file re-extracts
    /// it with both blocks REUSED -- the snapshot must still hold the
    /// headers' file rows; (3) a no-change update must then reuse (the
    /// unchanged short-circuit), not re-extract.
    #[test]
    fn reused_block_headers_keep_their_file_rows_for_the_next_decide() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-block-file-rows");
        let config = config_with_shared_header_cxx_sources(&repo, 1, 2);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.cxx_failed_shards, 0);
        assert_eq!(first.shards_extracted, 1);
        assert_eq!(first.cxx_blocks_interned, 2, "{first:#?}");

        // (2) a real content change to the TU's main file only: the TU
        // re-extracts, both header blocks are already known and reused.
        let main_file = repo.path().join("src/tu_0.cpp");
        let mut contents = fs::read_to_string(&main_file).unwrap();
        contents.push_str("// edited for the block-file-row regression test\n");
        fs::write(&main_file, contents).unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(second.shards_extracted, 1, "{second:#?}");
        assert_eq!(second.cxx_blocks_interned, 0, "{second:#?}");
        assert_eq!(second.cxx_blocks_reused, 2, "{second:#?}");
        // The fix's direct observable: the reused blocks' headers have file
        // rows in the snapshot that was built while dropping their batches.
        for header_index in 0..2 {
            let path = format!("src/header_{header_index}.hpp");
            assert!(
                store.file_hash(second.snapshot, &path).unwrap().is_some(),
                "header {path} must have a file row in a snapshot built with reused blocks"
            );
        }

        // (3) nothing changed: decide must find every tracked file's hash
        // and reuse -- pre-fix this re-extracted the TU with reason
        // "no recorded hash for file src/header_0.hpp".
        let third = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            third.shards_extracted, 0,
            "a no-change update after a block-reuse snapshot must not re-extract: {third:#?}"
        );
    }

    /// Parallel extraction must remain byte-for-byte deterministic
    /// regardless of `--jobs` even when translation units share headers
    /// (plan/codekb.md item 43 Stage 3): ingestion (and therefore every
    /// intern-vs-reuse decision) always runs sequentially in decide order,
    /// so which TU interns a header fresh and which ones reuse it does not
    /// depend on how many driver processes ran concurrently -- mirroring
    /// [`cxx_parallel_extraction_matches_serial_byte_for_byte`], extended to
    /// a fixture with shared headers.
    #[test]
    fn shared_header_blocks_parallel_extraction_matches_serial_byte_for_byte() {
        let driver = real_cxx_driver_config();

        let repo_serial = temp_repo("cxx-shared-header-det-serial");
        let config_serial = config_with_shared_header_cxx_sources(&repo_serial, 6, 3);
        let store_serial = Store::open(&repo_serial.db_path()).unwrap();
        let summary_serial = run_update(
            &repo_serial,
            &config_serial,
            &store_serial,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();

        let repo_parallel = temp_repo("cxx-shared-header-det-parallel");
        let config_parallel = config_with_shared_header_cxx_sources(&repo_parallel, 6, 3);
        let store_parallel = Store::open(&repo_parallel.db_path()).unwrap();
        let summary_parallel = run_update(
            &repo_parallel,
            &config_parallel,
            &store_parallel,
            Some(&driver),
            None,
            false,
            4,
            None,
            None,
        )
        .unwrap();

        assert_eq!(summary_serial.cxx_failed_shards, 0);
        assert_eq!(summary_parallel.cxx_failed_shards, 0);
        assert_eq!(summary_serial.cxx_blocks_interned, 3);
        assert_eq!(summary_parallel.cxx_blocks_interned, 3);
        assert_eq!(
            summary_serial.cxx_blocks_reused,
            summary_parallel.cxx_blocks_reused
        );
        assert_eq!(
            store_serial
                .distinct_shard_count(summary_serial.snapshot)
                .unwrap(),
            store_parallel
                .distinct_shard_count(summary_parallel.snapshot)
                .unwrap()
        );

        assert_fact_tables_identical(
            &store_serial,
            summary_serial.snapshot,
            &store_parallel,
            summary_parallel.snapshot,
        );
    }

    /// A header content change must intern a brand-new block shard (a new
    /// content hash), never silently reuse the stale one, and the OLD
    /// block must become garbage-collectable once no snapshot references
    /// it any longer (plan/codekb.md item 43 Stage 3).
    #[test]
    fn changed_header_content_interns_a_new_block_and_the_old_one_is_garbage_collected() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-changed");
        let config = config_with_shared_header_cxx_sources(&repo, 2, 1);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary_1 = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(summary_1.cxx_blocks_interned, 1);
        assert_eq!(summary_1.cxx_blocks_reused, 1);
        let old_hashes = store.known_block_hashes().unwrap();
        assert_eq!(
            old_hashes.len(),
            1,
            "exactly one header block after the first update"
        );

        // Change the header's content (a different returned value, so its
        // byte content -- and therefore its content hash -- genuinely
        // changes; the file's size also changes, so this is detected
        // regardless of filesystem mtime resolution).
        let header_path = repo.path().join("src/header_0.hpp");
        fs::write(
            &header_path,
            "#pragma once\ninline int header_0_value() { return 999; }\n",
        )
        .unwrap();

        let summary_2 = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            summary_2.shards_extracted, 2,
            "both TUs must re-extract: the changed header is part of each one's own \
             tracked-file union (Stage 1)"
        );
        assert_eq!(
            summary_2.cxx_blocks_interned, 1,
            "the new header content must intern as a brand-new block"
        );
        assert_eq!(summary_2.cxx_blocks_reused, 1);
        assert_eq!(
            summary_2.gc_removed, 1,
            "the first update's now-superseded snapshot must be collected"
        );

        let new_hashes = store.known_block_hashes().unwrap();
        assert_eq!(
            new_hashes.len(),
            1,
            "exactly one header block after the second update"
        );
        assert_ne!(
            old_hashes, new_hashes,
            "the changed header's content hash must differ from the original"
        );
        assert_eq!(
            store.distinct_shard_count(summary_2.snapshot).unwrap(),
            3,
            "2 main shards + 1 (new) block shard -- the old block must be gone, not merely \
             unreferenced"
        );
    }

    /// Like [`write_shared_header_cxx_sources`], but only the first
    /// `n_including` of `n_tus` translation units include the LAST header
    /// (index `n_headers - 1`); every TU (including or not) includes every
    /// OTHER header. This lets a Stage 4 test (plan/codekb.md item 43) edit
    /// that one header and observe the reuse/extract split it should
    /// produce: the including TUs' tracked-file union contains the changed
    /// header and must decide `Extract`, while the non-including TUs' union
    /// never referenced it and must decide `Reuse`, re-registering their
    /// full shard list (main shard plus every block shard) unchanged.
    fn write_partially_shared_header_cxx_sources(
        repo: &RepoRoot,
        n_tus: usize,
        n_headers: usize,
        n_including: usize,
    ) -> Vec<String> {
        assert!(
            n_headers >= 1,
            "need at least one header to partially share"
        );
        assert!(
            n_including <= n_tus,
            "cannot have more including TUs than TUs"
        );
        for header_index in 0..n_headers {
            let rel = format!("src/header_{header_index}.hpp");
            let abs = repo.path().join(&rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(
                &abs,
                format!(
                    "#pragma once\n\
                     inline int header_{header_index}_value() {{ return {header_index}; }}\n"
                ),
            )
            .unwrap();
        }

        let last_header = n_headers.checked_sub(1).unwrap();
        let mut sources = Vec::with_capacity(n_tus);
        for tu_index in 0..n_tus {
            let includes_last = tu_index < n_including;
            let header_count = if includes_last {
                n_headers
            } else {
                last_header
            };
            let rel = format!("src/tu_{tu_index}.cpp");
            let abs = repo.path().join(&rel);
            let mut contents = String::new();
            for header_index in 0..header_count {
                writeln!(contents, "#include \"header_{header_index}.hpp\"").unwrap();
            }
            writeln!(contents, "int tu_{tu_index}_entry() {{\n    int total = 0;").unwrap();
            for header_index in 0..header_count {
                writeln!(contents, "    total += header_{header_index}_value();").unwrap();
            }
            contents.push_str("    return total;\n}\n");
            fs::write(&abs, contents).unwrap();
            sources.push(rel);
        }
        sources
    }

    /// [`write_partially_shared_header_cxx_sources`] plus the
    /// `compile_commands.json` chaining every TU, as a `Config` pointing at
    /// it with Rust disabled.
    fn config_with_partially_shared_header_cxx_sources(
        repo: &RepoRoot,
        n_tus: usize,
        n_headers: usize,
        n_including: usize,
    ) -> Config {
        let sources =
            write_partially_shared_header_cxx_sources(repo, n_tus, n_headers, n_including);
        let source_refs: Vec<&str> = sources.iter().map(String::as_str).collect();
        write_compile_commands(repo, &source_refs);
        config_with_cxx_compile_commands()
    }

    /// plan/codekb.md item 43 Stage 4, verification item 1: a second
    /// `codekb update` with nothing changed on disk must short-circuit
    /// (`unchanged`, the previously active snapshot stays active) exactly
    /// as it does without shared headers, even though this context's
    /// tracked-file union now spans more than one physical shard (its own
    /// main shard plus every header block it includes) -- proving
    /// `has_registered_shard`'s "at least one shard" semantics and the
    /// no-change short-circuit's `context_sets_equal` (which compares
    /// build-context identity, never shard counts) are unaffected by a
    /// context owning N shards.
    #[test]
    fn no_change_update_short_circuits_with_shared_header_blocks() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-no-change");
        let config = config_with_shared_header_cxx_sources(&repo, 3, 2);
        let store = Arc::new(Store::open(&repo.db_path()).unwrap());

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.shards_extracted, 3);
        assert_eq!(first.cxx_blocks_interned, 2);
        assert_eq!(first.cxx_blocks_reused, 4);
        let counts_first = store.fact_counts(first.snapshot).unwrap();
        let keys_first = stable_symbol_keys(&store, first.snapshot);
        let shard_count_first = store.distinct_shard_count(first.snapshot).unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            second.unchanged,
            "an unchanged repo with shared header blocks must still short-circuit"
        );
        assert_eq!(second.snapshot, first.snapshot);
        assert_eq!(second.shards_extracted, 0);
        // Every TU's full shard list (main + 2 header blocks) is
        // re-registered as a `Reuse`: 3 TUs.
        assert_eq!(second.shards_reused, 3);
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));
        assert_eq!(store.fact_counts(first.snapshot).unwrap(), counts_first);
        assert_eq!(stable_symbol_keys(&store, first.snapshot), keys_first);
        assert_eq!(
            store.distinct_shard_count(first.snapshot).unwrap(),
            shard_count_first
        );
        assert_eq!(
            store.list_snapshots().unwrap(),
            vec![(first.snapshot, SnapshotState::Active)],
            "the short-circuited snapshot must be gc'd away immediately"
        );
    }

    /// DEFECT-B reproduction (plan/codekb.md item 43's incremental/reuse
    /// accounting record): one header shared by 3 translation units, plus a
    /// fourth, unrelated standalone TU that is edited between updates -- just
    /// enough to force the second update to actually materialize (an
    /// all-unchanged repo would short-circuit before ever calling
    /// `incremental::reuse_shards_batch`, per the O-1 no-change
    /// short-circuit, so it can never exercise this accounting path) while
    /// the 3 header-sharing TUs (and the shared header's own BLOCK shard)
    /// are all `Reuse`-decided. `summary.cxx_facts` must report the SAME
    /// total both times: a from-scratch extraction counts the shared block's
    /// facts once (`ingest_cxx_extraction`'s known-BLOCK fast path never
    /// adds to the tally for anything but the first context to see a given
    /// block), so an all-reuse incremental update over the same content must
    /// too, not once per REUSING context.
    #[test]
    fn cxx_facts_do_not_inflate_when_a_shared_shard_is_reused_by_several_contexts() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-shard-facts-no-inflation");

        let mut sources = write_shared_header_cxx_sources(&repo, 3, 1);
        let standalone_rel = "src/standalone.cpp";
        fs::write(
            repo.path().join(standalone_rel),
            "int standalone_value() { return 1; }\n",
        )
        .unwrap();
        sources.push(standalone_rel.to_owned());
        let source_refs: Vec<&str> = sources.iter().map(String::as_str).collect();
        write_compile_commands(&repo, &source_refs);
        let config = config_with_cxx_compile_commands();
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(!first.unchanged);
        assert_eq!(first.cxx_failed_shards, 0);
        assert_eq!(first.shards_extracted, 4);
        assert!(first.cxx_facts > 0, "{first:#?}");

        // Edit ONLY the standalone TU (same fact SHAPE, different literal),
        // leaving the shared header and its 3 including TUs byte-identical:
        // the standalone context decides `Extract` (its own tracked file
        // changed), every header-sharing context decides `Reuse` and
        // re-registers its full shard list -- main shard plus the shared
        // header's BLOCK shard -- three separate times in ONE
        // `reuse_shards_batch` call.
        fs::write(
            repo.path().join(standalone_rel),
            "int standalone_value() { return 2; }\n",
        )
        .unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(
            !second.unchanged,
            "editing the standalone TU must prevent the no-change short-circuit"
        );
        assert_eq!(second.shards_extracted, 1, "only the standalone TU");
        assert_eq!(second.shards_reused, 3, "the 3 header-sharing TUs");

        assert_eq!(
            second.cxx_facts, first.cxx_facts,
            "an all-reuse-plus-one-edit update must report the SAME total fact count as the \
             original full extraction over equivalent content -- DEFECT-B"
        );
    }

    /// plan/codekb.md item 43 Stage 4, verification item 2: editing ONE
    /// shared header must flip every INCLUDING TU's context to `Extract`
    /// (its tracked-file union now names a changed file), while a TU that
    /// never included that header decides `Reuse` and re-registers its
    /// full shard list (main shard plus its own header block) untouched.
    /// The re-extracted TUs must hash-hit the UNCHANGED header's block
    /// (`cxx_blocks_reused`) and intern the changed header's new content
    /// exactly once (`cxx_blocks_interned == 1`); the previous snapshot's
    /// now-orphaned block dies at GC.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "test code: one end-to-end scenario covering three TUs' worth of shared-header \
                  partial-invalidation bookkeeping (which contexts flip to Extract, block reuse \
                  vs. interning counts, and orphaned-block GC)"
    )]
    fn single_header_edit_flips_only_including_tus_to_extract() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-partial-edit");
        // header_0 is shared by all 3 TUs; header_1 (the one that will
        // change) is included only by tu_0 and tu_1 -- tu_2 never
        // references it.
        let config = config_with_partially_shared_header_cxx_sources(&repo, 3, 2, 2);
        let store = Arc::new(Store::open(&repo.db_path()).unwrap());

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.shards_extracted, 3);
        // tu_0: header_0 (intern), header_1 (intern) = 2 interned.
        // tu_1: header_0 (reuse), header_1 (reuse) = 2 reused.
        // tu_2: header_0 (reuse) = 1 reused.
        assert_eq!(first.cxx_blocks_interned, 2, "{first:#?}");
        assert_eq!(first.cxx_blocks_reused, 3, "{first:#?}");
        assert_eq!(
            store.distinct_shard_count(first.snapshot).unwrap(),
            5,
            "3 main shards + header_0 block + header_1 block"
        );
        let old_hashes = store.known_block_hashes().unwrap();
        assert_eq!(old_hashes.len(), 2);

        // Edit header_1's content -- included only by tu_0/tu_1.
        fs::write(
            repo.path().join("src/header_1.hpp"),
            "#pragma once\ninline int header_1_value() { return 999; }\n",
        )
        .unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            second.shards_extracted, 2,
            "only tu_0 and tu_1 include the changed header: {second:#?}"
        );
        assert_eq!(
            second.shards_reused, 1,
            "tu_2 never included header_1 and must reuse its full shard list: {second:#?}"
        );
        assert_eq!(second.invalidation_reasons.len(), 2);
        assert!(
            second
                .invalidation_reasons
                .values()
                .all(|reason| reason == "changed file src/header_1.hpp"),
            "{:#?}",
            second.invalidation_reasons
        );

        // header_0 is unchanged, so both re-extracted TUs hash-hit it;
        // header_1's new content is interned exactly once (whichever of
        // tu_0/tu_1 is ingested first) and the other re-extracted TU
        // hash-hits that freshly interned block -- 3 hash-hits total
        // (tu_0's header_0, tu_1's header_0, and the second-ingested TU's
        // header_1), 1 fresh intern.
        assert_eq!(
            second.cxx_blocks_interned, 1,
            "only the changed header's new content is freshly interned: {second:#?}"
        );
        assert_eq!(second.cxx_blocks_reused, 3, "{second:#?}");

        let new_hashes = store.known_block_hashes().unwrap();
        assert_eq!(new_hashes.len(), 2, "header_0 unchanged, header_1 new");
        assert_ne!(
            old_hashes, new_hashes,
            "the changed header's content hash must differ from the original"
        );
        assert_eq!(
            old_hashes.intersection(&new_hashes).count(),
            1,
            "header_0's block hash must be unchanged; header_1's must be replaced"
        );
        assert_eq!(
            store.distinct_shard_count(second.snapshot).unwrap(),
            5,
            "3 main shards (2 fresh, 1 reused) + header_0 block (reused) + header_1 block (new): \
             {second:#?}"
        );

        // Order/virtual-id integrity for the reused context (tu_2): it
        // must still resolve as a caller of header_0_value through the
        // query layer, exactly as before the edit -- proving its
        // re-registered shard list (main shard, then header_0's block, in
        // the same relative order) still translates correctly.
        let norm_symbols = store.norm_symbols(second.snapshot).unwrap();
        let header_0_symbol = norm_symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "header_0_value")
            .unwrap();
        let query = codekb_query::QueryService::open(Arc::clone(&store), second.snapshot).unwrap();
        let limits = codekb_query::QueryLimits::default();
        let callers = query
            .find_callers(header_0_symbol.id, false, &limits)
            .unwrap();
        let caller_names: BTreeSet<String> = callers
            .results
            .iter()
            .map(|call| call.from.qualified_name.clone())
            .collect();
        let expected_callers: BTreeSet<String> = (0..3)
            .map(|tu_index| format!("tu_{tu_index}_entry"))
            .collect();
        assert_eq!(
            caller_names, expected_callers,
            "header_0_value must still show all 3 TUs as callers after tu_2's shard-list reuse"
        );
    }

    /// plan/codekb.md item 43 Stage 4, verification item 3: editing only a
    /// TU's OWN main-file content (no header touched) must re-extract only
    /// that TU; every header block it references still hash-hits (zero
    /// fresh interns, one reuse per included header), and every other TU's
    /// context reuses its full shard list untouched.
    #[test]
    fn single_source_edit_reextracts_only_that_tu_and_hash_hits_its_blocks() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-source-edit");
        let config = config_with_shared_header_cxx_sources(&repo, 3, 2);
        let store = Arc::new(Store::open(&repo.db_path()).unwrap());

        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.shards_extracted, 3);

        // Edit only tu_0.cpp's own body -- an extra no-op statement, no
        // header touched.
        let tu0_path = repo.path().join("src/tu_0.cpp");
        let original = fs::read_to_string(&tu0_path).unwrap();
        fs::write(&tu0_path, format!("{original}// a trailing comment\n")).unwrap();

        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            second.shards_extracted, 1,
            "only tu_0 changed on disk: {second:#?}"
        );
        assert_eq!(
            second.shards_reused, 2,
            "tu_1 and tu_2 must reuse their full shard lists: {second:#?}"
        );
        assert_eq!(second.invalidation_reasons.len(), 1);
        assert_eq!(
            second.invalidation_reasons.values().next().unwrap(),
            "changed file src/tu_0.cpp"
        );
        assert_eq!(
            second.cxx_blocks_interned, 0,
            "no header content changed, so nothing is freshly interned: {second:#?}"
        );
        assert_eq!(
            second.cxx_blocks_reused, 2,
            "tu_0's re-extraction hash-hits both of its unchanged headers: {second:#?}"
        );
        assert_eq!(
            store.distinct_shard_count(second.snapshot).unwrap(),
            5,
            "3 main shards (1 fresh, 2 reused) + 2 unchanged, reused header blocks: {second:#?}"
        );
    }

    /// plan/codekb.md item 43 Stage 4, verification item 4: a window that
    /// mixes `Reuse` and `Extract` decisions across contexts that share
    /// headers (the contiguous-run reuse batching of item 38 interleaved
    /// with per-context block registration) must leave the same logical
    /// facts as a from-scratch full index of the identical final tree --
    /// compared at the norm/query level (stable keys, relation and
    /// call-site projections), not by raw virtual/physical ids, since
    /// nothing here promises the incremental path and a fresh full index
    /// assign ids or interning order the same way.
    #[test]
    fn mixed_window_reuse_and_extract_interleave_matches_a_fresh_full_reindex() {
        let driver = real_cxx_driver_config();

        // tu_0/tu_1 include the header that will change; tu_2/tu_3 do not.
        // All four run in one window (`--jobs 4`), so the decision loop
        // must interleave tu_0/tu_1's `Extract` entries with tu_2/tu_3's
        // contiguous `Reuse` run correctly.
        let repo = temp_repo("cxx-shared-header-mixed-window");
        let config = config_with_partially_shared_header_cxx_sources(&repo, 4, 2, 2);
        let store = Arc::new(Store::open(&repo.db_path()).unwrap());
        run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            4,
            None,
            None,
        )
        .unwrap();

        fs::write(
            repo.path().join("src/header_1.hpp"),
            "#pragma once\ninline int header_1_value() { return 999; }\n",
        )
        .unwrap();
        let incremental = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            4,
            None,
            None,
        )
        .unwrap();
        assert_eq!(incremental.shards_extracted, 2);
        assert_eq!(incremental.shards_reused, 2);

        // Build a completely independent repository with the SAME final
        // file contents and index it from scratch in one shot.
        let fresh_repo = temp_repo("cxx-shared-header-mixed-window-fresh");
        let fresh_config = config_with_partially_shared_header_cxx_sources(&fresh_repo, 4, 2, 2);
        fs::write(
            fresh_repo.path().join("src/header_1.hpp"),
            "#pragma once\ninline int header_1_value() { return 999; }\n",
        )
        .unwrap();
        let fresh_store = Arc::new(Store::open(&fresh_repo.db_path()).unwrap());
        let fresh = run_update(
            &fresh_repo,
            &fresh_config,
            &fresh_store,
            Some(&driver),
            None,
            false,
            4,
            None,
            None,
        )
        .unwrap();
        assert_eq!(fresh.shards_extracted, 4);

        assert_eq!(
            stable_symbol_keys(&store, incremental.snapshot),
            stable_symbol_keys(&fresh_store, fresh.snapshot),
            "an incrementally-updated tree with mixed reuse/extract decisions must carry the \
             same symbol identities as a from-scratch full index of the same final tree"
        );
        assert_eq!(
            relation_stable_projection(&store, incremental.snapshot),
            relation_stable_projection(&fresh_store, fresh.snapshot)
        );
        assert_eq!(
            call_site_stable_counts(&store, incremental.snapshot),
            call_site_stable_counts(&fresh_store, fresh.snapshot)
        );
    }

    /// plan/codekb.md item 43 Stage 4, verification item 5: mirrors
    /// [`incremental_update_reuses_unchanged_shards_and_full_matches_incremental`]
    /// for a fixture with shared header blocks, closing the Phase 6
    /// full-vs-incremental equivalence gate for the dedup design.
    ///
    /// # Why logical projections, not `fact_counts`/raw ids
    ///
    /// [`Store::fact_counts`] sums `snapshot_shards`-scoped counts, i.e. it
    /// already counts a shared block once PER REGISTRATION (its
    /// documented multiplicity semantics -- plan item 43's "synthesized
    /// session counts unchanged" note), and that count is a property of
    /// how many TUs include a header, not of how the header's block was
    /// computed -- so it is expected to match between the incremental and
    /// `--full` snapshots here exactly as it does without shared headers.
    /// What is NOT expected to match is which PHYSICAL shard id backs a
    /// given registration: `--full` re-extracts and re-interns every
    /// header from scratch in decide order, so the same header's block can
    /// land under a different physical shard id than the incremental
    /// path's (reused) one even though its content -- and therefore every
    /// symbol/relation/call-site derived from it -- is identical. The
    /// comparison below therefore stays at the stable-key/query level
    /// ([`stable_symbol_keys`]/[`relation_stable_projection`]/
    /// [`call_site_stable_counts`]), matching what the plan's Phase 6 gate
    /// has always actually asked for (semantic equivalence, not byte
    /// identity of physical storage).
    #[test]
    fn incremental_lifecycle_with_shared_header_blocks_matches_a_full_reindex() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-shared-header-lifecycle");
        // header_0 shared by all 3 TUs; header_1 shared only by tu_0/tu_1.
        let config = config_with_partially_shared_header_cxx_sources(&repo, 3, 2, 2);
        let store = Arc::new(Store::open(&repo.db_path()).unwrap());

        // (a) First update: everything is new.
        let first = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first.shards_extracted, 3);

        // (b) No-change update: short-circuits.
        let second = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert!(second.unchanged);
        assert_eq!(second.snapshot, first.snapshot);

        // (c) Edit the partially-shared header: tu_0/tu_1 extract, tu_2
        // reuses.
        fs::write(
            repo.path().join("src/header_1.hpp"),
            "#pragma once\ninline int header_1_value() { return 999; }\n",
        )
        .unwrap();
        let third = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            false,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(third.shards_extracted, 2);
        assert_eq!(third.shards_reused, 1);

        let symbols_third = stable_symbol_keys(&store, third.snapshot);
        let relations_third = relation_stable_projection(&store, third.snapshot);
        let call_sites_third = call_site_stable_counts(&store, third.snapshot);
        let counts_third = store.fact_counts(third.snapshot).unwrap();

        // (d) `--full` re-extracts and re-interns everything from scratch;
        // the result must be logically equivalent to (c) -- see this
        // test's doc comment for why the comparison is at the stable-key
        // level rather than `fact_counts`/raw ids.
        let fourth = run_update(
            &repo,
            &config,
            &store,
            Some(&driver),
            None,
            true,
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(fourth.shards_reused, 0);
        assert_eq!(fourth.shards_extracted, 3);

        assert_eq!(stable_symbol_keys(&store, fourth.snapshot), symbols_third);
        assert_eq!(
            relation_stable_projection(&store, fourth.snapshot),
            relations_third
        );
        assert_eq!(
            call_site_stable_counts(&store, fourth.snapshot),
            call_sites_third
        );
        // `fact_counts` (session-level, multiplicity-scoped) IS expected
        // to match here too -- see this test's doc comment.
        assert_eq!(store.fact_counts(fourth.snapshot).unwrap(), counts_third);
    }
}
