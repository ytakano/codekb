//! `codekb update`: the orchestration entry point that drives the snapshot
//! lifecycle (`plan/codekb.md` Phase 1).
//!
//! [`run_update`] is the testable core: it takes an already-discovered
//! [`RepoRoot`], an already-loaded [`Config`], and an already-open [`Store`]
//! so tests can drive it without spawning a process or a real Cargo/Clang
//! toolchain invocation (beyond what the test itself chooses to enable).
//! [`run`] is the CLI-facing wrapper that discovers all three from `--dir`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use codekb_build_rust::{RustBuildContext, SystemRunner, TargetKind};
use codekb_core::{Config, RepoRoot};
use codekb_extract_cxx::DriverConfig;
use codekb_extract_rust::{RaWorkerConfig, RustTarget};
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, ExtractorDiagnostic, FileId, Language, SnapshotId,
    SnapshotState,
};
use codekb_scip::{FileResolver, ScipImportAbort};
use codekb_store::{ExtractorRunStatus, FactOffsets, Store};
use sha2::{Digest, Sha256};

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
pub struct UpdateSummary {
    /// The snapshot this update created and (on success) activated.
    pub snapshot: SnapshotId,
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
    /// see [`extract_cxx`]'s doc comment.
    pub cxx_failed_shards: usize,
    /// True when C++ build contexts were discovered but
    /// `codekb-clang-driver` could not be located, so no C++ semantic
    /// extraction ran at all (facts limited to whatever
    /// `[scip]`/build-context discovery itself produced). Extraction is
    /// optional until the driver is packaged with the `codekb` binary.
    pub cxx_extraction_skipped: bool,
    /// Total number of Rust facts ingested from `codekb-ra-worker` output
    /// (symbols, relations, and call sites summed across every batch of
    /// every crate instance; `plan/codekb.md` Phase 4/6).
    pub rust_facts: usize,
    /// Number of Rust crate instances whose worker invocation completed a
    /// protocol session but reported `summary.failed` (that crate instance
    /// could not be fully extracted). Recorded as coverage, not an update
    /// failure: see [`extract_rust`]'s doc comment.
    pub rust_failed_shards: usize,
    /// True when Rust build contexts were discovered but
    /// `codekb-ra-worker` could not be located, so no Rust semantic
    /// extraction ran at all (facts limited to whatever
    /// `[scip]`/build-context discovery itself produced). Extraction is
    /// optional until the worker is packaged with the `codekb` binary.
    pub rust_extraction_skipped: bool,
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
}

/// Runs `codekb update --dir <dir>`.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, configuration loading,
/// opening the snapshot database, or the update transaction itself
/// ([`run_update`]) fails.
pub fn run(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let config = Config::load(&repo.config_path())?;
    let store = Store::open(&repo.db_path())?;
    let cxx_driver = locate_cxx_driver(&repo);
    let ra_worker = locate_ra_worker(&repo, &config);

    let summary = run_update(
        &repo,
        &config,
        &store,
        cxx_driver.as_ref(),
        ra_worker.as_ref(),
    )?;

    println!("Snapshot {} activated", summary.snapshot.0);
    println!("  C++ build contexts interned: {}", summary.cxx_contexts);
    println!("  Rust build contexts interned: {}", summary.rust_contexts);
    println!("  Files recorded: {}", summary.files_recorded);
    println!("  Missing files: {}", summary.missing_files);
    println!("  Garbage-collected snapshots: {}", summary.gc_removed);
    if summary.rust_skipped_no_manifest {
        println!("  Rust discovery skipped: no Cargo.toml under rust.workspace_root");
    }
    if !config.scip.indexes.is_empty() {
        println!("  SCIP symbols imported: {}", summary.scip_symbols);
        println!("  SCIP relations imported: {}", summary.scip_relations);
        println!(
            "  SCIP documents skipped (unsupported language): {}",
            summary.scip_skipped_documents
        );
    }
    if config.cxx.compile_commands.is_some() {
        println!("  C++ facts ingested: {}", summary.cxx_facts);
        println!("  C++ failed shards: {}", summary.cxx_failed_shards);
        if summary.cxx_extraction_skipped {
            println!(
                "  C++ semantic extraction skipped: codekb-clang-driver not found \
                 (extraction is optional until the driver is packaged)"
            );
        }
    }
    if config.rust.enabled && !summary.rust_skipped_no_manifest {
        println!("  Rust facts ingested: {}", summary.rust_facts);
        println!("  Rust failed shards: {}", summary.rust_failed_shards);
        if summary.rust_extraction_skipped {
            println!(
                "  Rust semantic extraction skipped: codekb-ra-worker not found \
                 (extraction is optional until the worker is packaged)"
            );
        }
    }
    println!(
        "  Normalized: {} session symbols -> {} identities, {} cross-context, \
         files matched {}/{}",
        summary.norm_session_symbols,
        summary.norm_symbols,
        summary.norm_cross_context_groups,
        summary.norm_files_matched,
        summary.norm_files_unmatched
    );
    println!(
        "  Validation: {} violations; exact={} candidate={} unresolved={}",
        summary.validation_violations,
        summary.validation_exact,
        summary.validation_candidate_set,
        summary.validation_unresolved
    );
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
        binary,
        timeout: CXX_DRIVER_TIMEOUT,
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
/// its result is reported in [`UpdateSummary::gc_removed`].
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
/// [`extract_cxx`]). `ra_worker`, when `Some`, is used to run
/// `codekb-ra-worker` once per discovered Rust build context, with the same
/// error-vs-failed-shard distinction (see [`extract_rust`]).
pub fn run_update(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    cxx_driver: Option<&DriverConfig>,
    ra_worker: Option<&RaWorkerConfig>,
) -> Result<UpdateSummary, CliError> {
    let snapshot =
        store.create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))?;

    match extract_into_snapshot(repo, config, store, snapshot, cxx_driver, ra_worker) {
        Ok(mut summary) => {
            let removed = store.collect_garbage()?;
            summary.gc_removed = removed.len();
            Ok(summary)
        }
        Err(err) => {
            demote_failed_snapshot(store, snapshot);
            Err(err)
        }
    }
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

/// The extraction-through-activation body of [`run_update`], factored out
/// so `run_update` can uniformly demote `snapshot` on any error this
/// function returns.
fn extract_into_snapshot(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    cxx_driver: Option<&DriverConfig>,
    ra_worker: Option<&RaWorkerConfig>,
) -> Result<UpdateSummary, CliError> {
    store.advance_snapshot(snapshot, SnapshotState::Extracting)?;

    let mut summary = UpdateSummary {
        snapshot,
        cxx_contexts: 0,
        rust_contexts: 0,
        files_recorded: 0,
        missing_files: 0,
        gc_removed: 0,
        rust_skipped_no_manifest: false,
        scip_symbols: 0,
        scip_relations: 0,
        scip_skipped_documents: 0,
        cxx_facts: 0,
        cxx_failed_shards: 0,
        cxx_extraction_skipped: false,
        rust_facts: 0,
        rust_failed_shards: 0,
        rust_extraction_skipped: false,
        norm_session_symbols: 0,
        norm_symbols: 0,
        norm_cross_context_groups: 0,
        norm_corroborated: 0,
        norm_files_matched: 0,
        norm_files_unmatched: 0,
        validation_violations: 0,
        validation_exact: 0,
        validation_candidate_set: 0,
        validation_unresolved: 0,
    };

    // One running set of per-family id offsets, shared across every batch
    // ingested into this snapshot regardless of which extractor produced
    // it: each C++ translation unit and each Rust crate instance is its own
    // extractor session with its own zero-based id counters (see
    // `codekb_store::FactOffsets`'s module docs), so every `ingest_batch`
    // call below goes through `offsets.shift` first.
    let mut offsets = FactOffsets::default();

    if let Some(compile_commands) = &config.cxx.compile_commands {
        extract_cxx(
            repo,
            compile_commands,
            store,
            snapshot,
            cxx_driver,
            &mut offsets,
            &mut summary,
        )?;
    }
    if config.rust.enabled {
        extract_rust(
            repo,
            config,
            store,
            snapshot,
            ra_worker,
            &mut offsets,
            &mut summary,
        )?;
    }
    extract_scip(repo, config, store, snapshot, &mut offsets, &mut summary)?;

    // Phase 5 normalization: build the snapshot-wide symbol identity
    // overlay (stable-key grouping, authority precedence, file-table
    // reconciliation) over every fact ingested above. A normalization
    // failure propagates with `?` and fails the update the same way any
    // other extraction failure does -- the new snapshot is demoted, the
    // previously active one is untouched (see this function's "Failure
    // semantics" doc comment).
    store.advance_snapshot(snapshot, SnapshotState::Normalizing)?;
    let norm_stats = codekb_normalize::normalize_snapshot(store, snapshot)?;
    summary.norm_session_symbols = norm_stats.session_symbols;
    summary.norm_symbols = norm_stats.norm_symbols;
    summary.norm_cross_context_groups = norm_stats.cross_context_groups;
    summary.norm_corroborated = norm_stats.corroborated;
    summary.norm_files_matched = norm_stats.files_matched;
    summary.norm_files_unmatched = norm_stats.files_unmatched;

    // Phase 6 semantic validation: check every base-fact invariant
    // docs/semantic-model.md promises over the snapshot just normalized.
    // Any violation fails the whole update -- an internally-inconsistent
    // snapshot must never be promoted to `Ready`/`Active` (plan/codekb.md
    // Phase 1: "an incomplete snapshot is never queryable as active",
    // restated as a Phase 6 release gate). `validate_snapshot` runs to
    // completion regardless of outcome, so `summary`'s resolution counts are
    // always populated, even on the failure path -- but note the update
    // returns `Err` before reaching `run`'s print statements in that case,
    // so `run`'s "Validation: N violations" line is only ever seen with
    // `N == 0`.
    store.advance_snapshot(snapshot, SnapshotState::Validating)?;
    let validation = codekb_validate::validate_snapshot(store, snapshot)?;
    summary.validation_violations = validation.violations.len();
    summary.validation_exact = validation.metrics.call_sites.exact;
    summary.validation_candidate_set = validation.metrics.call_sites.candidate_set;
    summary.validation_unresolved = validation.metrics.call_sites.unresolved;
    if !validation.violations.is_empty() {
        return Err(CliError::ValidationFailed {
            count: validation.violations.len(),
            rules_summary: summarize_violation_rules(&validation.violations),
        });
    }

    store.advance_snapshot(snapshot, SnapshotState::Ready)?;
    store.activate_snapshot(snapshot)?;

    Ok(summary)
}

/// Maximum number of distinct rule ids named in
/// [`CliError::ValidationFailed`]'s `rules_summary`.
const MAX_VIOLATION_RULES_IN_SUMMARY: usize = 3;

/// Summarizes `violations` for [`CliError::ValidationFailed`]: up to the
/// first [`MAX_VIOLATION_RULES_IN_SUMMARY`] distinct rule ids, in the order
/// they were found, joined by `", "`, with a trailing `", ..."` when more
/// distinct rules were found than fit.
fn summarize_violation_rules(violations: &[codekb_validate::Violation]) -> String {
    let mut distinct = Vec::new();
    for violation in violations {
        if !distinct.contains(&violation.rule) {
            distinct.push(violation.rule);
        }
        if distinct.len() >= MAX_VIOLATION_RULES_IN_SUMMARY {
            break;
        }
    }
    let total_distinct = violations
        .iter()
        .map(|violation| violation.rule)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if total_distinct > distinct.len() {
        format!("{}, ...", distinct.join(", "))
    } else {
        distinct.join(", ")
    }
}

/// Loads `compile_commands` (resolved against `repo`), interns each
/// resulting C++ build context, records its main file's content hash, and
/// -- when `cxx_driver` is `Some` -- runs `codekb-clang-driver` against it
/// and ingests the resulting facts.
///
/// A driver-level error ([`codekb_extract_cxx::ExtractCxxError`]: the
/// driver could not be spawned, its output violated the wire protocol, or
/// it timed out) is propagated with `?`, which fails the whole update the
/// same way any other extraction failure does (the new snapshot is demoted,
/// the previously active one is untouched). A driver session that completes
/// but reports `summary.failed` (the translation unit itself failed to
/// parse or compile) is *not* an error: it is recorded as a
/// [`codekb_store::ExtractorRunStatus::Failed`] extractor run and counted
/// in [`UpdateSummary::cxx_failed_shards`], and extraction continues with
/// the next context, so one bad translation unit does not take down an
/// otherwise-successful update (`plan/codekb.md` Phase 3: "Preserve
/// diagnostics from failed translation units").
fn extract_cxx(
    repo: &RepoRoot,
    compile_commands: &Path,
    store: &Store,
    snapshot: SnapshotId,
    cxx_driver: Option<&DriverConfig>,
    offsets: &mut FactOffsets,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let resolved = resolve_repo_relative(repo, compile_commands, "cxx.compile_commands")?;
    let contexts = codekb_build_cxx::load_compilation_database(&resolved)?;

    if cxx_driver.is_none() {
        summary.cxx_extraction_skipped = true;
    }

    for context in &contexts {
        let identity_hash = context.identity_hash();
        let payload = context.payload_json()?;
        let build_context =
            store.intern_build_context(snapshot, Language::Cxx, &identity_hash, &payload)?;
        increment(&mut summary.cxx_contexts)?;
        record_main_file(repo, &context.main_file, store, snapshot, summary)?;

        if let Some(driver) = cxx_driver {
            extract_cxx_shard(
                driver,
                &resolved,
                &context.main_file,
                build_context,
                &mut IngestSink {
                    store,
                    snapshot,
                    offsets,
                    summary,
                },
            )?;
        }
    }
    Ok(())
}

/// Bundles the per-snapshot state one extractor shard's ingestion updates:
/// the store to ingest into, which snapshot, the running per-fact-family id
/// offsets (see [`codekb_store::FactOffsets`]'s module docs), and the
/// [`UpdateSummary`] counters to update. Exists only to keep
/// [`extract_cxx_shard`]/[`extract_rust_shard`] under clippy's
/// too-many-arguments limit; it carries no state of its own beyond what its
/// caller already owns.
struct IngestSink<'a> {
    store: &'a Store,
    snapshot: SnapshotId,
    offsets: &'a mut FactOffsets,
    summary: &'a mut UpdateSummary,
}

/// Runs `codekb-clang-driver` for `main_file` (part of the `build_context`
/// interned from `compile_commands`), ingests every fact batch it streams
/// back (after shifting its ids past `sink.offsets`, so it cannot collide
/// with a batch already ingested into `sink.snapshot`), and records the
/// run's outcome. See [`extract_cxx`]'s doc comment for the
/// driver-error-vs-failed-shard distinction.
fn extract_cxx_shard(
    driver: &DriverConfig,
    compile_commands: &Path,
    main_file: &Path,
    build_context: BuildContextId,
    sink: &mut IngestSink<'_>,
) -> Result<(), CliError> {
    let mut extraction =
        codekb_extract_cxx::run_driver(driver, compile_commands, main_file, build_context)?;

    for batch in &mut extraction.batches {
        sink.offsets.shift(batch)?;
        let stats = sink.store.ingest_batch(sink.snapshot, batch)?;
        let batch_facts = stats
            .symbols
            .checked_add(stats.relations)
            .and_then(|total| total.checked_add(stats.call_sites))
            .ok_or(CliError::CountOverflow)?;
        sink.summary.cxx_facts = sink
            .summary
            .cxx_facts
            .checked_add(batch_facts)
            .ok_or(CliError::CountOverflow)?;
    }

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

    sink.store.record_extractor_run(
        sink.snapshot,
        Some(build_context),
        &extraction.header.extractor_name,
        &extraction.header.extractor_version,
        Some(extraction.header.protocol_version),
        status,
        diagnostics.as_deref(),
    )?;
    Ok(())
}

/// A short, human-readable summary of why an extractor shard failed: every
/// error-severity diagnostic's message, joined; or, if the extractor
/// reported none (a failure with no accompanying diagnostic), `reason` (its
/// own `summary.failure_reason`), or `fallback` if that is also absent.
/// Recorded as [`codekb_store::ExtractorRun::diagnostics`]. Shared between
/// [`extract_cxx_shard`] and [`extract_rust_shard`], since both extractors'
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

/// Probes the Rust toolchain, discovers this workspace's default build
/// contexts, interns each, records its crate root's content hash, and --
/// when `ra_worker` is `Some` -- runs `codekb-ra-worker` against it and
/// ingests the resulting facts.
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
/// otherwise-successful update (mirrors [`extract_cxx`]'s treatment of a
/// failed translation unit).
fn extract_rust(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    ra_worker: Option<&RaWorkerConfig>,
    offsets: &mut FactOffsets,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let workspace_root =
        resolve_repo_relative(repo, &config.rust.workspace_root, "rust.workspace_root")?;
    if !workspace_root.join("Cargo.toml").is_file() {
        summary.rust_skipped_no_manifest = true;
        return Ok(());
    }
    let toolchain = codekb_build_rust::probe_toolchain(&SystemRunner)?;
    let contexts = codekb_build_rust::discover_contexts(
        &workspace_root,
        &toolchain,
        config.rust.run_build_scripts,
    )?;

    if ra_worker.is_none() {
        summary.rust_extraction_skipped = true;
    }

    for context in &contexts {
        let identity_hash = context.identity_hash();
        let payload = context.payload_json()?;
        let build_context =
            store.intern_build_context(snapshot, Language::Rust, &identity_hash, &payload)?;
        increment(&mut summary.rust_contexts)?;
        record_main_file(repo, &context.crate_root, store, snapshot, summary)?;

        if let Some(worker) = ra_worker {
            extract_rust_shard(
                worker,
                &workspace_root,
                build_context,
                context,
                &mut IngestSink {
                    store,
                    snapshot,
                    offsets,
                    summary,
                },
            )?;
        }
    }
    Ok(())
}

/// Runs `codekb-ra-worker` for `context` (interned as `build_context`),
/// ingests every fact batch it streams back (after shifting its ids past
/// `sink.offsets`, so it cannot collide with a batch already ingested into
/// `sink.snapshot`), and records the run's outcome. See [`extract_rust`]'s
/// doc comment for the worker-error-vs-failed-shard distinction.
fn extract_rust_shard(
    worker: &RaWorkerConfig,
    workspace_root: &Path,
    build_context: BuildContextId,
    context: &RustBuildContext,
    sink: &mut IngestSink<'_>,
) -> Result<(), CliError> {
    let target = rust_target_for(context);
    let mut extraction = codekb_extract_rust::run_worker(
        worker,
        workspace_root,
        build_context,
        &context.package_name,
        &target,
    )?;

    for batch in &mut extraction.batches {
        sink.offsets.shift(batch)?;
        let stats = sink.store.ingest_batch(sink.snapshot, batch)?;
        let batch_facts = stats
            .symbols
            .checked_add(stats.relations)
            .and_then(|total| total.checked_add(stats.call_sites))
            .ok_or(CliError::CountOverflow)?;
        sink.summary.rust_facts = sink
            .summary
            .rust_facts
            .checked_add(batch_facts)
            .ok_or(CliError::CountOverflow)?;
    }

    let status = if extraction.summary.failed {
        increment(&mut sink.summary.rust_failed_shards)?;
        ExtractorRunStatus::Failed
    } else {
        ExtractorRunStatus::Succeeded
    };
    let diagnostics = extraction.summary.failed.then(|| {
        summarize_error_diagnostics(
            &extraction.diagnostics,
            extraction.summary.failure_reason.as_deref(),
            "crate instance failed with no diagnostic detail",
        )
    });

    sink.store.record_extractor_run(
        sink.snapshot,
        Some(build_context),
        &extraction.header.extractor_name,
        &extraction.header.extractor_version,
        Some(extraction.header.protocol_version),
        status,
        diagnostics.as_deref(),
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
    offsets: &mut FactOffsets,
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
            let mut import = index.import(language, build_context, &mut resolver)?;

            if !skipped_documents_recorded {
                summary.scip_skipped_documents = summary
                    .scip_skipped_documents
                    .checked_add(import.skipped_documents)
                    .ok_or(CliError::CountOverflow)?;
                skipped_documents_recorded = true;
            }

            offsets.shift(&mut import.batch)?;
            let stats = store.ingest_batch(snapshot, &import.batch)?;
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
    }
}

/// Resolves a SCIP document's `relative_path` against `repo`'s root,
/// hashing and recording the file when it exists there.
///
/// Mirrors [`record_main_file`]'s missing-file tolerance, but returns the
/// [`FileId`] directly (as [`codekb_scip::FileResolver`] requires) instead
/// of updating an [`UpdateSummary`] counter: [`ScipImport::unresolved_files`]
/// (docs on [`codekb_scip::ScipImport`]) already reports this count back to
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

/// Resolves `relative` (a configuration path, expected to be relative to
/// `repo`) against `repo`'s root, rejecting the result if it lexically
/// escapes the root.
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

/// Increments `*counter` by one, propagating a [`CliError::CountOverflow`]
/// instead of wrapping.
fn increment(counter: &mut usize) -> Result<(), CliError> {
    *counter = counter.checked_add(1).ok_or(CliError::CountOverflow)?;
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
    use codekb_core::{
        CONFIG_VERSION, CxxSection, RepositorySection, RustSection, ScipSection, init_repository,
    };
    use codekb_schema::SnapshotState;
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
                compile_commands: Some(PathBuf::from("compile_commands.json")),
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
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

        let summary = run_update(&repo, &config, &store, None, None).unwrap();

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

        let summary = run_update(&repo, &config, &store, None, None).unwrap();

        assert!(summary.rust_skipped_no_manifest);
        assert_eq!(summary.rust_contexts, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
    }

    #[test]
    fn failed_update_leaves_previously_active_snapshot_unchanged() {
        let repo = temp_repo("failed-update");
        let good_config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(&repo, &good_config, &store, None, None).unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.cxx.compile_commands = Some(PathBuf::from("does/not/exist.json"));

        let before = store.list_snapshots().unwrap();
        let err = run_update(&repo, &bad_config, &store, None, None).unwrap_err();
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
        config.cxx.compile_commands = Some(PathBuf::from("../outside.json"));
        let store = Store::open(&repo.db_path()).unwrap();

        let err = run_update(&repo, &config, &store, None, None).unwrap_err();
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
        }
    }

    #[test]
    fn scip_index_is_imported_into_the_active_snapshot() {
        let repo = temp_repo("scip-happy-path");
        let config = config_with_scip_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None).unwrap();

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

        let first = run_update(&repo, &good_config, &store, None, None).unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.scip.indexes = vec![PathBuf::from("does/not/exist.scip")];

        let before = store.list_snapshots().unwrap();
        let err = run_update(&repo, &bad_config, &store, None, None).unwrap_err();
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
                compile_commands: Some(PathBuf::from("compile_commands.json")),
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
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
                compile_commands: Some(PathBuf::from("compile_commands.json")),
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
        }
    }

    #[test]
    fn cxx_extraction_happy_path_ingests_facts_and_records_a_succeeded_run() {
        let driver = real_cxx_driver_config();
        let repo = temp_repo("cxx-happy-path");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, Some(&driver), None).unwrap();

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

        let summary = run_update(&repo, &config, &store, Some(&driver), None).unwrap();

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

    #[test]
    fn cxx_extraction_absent_driver_is_skipped_not_fatal() {
        // No `DriverConfig` is even constructed here: `run_update` takes
        // `cxx_driver: Option<&DriverConfig>` directly (rather than
        // resolving it from `$CODEKB_CLANG_DRIVER`/the default build
        // location itself), so the driver-absent path is exercised simply
        // by passing `None` -- no process environment to fight with.
        let repo = temp_repo("cxx-driver-absent");
        let config = config_with_member_calls_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None).unwrap();

        assert!(summary.cxx_extraction_skipped);
        assert_eq!(summary.cxx_facts, 0);
        assert_eq!(summary.cxx_failed_shards, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert!(
            runs.is_empty(),
            "no extractor run should be recorded when the driver is unavailable"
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
            },
            scip: ScipSection::default(),
        }
    }

    /// Invokes `cargo build -p codekb-ra-worker`, panicking if it fails.
    /// Called through a shared `Once` so concurrently running tests share
    /// one build rather than racing to build it multiple times. Mirrors
    /// `build_cxx_driver_once` above; `codekb-ra-worker` is an ordinary
    /// workspace binary (plain `cargo build`, not
    /// `tools/build-clang-driver.sh`'s `CMake` invocation).
    fn build_ra_worker_once(release: bool) {
        static BUILD_ONCE: std::sync::Once = std::sync::Once::new();
        BUILD_ONCE.call_once(|| {
            let mut command = std::process::Command::new("cargo");
            command.args(["build", "-p", "codekb-ra-worker"]);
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
    fn built_ra_worker_binary() -> PathBuf {
        let current_exe = std::env::current_exe().unwrap();
        let profile_dir = current_exe
            .parent() // target/{debug,release}/deps
            .unwrap()
            .parent() // target/{debug,release}
            .unwrap()
            .to_path_buf();
        let release = profile_dir.file_name().and_then(|name| name.to_str()) == Some("release");
        let candidate = profile_dir.join("codekb-ra-worker");
        if !candidate.is_file() {
            build_ra_worker_once(release);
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

        let summary = run_update(&repo, &config, &store, None, Some(&worker)).unwrap();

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
        assert!(runs[0].diagnostics.is_none());
    }

    #[test]
    fn rust_extraction_absent_worker_is_skipped_not_fatal() {
        // No `RaWorkerConfig` is even constructed here: `run_update` takes
        // `ra_worker: Option<&RaWorkerConfig>` directly, so the
        // worker-absent path is exercised simply by passing `None` -- no
        // process environment to fight with (mirrors
        // `cxx_extraction_absent_driver_is_skipped_not_fatal` above).
        let repo = temp_repo("rust-worker-absent");
        let config = config_with_rust_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store, None, None).unwrap();

        assert!(summary.rust_extraction_skipped);
        assert_eq!(summary.rust_facts, 0);
        assert_eq!(summary.rust_failed_shards, 0);
        assert_eq!(summary.rust_contexts, 1);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let runs = store.extractor_runs(summary.snapshot).unwrap();
        assert!(
            runs.is_empty(),
            "no extractor run should be recorded when the worker is unavailable"
        );
    }
}
