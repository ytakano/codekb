//! End-to-end test for `[[rust.contexts]]`'s `packages` field (plan/
//! codekb.md Remaining-work #11): runs the real `codekb` binary's `init`/
//! `update` through a hermetic scratch workspace -- not a `fixtures/rust/`
//! project, per the same rationale `tests/rust_contexts_golden.rs`
//! documents -- with two configured `[[rust.contexts]]` entries that each
//! select a different package (`sel_a` selects `fixture_selection_a`,
//! `sel_b` selects `fixture_selection_b`), then reads back through
//! `codekb_store::Store` to prove:
//!
//! * `sel_a`'s build contexts cover exactly `fixture_selection_a` and the
//!   shared dependency `fixture_selection_l` it pulls in -- `fixture_
//!   selection_b` is absent, even though it is a workspace member;
//! * `sel_b`'s build contexts are the mirror image;
//! * each package's own distinguishing symbol shows up only under the
//!   context whose selection actually reaches that package.
//!
//! This exercises `codekb_build_rust::discover_contexts`'s selection-closure
//! restriction (the DISCOVERY side of Remaining-work #11) end to end through
//! the CLI; see `codekb-ra-worker/tests/selection_overrides.rs` for the
//! worker-side `cfg_overrides` mechanism this does not depend on (and that
//! test's module doc comment for why that mechanism is currently a known
//! limitation, unrelated to what this test checks).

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
        "codekb-cli-rust-contexts-packages-golden-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["l", "a", "b"]
resolver = "2"
"#;

const L_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_l"
version = "0.1.0"
edition = "2021"
"#;

const L_LIB_RS: &str = r"//! Shared dependency for the packages-selection golden test.

pub fn shared() -> i32 {
    0
}
";

const A_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_a"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_selection_l = { path = "../l" }
"#;

const A_LIB_RS: &str = r"pub fn only_in_a() -> i32 {
    fixture_selection_l::shared()
}
";

const B_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_b"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_selection_l = { path = "../l" }
"#;

const B_LIB_RS: &str = r"pub fn only_in_b() -> i32 {
    fixture_selection_l::shared()
}
";

/// Writes the hermetic three-crate scratch workspace directly into `dir`
/// (never under `fixtures/`): `l` (shared dependency), `a`/`b` (each
/// depending on `l`, each with its own distinguishing symbol).
fn write_scratch_workspace(dir: &Path) {
    for member in ["l", "a", "b"] {
        fs::create_dir_all(dir.join(member).join("src")).unwrap();
    }
    fs::write(dir.join("Cargo.toml"), WORKSPACE_CARGO_TOML).unwrap();
    fs::write(dir.join("l").join("Cargo.toml"), L_CARGO_TOML).unwrap();
    fs::write(dir.join("l").join("src").join("lib.rs"), L_LIB_RS).unwrap();
    fs::write(dir.join("a").join("Cargo.toml"), A_CARGO_TOML).unwrap();
    fs::write(dir.join("a").join("src").join("lib.rs"), A_LIB_RS).unwrap();
    fs::write(dir.join("b").join("Cargo.toml"), B_CARGO_TOML).unwrap();
    fs::write(dir.join("b").join("src").join("lib.rs"), B_LIB_RS).unwrap();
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

/// Reads a `RustBuildContext` payload's `context_spec_name`/`package_name`
/// string fields back out of its JSON (both round-trip there via
/// `RustBuildContext`'s `#[derive(Serialize)]`; there is no dedicated store
/// accessor for a single payload field -- mirrors `rust_contexts_golden.rs`'s
/// identical helper).
fn payload_field(
    store: &Store,
    snapshot: codekb_schema::SnapshotId,
    id: u32,
    field: &str,
) -> String {
    let payload = store
        .build_context_payload(snapshot, codekb_schema::BuildContextId(id))
        .expect("build context payload");
    let value: serde_json::Value = serde_json::from_str(&payload).expect("parse payload JSON");
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("payload has no {field} string: {payload}"))
        .to_owned()
}

/// Per `context_spec_name`, the set of package names its build contexts
/// cover -- collected once so the two specs' assertions never need a pair
/// of near-identically-named local variables.
fn packages_by_spec(
    store: &Store,
    snapshot: codekb_schema::SnapshotId,
    contexts: &[(
        codekb_schema::BuildContextId,
        codekb_schema::Language,
        String,
    )],
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut result: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (id, _language, _identity_hash) in contexts {
        let spec_name = payload_field(store, snapshot, id.0, "context_spec_name");
        let package_name = payload_field(store, snapshot, id.0, "package_name");
        result.entry(spec_name).or_default().push(package_name);
    }
    for packages in result.values_mut() {
        packages.sort();
        packages.dedup();
    }
    result
}

/// Whether any symbol under one of `spec`'s build contexts is named `name`.
fn spec_has_symbol(
    store: &Store,
    snapshot: codekb_schema::SnapshotId,
    contexts: &[(
        codekb_schema::BuildContextId,
        codekb_schema::Language,
        String,
    )],
    spec: &str,
    name: &str,
) -> bool {
    let ids: Vec<codekb_schema::BuildContextId> = contexts
        .iter()
        .filter(|(id, _language, _identity_hash)| {
            payload_field(store, snapshot, id.0, "context_spec_name") == spec
        })
        .map(|(id, _language, _identity_hash)| *id)
        .collect();
    store
        .all_symbols(snapshot)
        .expect("read symbols")
        .iter()
        .any(|symbol| ids.contains(&symbol.build_context) && symbol.display_name == name)
}

#[test]
fn packages_selection_restricts_each_context_to_its_own_closure() {
    let worker = ra_worker_binary();
    let dir = temp_dir("sel-a-sel-b");
    write_scratch_workspace(&dir);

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
            name: "sel-a".to_string(),
            features: vec![],
            no_default_features: false,
            target: None,
            packages: vec!["fixture_selection_a".to_string()],
        },
        RustContextSpec {
            name: "sel-b".to_string(),
            features: vec![],
            no_default_features: false,
            target: None,
            packages: vec!["fixture_selection_b".to_string()],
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
    let contexts = store.build_contexts(snapshot).expect("read build contexts");

    let by_spec = packages_by_spec(&store, snapshot, &contexts);
    assert_eq!(
        by_spec.get("sel-a"),
        Some(&vec![
            "fixture_selection_a".to_string(),
            "fixture_selection_l".to_string()
        ]),
        "sel-a must cover exactly its selection's closure: {contexts:#?}"
    );
    assert_eq!(
        by_spec.get("sel-b"),
        Some(&vec![
            "fixture_selection_b".to_string(),
            "fixture_selection_l".to_string()
        ]),
        "sel-b must cover exactly its selection's closure: {contexts:#?}"
    );

    // Per-context symbols: each package's distinguishing symbol is present
    // only where its own selection actually reaches it.
    assert!(spec_has_symbol(
        &store,
        snapshot,
        &contexts,
        "sel-a",
        "only_in_a"
    ));
    assert!(
        !spec_has_symbol(&store, snapshot, &contexts, "sel-a", "only_in_b"),
        "fixture_selection_b must be entirely absent from sel-a"
    );
    assert!(spec_has_symbol(
        &store,
        snapshot,
        &contexts,
        "sel-b",
        "only_in_b"
    ));
    assert!(
        !spec_has_symbol(&store, snapshot, &contexts, "sel-b", "only_in_a"),
        "fixture_selection_a must be entirely absent from sel-b"
    );
}
