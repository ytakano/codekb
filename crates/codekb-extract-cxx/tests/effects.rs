//! Integration test for Phase 13a's C++ effect relations (`throws`,
//! `allocates`, `accesses_global_state`; docs/semantic-model.md section 5.7
//! and `codekb_schema::RelationKind`'s doc comment): runs the real
//! `codekb-clang-driver` against a throwaway temp-dir translation unit --
//! not a `fixtures/cxx/` project, since `codekb-fixtures/tests/matrix.rs`
//! enumerates every fixture directory by a fixed vocabulary list and this
//! scratch source has no place in it -- exercising a `throw` of a locally
//! declared class (plus a bare `new` with no record type, the documented
//! self-edge fallback), a `new` expression of that same class, and both a
//! mutable and a `const` namespace-scope global access (the latter to prove
//! the `const`-exclusion rule actually excludes something).
//!
//! This complements `tests/driver_integration.rs`, which covers the
//! pre-existing relation kinds against the checked-in fixture matrix; the
//! task that added these three relations was explicit that no fixture
//! should be extended to cover them.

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

use codekb_extract_cxx::{DRIVER_ENV_VAR, DriverConfig, KnownBlocks, locate_driver, run_driver};
use codekb_schema::{BuildContextId, FactBatch, RelationKind, SymbolFact};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times (mirrors
/// `driver_integration.rs`'s own helper).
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

/// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`, building
/// it first if neither `$CODEKB_CLANG_DRIVER` nor an already-built binary at
/// the default location is available.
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

const SOURCE: &str = r"namespace app {

class LocalError {};

int mutable_global = 0;
const int immutable_global = 1;

int *allocate_primitive() {
  return new int(42);
}

LocalError *allocate_error() {
  return new LocalError();
}

void throw_local() {
  throw LocalError();
}

void bump_global() {
  mutable_global = mutable_global + immutable_global;
}

} // namespace app
";

/// A fresh scratch directory under the system temp dir, holding this test's
/// own `effects.cpp` and `compile_commands.json` -- never under
/// `fixtures/`, per this test's module doc comment.
fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-extract-cxx-effects-test-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn symbol_by_qualified_name<'a>(batch: &'a FactBatch, qualified_name: &str) -> &'a SymbolFact {
    batch
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == qualified_name)
        .unwrap_or_else(|| {
            panic!(
                "no symbol with qualified_name {qualified_name:?}; extracted: {:?}",
                batch
                    .symbols
                    .iter()
                    .map(|symbol| &symbol.qualified_name)
                    .collect::<Vec<_>>()
            )
        })
}

fn has_relation(batch: &FactBatch, kind: RelationKind, subject: u32, object: u32) -> bool {
    batch.relations.iter().any(|relation| {
        relation.kind == kind && relation.subject.0 == subject && relation.object.0 == object
    })
}

#[test]
fn effects_scratch_tu_extracts_throws_allocates_and_accesses_global_state() {
    let dir = scratch_dir();
    let source_path = dir.join("effects.cpp");
    fs::write(&source_path, SOURCE).expect("write scratch source");
    let compile_commands = dir.join("compile_commands.json");
    fs::write(
        &compile_commands,
        r#"[{"directory": ".", "file": "effects.cpp", "arguments": ["clang++", "-std=c++17", "-c", "effects.cpp"]}]"#,
    )
    .expect("write compile_commands.json");

    let config = driver_config();
    let mut extraction = run_driver(
        &config,
        &compile_commands,
        &source_path,
        BuildContextId(0),
        None,
        None,
        &Arc::new(KnownBlocks::default()),
    )
    .expect("run_driver completes a protocol session for a clean scratch TU");
    assert!(
        !extraction.summary.failed,
        "scratch effects.cpp is valid C++ and must not be reported failed: {:?}",
        extraction.summary
    );
    assert_eq!(
        extraction.groups.len(),
        1,
        "expected exactly one FactsGroup, got {:?}",
        extraction.groups
    );
    // The MAIN (and here, only) group is never streaming-dropped.
    let batch = extraction
        .groups
        .remove(0)
        .batch
        .expect("the main group's batch is never dropped");

    let local_error = symbol_by_qualified_name(&batch, "app::LocalError");
    let throw_local = symbol_by_qualified_name(&batch, "app::throw_local");
    let allocate_error = symbol_by_qualified_name(&batch, "app::allocate_error");
    let allocate_primitive = symbol_by_qualified_name(&batch, "app::allocate_primitive");
    let mutable_global = symbol_by_qualified_name(&batch, "app::mutable_global");
    let immutable_global = symbol_by_qualified_name(&batch, "app::immutable_global");
    let bump_global = symbol_by_qualified_name(&batch, "app::bump_global");

    // `throw LocalError();` inside `throw_local`: a `throws` edge to the
    // thrown class's own symbol.
    assert!(
        has_relation(
            &batch,
            RelationKind::Throws,
            throw_local.id.0,
            local_error.id.0,
        ),
        "expected throws(app::throw_local -> app::LocalError), relations: {:?}",
        batch.relations
    );

    // `new LocalError();` inside `allocate_error`: an `allocates` edge to
    // the allocated class's own symbol.
    assert!(
        has_relation(
            &batch,
            RelationKind::Allocates,
            allocate_error.id.0,
            local_error.id.0,
        ),
        "expected allocates(app::allocate_error -> app::LocalError), relations: {:?}",
        batch.relations
    );

    // `new int(42);` inside `allocate_primitive`: no record type to name,
    // so the documented self-edge fallback applies.
    assert!(
        has_relation(
            &batch,
            RelationKind::Allocates,
            allocate_primitive.id.0,
            allocate_primitive.id.0,
        ),
        "expected allocates(app::allocate_primitive -> app::allocate_primitive) \
         self-edge for `new int(42)`, relations: {:?}",
        batch.relations
    );

    // `mutable_global = mutable_global + immutable_global;` inside
    // `bump_global`: `mutable_global` is non-const namespace-scope static
    // storage duration, so it is flagged.
    assert!(
        has_relation(
            &batch,
            RelationKind::AccessesGlobalState,
            bump_global.id.0,
            mutable_global.id.0,
        ),
        "expected accesses_global_state(app::bump_global -> app::mutable_global), \
         relations: {:?}",
        batch.relations
    );

    // `immutable_global` is `const`, so it must be excluded even though it
    // is referenced from the very same function.
    assert!(
        !has_relation(
            &batch,
            RelationKind::AccessesGlobalState,
            bump_global.id.0,
            immutable_global.id.0,
        ),
        "const global app::immutable_global must not be flagged as \
         accesses_global_state, relations: {:?}",
        batch.relations
    );
}
