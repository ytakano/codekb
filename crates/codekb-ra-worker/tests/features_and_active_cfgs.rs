//! Integration test for `codekb-ra-worker`'s `--features`/
//! `--no-default-features` CLI flags and the `active_cfgs` header field
//! (Remaining-work items 10/11): runs the real worker binary against a
//! throwaway temp-dir cargo project -- not a `fixtures/rust/` project, per
//! the same rationale `tests/effects.rs` documents -- once with no
//! `--features` and once with `--features alt`, checking that the
//! `#[cfg(feature = "alt")]`-gated symbol and the `feature="alt"` cfg atom
//! both track the flag.
//!
//! Also covers a `--target-triple` naming a custom target-spec JSON file
//! (as opposed to a builtin triple string): this is the regression test for
//! a bug found indexing a real bare-metal kernel repository, where a
//! relative `.json` `--target-triple` made `active_cfgs` collapse to just
//! `["rust_analyzer", "true"]` for every crate instance -- no
//! `target_arch`/`target_os`/feature atoms at all -- because
//! `ra_ap_project_model` 0.0.345's `cargo rustc --print cfg`/`cargo metadata
//! --filter-platform` probes for a `.json` target both hard-fail on the
//! pinned toolchain without `CARGO_UNSTABLE_JSON_TARGET_SPEC` (see
//! `workspace::load`'s doc comment and inline comment for the full
//! diagnosis). `with_a_target_json_only_aarch64_and_the_feature_are_present`
//! is what would have caught it: without the fix, `only_aarch64` is absent
//! and `active_cfgs` has no `target_arch` atom.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use codekb_extract_rust::{RaWorkerConfig, RustExtraction, RustTarget, run_worker};
use codekb_schema::BuildContextId;

const CARGO_TOML: &str = r#"[package]
name = "fixture_features_and_active_cfgs"
version = "0.1.0"
edition = "2021"

[features]
alt = []

[workspace]
"#;

const LIB_RS: &str = r#"//! Scratch crate for `codekb-ra-worker`'s `--features`/`active_cfgs` test
//! (see `tests/features_and_active_cfgs.rs`).

pub fn always_here() -> i32 {
    1
}

#[cfg(feature = "alt")]
pub fn only_alt() -> i32 {
    2
}
"#;

/// A fresh scratch cargo project under the system temp dir -- never under
/// `fixtures/`, per this test's module doc comment. `tag` must be unique
/// per calling test: `cargo test` runs one binary's tests as parallel
/// threads in a single process, so a PID-only path is shared by every test
/// in this file and the `remove_dir_all` below would race.
fn scratch_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-features-active-cfgs-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("create scratch src dir");
    fs::write(dir.join("Cargo.toml"), CARGO_TOML).expect("write scratch Cargo.toml");
    fs::write(src.join("lib.rs"), LIB_RS).expect("write scratch lib.rs");
    dir
}

/// Runs the worker against `dir`'s `fixture_features_and_active_cfgs` lib
/// target with `features` (`--features <f>` once per entry, none when
/// empty).
fn extract(dir: &std::path::Path, features: &[String]) -> RustExtraction {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts: false,
        ..RaWorkerConfig::new(worker_binary.into())
    };
    run_worker(
        &config,
        dir,
        BuildContextId(0),
        "fixture_features_and_active_cfgs",
        &RustTarget::Lib,
        features,
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

fn has_symbol_named(extraction: &RustExtraction, name: &str) -> bool {
    extraction
        .batches
        .iter()
        .flat_map(|batch| &batch.symbols)
        .any(|symbol| symbol.display_name == name)
}

const TARGET_JSON_CARGO_TOML: &str = r#"[package]
name = "fixture_target_json_active_cfgs"
version = "0.1.0"
edition = "2021"

[features]
widget = []

[workspace]
"#;

const TARGET_JSON_LIB_RS: &str = r#"//! Scratch crate for `codekb-ra-worker`'s custom-target-spec-JSON
//! `active_cfgs` regression test (see `tests/features_and_active_cfgs.rs`).

pub fn always_here() -> i32 {
    1
}

#[cfg(target_arch = "aarch64")]
pub fn only_aarch64() -> i32 {
    2
}

#[cfg(feature = "widget")]
pub fn only_widget() -> i32 {
    3
}
"#;

/// A minimal `aarch64`/`os = "none"` custom target spec: small enough for
/// rustc to accept, but structurally the same shape (arch/data-layout/
/// disable-redzone/panic-strategy/os) as the real bare-metal kernel target
/// spec this regression was found against, minus its BSP-specific linker
/// arguments (irrelevant to cfg probing and `cargo metadata`).
const TARGET_JSON: &str = r#"{
    "arch": "aarch64",
    "data-layout": "e-m:e-p270:32:32-p271:32:32-p272:64:64-i8:8:32-i16:16:32-i64:64-i128:128-n32:64-S128-Fn32",
    "disable-redzone": true,
    "env": "",
    "executables": true,
    "llvm-target": "aarch64-unknown-none",
    "max-atomic-width": 128,
    "os": "none",
    "panic-strategy": "abort",
    "relocation-model": "static",
    "target-c-int-width": 32,
    "target-endian": "little",
    "target-pointer-width": 64,
    "vendor": "unknown"
}
"#;

/// The name the target-spec JSON is written under, relative to the scratch
/// project's root -- `extract_with_target_json` always passes this same
/// relative path as `--target-triple`, exercising the same "relative
/// `.json` path, resolved against the workspace root" shape as the
/// bug report's `--target-triple targets/aarch64-kernel.json`.
const TARGET_JSON_NAME: &str = "aarch64-test-kernel.json";

/// A fresh scratch cargo project (see [`scratch_project`]'s doc comment for
/// why never under `fixtures/`) carrying [`TARGET_JSON`] at its root,
/// alongside a lib target gated on both `target_arch = "aarch64"` and a
/// Cargo feature.
fn scratch_project_with_target_json(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-target-json-active-cfgs-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("create scratch src dir");
    fs::write(dir.join("Cargo.toml"), TARGET_JSON_CARGO_TOML).expect("write scratch Cargo.toml");
    fs::write(src.join("lib.rs"), TARGET_JSON_LIB_RS).expect("write scratch lib.rs");
    fs::write(dir.join(TARGET_JSON_NAME), TARGET_JSON).expect("write scratch target spec json");
    dir
}

/// Runs the worker against `dir`'s `fixture_target_json_active_cfgs` lib
/// target with `features` and `--target-triple` set to [`TARGET_JSON_NAME`]
/// (a path relative to `dir`, exactly as `extract`'s `--target-triple`-less
/// calls never pass one).
fn extract_with_target_json(dir: &std::path::Path, features: &[String]) -> RustExtraction {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts: false,
        ..RaWorkerConfig::new(worker_binary.into())
    };
    run_worker(
        &config,
        dir,
        BuildContextId(0),
        "fixture_target_json_active_cfgs",
        &RustTarget::Lib,
        features,
        false,
        Some(TARGET_JSON_NAME),
        &[],
    )
    .expect("run_worker completes a protocol session")
}

#[test]
fn without_the_feature_only_alt_is_absent_and_uncfgd() {
    let dir = scratch_project("without-feature");
    let extraction = extract(&dir, &[]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    assert!(
        !has_symbol_named(&extraction, "only_alt"),
        "only_alt must not be extracted without --features alt"
    );
    assert!(
        !extraction
            .header
            .active_cfgs
            .contains(&"feature=\"alt\"".to_owned()),
        "active_cfgs must not report feature=\"alt\" without --features alt: {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        extraction.header.active_cfgs.contains(&"test".to_owned()),
        "active_cfgs must report the `test` flag atom for every local crate \
         (rust-analyzer IDE parity, docs/semantic-model.md 2.3): {:?}",
        extraction.header.active_cfgs
    );
}

#[test]
fn with_the_feature_only_alt_is_present_and_cfgd() {
    let dir = scratch_project("with-feature");
    let extraction = extract(&dir, &["alt".to_owned()]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    assert!(
        has_symbol_named(&extraction, "only_alt"),
        "only_alt must be extracted with --features alt"
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"alt\"".to_owned()),
        "active_cfgs must report feature=\"alt\" with --features alt: {:?}",
        extraction.header.active_cfgs
    );
}

/// The regression test for the custom-target-spec-JSON cfg collapse (see
/// this file's module doc comment): with a relative `--target-triple
/// aarch64-test-kernel.json` and `--features widget`, `active_cfgs` must
/// carry both `target_arch="aarch64"` and `feature="widget"`, and both
/// gated symbols must be extracted. Before the `CARGO_UNSTABLE_JSON_TARGET_SPEC`
/// fix in `workspace::load`, this failed: `active_cfgs` was exactly
/// `["rust_analyzer", "true"]`, `only_aarch64` and `only_widget` were both
/// absent, and the worker still reported `summary.failed == false` --
/// degradation with no error signal at all.
#[test]
fn with_a_target_json_only_aarch64_and_the_feature_are_present() {
    let dir = scratch_project_with_target_json("with-feature");
    let extraction = extract_with_target_json(&dir, &["widget".to_owned()]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    assert!(
        has_symbol_named(&extraction, "always_here"),
        "always_here must always be extracted"
    );
    assert!(
        has_symbol_named(&extraction, "only_aarch64"),
        "only_aarch64 must be extracted once the target-spec JSON's cfgs are \
         evaluated correctly: active_cfgs {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        has_symbol_named(&extraction, "only_widget"),
        "only_widget must be extracted with --features widget even when a \
         custom target-spec JSON is also in play: active_cfgs {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"target_arch=\"aarch64\"".to_owned()),
        "active_cfgs must report target_arch=\"aarch64\" for a custom aarch64 \
         target-spec JSON: {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"widget\"".to_owned()),
        "active_cfgs must report feature=\"widget\" alongside the target atoms: {:?}",
        extraction.header.active_cfgs
    );
}

/// A custom target-spec JSON without a matching feature flag must still
/// evaluate cfgs correctly (isolates the target-triple fix from the
/// feature-flag fix; a bug that only restored one of the two would still
/// pass `with_a_target_json_only_aarch64_and_the_feature_are_present`'s
/// `only_aarch64` assertion vacuously if features were the sole reason
/// metadata resolution failed).
#[test]
fn with_a_target_json_and_no_feature_flag_only_aarch64_is_still_present() {
    let dir = scratch_project_with_target_json("no-feature");
    let extraction = extract_with_target_json(&dir, &[]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    assert!(
        has_symbol_named(&extraction, "only_aarch64"),
        "only_aarch64 must be extracted from the target-spec JSON's cfgs alone: \
         active_cfgs {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        !has_symbol_named(&extraction, "only_widget"),
        "only_widget must not be extracted without --features widget"
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"target_arch=\"aarch64\"".to_owned()),
        "active_cfgs must report target_arch=\"aarch64\": {:?}",
        extraction.header.active_cfgs
    );
}
