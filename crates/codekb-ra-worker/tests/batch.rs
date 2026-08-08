//! Integration test for `codekb-ra-worker --batch` (plan/codekb.md
//! Remaining-work #12): running two crate instances through ONE worker
//! process -- one rust-analyzer workspace load -- via
//! `codekb_extract_rust::run_worker_batch`, checking that:
//!
//! * both sessions come back well-formed, in file order, each carrying the
//!   `build_context` its entry requested;
//! * the facts extracted this way are equivalent (same `qualified_name`
//!   symbol sets) to running each crate instance through `run_worker`
//!   separately, one workspace load per crate instance;
//! * a batch entry naming a nonexistent package reports its own session
//!   failed, without preventing the other entry from succeeding.
//!
//! Mirrors `tests/cross_crate.rs`'s scratch two-crate workspace pattern
//! (a dependency crate plus a root crate wired together by a path
//! dependency) -- not a `fixtures/rust/` project, since none of the
//! existing fixtures have that two-package shape.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use codekb_extract_rust::{
    BatchEntry, RaWorkerConfig, RustExtraction, RustTarget, run_worker, run_worker_batch,
};
use codekb_schema::BuildContextId;

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["dep_crate", "root_crate"]
resolver = "2"
"#;

const DEP_CARGO_TOML: &str = r#"[package]
name = "fixture_batch_dep"
version = "0.1.0"
edition = "2021"
"#;

const DEP_LIB_RS: &str = r"//! Dependency crate for `codekb-ra-worker`'s `--batch` test.

pub fn helper(value: i32) -> i32 {
    value + 1
}
";

const ROOT_CARGO_TOML: &str = r#"[package]
name = "fixture_batch_root"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_batch_dep = { path = "../dep_crate" }
"#;

const ROOT_LIB_RS: &str = r"//! Root crate for `codekb-ra-worker`'s `--batch` test.

pub fn call_helper() -> i32 {
    fixture_batch_dep::helper(1)
}
";

/// A fresh scratch two-crate cargo workspace under the system temp dir,
/// tagged so the two tests in this file (which each need their own
/// workspace, run independently) do not collide on disk.
fn scratch_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-batch-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    let dep_src = dir.join("dep_crate").join("src");
    let root_src = dir.join("root_crate").join("src");
    fs::create_dir_all(&dep_src).expect("create scratch dep_crate/src dir");
    fs::create_dir_all(&root_src).expect("create scratch root_crate/src dir");

    fs::write(dir.join("Cargo.toml"), WORKSPACE_CARGO_TOML).expect("write workspace Cargo.toml");
    fs::write(dir.join("dep_crate").join("Cargo.toml"), DEP_CARGO_TOML)
        .expect("write dep_crate/Cargo.toml");
    fs::write(dep_src.join("lib.rs"), DEP_LIB_RS).expect("write dep_crate/src/lib.rs");
    fs::write(dir.join("root_crate").join("Cargo.toml"), ROOT_CARGO_TOML)
        .expect("write root_crate/Cargo.toml");
    fs::write(root_src.join("lib.rs"), ROOT_LIB_RS).expect("write root_crate/src/lib.rs");

    dir
}

fn worker_config() -> RaWorkerConfig {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts: false,
        ..RaWorkerConfig::new(worker_binary.into())
    }
}

/// Every symbol's `qualified_name` this extraction carries, pooled across
/// its batches -- the fact-equivalence check this test cares about, not
/// the extractor-local ids (which legitimately differ between a batched
/// and a standalone run).
fn qualified_names(extraction: &RustExtraction) -> BTreeSet<String> {
    extraction
        .batches
        .iter()
        .flat_map(|batch| batch.symbols.iter())
        .map(|symbol| symbol.qualified_name.clone())
        .collect()
}

#[test]
fn batch_of_two_crates_matches_two_separate_single_runs() {
    let dir = scratch_workspace("equivalence");
    let config = worker_config();

    let entries = vec![
        BatchEntry {
            build_context: BuildContextId(10),
            package: "fixture_batch_dep".to_owned(),
            target: RustTarget::Lib,
        },
        BatchEntry {
            build_context: BuildContextId(11),
            package: "fixture_batch_root".to_owned(),
            target: RustTarget::Lib,
        },
    ];
    let batched = run_worker_batch(&config, &dir, &entries, &[], false, None, false, &[])
        .expect("run_worker_batch completes both sessions through one process");
    assert_eq!(batched.len(), 2, "one session per batch entry");

    assert_eq!(batched[0].header.build_context, BuildContextId(10));
    assert!(
        !batched[0].summary.failed,
        "dep session must succeed: {:?}",
        batched[0].summary
    );
    assert_eq!(batched[1].header.build_context, BuildContextId(11));
    assert!(
        !batched[1].summary.failed,
        "root session must succeed: {:?}",
        batched[1].summary
    );

    let single_dep = run_worker(
        &config,
        &dir,
        BuildContextId(10),
        "fixture_batch_dep",
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes for the dep crate on its own");
    let single_root = run_worker(
        &config,
        &dir,
        BuildContextId(11),
        "fixture_batch_root",
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes for the root crate on its own");

    assert_eq!(
        qualified_names(&batched[0]),
        qualified_names(&single_dep),
        "the batched dep session's symbols must match a standalone run"
    );
    assert_eq!(
        qualified_names(&batched[1]),
        qualified_names(&single_root),
        "the batched root session's symbols must match a standalone run"
    );
}

#[test]
fn a_bad_entry_fails_its_own_session_without_sinking_the_batch() {
    let dir = scratch_workspace("bad-entry");
    let config = worker_config();

    let entries = vec![
        BatchEntry {
            build_context: BuildContextId(20),
            package: "does_not_exist".to_owned(),
            target: RustTarget::Lib,
        },
        BatchEntry {
            build_context: BuildContextId(21),
            package: "fixture_batch_dep".to_owned(),
            target: RustTarget::Lib,
        },
    ];
    let extractions = run_worker_batch(&config, &dir, &entries, &[], false, None, false, &[])
        .expect("run_worker_batch completes both sessions even though the first entry fails");
    assert_eq!(extractions.len(), 2);

    assert_eq!(extractions[0].header.build_context, BuildContextId(20));
    assert!(
        extractions[0].summary.failed,
        "the nonexistent-package entry must report its session failed"
    );
    assert!(
        extractions[0]
            .summary
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("does_not_exist")),
        "the failure reason must name the offending package: {:?}",
        extractions[0].summary
    );

    assert_eq!(extractions[1].header.build_context, BuildContextId(21));
    assert!(
        !extractions[1].summary.failed,
        "the other entry must still succeed: {:?}",
        extractions[1].summary
    );
    assert!(
        !extractions[1].batches.is_empty(),
        "the surviving entry must still carry facts"
    );
}
