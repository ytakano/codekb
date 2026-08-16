//! Integration test for the PCH acceleration plan's Stage 1 (driver-side
//! `--emit-pch`/`--pch`): builds the real `codekb-clang-driver` (if not
//! already built or pinned via `$CODEKB_CLANG_DRIVER`, mirroring
//! `tests/driver_integration.rs`'s own bootstrap) and exercises
//! [`run_emit_pch`] and [`run_driver`]'s `pch` parameter over the
//! `fixtures/cxx/pch_shared_headers` fixture, over real process pipes.
//!
//! PCH is a pure parse *accelerator*: with or without it, extraction must
//! produce byte-identical [`codekb_extract_cxx::CxxExtraction`]s. That
//! soundness contract is this file's whole point:
//!
//! * [`pch_extraction_is_byte_identical_to_no_pch_extraction`] proves it
//!   for a PCH that actually loads.
//! * [`corrupt_pch_falls_back_transparently_to_a_no_pch_extraction`]
//!   proves it even when the PCH itself cannot be used at all (the
//!   fallback contract on `codekb-clang-driver/src/main.cpp`'s `run`).
//! * [`emit_pch_fails_and_leaves_no_output_for_a_broken_prefix_header`]
//!   covers the other side: `--emit-pch` itself failing cleanly, and never
//!   leaving a partial file behind.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use codekb_extract_cxx::{
    DRIVER_ENV_VAR, DriverConfig, ExtractCxxError, KnownBlocks, locate_driver, run_driver,
    run_emit_pch,
};
use codekb_fixtures::{Fixture, FixtureLanguage};
use codekb_schema::BuildContextId;

/// A fresh, never-populated registry: every test in this file reads every
/// group's own batch (to compare PCH vs. no-PCH extraction byte-for-byte),
/// so nothing here should ever be streaming-dropped.
fn no_known_blocks() -> Arc<KnownBlocks> {
    Arc::new(KnownBlocks::default())
}

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
///
/// Duplicated from `tests/driver_integration.rs`/`tests/golden.rs` rather
/// than factored into a shared helper crate: each integration-test file
/// already compiles to its own binary, and this is the same small (~20
/// line) bootstrap those files' own doc comments describe.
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
/// `expected/facts.toml`, via the shared `codekb-fixtures` harness.
fn find_cxx_fixture(name: &str) -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Cxx && fixture.name == name)
        .unwrap_or_else(|| panic!("no fixtures/cxx/{name} fixture found"))
}

/// A fresh scratch directory under the system temp dir -- never under
/// `fixtures/`. `tag` must be unique per calling test: `cargo test` runs
/// one binary's tests as parallel threads in a single process, so a
/// PID-only path would be shared (and raced over) by every test in this
/// file (see `crates/codekb-ra-worker/tests/features_and_active_cfgs.rs`'s
/// own `scratch_project` for the same convention).
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-extract-cxx-pch-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// Writes a prefix header covering `pch_shared_headers`'s two "external"
/// headers into `scratch_dir`, returning its path.
fn write_prefix_header(scratch_dir: &Path) -> PathBuf {
    let prefix_header = scratch_dir.join("prefix.hpp");
    fs::write(
        &prefix_header,
        "#include <shared/geometry.hpp>\n#include <shared/util.hpp>\n",
    )
    .expect("write prefix header");
    prefix_header
}

/// The three translation units the `pch_shared_headers` fixture defines
/// (see its own `expected/facts.toml`), in a fixed order so every test
/// here iterates them identically.
const PCH_FIXTURE_TUS: [&str; 3] = ["tu1", "tu2", "tu3"];

#[test]
fn pch_extraction_is_byte_identical_to_no_pch_extraction() {
    let config = driver_config();
    let fixture = find_cxx_fixture("pch_shared_headers");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let repo_root = fixture.dir.clone();

    // Baseline: extract every TU without a PCH at all. This is the ground
    // truth `--pch`-based extraction must reproduce byte-for-byte.
    let baselines = PCH_FIXTURE_TUS.map(|tu| {
        let main_file = fixture.dir.join("src").join(format!("{tu}.cpp"));
        run_driver(
            &config,
            &compile_commands,
            &main_file,
            BuildContextId(0),
            Some(&repo_root),
            None,
            &no_known_blocks(),
        )
        .unwrap_or_else(|err| panic!("no-pch run_driver for {tu} failed: {err}"))
    });

    let scratch = scratch_dir("byte-equality");
    let prefix_header = write_prefix_header(&scratch);
    let pch_out = scratch.join("prefix.pch");
    // TU 1 is the representative translation unit whose flags the PCH
    // borrows, per this fixture's own `expected/facts.toml` note.
    let representative_file = fixture.dir.join("src").join("tu1.cpp");
    run_emit_pch(
        &config,
        &compile_commands,
        &representative_file,
        &prefix_header,
        &pch_out,
    )
    .expect("run_emit_pch succeeds for pch_shared_headers' prefix header");
    assert!(
        pch_out.is_file(),
        "run_emit_pch must leave a PCH file at pch_out on success"
    );

    for (tu, baseline) in PCH_FIXTURE_TUS.iter().zip(baselines.iter()) {
        let main_file = fixture.dir.join("src").join(format!("{tu}.cpp"));
        let with_pch = run_driver(
            &config,
            &compile_commands,
            &main_file,
            BuildContextId(0),
            Some(&repo_root),
            Some(&pch_out),
            &no_known_blocks(),
        )
        .unwrap_or_else(|err| panic!("pch-accelerated run_driver for {tu} failed: {err}"));
        assert_eq!(
            &with_pch, baseline,
            "pch-accelerated extraction for {tu} must be byte-identical to the no-pch baseline"
        );
    }
}

#[test]
fn corrupt_pch_falls_back_transparently_to_a_no_pch_extraction() {
    let config = driver_config();
    let fixture = find_cxx_fixture("pch_shared_headers");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let repo_root = fixture.dir.clone();

    let scratch = scratch_dir("fallback");
    let garbage_pch = scratch.join("garbage.pch");
    fs::write(&garbage_pch, b"this is not a precompiled header at all").expect("write garbage pch");

    for tu in PCH_FIXTURE_TUS {
        let main_file = fixture.dir.join("src").join(format!("{tu}.cpp"));
        let baseline = run_driver(
            &config,
            &compile_commands,
            &main_file,
            BuildContextId(0),
            Some(&repo_root),
            None,
            &no_known_blocks(),
        )
        .unwrap_or_else(|err| panic!("no-pch baseline run_driver for {tu} failed: {err}"));
        let with_garbage_pch = run_driver(
            &config,
            &compile_commands,
            &main_file,
            BuildContextId(0),
            Some(&repo_root),
            Some(&garbage_pch),
            &no_known_blocks(),
        )
        .unwrap_or_else(|err| panic!("garbage-pch run_driver for {tu} failed: {err}"));

        assert!(
            !with_garbage_pch.summary.failed,
            "the fallback must be transparent: summary.failed must be false for {tu} \
             even though its --pch was unusable garbage"
        );
        assert_eq!(
            with_garbage_pch, baseline,
            "falling back from a corrupt --pch for {tu} must reproduce the no-pch \
             baseline exactly"
        );
    }
}

#[test]
fn emit_pch_fails_and_leaves_no_output_for_a_broken_prefix_header() {
    let config = driver_config();
    let fixture = find_cxx_fixture("pch_shared_headers");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let representative_file = fixture.dir.join("src").join("tu1.cpp");

    let scratch = scratch_dir("emit-failure");
    let bad_prefix_header = scratch.join("bad_prefix.hpp");
    fs::write(&bad_prefix_header, "this is not valid c++ &&&& ;;;\n")
        .expect("write a syntactically broken prefix header");
    let pch_out = scratch.join("bad.pch");

    let err = run_emit_pch(
        &config,
        &compile_commands,
        &representative_file,
        &bad_prefix_header,
        &pch_out,
    )
    .expect_err("a syntactically broken prefix header must fail PCH emission");
    assert!(
        matches!(err, ExtractCxxError::PchEmitFailed { .. }),
        "unexpected error variant for a broken prefix header: {err:?}"
    );
    assert!(
        !pch_out.exists(),
        "a failed PCH emission must not leave a file at --pch-out"
    );
}
