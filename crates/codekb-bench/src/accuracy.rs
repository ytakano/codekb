//! Accuracy bench: runs `codekb-clang-driver` directly (via
//! `codekb-extract-cxx`, never through the `codekb` binary) over every C++
//! fixture and checks the result against its `expected/facts.toml` via
//! [`codekb_fixtures::check`].
//!
//! [`check_cxx_fixture`] mirrors `codekb-extract-cxx/tests/golden.rs`'s
//! harness (including its three fixture-specific exceptions for merge-time
//! and coordinator-scope expectations a single-translation-unit driver
//! cannot satisfy on its own -- see that file's module docs for the full
//! rationale), so this bench's accuracy number is the same golden-suite
//! pass criterion that test enforces, exposed here as a benchable metric
//! (pass/total) rather than a hard test failure.

use std::path::PathBuf;
use std::sync::Arc;

use codekb_extract_cxx::{CxxExtraction, DriverConfig, KnownBlocks, run_driver};
use codekb_fixtures::{Fixture, FixtureLanguage, TRANSLATION_UNIT_PLACEHOLDER};
use codekb_schema::{BuildContextId, DiagnosticSeverity, FactBatch};
use serde::Serialize;

use crate::error::BenchError;

/// The `--repo-root` this bench passes to the driver for `fixture`, mirroring
/// `codekb-extract-cxx/tests/golden.rs`'s `repo_root_for` byte-for-byte (see
/// that file's doc comment): the fixture's own directory, except
/// `external_header_filter`, which is scoped to its `repo/` subdirectory so
/// its sibling `-I`-included header is exercised as external. Kept in sync
/// with `golden.rs` so this bench's accuracy number stays the same
/// golden-suite pass criterion that test enforces.
fn repo_root_for(fixture: &Fixture) -> PathBuf {
    if fixture.name == "external_header_filter" {
        fixture.dir.join("repo")
    } else {
        fixture.dir.clone()
    }
}

/// One fixture's accuracy-check outcome.
#[derive(Debug, Clone, Serialize)]
pub struct FixtureOutcome {
    /// Fixture directory name (`fixtures/cxx/<name>`).
    pub name: String,
    /// Whether every assertion in the fixture's `expected/facts.toml` was
    /// satisfied.
    pub passed: bool,
    /// Human-readable descriptions of every unsatisfied assertion; empty
    /// when `passed` is `true`.
    pub problems: Vec<String>,
}

/// Full accuracy-bench result: one [`FixtureOutcome`] per C++ fixture.
#[derive(Debug, Clone, Serialize)]
pub struct AccuracyReport {
    pub fixtures: Vec<FixtureOutcome>,
}

impl AccuracyReport {
    /// Number of fixtures that fully satisfied their `expected/facts.toml`.
    #[must_use]
    pub fn passed(&self) -> usize {
        self.fixtures
            .iter()
            .filter(|fixture| fixture.passed)
            .count()
    }

    /// Total number of fixtures checked.
    #[must_use]
    pub fn total(&self) -> usize {
        self.fixtures.len()
    }
}

/// Runs the accuracy bench over every C++ fixture `codekb_fixtures::discover`
/// finds under `repo_root`, running `codekb-clang-driver` (as configured by
/// `driver_config`) directly against each one.
///
/// # Errors
///
/// Returns [`BenchError::Fixture`] if the fixture matrix cannot be
/// discovered or parsed. A single fixture's own driver/checker failures are
/// recorded in its [`FixtureOutcome::problems`] instead of aborting the
/// whole run.
pub fn run_accuracy_bench(
    repo_root: &std::path::Path,
    driver_config: &DriverConfig,
) -> Result<AccuracyReport, BenchError> {
    let fixtures = codekb_fixtures::discover(repo_root)?;
    let mut outcomes = Vec::new();
    for fixture in fixtures {
        if fixture.language != FixtureLanguage::Cxx {
            continue;
        }
        let name = fixture.name.clone();
        let problems = check_cxx_fixture(driver_config, fixture);
        outcomes.push(FixtureOutcome {
            name,
            passed: problems.is_empty(),
            problems,
        });
    }
    Ok(AccuracyReport { fixtures: outcomes })
}

/// Runs the driver once per `compile_commands.json` entry of `fixture`,
/// then checks the pooled result against `fixture.expected`, applying the
/// same three harness exceptions as
/// `codekb-extract-cxx/tests/golden.rs`. Returns one human-readable problem
/// string per unsatisfied assertion; empty means the fixture is fully
/// satisfied.
#[must_use]
pub fn check_cxx_fixture(config: &DriverConfig, fixture: Fixture) -> Vec<String> {
    let mut problems = Vec::new();
    let compile_commands = fixture.dir.join("compile_commands.json");
    let repo_root = repo_root_for(&fixture);

    let contexts = match codekb_build_cxx::load_compilation_database(&compile_commands) {
        Ok(loaded) => loaded.contexts,
        Err(err) => {
            problems.push(format!(
                "{}: failed to load {}: {err}",
                fixture.name,
                compile_commands.display()
            ));
            return problems;
        }
    };

    // Fresh and never populated: this bench pools every group's facts
    // unconditionally (below), so nothing here should ever be streaming-
    // dropped -- see the `None` handling in that pooling loop.
    let known_blocks = Arc::new(KnownBlocks::default());
    let mut extractions: Vec<CxxExtraction> = Vec::new();
    for context in &contexts {
        match run_driver(
            config,
            &compile_commands,
            &context.main_file,
            BuildContextId(0),
            Some(&repo_root),
            None,
            &known_blocks,
        ) {
            Ok(extraction) => extractions.push(extraction),
            Err(err) => problems.push(format!(
                "{}: driver error extracting {}: {err}",
                fixture.name,
                context.main_file.display()
            )),
        }
    }
    // A driver-level error (spawn/protocol/timeout) is not something the
    // checker can meaningfully reason about; report it directly rather than
    // pooling a partial set of extractions.
    if !problems.is_empty() {
        return problems;
    }

    let mut expected = fixture.expected;
    match fixture.name.as_str() {
        "parse_failure" => {
            drop_translation_unit_expectation(&mut expected);
            assert_some_translation_unit_failed(&extractions, &fixture.name, &mut problems);
        }
        "missing_build_context" => {
            expected
                .unresolved
                .retain(|u| !(u.within == "uncovered" && u.reason == "missing_build_context"));
            if any_batch_file_matches(&extractions, "uncovered.cpp") {
                problems.push(format!(
                    "{}: no pooled batch should reference uncovered.cpp -- it has no compile \
                     command, so the driver should never even see it",
                    fixture.name
                ));
            }
        }
        "partial_candidates" => {
            drop_translation_unit_expectation(&mut expected);
            for call in &mut expected.calls {
                if call.completeness.as_deref() == Some("partial") {
                    call.completeness = Some("complete_within_build_context".to_owned());
                }
            }
            assert_some_translation_unit_failed(&extractions, &fixture.name, &mut problems);
        }
        _ => {
            for extraction in &extractions {
                if extraction.summary.failed {
                    problems.push(format!(
                        "{}: translation unit unexpectedly reported summary.failed = true \
                         (diagnostics: {:?})",
                        fixture.name, extraction.diagnostics
                    ));
                }
            }
        }
    }

    let mut batches: Vec<FactBatch> = Vec::new();
    for group in extractions.into_iter().flat_map(|e| e.groups) {
        match group.batch {
            Some(batch) => batches.push(batch),
            None => problems.push(format!(
                "{}: a group's batch was unexpectedly streaming-dropped (known_blocks was \
                 fresh and empty for this run)",
                fixture.name
            )),
        }
    }
    for violation in codekb_fixtures::check(&expected, &batches) {
        problems.push(format!("{}: {violation}", fixture.name));
    }
    problems
}

/// Drops every `[[unresolved]]` expectation whose `within` is the
/// whole-translation-unit placeholder: [`codekb_fixtures::check`] never
/// matches it against facts, and harness exceptions 1 and 3 assert the
/// underlying parse failure directly instead (see
/// [`assert_some_translation_unit_failed`]).
fn drop_translation_unit_expectation(expected: &mut codekb_fixtures::ExpectedFacts) {
    expected
        .unresolved
        .retain(|u| u.within != TRANSLATION_UNIT_PLACEHOLDER);
}

/// Harness exceptions 1 and 3 (`parse_failure`/`partial_candidates`):
/// asserts that at least one of this fixture's translation units reported
/// `summary.failed = true` alongside an error-severity diagnostic, pushing
/// a problem to `problems` if none did.
fn assert_some_translation_unit_failed(
    extractions: &[CxxExtraction],
    fixture_name: &str,
    problems: &mut Vec<String>,
) {
    let any_failed_with_error = extractions.iter().any(|extraction| {
        extraction.summary.failed
            && extraction
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
    });
    if !any_failed_with_error {
        problems.push(format!(
            "{fixture_name}: expected at least one translation unit to report \
             summary.failed = true with an error-severity diagnostic, but none did"
        ));
    }
}

/// Harness exception 2 (`missing_build_context`): whether any pooled
/// batch's file table records a path ending in `suffix`.
fn any_batch_file_matches(extractions: &[CxxExtraction], suffix: &str) -> bool {
    extractions
        .iter()
        .flat_map(|extraction| &extraction.groups)
        .filter_map(|group| group.batch.as_ref())
        .flat_map(|batch| &batch.files)
        .any(|file| file.relative_path.ends_with(suffix))
}
