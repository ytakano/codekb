//! `codekb validate`: run Phase 6 semantic validation against the
//! repository's active snapshot and report every invariant violation plus
//! quality metrics (`plan/codekb.md` Phase 6: "Semantic Validation and
//! Quality Gates").
//!
//! Mirrors `codekb doctor`'s never-stop-at-the-first-failure convention: a
//! violation is a validation *result*, not a [`CliError`] -- only a failure
//! to resolve `--dir`, open the repository, or read the snapshot store
//! surfaces as an error. Overall pass/fail is encoded directly in the
//! returned [`ExitCode`]: `SUCCESS` when there are no violations, `FAILURE`
//! otherwise, exactly like `codekb doctor`.

use std::path::Path;
use std::process::ExitCode;

use codekb_core::RepoRoot;
use codekb_store::Store;
use codekb_validate::{Metrics, validate_snapshot};

use super::resolve_dir;
use crate::error::CliError;

/// Runs `codekb validate --dir <dir> [--semantic]`.
///
/// Validates the repository's *active* snapshot; there is no snapshot
/// selector yet, so a repository without an active snapshot (never updated,
/// or every update so far failed) prints a note and exits successfully
/// rather than treating "nothing to validate" as a violation.
///
/// `--semantic` is reserved for a future, more expensive validation pass
/// (differential checks against a labeled reference corpus --
/// `codekb-bench`'s territory, plan/codekb.md Phase 6). Today it is accepted
/// for forward compatibility but does not change behavior:
/// [`validate_snapshot`] already runs its full invariant and metrics pass
/// unconditionally.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, opening the snapshot
/// database, or reading the active snapshot's facts fails.
pub fn run(dir: Option<&Path>, semantic: bool) -> Result<ExitCode, CliError> {
    let _ = semantic; // reserved; see doc comment above.
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let store = Store::open(&repo.db_path())?;

    let Some(snapshot) = store.active_snapshot()? else {
        println!("No active snapshot. Run `codekb update` first.");
        return Ok(ExitCode::SUCCESS);
    };

    let report = validate_snapshot(&store, snapshot)?;
    print_metrics(&report.metrics);
    for violation in &report.violations {
        println!("violation: {}: {}", violation.rule, violation.detail);
    }

    Ok(if report.violations.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Prints [`Metrics`] in the same shape `codekb update`'s summary uses (see
/// `commands::update::run`), so `codekb validate`'s output is recognizable
/// against an update's own validation summary line.
fn print_metrics(metrics: &Metrics) {
    println!(
        "Validation metrics: {} symbols, {} relations",
        metrics.symbols, metrics.relations
    );
    println!(
        "  call sites: exact={} candidate_set={} unresolved={} unresolved_rate={:.3}",
        metrics.call_sites.exact,
        metrics.call_sites.candidate_set,
        metrics.call_sites.unresolved,
        metrics.unresolved_rate
    );
    println!(
        "  facts_with_source_span={:.3}",
        metrics.facts_with_source_span
    );
    println!(
        "  contexts: discovered={} indexed={} failed={}",
        metrics.contexts.discovered, metrics.contexts.indexed, metrics.contexts.failed
    );
    println!(
        "  norm: session_symbols={} norm_symbols={} cross_context_groups={}",
        metrics.norm.session_symbols, metrics.norm.norm_symbols, metrics.norm.cross_context_groups
    );
    println!(
        "  symbols by language: cxx={} rust={} c={}",
        metrics.symbols_by_language.cxx,
        metrics.symbols_by_language.rust,
        metrics.symbols_by_language.c
    );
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

    use codekb_core::{Config, init_repository};

    use super::*;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-validate-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        let mut config = Config::default_for(tag);
        config.rust.enabled = false;
        init_repository(&root, &config).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    #[test]
    fn run_without_an_active_snapshot_succeeds() {
        let repo = temp_repo("no-snapshot");
        let code = run(Some(repo.path()), false).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn run_against_a_valid_active_snapshot_exits_success() {
        let repo = temp_repo("valid-snapshot");
        let config = Config::load(&repo.config_path()).unwrap();
        let store = Store::open(&repo.db_path()).unwrap();
        let summary = super::super::update::run_update(
            &repo, &config, &store, None, None, false, 1, None, None,
        )
        .unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));

        let code = run(Some(repo.path()), false).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
    }
}
