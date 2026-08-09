//! End-to-end golden test for Rust extraction (plan/codekb.md Phase 4/6):
//! runs the real `codekb` binary's `init`/`update` through
//! `fixtures/rust/trait_objects` (a lib + bin target package) with the real
//! `codekb-ra-worker`, then reconstructs a [`FactBatch`] straight from the
//! snapshot store's read-back APIs and checks it against the fixture's
//! `expected/facts.toml` with `codekb_fixtures::check` -- the same checker
//! `codekb-extract-cxx`'s golden harness and `codekb-ra-worker`'s own
//! integration tests use.
//!
//! This is deliberately not a second copy of the full Rust fixture matrix:
//! `codekb-ra-worker/tests/integration.rs` already runs the worker directly
//! against every fixture and checks its raw output, which is where
//! per-fixture *extractor* conformance is verified (mirroring
//! `codekb-extract-cxx/tests/golden.rs`'s relationship to
//! `codekb-clang-driver`'s own tests). What this test proves instead, and
//! what nothing else in the suite does, is that the full pipeline --
//! `codekb update` driving discovery, worker invocation, id-offsetting
//! (`codekb_store::FactOffsets`), and `Store::ingest_batch` -- preserves
//! that same semantics all the way through a live SQLite snapshot and back
//! out again. `trait_objects` is chosen because it has both a `lib` and a
//! `bin` target in one package: exactly the two-build-context-per-snapshot
//! case whose independently-numbered extractor ids must survive ingestion
//! into one snapshot without colliding (see `codekb_store::offset_batch`'s
//! module docs).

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
use codekb_extract_rust::WORKER_ENV_VAR;
use codekb_schema::FactBatch;
use codekb_store::Store;

static BUILD_RA_WORKER_ONCE: Once = Once::new();

/// Invokes `cargo build -p codekb-ra-worker`, panicking if it fails. Called
/// through [`BUILD_RA_WORKER_ONCE`] so concurrently running tests share one
/// build rather than racing to build it multiple times.
fn build_ra_worker() {
    let status = Command::new("cargo")
        .args(["build", "-p", "codekb-ra-worker"])
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn cargo build -p codekb-ra-worker: {err}"));
    assert!(
        status.success(),
        "cargo build -p codekb-ra-worker exited with {status}"
    );
}

/// The `codekb-ra-worker` binary a sibling `cargo build` places next to
/// this test binary's own `target/{debug,release}/` directory, building it
/// first if it is not already there.
fn ra_worker_binary() -> PathBuf {
    let current_exe = std::env::current_exe().unwrap();
    let profile_dir = current_exe
        .parent() // target/{debug,release}/deps
        .unwrap()
        .parent() // target/{debug,release}
        .unwrap();
    let candidate = profile_dir.join("codekb-ra-worker");
    if !candidate.is_file() {
        BUILD_RA_WORKER_ONCE.call_once(build_ra_worker);
    }
    assert!(
        candidate.is_file(),
        "codekb-ra-worker not found at {} after cargo build -p codekb-ra-worker",
        candidate.display()
    );
    candidate
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-rust-golden-test-{tag}-{}",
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

fn codekb(args: &[&str], dir: &Path, worker: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env(WORKER_ENV_VAR, worker)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Reconstructs one [`FactBatch`] from every fact `store` holds for
/// `snapshot`, via the unfiltered `Store::all_*` readers -- the same
/// read-back path a real query layer would use, not a shortcut specific to
/// this test.
fn reconstruct_batch(store: &Store, snapshot: codekb_schema::SnapshotId) -> FactBatch {
    FactBatch {
        files: store.fact_files(snapshot).expect("fact_files"),
        types: store.fact_types(snapshot).expect("fact_types"),
        symbols: store.all_symbols(snapshot).expect("all_symbols"),
        relations: store.all_relations(snapshot).expect("all_relations"),
        call_sites: store.all_call_sites(snapshot).expect("all_call_sites"),
        call_targets: store.all_call_targets(snapshot).expect("all_call_targets"),
        evidence: store.all_evidence(snapshot).expect("all_evidence"),
    }
}

#[test]
fn trait_objects_survives_update_and_store_read_back() {
    let worker = ra_worker_binary();
    let dir = temp_dir("trait-objects");

    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/rust/trait_objects");
    copy_dir_recursive(&fixture_dir, &dir);

    // `codekb init`'s defaults already match this layout: `rust.enabled =
    // true` and `rust.workspace_root = "."`, and C++/SCIP are unconfigured
    // by default -- so the vendored fixture (copied directly into the repo
    // root) needs no config edits beyond `init` itself.
    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir, &worker);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir, &worker);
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

    // Two build contexts (the package's `lib` and `bin` targets) must have
    // been discovered and both extracted -- this is the two-crate-instance
    // case `FactOffsets` exists for.
    let contexts = store.build_contexts(snapshot).expect("read build contexts");
    assert_eq!(
        contexts.len(),
        2,
        "trait_objects has a lib and a bin target: {contexts:#?}"
    );
    let runs = store.extractor_runs(snapshot).expect("read extractor runs");
    assert_eq!(
        runs.len(),
        2,
        "one codekb-ra-worker run per target: {runs:#?}"
    );
    for run in &runs {
        assert_eq!(run.extractor_name, "codekb-ra-worker");
        assert_eq!(
            run.status,
            codekb_store::ExtractorRunStatus::Succeeded,
            "run: {run:#?}"
        );
    }

    let fixture = codekb_fixtures::discover(&codekb_fixtures::repo_root())
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| {
            fixture.language == codekb_fixtures::FixtureLanguage::Rust
                && fixture.name == "trait_objects"
        })
        .expect("fixtures/rust/trait_objects exists");

    let batch = reconstruct_batch(&store, snapshot);
    let violations = codekb_fixtures::check(&fixture.expected, std::slice::from_ref(&batch));
    assert!(
        violations.is_empty(),
        "store read-back violated the trait_objects fixture's expectations:\n{}",
        violations.join("\n")
    );
}
