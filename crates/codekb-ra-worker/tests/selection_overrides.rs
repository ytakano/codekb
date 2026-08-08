//! Integration test for `codekb-ra-worker`'s `--select` flag (plan/
//! codekb.md Remaining-work #11): a hermetic, awkernel-shaped scratch
//! workspace (a lib `L` with two mutually-exclusive, cfg-gated features,
//! and two members `A`/`B` that each depend on `L` requesting a DIFFERENT
//! one of those features) reproducing cargo's whole-workspace feature
//! unification bug and proving `--select` defeats it.
//!
//! Not a `fixtures/rust/` project, per the same rationale
//! `tests/features_and_active_cfgs.rs`/`tests/batch.rs` document.
//!
//! * [`without_selection_l_blends_both_features`] pins the BUG: with no
//!   `--select`, extracting `L` directly sees both `fa`/`fb` and both
//!   `feature="arch_a"`/`feature="arch_b"` cfg atoms, because cargo's
//!   whole-workspace resolution unions `A`'s and `B`'s mutually exclusive
//!   feature requests onto their shared dependency `L`.
//! * [`select_a_currently_still_blends_but_the_guardrail_flags_it`] pins
//!   what `--select fixture_selection_a` ACTUALLY does today (this is the
//!   test that runs by default and must stay truthful, not aspirational):
//!   `L` still carries both `fa`/`fb` and both `feature="arch_a"`/
//!   `feature="arch_b"` -- the `cfg_overrides` disable diff computed for the
//!   excess `arch_b` atom does not survive rust-analyzer's crate-graph
//!   construction (see `resolve.rs`'s module doc comment, "Known
//!   limitation", for the exact root cause pinned down in
//!   `ra_ap_project_model` 0.0.345's source) -- but the session's
//!   diagnostics DO carry the selection-guardrail `Warning` naming `arch_b`
//!   as a surviving atom, so the failure is visible rather than a silently
//!   wrong fact set.
//! * [`select_a_isolates_l_to_arch_a_only`] states the INTENDED fix once the
//!   limitation above is resolved (fa present, fb absent, no diagnostics).
//!   **Left `#[ignore]`d on purpose** as the regression target for that
//!   future fix, rather than deleted, weakened, or left failing the default
//!   suite.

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

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["l", "a", "b"]
resolver = "2"
"#;

const L_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_l"
version = "0.1.0"
edition = "2021"

[features]
arch_a = []
arch_b = []
"#;

const L_LIB_RS: &str = r#"//! Shared dependency for `codekb-ra-worker`'s `--select` test: two
//! mutually exclusive, architecture-shaped features.

#[cfg(feature = "arch_a")]
pub fn fa() -> i32 {
    1
}

#[cfg(feature = "arch_b")]
pub fn fb() -> i32 {
    2
}
"#;

const A_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_a"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_selection_l = { path = "../l", features = ["arch_a"], default-features = false }
"#;

const A_LIB_RS: &str = r"pub fn use_l() -> i32 {
    fixture_selection_l::fa()
}
";

const B_CARGO_TOML: &str = r#"[package]
name = "fixture_selection_b"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_selection_l = { path = "../l", features = ["arch_b"], default-features = false }
"#;

const B_LIB_RS: &str = r"pub fn use_l() -> i32 {
    fixture_selection_l::fb()
}
";

/// A fresh scratch virtual workspace under the system temp dir: `l` (the
/// shared, mutually-exclusive-feature-gated dependency), and `a`/`b` (each
/// requesting a different one of `l`'s features).
fn scratch_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-selection-overrides-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    for member in ["l", "a", "b"] {
        fs::create_dir_all(dir.join(member).join("src"))
            .unwrap_or_else(|err| panic!("create scratch {member}/src dir: {err}"));
    }
    fs::write(dir.join("Cargo.toml"), WORKSPACE_CARGO_TOML).expect("write workspace Cargo.toml");
    fs::write(dir.join("l").join("Cargo.toml"), L_CARGO_TOML).expect("write l/Cargo.toml");
    fs::write(dir.join("l").join("src").join("lib.rs"), L_LIB_RS).expect("write l/src/lib.rs");
    fs::write(dir.join("a").join("Cargo.toml"), A_CARGO_TOML).expect("write a/Cargo.toml");
    fs::write(dir.join("a").join("src").join("lib.rs"), A_LIB_RS).expect("write a/src/lib.rs");
    fs::write(dir.join("b").join("Cargo.toml"), B_CARGO_TOML).expect("write b/Cargo.toml");
    fs::write(dir.join("b").join("src").join("lib.rs"), B_LIB_RS).expect("write b/src/lib.rs");
    dir
}

/// Extracts `l`'s lib target directly, with `selections` forwarded verbatim
/// as `--select` (empty forwards none).
fn extract_l(dir: &std::path::Path, selections: &[String]) -> RustExtraction {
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
        "fixture_selection_l",
        &RustTarget::Lib,
        &[],
        false,
        None,
        selections,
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
fn without_selection_l_blends_both_features() {
    // Pins the mechanism this feature exists to fix: with no `--select`,
    // cargo's whole-workspace resolution unions `a`'s and `b`'s mutually
    // exclusive feature requests onto their shared dependency `l`, so
    // extracting `l` directly sees BOTH features blended together.
    let dir = scratch_workspace("blended");
    let extraction = extract_l(&dir, &[]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    assert!(
        has_symbol_named(&extraction, "fa"),
        "fa must be present without a selection: {extraction:#?}"
    );
    assert!(
        has_symbol_named(&extraction, "fb"),
        "fb must be present without a selection: {extraction:#?}"
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_a\"".to_owned()),
        "active_cfgs: {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_b\"".to_owned()),
        "active_cfgs: {:?}",
        extraction.header.active_cfgs
    );
}

#[test]
fn select_a_currently_still_blends_but_the_guardrail_flags_it() {
    // Pins TODAY's actual, verified behavior of `--select` -- not the
    // intended one (see `select_a_isolates_l_to_arch_a_only` below for
    // that) -- so this default-suite test stays truthful if anyone is
    // tempted to "fix" it by loosening the assertions instead of fixing the
    // underlying `ra_ap_project_model` limitation.
    let dir = scratch_workspace("select-a-current");
    let extraction = extract_l(&dir, &["fixture_selection_a".to_owned()]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );

    // The excess `arch_b` atom survives: `cfg_overrides` did not remove it.
    assert!(
        has_symbol_named(&extraction, "fa"),
        "fa must be present under --select fixture_selection_a: {extraction:#?}"
    );
    assert!(
        has_symbol_named(&extraction, "fb"),
        "fb currently still survives under --select fixture_selection_a (this is the bug \
         `select_a_isolates_l_to_arch_a_only` documents the fix for): {extraction:#?}"
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_a\"".to_owned()),
        "active_cfgs: {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_b\"".to_owned()),
        "active_cfgs currently still carries feature=\"arch_b\" under --select \
         fixture_selection_a: {:?}",
        extraction.header.active_cfgs
    );

    // The guardrail is authoritative: it must have actually fired, naming
    // the atom that survived, so the failure is visible rather than silent.
    assert_eq!(
        extraction.diagnostics.len(),
        1,
        "expected exactly one selection-guardrail diagnostic: {:?}",
        extraction.diagnostics
    );
    let message = &extraction.diagnostics[0].message;
    assert!(
        message.contains("package selection guardrail") && message.contains("arch_b"),
        "diagnostic must name the surviving arch_b atom: {message}"
    );
}

#[test]
#[ignore = "known failing: ra_ap_project_model 0.0.345's cargo_to_crate_graph applies \
            cfg_overrides before re-inserting pkg.active_features, so the disable diff never \
            survives crate-graph construction for a Cargo workspace -- see resolve.rs's module \
            doc comment (\"Known limitation\") for the pinned-down root cause. Run with \
            `cargo test -- --ignored` to reproduce; kept here as the regression target for the \
            eventual fix rather than deleted or weakened."]
fn select_a_isolates_l_to_arch_a_only() {
    // `cargo tree -p fixture_selection_a`'s selected-package closure reaches
    // `l` requesting only `arch_a` (never `arch_b`, since `b` is outside
    // that closure); `--select fixture_selection_a` must make `l`'s
    // `cfg_overrides` disable the excess `feature="arch_b"` atom cargo's
    // whole-workspace resolution would otherwise have blended in (see
    // `without_selection_l_blends_both_features` for that blended
    // behavior).
    let dir = scratch_workspace("select-a");
    let extraction = extract_l(&dir, &["fixture_selection_a".to_owned()]);
    assert!(
        !extraction.summary.failed,
        "summary: {:?}",
        extraction.summary
    );
    // No selection-guardrail warning: the override must have actually
    // taken effect, not merely been computed and ignored.
    assert!(
        extraction.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        extraction.diagnostics
    );

    assert!(
        has_symbol_named(&extraction, "fa"),
        "fa must be present under --select fixture_selection_a: {extraction:#?}"
    );
    assert!(
        !has_symbol_named(&extraction, "fb"),
        "fb must be ABSENT under --select fixture_selection_a: {extraction:#?}"
    );
    assert!(
        extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_a\"".to_owned()),
        "active_cfgs: {:?}",
        extraction.header.active_cfgs
    );
    assert!(
        !extraction
            .header
            .active_cfgs
            .contains(&"feature=\"arch_b\"".to_owned()),
        "active_cfgs must lack feature=\"arch_b\" under --select fixture_selection_a: {:?}",
        extraction.header.active_cfgs
    );
}
