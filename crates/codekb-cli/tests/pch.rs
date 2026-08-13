//! `codekb update`-level test for PCH acceleration Stage 2 (plan/codekb.md
//! item 30): runs `codekb init` + `codekb update` against two independent,
//! freshly created temp repositories vendoring identical content (a copy of
//! `fixtures/cxx/pch_shared_headers`, which crosses the `>=3`-member
//! flag-compatibility threshold with its 3 translation units and one flag
//! class), one with `cxx.pch = "off"` and one with `cxx.pch = "auto"`, with
//! the real `codekb-clang-driver`.
//!
//! PCH is a pure parse accelerator (`codekb_extract_cxx::run_driver`'s own
//! doc comment; `crates/codekb-extract-cxx/tests/pch.rs` pins this at the
//! driver level): the two runs' snapshots must be byte-for-byte identical
//! fact tables regardless of which mode built them. The `"auto"` run must
//! additionally report `cxx_pch_built >= 1` (proving the PCH path actually
//! ran, not just that it was configured), and its run-scoped scratch
//! directory must be gone once `codekb update` returns.
//!
//! Structurally this mirrors `determinism.rs`'s own
//! `full_rebuild_of_identical_inputs_is_deterministic` test (same vendoring/
//! real-driver bootstrap, same fact-table equality checks); duplicated
//! rather than shared, per this workspace's established per-test-file
//! bootstrap convention (see either file's own doc comment on that point).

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
/// build rather than racing to build it multiple times -- duplicated from
/// `determinism.rs`'s own copy of this bootstrap (see its doc comment).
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
        "codekb-cli-pch-update-test-{tag}-{}",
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

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Vendors `fixtures/cxx/pch_shared_headers` into a fresh temp repository
/// tagged `tag`, configures `cxx.pch = pch_mode`, and runs `codekb init`/
/// `codekb update` against it with the real `codekb-clang-driver`,
/// returning the resulting [`Store`], its active snapshot, `codekb
/// update`'s repository root, and `codekb update`'s own stdout (so the
/// caller can inspect the rendered summary text).
fn build_repo(tag: &str, pch_mode: &str, driver: &Path) -> (Store, SnapshotId, RepoRoot, String) {
    let dir = temp_dir(tag);
    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/cxx/pch_shared_headers");
    copy_dir_recursive(&fixture_dir, &dir);

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir, driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    fs::write(
        dir.join(".codekb").join("config.toml"),
        format!(
            "[config]\nversion = 1\n\n\
             [cxx]\ncompile_commands = \"compile_commands.json\"\npch = \"{pch_mode}\"\n\n\
             [rust]\nenabled = false\n"
        ),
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
    (store, snapshot, repo, stdout_of(&update_output))
}

/// Sorts `items` by `key` and returns them, for a defensive canonical
/// ordering before comparing two independently-built fact vectors (belt and
/// suspenders on top of the store's own deterministic `ORDER BY` clauses) --
/// duplicated from `determinism.rs`'s own copy of this helper.
fn sorted_by<T, K: Ord, F: Fn(&T) -> K>(mut items: Vec<T>, key: F) -> Vec<T> {
    items.sort_by_key(key);
    items
}

/// Parses `"  C++ PCH built: <n>"` (or any other `"label: <n>"` line) out of
/// `codekb update`'s rendered summary text, returning `0` if the label
/// never appears (matching [`crate::commands::update::write_extraction_summary`]'s
/// own convention of only printing counters that are nonzero).
fn parse_summary_count(stdout: &str, label: &str) -> u64 {
    for line in stdout.lines() {
        if let Some(rest) = line.trim_start().strip_prefix(label)
            && let Ok(value) = rest.trim().parse()
        {
            return value;
        }
    }
    0
}

/// Every entry name directly under `<repo>/.codekb/cache/` that starts with
/// `pch-run-` (the run-scoped PCH scratch directory's own naming
/// convention -- plan/codekb.md item 30's "PCHs live only for this update
/// run"). Empty once `codekb update` has returned successfully: either no
/// scratch directory was ever created (`cxx.pch = "off"`), or its `Drop`
/// guard removed it at the end of the run.
fn leftover_pch_scratch_dirs(repo: &RepoRoot) -> Vec<String> {
    let cache_dir = repo.path().join(".codekb").join("cache");
    let Ok(entries) = fs::read_dir(&cache_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("pch-run-"))
        .collect()
}

#[test]
fn pch_auto_matches_off_byte_for_byte_and_reports_a_built_pch() {
    let driver = driver_binary();

    let (store_off, snapshot_off, _repo_off, _stdout_off) = build_repo("off", "off", &driver);
    let (store_auto, snapshot_auto, repo_auto, stdout_auto) = build_repo("auto", "auto", &driver);

    // The whole point: PCH acceleration must have actually run for this
    // fixture (3 translation units, one flag-compatibility class -- exactly
    // at the `>=3`-member threshold), not merely been configured.
    let pch_built = parse_summary_count(&stdout_auto, "C++ PCH built:");
    assert!(
        pch_built >= 1,
        "expected at least one PCH build with cxx.pch = \"auto\"; update output was:\n{stdout_auto}"
    );
    assert_eq!(
        parse_summary_count(&stdout_auto, "C++ PCH build failures:"),
        0,
        "no PCH build should fail for this fixture; update output was:\n{stdout_auto}"
    );

    // The run-scoped scratch directory must not outlive the update.
    assert!(
        leftover_pch_scratch_dirs(&repo_auto).is_empty(),
        "the PCH scratch directory must be removed by the end of `codekb update`"
    );

    let counts_off = store_off
        .fact_counts(snapshot_off)
        .expect("fact_counts off");
    let counts_auto = store_auto
        .fact_counts(snapshot_auto)
        .expect("fact_counts auto");
    assert_eq!(
        counts_off, counts_auto,
        "fact counts must match between cxx.pch = \"off\" and \"auto\""
    );
    assert!(
        counts_off.symbols > 0,
        "pch_shared_headers must contribute symbols"
    );

    let symbols_off = sorted_by(store_off.all_symbols(snapshot_off).unwrap(), |s| s.id);
    let symbols_auto = sorted_by(store_auto.all_symbols(snapshot_auto).unwrap(), |s| s.id);
    assert_eq!(
        symbols_off, symbols_auto,
        "symbols must be byte-identical between cxx.pch = \"off\" and \"auto\""
    );

    // `relations` and `call_targets` are already returned in a fully
    // deterministic order by the store's own `ORDER BY` clauses over their
    // (unique) composite primary keys, so no additional sort is needed.
    let relations_off = store_off.all_relations(snapshot_off).unwrap();
    let relations_auto = store_auto.all_relations(snapshot_auto).unwrap();
    assert_eq!(
        relations_off, relations_auto,
        "relations must be byte-identical between cxx.pch = \"off\" and \"auto\""
    );

    let call_sites_off = sorted_by(store_off.all_call_sites(snapshot_off).unwrap(), |c| c.id);
    let call_sites_auto = sorted_by(store_auto.all_call_sites(snapshot_auto).unwrap(), |c| c.id);
    assert_eq!(
        call_sites_off, call_sites_auto,
        "call sites must be byte-identical between cxx.pch = \"off\" and \"auto\""
    );

    let call_targets_off = store_off.all_call_targets(snapshot_off).unwrap();
    let call_targets_auto = store_auto.all_call_targets(snapshot_auto).unwrap();
    assert_eq!(
        call_targets_off, call_targets_auto,
        "call targets must be byte-identical between cxx.pch = \"off\" and \"auto\""
    );

    let evidence_off = sorted_by(store_off.all_evidence(snapshot_off).unwrap(), |e| e.id);
    let evidence_auto = sorted_by(store_auto.all_evidence(snapshot_auto).unwrap(), |e| e.id);
    assert_eq!(
        evidence_off, evidence_auto,
        "evidence (including extractor_version strings) must be byte-identical \
         between cxx.pch = \"off\" and \"auto\""
    );

    let norm_off = sorted_by(store_off.norm_symbols(snapshot_off).unwrap(), |n| n.id);
    let norm_auto = sorted_by(store_auto.norm_symbols(snapshot_auto).unwrap(), |n| n.id);
    assert_eq!(
        norm_off, norm_auto,
        "normalized symbol identities must be byte-identical between \
         cxx.pch = \"off\" and \"auto\""
    );

    let widened_off = store_off.all_widened_call_targets(snapshot_off).unwrap();
    let widened_auto = store_auto.all_widened_call_targets(snapshot_auto).unwrap();
    assert_eq!(
        widened_off, widened_auto,
        "the widened-call-targets overlay must be byte-identical between \
         cxx.pch = \"off\" and \"auto\""
    );

    let effective_off = store_off.all_effective_completeness(snapshot_off).unwrap();
    let effective_auto = store_auto
        .all_effective_completeness(snapshot_auto)
        .unwrap();
    assert_eq!(
        effective_off, effective_auto,
        "the effective-completeness overlay must be byte-identical between \
         cxx.pch = \"off\" and \"auto\""
    );
}

#[test]
fn pch_off_never_reports_a_built_pch() {
    let driver = driver_binary();
    let (_store, _snapshot, repo, stdout) = build_repo("off-only", "off", &driver);

    assert_eq!(
        parse_summary_count(&stdout, "C++ PCH built:"),
        0,
        "cxx.pch = \"off\" must never build a PCH; update output was:\n{stdout}"
    );
    assert!(leftover_pch_scratch_dirs(&repo).is_empty());
}
