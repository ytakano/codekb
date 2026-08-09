//! Full-rebuild determinism test (plan/codekb.md Phase 6 release gate:
//! "Full rebuilds are deterministic for fixed inputs"): runs `codekb init` +
//! `codekb update` against two independent, freshly created temp
//! repositories vendoring identical content (a copy of
//! `fixtures/cxx/virtual_override`), with the real `codekb-clang-driver`,
//! and asserts every fact table each snapshot's store holds is
//! byte-for-byte identical between the two runs.
//!
//! `virtual_override` is chosen because it exercises the semantically
//! richest C++ path implemented so far (inheritance, virtual dispatch,
//! candidate sets, devirtualization) -- exactly the kind of extraction where
//! nondeterminism (unordered-container iteration during candidate-set
//! construction, pointer-derived identifiers, etc.) would first show up.
//!
//! Timestamps live only in the `snapshots` table (`created_at`/
//! `activated_at`), never in any fact row, so full fact-table equality is
//! achievable without excluding any field.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

use codekb_core::RepoRoot;
use codekb_extract_cxx::DRIVER_ENV_VAR;
use codekb_schema::SnapshotId;
use codekb_store::Store;

static BUILD_DRIVER_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_DRIVER_ONCE`] so concurrently running tests share one
/// build rather than racing to build it multiple times. Duplicated (rather
/// than factored into a shared helper crate) from
/// `codekb-cli/src/commands/update.rs`'s and
/// `codekb-extract-cxx/tests/driver_integration.rs`'s own copies of this
/// same bootstrap -- an established pattern in this workspace (see either
/// file's doc comment).
fn build_driver() {
    let repo_root = codekb_fixtures::repo_root();
    let script = repo_root.join("tools").join("build-clang-driver.sh");
    let status = Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
    assert!(
        status.success(),
        "{} exited with {status}",
        script.display()
    );
}

/// Resolves the real `codekb-clang-driver` binary, building it first (via
/// [`build_driver`]) if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_binary() -> PathBuf {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && codekb_extract_cxx::locate_driver(Some(&repo_root)).is_none() {
        BUILD_DRIVER_ONCE.call_once(build_driver);
    }
    codekb_extract_cxx::locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found after running tools/build-clang-driver.sh, \
             and {DRIVER_ENV_VAR} is unset"
        )
    })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-determinism-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Recursively copies every file under `src` into `dst` (which must already
/// exist), preserving the directory structure. Used to vendor a fixture
/// project into a throwaway repository without disturbing the checked-in
/// `fixtures/` tree.
fn copy_dir_recursive(src: &Path, dst: &Path) {
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir_all(&dst_path).unwrap();
            copy_dir_recursive(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), &dst_path).unwrap();
        }
    }
}

fn codekb(args: &[&str], dir: &Path, driver: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env(DRIVER_ENV_VAR, driver)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Vendors `fixtures/cxx/virtual_override` into a fresh temp repository
/// tagged `tag` and runs `codekb init`/`codekb update` against it with the
/// real `codekb-clang-driver`, returning the resulting [`Store`] and its
/// active snapshot.
///
/// `virtual_override`'s own `compile_commands.json` already uses
/// `"directory": "."` (anchored at its own location, per
/// `codekb-build-cxx`'s normalization) and a repo-relative source path, so
/// vendoring the fixture directory wholesale into the repo root needs no
/// config beyond pointing `cxx.compile_commands` at the copied file.
fn build_repo(tag: &str, driver: &Path) -> (Store, SnapshotId) {
    let dir = temp_dir(tag);
    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/cxx/virtual_override");
    copy_dir_recursive(&fixture_dir, &dir);

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir, driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n\
         [cxx]\ncompile_commands = \"compile_commands.json\"\n\n\
         [rust]\nenabled = false\n",
    )
    .unwrap();

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir, driver);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    let repo = RepoRoot::discover(&dir).expect("discover the repo just initialized");
    let store = Store::open(&repo.db_path()).expect("open the snapshot store");
    let snapshot = store
        .active_snapshot()
        .expect("read active snapshot")
        .expect("an active snapshot must exist after a successful update");
    (store, snapshot)
}

/// Sorts `items` by `key` and returns them, for a defensive canonical
/// ordering before comparing two independently-built fact vectors (belt and
/// suspenders on top of the store's own deterministic `ORDER BY` clauses).
fn sorted_by<T, K: Ord, F: Fn(&T) -> K>(mut items: Vec<T>, key: F) -> Vec<T> {
    items.sort_by_key(key);
    items
}

#[test]
fn full_rebuild_of_identical_inputs_is_deterministic() {
    let driver = driver_binary();

    let (store_a, snapshot_a) = build_repo("a", &driver);
    let (store_b, snapshot_b) = build_repo("b", &driver);

    let counts_a = store_a.fact_counts(snapshot_a).expect("fact_counts a");
    let counts_b = store_b.fact_counts(snapshot_b).expect("fact_counts b");
    assert_eq!(
        counts_a, counts_b,
        "fact counts must match across identical rebuilds"
    );
    assert!(
        counts_a.symbols > 0,
        "virtual_override must contribute symbols"
    );

    let symbols_a = sorted_by(store_a.all_symbols(snapshot_a).unwrap(), |s| s.id);
    let symbols_b = sorted_by(store_b.all_symbols(snapshot_b).unwrap(), |s| s.id);
    assert_eq!(
        symbols_a, symbols_b,
        "symbols must be byte-identical across identical rebuilds"
    );

    // `relations` and `call_targets` are already returned in a fully
    // deterministic order by the store's own `ORDER BY` clauses over their
    // (unique) composite primary keys, so no additional sort is needed.
    let relations_a = store_a.all_relations(snapshot_a).unwrap();
    let relations_b = store_b.all_relations(snapshot_b).unwrap();
    assert_eq!(
        relations_a, relations_b,
        "relations must be byte-identical across identical rebuilds"
    );

    let call_sites_a = sorted_by(store_a.all_call_sites(snapshot_a).unwrap(), |c| c.id);
    let call_sites_b = sorted_by(store_b.all_call_sites(snapshot_b).unwrap(), |c| c.id);
    assert_eq!(
        call_sites_a, call_sites_b,
        "call sites must be byte-identical across identical rebuilds"
    );

    let call_targets_a = store_a.all_call_targets(snapshot_a).unwrap();
    let call_targets_b = store_b.all_call_targets(snapshot_b).unwrap();
    assert_eq!(
        call_targets_a, call_targets_b,
        "call targets must be byte-identical across identical rebuilds"
    );

    let evidence_a = sorted_by(store_a.all_evidence(snapshot_a).unwrap(), |e| e.id);
    let evidence_b = sorted_by(store_b.all_evidence(snapshot_b).unwrap(), |e| e.id);
    assert_eq!(
        evidence_a, evidence_b,
        "evidence (including extractor_version strings) must be byte-identical \
         across identical rebuilds"
    );

    let norm_a = sorted_by(store_a.norm_symbols(snapshot_a).unwrap(), |n| n.id);
    let norm_b = sorted_by(store_b.norm_symbols(snapshot_b).unwrap(), |n| n.id);
    assert_eq!(
        norm_a, norm_b,
        "normalized symbol identities must be byte-identical across identical rebuilds"
    );

    // Part 3's merge-time candidate-set widening overlay: already returned
    // in a fully deterministic order by the store's own `ORDER BY` clauses
    // over their (unique) composite primary keys, so no additional sort is
    // needed (mirrors `relations`/`call_targets` above).
    let widened_a = store_a.all_widened_call_targets(snapshot_a).unwrap();
    let widened_b = store_b.all_widened_call_targets(snapshot_b).unwrap();
    assert_eq!(
        widened_a, widened_b,
        "the widened-call-targets overlay must be byte-identical across identical rebuilds"
    );

    let effective_a = store_a.all_effective_completeness(snapshot_a).unwrap();
    let effective_b = store_b.all_effective_completeness(snapshot_b).unwrap();
    assert_eq!(
        effective_a, effective_b,
        "the effective-completeness overlay must be byte-identical across identical rebuilds"
    );
}
