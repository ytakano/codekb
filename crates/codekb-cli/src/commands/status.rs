//! `codekb status`: report the repository's active snapshot and, with
//! `--semantic`, a semantic-coverage summary (`plan/codekb.md` Phase 10)
//! derived from the extractor runs recorded against the active snapshot.

use std::collections::BTreeSet;
use std::path::Path;

use codekb_core::{Config, RepoRoot};
use codekb_schema::{BuildContextId, Language};
use codekb_store::{ExtractorRunStatus, Store};

use super::resolve_dir;
use crate::error::CliError;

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
        let summary = super::super::update::run_update(&repo, &config, &store, None, None).unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        run(Some(repo.path()), true).unwrap();
    }
}
