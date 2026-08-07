//! Integration test: builds the real `codekb-clang-driver` (if it is not
//! already built or pinned via `$CODEKB_CLANG_DRIVER`) and runs it through
//! [`run_driver`] against two of the shared `fixtures/cxx` projects, over
//! its real stdout/stderr pipes and real process lifecycle.
//!
//! This complements `tests/wire_conformance.rs`, which proves the wire
//! contract with hand-assembled bytes and never spawns a process; this
//! test proves the actual driver binary and `run_driver`'s process
//! management agree with that contract end-to-end.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::Path;
use std::sync::Once;

use codekb_extract_cxx::{DRIVER_ENV_VAR, DriverConfig, locate_driver, run_driver};
use codekb_fixtures::{Fixture, FixtureLanguage};
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, DispatchKind, EdgeModality, FactBatch, Language,
    PROTOCOL_VERSION, Resolution, SCHEMA_VERSION, SymbolFact, SymbolId,
};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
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

/// Loads fixture `name` under `fixtures/cxx/` and its parsed
/// `expected/facts.toml`, via the shared `codekb-fixtures` harness (the same
/// one the eventual golden-fixture test suite, plan Phase 6, will use).
fn find_cxx_fixture(name: &str) -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Cxx && fixture.name == name)
        .unwrap_or_else(|| panic!("no fixtures/cxx/{name} fixture found"))
}

/// Looks up the [`SymbolFact`] with dense id `id` in `batch`, panicking if
/// `id` is not present -- every `SymbolId` a batch's own call
/// sites/targets/relations reference must resolve within that same batch.
fn symbol_by_id(batch: &FactBatch, id: SymbolId) -> &SymbolFact {
    batch
        .symbols
        .iter()
        .find(|symbol| symbol.id == id)
        .unwrap_or_else(|| panic!("symbol {id:?} not found among the batch's own symbols"))
}

/// Runs the driver against fixture `name`'s main file, asserting the
/// session succeeded and produced exactly one non-empty `Facts` batch.
/// Returns that batch.
fn run_driver_expect_one_batch(name: &str, main_file_relative: &str) -> (Fixture, FactBatch) {
    let config = driver_config();
    let fixture = find_cxx_fixture(name);
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join(main_file_relative);

    let mut extraction = run_driver(&config, &compile_commands, &main_file, BuildContextId(0))
        .expect("run_driver completes a protocol session for a clean fixture");

    assert_eq!(extraction.header.language, Language::Cxx);
    assert_eq!(extraction.header.protocol_version, PROTOCOL_VERSION);
    assert_eq!(extraction.header.schema_version, SCHEMA_VERSION);
    assert!(
        !extraction.summary.failed,
        "{name}.cpp is valid C++ and must not be reported failed: {:?}",
        extraction.summary
    );
    assert_eq!(
        extraction.batches.len(),
        1,
        "expected exactly one Facts batch for {name}, got {:?}",
        extraction.batches
    );
    (fixture, extraction.batches.remove(0))
}

#[test]
fn member_calls_fixture_extracts_cleanly() {
    let (fixture, batch) = run_driver_expect_one_batch("member_calls", "src/member_calls.cpp");

    // The files table must declare the fixture's own source file (task 2).
    assert!(
        batch
            .files
            .iter()
            .any(|file| Path::new(&file.relative_path).ends_with("member_calls.cpp")),
        "expected the files table to include member_calls.cpp, got {:?}",
        batch.files
    );

    // Every `[[symbol]]` the fixture's expected/facts.toml asserts must be
    // present among the extracted symbols' qualified names, with a
    // definition when `has_definition = true` is asserted.
    for expected in &fixture.expected.symbols {
        let matches: Vec<&SymbolFact> = batch
            .symbols
            .iter()
            .filter(|symbol| symbol.qualified_name == expected.path)
            .collect();
        assert!(
            !matches.is_empty(),
            "expected symbol `{}` not found; extracted qualified names: {:?}",
            expected.path,
            batch
                .symbols
                .iter()
                .map(|symbol| &symbol.qualified_name)
                .collect::<Vec<_>>()
        );
        if expected.has_definition == Some(true) {
            assert!(
                matches.iter().any(|symbol| symbol.definition.is_some()),
                "expected symbol `{}` to have a definition",
                expected.path
            );
        }
    }

    // Every exact `[[call]]` must have a matching call site: a caller
    // resolving to the expected qualified name, with a must-target for
    // every expected target symbol.
    for expected_call in &fixture.expected.calls {
        assert_eq!(
            expected_call.resolution, "exact",
            "this driver only ever emits Resolution::Exact call sites this task"
        );
        assert_eq!(expected_call.dispatch, "direct");

        let site = batch
            .call_sites
            .iter()
            .find(|site| symbol_by_id(&batch, site.caller).qualified_name == expected_call.caller)
            .unwrap_or_else(|| {
                panic!(
                    "no call site found whose caller is `{}`; callers seen: {:?}",
                    expected_call.caller,
                    batch
                        .call_sites
                        .iter()
                        .map(|site| &symbol_by_id(&batch, site.caller).qualified_name)
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(site.dispatch, DispatchKind::Direct);
        assert_eq!(site.resolution, Resolution::Exact);

        for expected_target in &expected_call.targets {
            assert_eq!(expected_target.modality, "must");
            let has_target = batch.call_targets.iter().any(|target| {
                target.call_site == site.id
                    && symbol_by_id(&batch, target.target).qualified_name == expected_target.symbol
                    && target.modality == EdgeModality::Must
            });
            assert!(
                has_target,
                "expected a must-target `{}` for the call site from `{}`",
                expected_target.symbol, expected_call.caller
            );
        }
    }
}

/// Overload disambiguation (docs/semantic-model.md section 4.3): two
/// overloads of `app::f` share one `semantic_path`
/// (`fixtures/cxx/overload_resolution/expected/facts.toml`'s
/// `"app::f(int)"`/`"app::f(double)"` paths encode a signature suffix this
/// driver's `semantic_path` deliberately omits -- disambiguation lives in
/// `signature_fingerprint` instead, see facts.hpp/extractor.cpp). Full
/// reconciliation of the suffixed expected paths against extracted facts is
/// the Phase 6 golden-fixture harness's job (task 18); this test only
/// checks the structural properties this driver is actually responsible
/// for: two distinct fingerprints, and a call resolving to one of them.
#[test]
fn overload_resolution_fixture_disambiguates_by_fingerprint() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("overload_resolution", "src/overload_resolution.cpp");

    let overloads: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == "app::f")
        .collect();
    assert_eq!(
        overloads.len(),
        2,
        "expected exactly two `app::f` overloads, got {overloads:#?}"
    );
    assert_ne!(
        overloads[0].stable_key.signature_fingerprint,
        overloads[1].stable_key.signature_fingerprint,
        "the two overloads must have distinct signature fingerprints"
    );

    let call_sites: Vec<_> = batch
        .call_sites
        .iter()
        .filter(|site| symbol_by_id(&batch, site.caller).qualified_name == "app::call_site")
        .collect();
    assert_eq!(
        call_sites.len(),
        1,
        "expected exactly one call site from app::call_site, got {call_sites:#?}"
    );
    let site = call_sites[0];
    assert_eq!(site.dispatch, DispatchKind::Direct);
    assert_eq!(site.resolution, Resolution::Exact);

    let targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .collect();
    assert_eq!(
        targets.len(),
        1,
        "expected exactly one must-target for the resolved overload call"
    );
    assert_eq!(targets[0].modality, EdgeModality::Must);

    let target_symbol = symbol_by_id(&batch, targets[0].target);
    assert!(
        target_symbol.display_name.contains('f'),
        "resolved target's display name should be `f`, got {:?}",
        target_symbol.display_name
    );
    assert!(
        overloads
            .iter()
            .any(|overload| overload.id == target_symbol.id),
        "the resolved call target must be one of the two `app::f` overloads"
    );
}

#[test]
fn parse_failure_fixture_reports_a_failed_summary_and_an_error_diagnostic() {
    let config = driver_config();
    let fixture = codekb_fixtures::repo_root().join("fixtures/cxx/parse_failure");
    let compile_commands = fixture.join("compile_commands.json");
    let main_file = fixture.join("src/broken.cpp");

    let extraction = run_driver(&config, &compile_commands, &main_file, BuildContextId(0)).expect(
        "run_driver is Ok even when the translation unit fails to parse: \
             that failure is data on Done.failed, not a process error",
    );

    assert!(
        extraction.summary.failed,
        "broken.cpp does not parse and must be reported failed"
    );
    assert!(
        extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error),
        "expected at least one error-severity diagnostic, got {:?}",
        extraction.diagnostics
    );
}
