//! Driver-level proof of the per-header-dedup plan's Stage 2 (plan/codekb.md
//! item 43's architectural-limit follow-up): one translation unit that
//! includes TWO in-repo headers must come back as three `FactsGroup`s
//! (`codekb_extract_cxx::CxxExtraction::groups`) -- the main file plus one
//! per header -- each with its own dense, group-local ids, in the
//! main-first-then-sorted-by-anchor-path order the driver guarantees, and
//! with declaration-only stubs (sharing the real symbol's `stable_key`)
//! wherever a fact in one group references a symbol whose real row lives in
//! another.
//!
//! Builds a throwaway scratch-dir project rather than a `fixtures/cxx/*`
//! fixture, for the same reason `tests/effects.rs`/`tests/symlink_repo_root.rs`
//! do: `codekb-fixtures/tests/matrix.rs` enumerates every fixture directory
//! against a fixed vocabulary this structural test has no place in, and this
//! test's assertions are about wire-level grouping shape, not about a
//! feature `codekb_fixtures::check`'s generic path/kind matching already
//! covers well (the existing `fixtures/cxx/generated_headers` fixture is the
//! golden-suite-level version of a single shared header producing a second
//! group; this file is the dedicated, stronger structural assertion the
//! per-header-dedup plan itself calls for).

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
    DRIVER_ENV_VAR, DriverConfig, FactsGroupReceived, KnownBlocks, locate_driver, run_driver,
};
use codekb_schema::{BuildContextId, FactBatch};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails (mirrors
/// `tests/effects.rs`/`tests/symlink_repo_root.rs`'s own small bootstrap).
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

/// A fresh scratch directory under the system temp dir, never under
/// `fixtures/` (mirrors `tests/pch.rs`/`tests/symlink_repo_root.rs`'s own
/// `scratch_dir`, PID-suffixed since `cargo test` runs this file's tests as
/// parallel threads in one process).
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-extract-cxx-grouping-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// `Foo` is fully defined here -- this header's group is `Foo`'s home.
const A_HPP: &str = "#pragma once\n\
namespace lib {\n\
class Foo {\n\
public:\n\
    int value() const { return value_; }\n\
private:\n\
    int value_ = 0;\n\
};\n\
}  // namespace lib\n";

/// Includes `a.hpp` and defines `Bar`, whose `make_foo` returns `Foo` by
/// value: a type-position `references` edge from `Bar::make_foo` (this
/// header's own group) to `Foo` (a.hpp's group) -- a cross-group reference
/// that must produce a `Foo` stub in THIS header's group.
const B_HPP: &str = "#pragma once\n\
#include \"a.hpp\"\n\
namespace lib {\n\
class Bar {\n\
public:\n\
    Foo make_foo() { return Foo(); }\n\
};\n\
}  // namespace lib\n";

/// Includes both headers and calls through both: `Bar::make_foo` (b.hpp's
/// group) and `Foo::value` (a.hpp's group) are both called from the main
/// file, so the main group must carry a stub for each.
const MAIN_CPP: &str = "#include \"a.hpp\"\n\
#include \"b.hpp\"\n\
\n\
namespace app {\n\
\n\
int use_both() {\n\
    lib::Bar bar;\n\
    lib::Foo foo = bar.make_foo();\n\
    return foo.value();\n\
}\n\
\n\
}  // namespace app\n";

/// Scaffolds the two-header project under a `tag`-named scratch dir and runs
/// the real driver over it with `--repo-root` scoped to it, streaming-
/// dropping against `known_blocks`, returning the ordered group list.
fn extract_two_header_tu_with(
    tag: &str,
    known_blocks: &Arc<KnownBlocks>,
) -> Vec<FactsGroupReceived> {
    let scratch = scratch_dir(tag);
    let src_dir = scratch.join("src");
    fs::create_dir_all(&src_dir).expect("create src/");
    fs::write(src_dir.join("a.hpp"), A_HPP).expect("write src/a.hpp");
    fs::write(src_dir.join("b.hpp"), B_HPP).expect("write src/b.hpp");
    let main_file = src_dir.join("main.cpp");
    fs::write(&main_file, MAIN_CPP).expect("write src/main.cpp");

    let compile_commands = scratch.join("compile_commands.json");
    fs::write(
        &compile_commands,
        r#"[{"directory": ".", "file": "src/main.cpp", "arguments": ["clang++", "-std=c++17", "-c", "src/main.cpp"]}]"#,
    )
    .expect("write compile_commands.json");

    let extraction = run_driver(
        &driver_config(),
        &compile_commands,
        &main_file,
        BuildContextId(0),
        Some(&scratch),
        None,
        known_blocks,
    )
    .expect("run_driver completes a protocol session for the two-header scratch TU");
    assert!(
        !extraction.summary.failed,
        "the two-header scratch TU must parse cleanly: {:?}",
        extraction.diagnostics
    );
    extraction.groups
}

/// [`extract_two_header_tu_with`] with a fresh, never-populated registry:
/// nothing is ever streaming-dropped, since the structural assertions below
/// read each group's own batch.
fn extract_two_header_tu() -> Vec<FactsGroupReceived> {
    extract_two_header_tu_with("shape", &Arc::new(KnownBlocks::default()))
}

/// Stage 3's streaming drop plus plan/codekb.md item 48's file-row fix, at
/// the driver level: a BLOCK group whose content hash is already in
/// `known_blocks` comes back with `batch: None` but MUST still carry the
/// dropped batch's own input-file list
/// (`FactsGroupReceived::dropped_files`) -- `codekb update` records those
/// files' `(path, hash)` rows into the snapshot it is building, and a
/// snapshot missing them mass-invalidates every shard on the next update's
/// decide pass (the kernel defect item 48 discovered).
#[test]
fn known_block_is_dropped_but_keeps_its_file_list() {
    let first = extract_two_header_tu_with("known-drop-first", &Arc::new(KnownBlocks::default()));
    let expected_files: Vec<(String, Vec<String>)> = first
        .iter()
        .filter(|group| group.anchor_path.is_some())
        .map(|group| {
            let files = group
                .batch
                .as_ref()
                .expect("a not-yet-known block is never dropped")
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect();
            (group.content_hash.clone(), files)
        })
        .collect();
    assert_eq!(expected_files.len(), 2, "two header blocks expected");

    // Second extraction (fresh scratch, same repo-relative content, so the
    // canonical hashes match) against a registry seeded with the first
    // run's block hashes: both blocks must now be dropped-with-files.
    let seeded = Arc::new(KnownBlocks::new(
        expected_files.iter().map(|(hash, _)| hash.clone()),
    ));
    let second = extract_two_header_tu_with("known-drop-second", &seeded);
    for group in second.iter().filter(|group| group.anchor_path.is_some()) {
        assert!(
            group.batch.is_none(),
            "a known block must be streaming-dropped: {:?}",
            group.anchor_path
        );
        let Some((_, expected)) = expected_files
            .iter()
            .find(|(hash, _)| *hash == group.content_hash)
        else {
            panic!("unexpected block hash {}", group.content_hash);
        };
        let got: Vec<String> = group
            .dropped_files
            .iter()
            .map(|file| file.relative_path.clone())
            .collect();
        assert_eq!(
            &got, expected,
            "a dropped block must keep its input-file list"
        );
    }
    let main = second
        .iter()
        .find(|group| group.anchor_path.is_none())
        .expect("main group present");
    assert!(main.batch.is_some(), "the main group is never dropped");
    assert!(
        main.dropped_files.is_empty(),
        "a retained group's files live in its batch, not in dropped_files"
    );
}

/// Every family's ids within `batch` are dense: `0..len`, in whatever order
/// the family's own vector holds them (the group-local id contract every
/// group must satisfy, per the per-header-dedup plan's task 2).
fn assert_dense_ids(batch: &FactBatch, group_label: &str) {
    let symbol_ids: Vec<u32> = batch.symbols.iter().map(|s| s.id.0).collect();
    assert_dense_u32(&symbol_ids, group_label, "symbols");
    let file_ids: Vec<u32> = batch.files.iter().map(|f| f.id.0).collect();
    assert_dense_u32(&file_ids, group_label, "files");
    let type_ids: Vec<u32> = batch.types.iter().map(|t| t.id.0).collect();
    assert_dense_u32(&type_ids, group_label, "types");
    let call_site_ids: Vec<u32> = batch.call_sites.iter().map(|c| c.id.0).collect();
    assert_dense_u32(&call_site_ids, group_label, "call_sites");
    let evidence_ids: Vec<u64> = batch.evidence.iter().map(|e| e.id.0).collect();
    assert_dense_u64(&evidence_ids, group_label, "evidence");
}

fn dense_range_u32(len: usize) -> Vec<u32> {
    let len = u32::try_from(len).expect("test fixture never has u32::MAX ids");
    (0..len).collect()
}

fn assert_dense_u32(ids: &[u32], group_label: &str, family: &str) {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        dense_range_u32(ids.len()),
        "{group_label}'s {family} ids must be dense 0..len, got {ids:?}"
    );
}

fn assert_dense_u64(ids: &[u64], group_label: &str, family: &str) {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    let expected: Vec<u64> = dense_range_u32(ids.len())
        .into_iter()
        .map(u64::from)
        .collect();
    assert_eq!(
        sorted, expected,
        "{group_label}'s {family} ids must be dense 0..len, got {ids:?}"
    );
}

/// Asserts the main-first-then-sorted-ascending-by-anchor-path group order
/// (Stage 1's shard registration order, which the driver's group order feeds
/// directly) and that every group's own family ids are dense.
fn assert_group_order_and_density(groups: &[FactsGroupReceived]) {
    assert_eq!(
        groups.len(),
        3,
        "expected main + a.hpp + b.hpp groups, got: {:?}",
        groups.iter().map(|g| &g.anchor_path).collect::<Vec<_>>()
    );
    assert_eq!(groups[0].anchor_path, None, "the main group must be first");
    assert_eq!(
        groups[1].anchor_path.as_deref(),
        Some("src/a.hpp"),
        "src/a.hpp sorts before src/b.hpp"
    );
    assert_eq!(groups[2].anchor_path.as_deref(), Some("src/b.hpp"));

    for group in groups {
        let label = group.anchor_path.as_deref().unwrap_or("<main>").to_owned();
        let batch = group
            .batch
            .as_ref()
            .unwrap_or_else(|| panic!("{label}'s batch was unexpectedly streaming-dropped"));
        assert_dense_ids(batch, &label);
    }
}

/// Asserts the cross-group stub shape: `Foo`/`Bar`'s real, definition-bearing
/// rows live in their own header's group; b.hpp's group (which only
/// references `Foo` via `Bar::make_foo`'s return type) and the main group
/// (which calls into both headers) each get a declaration-only stub sharing
/// the real symbol's `stable_key`.
fn assert_cross_group_stubs(main_batch: &FactBatch, a_batch: &FactBatch, b_batch: &FactBatch) {
    let find_symbol = |batch: &FactBatch, path: &str| -> Option<codekb_schema::SymbolFact> {
        batch
            .symbols
            .iter()
            .find(|s| s.qualified_name == path)
            .cloned()
    };

    let real_foo = find_symbol(a_batch, "lib::Foo")
        .unwrap_or_else(|| panic!("expected lib::Foo in a.hpp's group: {:?}", a_batch.symbols));
    assert!(
        real_foo.definition.is_some(),
        "lib::Foo's home group must carry its definition span"
    );

    let real_bar = find_symbol(b_batch, "lib::Bar")
        .unwrap_or_else(|| panic!("expected lib::Bar in b.hpp's group: {:?}", b_batch.symbols));
    assert!(
        real_bar.definition.is_some(),
        "lib::Bar's home group must carry its definition span"
    );

    let foo_stub_in_b = find_symbol(b_batch, "lib::Foo").unwrap_or_else(|| {
        panic!(
            "expected a lib::Foo stub in b.hpp's group (Bar::make_foo returns Foo): {:?}",
            b_batch.symbols
        )
    });
    assert!(
        foo_stub_in_b.definition.is_none(),
        "the cross-group Foo reference in b.hpp's group must be a declaration-only stub"
    );
    assert_eq!(
        foo_stub_in_b.stable_key, real_foo.stable_key,
        "a cross-group stub must carry the exact same stable_key as the real symbol, so \
         normalization unifies them into one identity"
    );

    let foo_stub_in_main = find_symbol(main_batch, "lib::Foo").unwrap_or_else(|| {
        panic!(
            "expected a lib::Foo stub in the main group: {:?}",
            main_batch.symbols
        )
    });
    assert!(foo_stub_in_main.definition.is_none());
    assert_eq!(foo_stub_in_main.stable_key, real_foo.stable_key);

    let bar_stub_in_main = find_symbol(main_batch, "lib::Bar").unwrap_or_else(|| {
        panic!(
            "expected a lib::Bar stub in the main group: {:?}",
            main_batch.symbols
        )
    });
    assert!(bar_stub_in_main.definition.is_none());
    assert_eq!(bar_stub_in_main.stable_key, real_bar.stable_key);
}

/// Asserts the design's endpoint rule: every relation/call site/call target
/// stays strictly intra-shard -- no `subject`/`object`/`caller`/
/// `declared_target`/`target` id in one group's batch may fall outside that
/// same group's own dense symbol id range.
fn assert_endpoints_stay_intra_shard(labeled_batches: &[(&str, &FactBatch)]) {
    for (label, batch) in labeled_batches {
        let symbol_count = u32::try_from(batch.symbols.len()).expect("fits u32");
        for relation in &batch.relations {
            assert!(
                relation.subject.0 < symbol_count && relation.object.0 < symbol_count,
                "{label}: relation {relation:?} references a symbol id outside this group's \
                 own {symbol_count} symbols"
            );
        }
        for call_site in &batch.call_sites {
            assert!(
                call_site.caller.0 < symbol_count,
                "{label}: call site {call_site:?} caller id outside this group's own symbols"
            );
            if let Some(declared) = call_site.declared_target {
                assert!(
                    declared.0 < symbol_count,
                    "{label}: call site {call_site:?} declared_target outside this group"
                );
            }
        }
        for call_target in &batch.call_targets {
            assert!(
                call_target.target.0 < symbol_count,
                "{label}: call target {call_target:?} target id outside this group"
            );
        }
    }
}

#[test]
fn two_header_translation_unit_produces_three_groups_in_main_first_sorted_order() {
    let groups = extract_two_header_tu();
    assert_group_order_and_density(&groups);

    let main_batch = groups[0]
        .batch
        .as_ref()
        .expect("the main group's batch is never dropped");
    let a_batch = groups[1]
        .batch
        .as_ref()
        .expect("a fresh, empty known_blocks never streaming-drops a.hpp's group");
    let b_batch = groups[2]
        .batch
        .as_ref()
        .expect("a fresh, empty known_blocks never streaming-drops b.hpp's group");

    assert_cross_group_stubs(main_batch, a_batch, b_batch);
    assert_endpoints_stay_intra_shard(&[
        ("<main>", main_batch),
        ("src/a.hpp", a_batch),
        ("src/b.hpp", b_batch),
    ]);
}
