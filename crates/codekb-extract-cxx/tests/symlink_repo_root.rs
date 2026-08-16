//! Regression tests for plan/codekb.md item 34: `--repo-root` containment
//! must outrank Clang's `isInSystemHeader` heuristic, and a repository path
//! reached through a symlink must canonicalize to its physical target.
//!
//! Modeled directly on the defect measured on the Autoware index:
//! colcon/ROS compiles each downstream package with its dependencies'
//! install trees passed as `-isystem` (verified compile command:
//! `-isystem
//! /autoware_workspace/install/autoware_vehicle_info_utils/include/autoware_vehicle_info_utils`),
//! and those install trees are themselves SYMLINKS into the repository
//! (`colcon build --symlink-install`) that live UNDER the declared
//! `--repo-root`. Before the item 34 fix, `FactBuilder::is_external`
//! (crates/codekb-clang-driver/src/facts.cpp) let `isInSystemHeader` decide
//! before ever consulting `--repo-root`, so every repository header seen
//! this way -- `autoware::vehicle_info_utils::VehicleInfo` among them -- was
//! misclassified as external: no definition span, no `contains` edge, no
//! type-position reference, from any downstream package's translation
//! unit.
//!
//! This file builds a from-scratch scaffold at runtime rather than a
//! `fixtures/cxx/*` fixture, since it needs a real filesystem symlink,
//! which a fixture checked into git cannot portably encode:
//!
//! ```text
//! <scratch>/
//!   src/
//!     vehicle_info.hpp   <- the real header
//!     main.cpp            <- #include <vehicle_info.hpp>, found via -isystem
//!   install/
//!     include/
//!       vehicle_info.hpp <- SYMLINK to ../../src/vehicle_info.hpp
//!   compile_commands.json
//! ```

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
use codekb_schema::{BuildContextId, FactBatch, RelationKind};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
///
/// Duplicated from `tests/driver_integration.rs`/`tests/golden.rs`/
/// `tests/pch.rs` rather than factored into a shared helper crate: each
/// integration-test file already compiles to its own binary, and this is
/// the same small (~20 line) bootstrap those files' own doc comments
/// describe.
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

/// A fresh scratch directory under the system temp dir -- never under
/// `fixtures/`. `tag` must be unique per calling test: `cargo test` runs
/// one binary's tests as parallel threads in a single process, so a
/// PID-only path would be shared (and raced over) by every test in this
/// file (matching `tests/pch.rs`'s own `scratch_dir` convention).
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-extract-cxx-symlink-repo-root-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// The header content shared by every scenario in this file: a class
/// modeled directly on the real-world symbol the item 34 defect was found
/// on, `autoware::vehicle_info_utils::VehicleInfo`.
const HEADER_CONTENTS: &str = "#pragma once\n\
\n\
namespace vehicle_info_utils {\n\
\n\
class VehicleInfo {\n\
public:\n\
    double wheel_base() const { return wheel_base_; }\n\
\n\
private:\n\
    double wheel_base_ = 0.0;\n\
};\n\
\n\
}  // namespace vehicle_info_utils\n";

/// The translation unit: names `VehicleInfo` only in type position (a
/// return type), so a `references` edge to it (plan/codekb.md item 33) can
/// only appear if `VehicleInfo` itself is treated as in-repo -- exactly
/// what item 34's containment fix is responsible for once `-isystem` is
/// involved.
const MAIN_CONTENTS: &str = "#include <vehicle_info.hpp>\n\
\n\
namespace app {\n\
\n\
vehicle_info_utils::VehicleInfo make_vehicle_info() {\n\
    return vehicle_info_utils::VehicleInfo();\n\
}\n\
\n\
}  // namespace app\n";

/// Minimal JSON string escaping, sufficient for the paths this file
/// generates (all under `std::env::temp_dir()`): escapes backslash and
/// double-quote, the two characters that would otherwise break a JSON
/// string literal.
fn json_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Creates `link` as a symlink to `target`, or returns `Err` if this
/// platform cannot create one. Callers skip the calling test gracefully on
/// `Err` rather than failing it: the whole point of this file is exercising
/// symlink handling, not asserting that symlinks are always creatable.
fn try_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no symlink support recognized on this platform",
        ))
    }
}

/// Scaffolds the shared project shape (this file's module doc comment)
/// under `scratch` (already created by [`scratch_dir`]). Returns `None` if
/// this platform could not create the symlink -- the caller must skip the
/// test in that case. On success, returns `(compile_commands.json path,
/// src/main.cpp path)`.
fn scaffold_symlinked_project(scratch: &Path) -> Option<(PathBuf, PathBuf)> {
    let src_dir = scratch.join("src");
    let install_include_dir = scratch.join("install").join("include");
    fs::create_dir_all(&src_dir).expect("create src/");
    fs::create_dir_all(&install_include_dir).expect("create install/include/");

    let header_target = src_dir.join("vehicle_info.hpp");
    fs::write(&header_target, HEADER_CONTENTS).expect("write src/vehicle_info.hpp");

    let main_file = src_dir.join("main.cpp");
    fs::write(&main_file, MAIN_CONTENTS).expect("write src/main.cpp");

    let symlinked_header = install_include_dir.join("vehicle_info.hpp");
    if let Err(err) = try_symlink(&header_target, &symlinked_header) {
        eprintln!(
            "skipping: this platform could not create a symlink ({} -> {}): {err}",
            symlinked_header.display(),
            header_target.display()
        );
        return None;
    }

    let compile_commands_path = scratch.join("compile_commands.json");
    let compile_commands_json = format!(
        "[\n  {{\n    \"directory\": \"{}\",\n    \"file\": \"src/main.cpp\",\n    \
         \"arguments\": [\"clang++\", \"-std=c++17\", \"-isystem\", \"{}\", \"-c\", \
         \"src/main.cpp\"]\n  }}\n]\n",
        json_escape(&scratch.display().to_string()),
        json_escape(&install_include_dir.display().to_string()),
    );
    fs::write(&compile_commands_path, compile_commands_json).expect("write compile_commands.json");

    Some((compile_commands_path, main_file))
}

/// Runs the driver over `compile_commands`/`main_file` with `repo_root`,
/// asserting the session completed, and returns every group's batch, in the
/// driver's own order (main group first -- see [`CxxExtraction::groups`]'s
/// doc comment). Per-header-dedup plan Stage 2: when `VehicleInfo` is
/// genuinely in-repo (the positive, `--repo-root`-scoped case), it gets its
/// own group (`src/vehicle_info.hpp`), so callers must not assume exactly
/// one group -- only [`run_scaffold_one_group`] does.
fn run_scaffold(
    compile_commands: &Path,
    main_file: &Path,
    repo_root: Option<&Path>,
) -> Vec<FactBatch> {
    // Fresh and never populated: every assertion this helper feeds reads
    // each group's own batch, so nothing here should ever be
    // streaming-dropped.
    let known_blocks = Arc::new(KnownBlocks::default());
    let extraction = run_driver(
        &driver_config(),
        compile_commands,
        main_file,
        BuildContextId(0),
        repo_root,
        None,
        &known_blocks,
    )
    .expect("run_driver completes a protocol session for the symlinked scaffold");
    assert!(
        !extraction.summary.failed,
        "the symlinked scaffold must parse cleanly: {:?}",
        extraction.diagnostics
    );
    extraction
        .groups
        .into_iter()
        .map(|g| {
            g.batch
                .expect("a fresh, empty known_blocks never drops a group's batch")
        })
        .collect()
}

/// As [`run_scaffold`], for a scenario where the whole session is expected
/// to stay in one group (e.g. the negative, no-`--repo-root` case, where
/// `VehicleInfo` never becomes in-repo at all).
fn run_scaffold_one_group(
    compile_commands: &Path,
    main_file: &Path,
    repo_root: Option<&Path>,
) -> FactBatch {
    let mut batches = run_scaffold(compile_commands, main_file, repo_root);
    assert_eq!(
        batches.len(),
        1,
        "expected exactly one FactsGroup for this scenario, got {} batches",
        batches.len()
    );
    batches.remove(0)
}

/// Finds the `qualified_name`-matching symbol across every pooled `batches`
/// entry that satisfies `predicate` (e.g. "has a definition") -- mirroring
/// `codekb_fixtures::check`'s "some pooled instance satisfies this" rule,
/// since a cross-group identity (a real row in one group, a declaration-only
/// stub in another) is now expected to appear more than once across the
/// pool.
fn find_symbol_matching<'a>(
    batches: &'a [FactBatch],
    qualified_name: &str,
    predicate: impl Fn(&codekb_schema::SymbolFact) -> bool,
) -> Option<&'a codekb_schema::SymbolFact> {
    batches
        .iter()
        .flat_map(|batch| &batch.symbols)
        .find(|symbol| symbol.qualified_name == qualified_name && predicate(symbol))
}

/// The positive case: `--repo-root` scoped to the whole scratch tree (so it
/// contains BOTH `src/` and the `install/include/` symlink, mirroring a
/// colcon workspace where the install tree lives under the repository
/// root). `VehicleInfo`, reached only via `-isystem` through the symlink,
/// must get full facts -- proving repository containment now outranks
/// `isInSystemHeader` -- and must be recorded under its symlink TARGET's
/// repo-relative path, proving path canonicalization.
#[test]
fn symlinked_isystem_header_under_repo_root_gets_full_facts_and_canonical_path() {
    let scratch = scratch_dir("repo-root-symlink");
    let Some((compile_commands, main_file)) = scaffold_symlinked_project(&scratch) else {
        return;
    };

    // Per-header-dedup plan Stage 2: `VehicleInfo` is genuinely in-repo here
    // (reached only via `-isystem`, but its declaring file resolves under
    // `--repo-root` once symlink-canonicalized), so it now gets its own
    // group (`src/vehicle_info.hpp`) alongside the main group -- the driver
    // no longer emits exactly one `FactsGroup` for this scaffold. Every
    // assertion below therefore pools every group's batch, mirroring how
    // `codekb_fixtures::check` already pools multiple translation units'
    // batches together.
    let batches = run_scaffold(&compile_commands, &main_file, Some(&scratch));

    // (1) VehicleInfo, reached only via -isystem, must get FULL facts
    // SOMEWHERE in the pool: a definition span, not only declaration-only
    // stubs. Before the item 34 fix, `isInSystemHeader` decided first and
    // this class was misclassified as external -- exactly the failure mode
    // measured on Autoware's VehicleInfo (7 of 11 sessions were
    // declaration-only stubs).
    let vehicle_info =
        find_symbol_matching(&batches, "vehicle_info_utils::VehicleInfo", |symbol| {
            symbol.definition.is_some()
        })
        .unwrap_or_else(|| {
            panic!(
                "expected a vehicle_info_utils::VehicleInfo symbol with a definition span \
             somewhere in the pool, got: {:?}",
                batches
                    .iter()
                    .flat_map(|batch| &batch.symbols)
                    .map(|symbol| (&symbol.qualified_name, symbol.definition.is_some()))
                    .collect::<Vec<_>>()
            )
        });
    assert!(vehicle_info.definition.is_some());

    // (2) The recorded file path is the symlink TARGET's repo-relative
    // path (src/vehicle_info.hpp), not the symlink's own path
    // (install/include/vehicle_info.hpp) -- both TUs that ever see this
    // physical file (one directly from src/, one through the symlink) must
    // agree on the same path.
    let all_files: Vec<&str> = batches
        .iter()
        .flat_map(|batch| &batch.files)
        .map(|file| file.relative_path.as_str())
        .collect();
    assert!(
        all_files.contains(&"src/vehicle_info.hpp"),
        "expected the header to be recorded at its symlink target's repo-relative path \
         src/vehicle_info.hpp, got: {all_files:?}"
    );
    assert!(
        !all_files.iter().any(|path| path.contains("install")),
        "the header must not ALSO be recorded under its symlink path \
         (install/include/vehicle_info.hpp): every consumer of this physical file must \
         agree on ONE repo-relative path, got: {all_files:?}"
    );

    // (3) A type-position `references` edge from app::make_vehicle_info to
    // VehicleInfo (plan/codekb.md item 33's capability, which the item 34
    // defect suppressed for every -isystem-reached repository header).
    // Scoped to a single batch at a time: `make_vehicle_info` (the main
    // group, where it is defined) references VehicleInfo through a
    // same-group stub when VehicleInfo's own definition lives in a
    // different group -- the endpoint rule's whole point.
    let has_reference = batches.iter().any(|batch| {
        batch.relations.iter().any(|relation| {
            relation.kind == RelationKind::References
                && batch.symbols.iter().any(|symbol| {
                    symbol.id == relation.object
                        && symbol.qualified_name == "vehicle_info_utils::VehicleInfo"
                })
                && batch.symbols.iter().any(|symbol| {
                    symbol.id == relation.subject
                        && symbol.qualified_name == "app::make_vehicle_info"
                })
        })
    });
    assert!(
        has_reference,
        "expected a type-position references edge from app::make_vehicle_info to \
         VehicleInfo within some single group, relations by group: {:?}",
        batches
            .iter()
            .map(|batch| batch
                .relations
                .iter()
                .map(|relation| (relation.kind, relation.subject, relation.object))
                .collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
}

/// The negative case: the SAME `-isystem`-reached scaffold with NO
/// `--repo-root` at all must still treat `VehicleInfo` as external -- this
/// driver's pre-`--repo-root` behavior (`isInSystemHeader` as the sole
/// test) must be completely unaffected by the item 34 fix, which only
/// changes the ordering when a repo root is actually given.
#[test]
fn symlinked_isystem_header_without_repo_root_stays_external() {
    let scratch = scratch_dir("no-repo-root-symlink");
    let Some((compile_commands, main_file)) = scaffold_symlinked_project(&scratch) else {
        return;
    };

    let batch = run_scaffold_one_group(&compile_commands, &main_file, None);

    // A type-position mention of an external type gets no stub at all
    // (mirroring fixtures/cxx/external_header_filter's `ext::Widget`
    // negative): VehicleInfo must be completely absent from the extracted
    // symbols, proving `-isystem` alone still means "external" when no
    // `--repo-root` is given.
    assert!(
        !batch
            .symbols
            .iter()
            .any(|symbol| symbol.qualified_name == "vehicle_info_utils::VehicleInfo"),
        "without --repo-root, VehicleInfo is reached only via -isystem and must be treated \
         as external (no stub at all for a type-position mention), but was found: {:?}",
        batch
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "vehicle_info_utils::VehicleInfo")
    );
}
