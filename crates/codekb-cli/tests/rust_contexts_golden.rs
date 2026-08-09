//! End-to-end test for `[[rust.contexts]]` (plan/codekb.md "Remaining work"
//! items 10/11; `docs/semantic-model.md` section 2.3's explicit opt-in
//! mechanism): runs the real `codekb` binary's `init`/`update` through a
//! hermetic scratch crate -- not a `fixtures/rust/` project, per the same
//! rationale `codekb-ra-worker`'s own `tests/features_and_active_cfgs.rs`
//! documents -- with two configured `[[rust.contexts]]` entries that differ
//! only by `features`, then reads back through `codekb_store::Store` (the
//! same pattern `tests/rust_golden.rs` uses) to prove:
//!
//! * two build contexts are discovered and extracted, one per spec;
//! * the `#[cfg(feature = "alt")]`-gated symbol is present under the `"alt"`
//!   context and absent under the `"default-ish"` context;
//! * the `"alt"` context's recorded extractor-run diagnostics include the
//!   `feature="alt"` cfg atom rust-analyzer actually applied.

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

use codekb_core::{Config, RepoRoot, RustContextSpec};
use codekb_extract_rust::WORKER_ENV_VAR;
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
        "codekb-cli-rust-contexts-golden-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

const CARGO_TOML: &str = r#"[package]
name = "fixture_rust_contexts_alt"
version = "0.1.0"
edition = "2021"

[features]
alt = []

[workspace]
"#;

const LIB_RS: &str = r#"//! Hermetic scratch crate for `tests/rust_contexts_golden.rs`.

pub fn always_here() -> i32 {
    1
}

#[cfg(feature = "alt")]
pub fn only_alt() -> i32 {
    2
}
"#;

/// Writes the hermetic `alt`-feature scratch crate directly into `dir`
/// (never under `fixtures/`).
fn write_scratch_crate(dir: &Path) {
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(dir.join("Cargo.toml"), CARGO_TOML).unwrap();
    fs::write(src.join("lib.rs"), LIB_RS).unwrap();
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

/// Reads `context_spec_name` back out of a build context's JSON payload
/// (the field round-trips there via `RustBuildContext`'s `#[derive(
/// Serialize)]`; there is no dedicated store accessor for a single payload
/// field).
fn context_spec_name(store: &Store, snapshot: codekb_schema::SnapshotId, id: u32) -> String {
    let payload = store
        .build_context_payload(snapshot, codekb_schema::BuildContextId(id))
        .expect("build context payload");
    let value: serde_json::Value = serde_json::from_str(&payload).expect("parse payload JSON");
    value
        .get("context_spec_name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("payload has no context_spec_name string: {payload}"))
        .to_owned()
}

#[test]
fn two_rust_contexts_produce_distinguishable_feature_gated_facts() {
    let worker = ra_worker_binary();
    let dir = temp_dir("alt-feature");
    write_scratch_crate(&dir);

    let init_output = codekb(&["init", "--dir", dir.to_str().unwrap()], &dir, &worker);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );

    let repo = RepoRoot::discover(&dir).expect("discover the repo just initialized");
    let mut config = Config::load(&repo.config_path()).expect("load config after init");
    config.rust.contexts = vec![
        RustContextSpec {
            name: "default-ish".to_string(),
            features: vec![],
            no_default_features: false,
            target: None,
            packages: vec![],
        },
        RustContextSpec {
            name: "alt".to_string(),
            features: vec!["alt".to_string()],
            no_default_features: false,
            target: None,
            packages: vec![],
        },
    ];
    config.save(&repo.config_path()).expect("save config");

    let update_output = codekb(&["update", "--dir", dir.to_str().unwrap()], &dir, &worker);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );

    let store = Store::open(&repo.db_path()).expect("open the snapshot store");
    let snapshot = store
        .active_snapshot()
        .expect("read active snapshot")
        .expect("an active snapshot must exist after a successful update");

    // Two build contexts (one per configured spec, since the scratch crate
    // has exactly one `lib` target) must have been discovered and both
    // extracted.
    let contexts = store.build_contexts(snapshot).expect("read build contexts");
    assert_eq!(
        contexts.len(),
        2,
        "one context per [[rust.contexts]] spec: {contexts:#?}"
    );

    let mut default_ish_id = None;
    let mut alt_id = None;
    for (id, _language, _identity_hash) in &contexts {
        match context_spec_name(&store, snapshot, id.0).as_str() {
            "default-ish" => default_ish_id = Some(*id),
            "alt" => alt_id = Some(*id),
            other => panic!("unexpected context_spec_name {other:?}"),
        }
    }
    let default_ish_id = default_ish_id.expect("a default-ish context");
    let alt_id = alt_id.expect("an alt context");

    let symbols = store.all_symbols(snapshot).expect("read symbols");
    let alt_has_only_alt = symbols
        .iter()
        .any(|symbol| symbol.build_context == alt_id && symbol.display_name == "only_alt");
    let default_ish_has_only_alt = symbols
        .iter()
        .any(|symbol| symbol.build_context == default_ish_id && symbol.display_name == "only_alt");
    assert!(
        alt_has_only_alt,
        "only_alt must be present under the alt context: {symbols:#?}"
    );
    assert!(
        !default_ish_has_only_alt,
        "only_alt must be absent under the default-ish context: {symbols:#?}"
    );

    let runs = store.extractor_runs(snapshot).expect("read extractor runs");
    let alt_run = runs
        .iter()
        .find(|run| run.build_context == Some(alt_id))
        .expect("an extractor run for the alt context");
    let diagnostics = alt_run
        .diagnostics
        .as_deref()
        .expect("the alt context's run must carry diagnostics");
    // `diagnostics` is itself a JSON *document* containing a JSON *string*
    // array element (`active_cfgs: ["feature=\"alt\"", ...]`), so the inner
    // quotes are backslash-escaped in the raw text -- this checks for that
    // literal escaped form, not the unescaped `feature="alt"`.
    assert!(
        diagnostics.contains(r#"feature=\"alt\""#),
        "alt context's extractor-run diagnostics must include the feature=\"alt\" cfg atom: \
         {diagnostics}"
    );
}
