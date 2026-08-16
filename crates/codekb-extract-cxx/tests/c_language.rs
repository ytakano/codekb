//! Driver-level proof of the C/C++ cross-language unification design
//! decision (docs/semantic-model.md section 4.3;
//! `codekb_schema::enums::Language`'s doc comment): a `.c` and a `.cpp`
//! translation unit that both include the same header and both name the
//! same `extern "C"` function must produce `SymbolFact`s with byte-
//! identical `StableSymbolKey`s -- one cross-snapshot identity -- even
//! though each fact's own `language` field differs precisely (`c` vs.
//! `cxx`).
//!
//! `fixtures/cxx/c_basics`'s golden-fixture check (`tests/golden.rs`, via
//! `codekb_fixtures::check`) already asserts that a `shared_add` symbol
//! with `language = "c"` and one with `language = "cxx"` both exist, but
//! that checker only proves presence by `qualified_name`, never that two
//! facts share one identical key -- exactly the stronger claim this test
//! exists to pin, reusing the same fixture's files rather than duplicating
//! them (see `fixtures/cxx/c_basics/expected/facts.toml`'s note).
//!
//! Duplicates the small `build_driver`/`driver_config` bootstrap from
//! `tests/driver_integration.rs` and `tests/golden.rs` rather than
//! factoring it into a shared helper crate, matching those files' own
//! stated rationale: each integration-test file already compiles to its
//! own binary.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::Path;
use std::sync::{Arc, Once};

use codekb_extract_cxx::{DRIVER_ENV_VAR, DriverConfig, KnownBlocks, locate_driver, run_driver};
use codekb_fixtures::{Fixture, FixtureLanguage};
use codekb_schema::{BuildContextId, FactBatch, Language, SymbolFact};

static BUILD_ONCE: Once = Once::new();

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

fn find_cxx_fixture(name: &str) -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Cxx && fixture.name == name)
        .unwrap_or_else(|| panic!("no fixtures/cxx/{name} fixture found"))
}

/// Runs the driver against `fixture`'s `main_file_relative` (one entry of
/// its `compile_commands.json`), returning its MAIN group's batch (per-
/// header-dedup plan Stage 2: `types.h`'s shared declarations now land in
/// their own group, but every symbol this file's assertions look up is
/// either defined in the main file itself or referenced from it, so the
/// main group alone -- always first, per `group_facts`'s ordering
/// guarantee -- carries either the real fact or a same-`stable_key` stub of
/// it, exactly as a single pre-Stage-2 batch would have).
fn extract_one_tu(fixture: &Fixture, main_file_relative: &str) -> FactBatch {
    let config = driver_config();
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join(main_file_relative);

    let mut extraction = run_driver(
        &config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        Some(&fixture.dir),
        None,
        &Arc::new(KnownBlocks::default()),
    )
    .unwrap_or_else(|err| panic!("driver error extracting {main_file_relative}: {err}"));
    assert!(
        !extraction.summary.failed,
        "{main_file_relative} is valid and must not report summary.failed: {:?}",
        extraction.summary
    );
    assert!(
        !extraction.groups.is_empty(),
        "expected at least one FactsGroup for {main_file_relative}, got none"
    );
    // The MAIN group (index 0) is never streaming-dropped -- see
    // `FactsGroupReceived`'s own doc comment -- so its batch is always
    // `Some`.
    extraction
        .groups
        .remove(0)
        .batch
        .expect("the main group's batch is never dropped")
}

fn find_shared_add(batch: &FactBatch) -> &SymbolFact {
    let matches: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == "shared_add")
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one shared_add symbol, got {matches:#?}"
    );
    matches[0]
}

/// The core proof: a `.c` translation unit (`shared_impl.c`, which defines
/// `shared_add`) and a `.cpp` translation unit (`consumer.cpp`, which only
/// declares it via the shared header) produce `SymbolFact`s for
/// `shared_add` with an IDENTICAL `StableSymbolKey` -- the c-family
/// unification bucket working as designed -- while each fact's own
/// `language` differs.
#[test]
fn c_and_cxx_translation_units_unify_a_shared_extern_c_function() {
    let fixture = find_cxx_fixture("c_basics");

    let c_batch = extract_one_tu(&fixture, "src/shared_impl.c");
    let cxx_batch = extract_one_tu(&fixture, "src/consumer.cpp");

    let c_symbol = find_shared_add(&c_batch);
    let cxx_symbol = find_shared_add(&cxx_batch);

    assert_eq!(
        c_symbol.language,
        Language::C,
        "shared_impl.c's shared_add fact must be tagged Language::C"
    );
    assert_eq!(
        cxx_symbol.language,
        Language::Cxx,
        "consumer.cpp's shared_add fact must be tagged Language::Cxx"
    );

    assert_eq!(
        c_symbol.stable_key, cxx_symbol.stable_key,
        "a C and a C++ translation unit's facts for the same extern \"C\" \
         function declared in a shared header must carry byte-identical \
         StableSymbolKeys (docs/semantic-model.md section 4.3): facts, not \
         keys, carry the C/C++ distinction"
    );
    // `StableSymbolKey::language` in particular is the c-family constant
    // (never `Language::C`), regardless of the fact's own precise
    // language above.
    assert_eq!(c_symbol.stable_key.language, Language::Cxx);
    assert_eq!(cxx_symbol.stable_key.language, Language::Cxx);

    assert!(
        c_symbol.definition.is_some(),
        "shared_impl.c defines shared_add"
    );
    assert!(
        cxx_symbol.definition.is_none(),
        "consumer.cpp only declares shared_add (via the shared header), \
         does not define it"
    );
}
