//! `codekb status`: report the repository's active snapshot and, with
//! `--semantic`, a semantic-coverage summary (`plan/codekb.md` Phase 10)
//! derived from the extractor runs recorded against the active snapshot.

use std::collections::BTreeSet;
use std::path::Path;

use codekb_core::{Config, RepoRoot};
use codekb_schema::{BuildContextId, Language, SnapshotId};
use codekb_store::{ExtractorRunStatus, Store};

use super::resolve_dir;
use super::update::{hash_input_file, is_pseudo_file_path};
use crate::error::CliError;

/// Above which [`print_stale_contexts`] skips its per-file hash check
/// entirely (`plan/codekb.md` Phase 11: "hash check bounded"). A snapshot
/// recording more files than this would make `codekb status --semantic`
/// re-hash a large fraction of the repository on every invocation, turning
/// a status query into an extraction-sized amount of I/O; skipping with an
/// explicit note keeps that cost bounded and visible rather than silently
/// slow.
const MAX_FILES_FOR_STALE_CHECK: usize = 10_000;

/// Above which [`print_stale_contexts`] stops naming individual stale
/// contexts (`plan/codekb.md` Phase 11: "up to 5 named contexts").
const MAX_NAMED_STALE_CONTEXTS: usize = 5;

/// Runs `codekb status --dir <dir> [--semantic]`.
///
/// Informational: exits successfully (status code `0`) whether or not an
/// active snapshot exists.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, configuration loading, or
/// opening the snapshot database fails.
pub fn run(dir: Option<&Path>, semantic: bool) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let config = Config::load(&repo.config_path())?;
    let store = Store::open(&repo.db_path())?;

    println!("Repository: {}", repo.path().display());
    if let Some(name) = &config.repository.name {
        println!("Name: {name}");
    }

    let mut coverage = Coverage::default();
    if let Some(active) = store.active_snapshot()? {
        let meta = store.snapshot_meta(active)?;
        println!("Active snapshot: {}", meta.id.0);
        println!("  Schema version: {}", meta.schema_version);
        println!("  Tool version: {}", meta.tool_version);
        println!("  Created at: {}", meta.created_at);
        match &meta.activated_at {
            Some(activated_at) => println!("  Activated at: {activated_at}"),
            None => println!("  Activated at: (not recorded)"),
        }

        let contexts = store.build_contexts(active)?;
        let cxx_count = contexts
            .iter()
            .filter(|(_, language, _)| *language == Language::Cxx)
            .count();
        let rust_count = contexts
            .iter()
            .filter(|(_, language, _)| *language == Language::Rust)
            .count();
        println!("  C++ build contexts: {cxx_count}");
        println!("  Rust build contexts: {rust_count}");

        coverage.discovered = contexts.len();
        for run in store.extractor_runs(active)? {
            if let Some(context) = run.build_context {
                match run.status {
                    ExtractorRunStatus::Succeeded => coverage.indexed.insert(context),
                    ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut => {
                        coverage.failed.insert(context)
                    }
                };
            }
        }
    } else {
        println!("No active snapshot. Run `codekb update` first.");
    }

    if semantic {
        print_semantic_coverage(&coverage);
        if let Some(active) = store.active_snapshot()? {
            print_stale_contexts(&store, &repo, active)?;
        }
    }

    println!("Snapshots:");
    for (id, state) in store.list_snapshots()? {
        println!("  {} - {state:?}", id.0);
    }

    Ok(())
}

/// Semantic-coverage tallies for the active snapshot, derived from the
/// recorded extractor runs (`plan/codekb.md` Phase 10's `semantic_coverage`
/// metadata).
#[derive(Debug, Default)]
struct Coverage {
    discovered: usize,
    indexed: BTreeSet<BuildContextId>,
    failed: BTreeSet<BuildContextId>,
}

/// The result of [`compute_stale_contexts`]: either the check ran (naming
/// every stale build context it found), or it was skipped because
/// `snapshot` records more files than [`MAX_FILES_FOR_STALE_CHECK`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StaleReport {
    /// The check ran; every `(context, language)` found stale, in
    /// [`codekb_store::Store::build_contexts`] order.
    Checked(Vec<(BuildContextId, Language)>),
    /// The check did not run: `snapshot` records more than
    /// [`MAX_FILES_FOR_STALE_CHECK`] files.
    Skipped {
        /// How many files `snapshot` records (for the printed note).
        total_files: usize,
    },
}

/// Computes which of `snapshot`'s build contexts are stale (`plan/codekb.md`
/// Phase 11: "`codekb status --semantic` reports stale contexts").
///
/// A build context is stale iff any real file its own shard referenced
/// ([`codekb_store::Store::shard_file_paths`], repo-relative or absolute --
/// see [`hash_input_file`]) either was never recorded with a content hash,
/// is missing on disk now, or hashes differently now than the hash
/// recorded for it in `snapshot`. A Clang scratch-buffer name like
/// `<built-in>` ([`is_pseudo_file_path`]) is not a real file and is
/// excluded from this check entirely, the same as it is from
/// `codekb update`'s own shard-reuse decision (`decide_shard`). Bounded per
/// [`MAX_FILES_FOR_STALE_CHECK`]: a snapshot recording more files than that
/// returns [`StaleReport::Skipped`] rather than re-hashing an unbounded
/// fraction of the repository on every `status` call.
///
/// Split out from [`print_stale_contexts`] (pure computation, no I/O other
/// than the store/filesystem reads the check itself requires) so it is
/// unit-testable without capturing `println!` output.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads can produce.
pub(crate) fn compute_stale_contexts(
    store: &Store,
    repo: &RepoRoot,
    snapshot: SnapshotId,
) -> Result<StaleReport, CliError> {
    let total_files = store.files(snapshot)?.len();
    if total_files > MAX_FILES_FOR_STALE_CHECK {
        return Ok(StaleReport::Skipped { total_files });
    }

    let mut stale = Vec::new();
    for (context, language, _identity_hash) in store.build_contexts(snapshot)? {
        let paths = store.shard_file_paths(snapshot, context)?;
        let mut is_stale = false;
        for relative_path in &paths {
            if is_pseudo_file_path(relative_path) {
                continue;
            }
            let current = hash_input_file(repo, relative_path);
            let unchanged = match (store.file_hash(snapshot, relative_path)?, current) {
                (Some(recorded), Some(current)) => recorded == current,
                (None, _) | (_, None) => false,
            };
            if !unchanged {
                is_stale = true;
                break;
            }
        }
        if is_stale {
            stale.push((context, language));
        }
    }
    Ok(StaleReport::Checked(stale))
}

/// Prints the `--semantic` stale-contexts line, from [`compute_stale_contexts`].
fn print_stale_contexts(
    store: &Store,
    repo: &RepoRoot,
    snapshot: SnapshotId,
) -> Result<(), CliError> {
    match compute_stale_contexts(store, repo, snapshot)? {
        StaleReport::Skipped { total_files } => println!(
            "Stale contexts: skipped ({total_files} files recorded exceeds the \
             {MAX_FILES_FOR_STALE_CHECK}-file bound)"
        ),
        StaleReport::Checked(stale) => {
            println!("Stale contexts: {}", stale.len());
            for (context, language) in stale.iter().take(MAX_NAMED_STALE_CONTEXTS) {
                println!(
                    "  build_context {} ({})",
                    context.0,
                    match language {
                        Language::Cxx => "cxx",
                        Language::Rust => "rust",
                        Language::C => "c",
                    }
                );
            }
            if stale.len() > MAX_NAMED_STALE_CONTEXTS {
                let more = stale
                    .len()
                    .checked_sub(MAX_NAMED_STALE_CONTEXTS)
                    .ok_or(CliError::CountOverflow)?;
                println!("  ... and {more} more");
            }
        }
    }
    Ok(())
}

/// Prints the `--semantic` coverage section.
///
/// A build context counts as indexed when at least one extractor run against
/// it succeeded, and as failed when it has runs and none succeeded. Contexts
/// with no runs at all (extraction unavailable or not yet implemented for
/// their language) are reported separately so partial coverage stays
/// explicit.
fn print_semantic_coverage(coverage: &Coverage) {
    let failed_only: BTreeSet<_> = coverage.failed.difference(&coverage.indexed).collect();
    let touched = coverage.indexed.len().saturating_add(failed_only.len());
    let unindexed = coverage.discovered.saturating_sub(touched);
    println!("Semantic coverage:");
    println!(
        "  discovered={} indexed={} failed={}",
        coverage.discovered,
        coverage.indexed.len(),
        failed_only.len()
    );
    if unindexed > 0 {
        println!("  contexts without extraction: {unindexed} (no extractor ran against them)");
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::fs;

    use codekb_core::{RustSection, init_repository};

    use super::*;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-status-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        let mut config = Config::default_for(tag);
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        init_repository(&root, &config).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    #[test]
    fn run_without_snapshots_succeeds() {
        let repo = temp_repo("no-snapshots");
        run(Some(repo.path()), false).unwrap();
    }

    #[test]
    fn run_semantic_succeeds_without_snapshots() {
        let repo = temp_repo("semantic-no-snapshots");
        run(Some(repo.path()), true).unwrap();
    }

    #[test]
    fn run_reports_active_snapshot_after_update() {
        let repo = temp_repo("with-update");
        let config = Config::load(&repo.config_path()).unwrap();
        let store = Store::open(&repo.db_path()).unwrap();
        let summary = super::super::update::run_update(
            &repo, &config, &store, None, None, false, 1, None, None,
        )
        .unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        run(Some(repo.path()), true).unwrap();
    }
}
