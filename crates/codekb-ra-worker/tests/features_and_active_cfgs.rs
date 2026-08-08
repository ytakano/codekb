//! Integration test for `codekb-ra-worker`'s `--features`/
//! `--no-default-features` CLI flags and the `active_cfgs` header field
//! (Remaining-work items 10/11): runs the real worker binary against a
//! throwaway temp-dir cargo project -- not a `fixtures/rust/` project, per
//! the same rationale `tests/effects.rs` documents -- once with no
//! `--features` and once with `--features alt`, checking that the
//! `#[cfg(feature = "alt")]`-gated symbol and the `feature="alt"` cfg atom
//! both track the flag.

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
/// `fixtures/`, per this test's module doc comment.
fn scratch_project() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-features-active-cfgs-test-{}",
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

#[test]
fn without_the_feature_only_alt_is_absent_and_uncfgd() {
    let dir = scratch_project();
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
}

#[test]
fn with_the_feature_only_alt_is_present_and_cfgd() {
    let dir = scratch_project();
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
