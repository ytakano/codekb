//! Golden fixture harness (plan/codekb.md Phase 3/6): runs the real
//! `codekb-clang-driver` over every `fixtures/cxx/*` fixture's
//! `compile_commands.json` (one driver invocation per entry), pools the
//! resulting fact batches per fixture, and checks them against the
//! fixture's `expected/facts.toml` with [`codekb_fixtures::check`].
//!
//! Three fixtures encode expectations that are not the driver's own job to
//! satisfy -- they describe merge-time (cross-translation-unit) or
//! coordinator-scope (build-discovery) judgments the single-TU driver
//! cannot make on its own. Those exceptions are handled *here*, by
//! transforming the fixture's `ExpectedFacts` (or asserting something
//! driver-level instead) before calling the generic checker, so
//! `codekb_fixtures::check` itself stays free of fixture-specific
//! knowledge:
//!
//! 1. `parse_failure`: its `[[unresolved]]` with
//!    `within = "<translation_unit>"` asserts that the whole translation
//!    unit failed to parse, which is not a call site at all; dropped from
//!    the checker input, and asserted directly against
//!    `ExtractorSummary::failed` plus an error-severity diagnostic instead.
//! 2. `missing_build_context`: `compile_commands.json` only covers
//!    `covered.cpp`, so `uncovered.cpp` is never even given to the driver
//!    (no compile command -> no driver run, a coordinator-level fact, not
//!    an extraction-level one); its `[[unresolved]]` naming `uncovered` is
//!    dropped from the checker input, and this harness instead asserts
//!    that no pooled batch's file table ever mentions `uncovered.cpp`.
//! 3. `partial_candidates`: the expected `completeness = "partial"` is a
//!    merge-time classification across `good.cpp` and the unparseable
//!    `broken.cpp`; at the single-TU driver level the same call site is
//!    only ever `complete_within_build_context` (widening/degrading it
//!    requires seeing every build context in the repository at once, the
//!    normalizer/coordinator's job). The expected call's completeness is
//!    rewritten before checking, and its own
//!    `within = "<translation_unit>"` expectation (for `broken.cpp`)
//!    follows exception 1.
//!
//! Every other fixture is checked verbatim.
//!
//! Every fixture is run with `--repo-root` set (see [`repo_root_for`]):
//! defaulting to the fixture's own directory, which matches production
//! (`codekb update` always passes the repository root it was invoked
//! against) and changes nothing for every existing fixture, since every
//! file each of them references already lives under its own directory.
//! `external_header_filter` is the deliberate exception, proving the C++
//! "external-header volume bound" (plan/codekb.md item 24): its
//! `--repo-root` is scoped to a *subdirectory*, so its `-I`-included header
//! -- a sibling of that subdirectory, still inside the fixture but outside
//! repo-root -- is treated as external.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use codekb_extract_cxx::{
    CxxExtraction, DRIVER_ENV_VAR, DriverConfig, KnownBlocks, locate_driver, run_driver,
};
use codekb_fixtures::{Fixture, FixtureLanguage, TRANSLATION_UNIT_PLACEHOLDER};
use codekb_schema::{BuildContextId, DiagnosticSeverity, FactBatch};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
///
/// Duplicated from `tests/driver_integration.rs` rather than factored into
/// a shared helper crate: each integration-test file already compiles to
/// its own binary, and this is the same small (~20 line) bootstrap
/// `driver_integration.rs`'s own doc comment describes.
fn build_driver(repo_root: &Path) {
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
}

/// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`,
/// building it first if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_config() -> DriverConfig {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && locate_driver(Some(&repo_root)).is_none() {
        BUILD_ONCE.call_once(|| build_driver(&repo_root));
    }
    let binary = locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found at the default build location after \
             running tools/build-clang-driver.sh, and {DRIVER_ENV_VAR} is unset"
        )
    });
    DriverConfig::new(binary)
}

/// The `--repo-root` this harness passes to the driver for `fixture`: the
/// fixture's own directory by default, matching production (`codekb
/// update` always passes the repository root it runs against, see
/// `codekb-cli/src/commands/update.rs::extract_cxx_shard`) -- every
/// existing fixture is entirely self-contained under its own directory, so
/// this changes nothing for them. `external_header_filter` is scoped to its
/// `repo/` subdirectory specifically, so its `-I`-included header (a
/// sibling of `repo/`) falls outside repo-root, exercising the filter this
/// module's doc comment describes.
fn repo_root_for(fixture: &Fixture) -> PathBuf {
    if fixture.name == "external_header_filter" {
        fixture.dir.join("repo")
    } else {
        fixture.dir.clone()
    }
}

/// Runs the driver once per `compile_commands.json` entry of `fixture`,
/// then checks the pooled result against `fixture.expected`, applying this
/// fixture's harness exception (if any). Returns one human-readable problem
/// string per unsatisfied assertion; empty means the fixture is fully
/// satisfied.
fn check_fixture(config: &DriverConfig, fixture: Fixture) -> Vec<String> {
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

    // Fresh and never populated: this harness pools every group's facts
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
/// matches it against facts (see its module docs), and harness exceptions 1
/// and 3 assert the underlying parse failure directly instead (see
/// [`assert_some_translation_unit_failed`]).
fn drop_translation_unit_expectation(expected: &mut codekb_fixtures::ExpectedFacts) {
    expected
        .unresolved
        .retain(|u| u.within != TRANSLATION_UNIT_PLACEHOLDER);
}

/// Harness exceptions 1 and 3: asserts that at least one of this fixture's
/// translation units reported `summary.failed = true` alongside an
/// error-severity diagnostic, pushing a problem to `problems` if none did.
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

/// Harness exception 2: whether any pooled batch's file table records a
/// path ending in `suffix`.
fn any_batch_file_matches(extractions: &[CxxExtraction], suffix: &str) -> bool {
    extractions
        .iter()
        .flat_map(|extraction| &extraction.groups)
        .filter_map(|group| group.batch.as_ref())
        .flat_map(|batch| &batch.files)
        .any(|file| file.relative_path.ends_with(suffix))
}

#[test]
fn every_cxx_fixture_matches_its_expected_facts() {
    let repo_root = codekb_fixtures::repo_root();
    let config = driver_config();
    let fixtures = codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses");

    let mut problems = Vec::new();
    for fixture in fixtures {
        if fixture.language != FixtureLanguage::Cxx {
            continue;
        }
        problems.extend(check_fixture(&config, fixture));
    }

    assert!(
        problems.is_empty(),
        "golden fixture harness found {} problem(s):\n{}",
        problems.len(),
        problems.join("\n")
    );
}
