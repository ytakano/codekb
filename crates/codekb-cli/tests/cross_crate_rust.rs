//! End-to-end acceptance test for the cross-crate call-target fix
//! (codekb's own dogfooding gap: a resolved call whose callee lives in a
//! *different* crate used to be silently dropped by `codekb-ra-worker`, so
//! `codekb query callers`/`callees`/impact queries against a symbol only
//! ever called from another crate silently returned nothing).
//!
//! `codekb-ra-worker/tests/cross_crate.rs` already proves the worker-level
//! mechanism (the two sessions' `StableSymbolKey`s unify byte-for-byte).
//! This test proves the thing that actually matters to an agent: driving
//! the *real* `codekb init`/`update` pipeline over a scratch two-crate
//! Cargo workspace (mirroring `tests/rust_golden.rs`'s pattern) end to end
//! through discovery, worker invocation, and `codekb-normalize`'s
//! stable-key grouping, then asking [`codekb_query::QueryService::find_callers`]
//! for the dependency crate's function and getting the root crate's call
//! site back -- not an empty, falsely "clean" answer.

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
use codekb_query::{QueryLimits, QueryService};
use codekb_store::Store;

static BUILD_RA_WORKER_ONCE: Once = Once::new();

/// Invokes `cargo build -p codekb-ra-worker`, panicking if it fails.
/// Duplicated (rather than shared) from `tests/rust_golden.rs`'s identical
/// helper -- see that file's doc comment for why this workspace prefers the
/// duplication.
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

fn ra_worker_binary() -> PathBuf {
    let current_exe = std::env::current_exe().unwrap();
    let profile_dir = current_exe.parent().unwrap().parent().unwrap();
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
        "codekb-cli-cross-crate-rust-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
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

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["dep_crate", "root_crate"]
resolver = "2"
"#;

const DEP_CARGO_TOML: &str = r#"[package]
name = "fixture_cross_crate_dep"
version = "0.1.0"
edition = "2021"
"#;

const DEP_LIB_RS: &str = r#"//! Dependency crate for the cross-crate call-target e2e test.

pub fn free_helper(value: i32) -> i32 {
    value + 1
}

pub struct Widget {
    pub value: i32,
}

impl Widget {
    pub fn new(value: i32) -> Self {
        Widget { value }
    }

    pub fn double(&self) -> i32 {
        self.value * 2
    }
}

pub trait Greet {
    fn greet(&self) -> String;
}

impl Greet for Widget {
    fn greet(&self) -> String {
        format!("widget {}", self.value)
    }
}
"#;

const ROOT_CARGO_TOML: &str = r#"[package]
name = "fixture_cross_crate_root"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_cross_crate_dep = { path = "../dep_crate" }
"#;

const ROOT_LIB_RS: &str = r"//! Root crate for the cross-crate call-target e2e test: calls a free
//! function, an inherent method, and a trait method, all defined in
//! `fixture_cross_crate_dep`.

use fixture_cross_crate_dep::{Greet, Widget};

pub fn call_free_helper() -> i32 {
    fixture_cross_crate_dep::free_helper(1)
}

pub fn call_inherent_method() -> i32 {
    let widget = Widget::new(3);
    widget.double()
}

pub fn call_trait_method() -> String {
    let widget = Widget::new(4);
    widget.greet()
}
";

/// Writes the scratch two-crate Cargo workspace directly at `dir`'s root:
/// `codekb init`'s defaults (`rust.enabled = true`, `rust.workspace_root =
/// "."`) already match this layout, exactly as `tests/rust_golden.rs`
/// vendors its fixture directly into the repo root.
fn write_workspace(dir: &Path) {
    let dep_src = dir.join("dep_crate").join("src");
    let root_src = dir.join("root_crate").join("src");
    fs::create_dir_all(&dep_src).unwrap();
    fs::create_dir_all(&root_src).unwrap();

    fs::write(dir.join("Cargo.toml"), WORKSPACE_CARGO_TOML).unwrap();
    fs::write(dir.join("dep_crate").join("Cargo.toml"), DEP_CARGO_TOML).unwrap();
    fs::write(dep_src.join("lib.rs"), DEP_LIB_RS).unwrap();
    fs::write(dir.join("root_crate").join("Cargo.toml"), ROOT_CARGO_TOML).unwrap();
    fs::write(root_src.join("lib.rs"), ROOT_LIB_RS).unwrap();
}

/// Resolves `qualified_path` against `service` and returns the qualified
/// names of every direct (non-candidate) caller `find_callers` reports.
fn caller_names(service: &QueryService, qualified_path: &str) -> Vec<String> {
    let limits = QueryLimits::default();
    let norm_id = service
        .resolve_symbol(qualified_path, &limits)
        .unwrap_or_else(|err| panic!("resolve_symbol({qualified_path:?}) failed: {err}"));
    let response = service
        .find_callers(norm_id, false, &limits)
        .unwrap_or_else(|err| panic!("find_callers({qualified_path:?}) failed: {err}"));
    response
        .results
        .into_iter()
        .map(|edge| edge.from.qualified_name)
        .collect()
}

#[test]
fn cross_crate_callers_are_visible_through_the_real_update_pipeline() {
    let worker = ra_worker_binary();
    let dir = temp_dir("cross-crate");
    write_workspace(&dir);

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
    let store = std::sync::Arc::new(Store::open(&repo.db_path()).expect("open the snapshot store"));
    let snapshot = store
        .active_snapshot()
        .expect("read active snapshot")
        .expect("an active snapshot must exist after a successful update");
    let service = QueryService::open(store, snapshot).expect("open the query service");

    // Before the fix, every one of these three `find_callers` calls
    // returned an empty result: the worker never emitted a call-target
    // fact for a cross-crate callee at all, so there was nothing for
    // normalization or the call graph to see -- a silent false negative,
    // not a reported "no callers" (which would also be wrong, but at least
    // honestly wrong). All three must now report the root crate's call
    // site.
    assert_eq!(
        caller_names(&service, "fixture_cross_crate_dep::free_helper"),
        vec!["fixture_cross_crate_root::call_free_helper".to_owned()],
        "pub free function called cross-crate"
    );
    assert_eq!(
        caller_names(&service, "fixture_cross_crate_dep::Widget::double"),
        vec!["fixture_cross_crate_root::call_inherent_method".to_owned()],
        "inherent method called cross-crate"
    );
    assert_eq!(
        caller_names(&service, "fixture_cross_crate_dep::Widget::greet"),
        vec!["fixture_cross_crate_root::call_trait_method".to_owned()],
        "trait-impl method called cross-crate"
    );
}
