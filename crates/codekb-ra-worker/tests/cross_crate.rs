//! Worker-level test for cross-crate call-target stubbing (the fix for
//! codekb's own dogfooding gap: a resolved call whose callee lives in a
//! *different* crate used to be silently dropped -- no call-site fact, no
//! call-target fact, nothing -- because the worker only ever looked up a
//! resolved [`ra_ap_hir::Function`] in this session's own
//! `functions_by_def` map. `crate::emit::Emitter::foreign_function_stub`
//! now interns a declaration-only stub for such a callee instead, built so
//! that its [`codekb_schema::StableSymbolKey`] is byte-identical to the one
//! the *defining* crate's own extraction session would assign the same
//! item -- so normalization unifies the two into one identity
//! (docs/semantic-model.md section 4.3).
//!
//! This test proves that unification directly at the worker level, without
//! going through `codekb-normalize`: it runs the real worker binary twice
//! against a scratch two-crate Cargo workspace (a dependency crate with a
//! `pub fn`, a struct with an inherent method, and a trait it implements;
//! a root crate that calls all three cross-crate) -- once per crate
//! instance, exactly as `codekb update` would for two build contexts in one
//! snapshot -- and checks that:
//!
//! * the root crate's session emits a `SymbolFact` stub (no `definition`)
//!   for each dependency item it calls, whose `StableSymbolKey` is
//!   field-for-field identical to the dependency session's own symbol for
//!   that same item (which *does* carry a `definition`);
//! * the root crate's call-site/call-target facts point at those stubs, so
//!   the calls are visible at all instead of silently vanishing.
//!
//! Not a `fixtures/rust/` project: this needs two packages wired together
//! by a path dependency, a shape none of the existing single-crate fixtures
//! have, and (matching `tests/effects.rs`'s own precedent) a throwaway
//! temp-dir workspace is the natural way to exercise it without extending
//! the checked-in fixture matrix.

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
use codekb_schema::{BuildContextId, RelationKind};
use codekb_schema::{DispatchKind, FactBatch, SymbolFact};

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["dep_crate", "root_crate"]
resolver = "2"
"#;

const DEP_CARGO_TOML: &str = r#"[package]
name = "fixture_cross_crate_dep"
version = "0.1.0"
edition = "2021"
"#;

const DEP_LIB_RS: &str = r#"//! Dependency crate for `codekb-ra-worker`'s cross-crate stub test.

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

const ROOT_LIB_RS: &str = r"//! Root crate for `codekb-ra-worker`'s cross-crate stub test: calls a free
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

/// A fresh scratch two-crate cargo workspace under the system temp dir.
fn scratch_workspace() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-cross-crate-test-{}",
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

fn extract(dir: &std::path::Path, build_context: u32, package: &str) -> RustExtraction {
    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let config = RaWorkerConfig {
        timeout: Duration::from_secs(300),
        run_build_scripts: false,
        ..RaWorkerConfig::new(worker_binary.into())
    };
    run_worker(
        &config,
        dir,
        BuildContextId(build_context),
        package,
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

fn pooled_batch(extraction: &RustExtraction) -> FactBatch {
    FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: extraction
            .batches
            .iter()
            .flat_map(|b| b.symbols.clone())
            .collect(),
        relations: extraction
            .batches
            .iter()
            .flat_map(|b| b.relations.clone())
            .collect(),
        call_sites: extraction
            .batches
            .iter()
            .flat_map(|b| b.call_sites.clone())
            .collect(),
        call_targets: extraction
            .batches
            .iter()
            .flat_map(|b| b.call_targets.clone())
            .collect(),
        evidence: Vec::new(),
    }
}

fn symbol_by_qualified_name<'a>(batch: &'a FactBatch, qualified_name: &str) -> &'a SymbolFact {
    let matches: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == qualified_name)
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one symbol with qualified_name {qualified_name:?}, got {matches:#?}"
    );
    matches[0]
}

fn caller_qualified_names_for_target(batch: &FactBatch, target: &SymbolFact) -> Vec<String> {
    batch
        .call_targets
        .iter()
        .filter(|ct| ct.target == target.id)
        .filter_map(|ct| batch.call_sites.iter().find(|site| site.id == ct.call_site))
        .map(|site| {
            batch
                .symbols
                .iter()
                .find(|s| s.id == site.caller)
                .map_or_else(
                    || "<unknown caller>".to_owned(),
                    |s| s.qualified_name.clone(),
                )
        })
        .collect()
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one scratch-workspace run checking every callee shape \
              (free function, inherent method, trait-impl method) so the ~40s \
              workspace load happens twice, not six times"
)]
fn cross_crate_call_targets_unify_with_the_defining_session_via_stable_key() {
    let dir = scratch_workspace();

    let dep_extraction = extract(&dir, 0, "fixture_cross_crate_dep");
    assert!(
        !dep_extraction.summary.failed,
        "the dep crate is valid Rust: {:?}",
        dep_extraction.summary
    );
    let root_extraction = extract(&dir, 1, "fixture_cross_crate_root");
    assert!(
        !root_extraction.summary.failed,
        "the root crate is valid Rust: {:?}",
        root_extraction.summary
    );

    let dep_batch = pooled_batch(&dep_extraction);
    let root_batch = pooled_batch(&root_extraction);

    // --- Free function -----------------------------------------------
    let dep_free = symbol_by_qualified_name(&dep_batch, "fixture_cross_crate_dep::free_helper");
    assert!(
        dep_free.definition.is_some(),
        "the defining session must record a real definition span: {dep_free:#?}"
    );
    let root_free_stub =
        symbol_by_qualified_name(&root_batch, "fixture_cross_crate_dep::free_helper");
    assert!(
        root_free_stub.definition.is_none(),
        "the calling session's stub must be declaration-only: {root_free_stub:#?}"
    );
    assert_eq!(
        dep_free.stable_key, root_free_stub.stable_key,
        "the free function's stable key must be identical across sessions so \
         normalization unifies them"
    );

    // --- Inherent method -----------------------------------------------
    let dep_double =
        symbol_by_qualified_name(&dep_batch, "fixture_cross_crate_dep::Widget::double");
    assert!(dep_double.definition.is_some());
    let root_double_stub =
        symbol_by_qualified_name(&root_batch, "fixture_cross_crate_dep::Widget::double");
    assert!(root_double_stub.definition.is_none());
    assert_eq!(dep_double.stable_key, root_double_stub.stable_key);

    // --- Trait-impl method -----------------------------------------------
    let dep_greet = symbol_by_qualified_name(&dep_batch, "fixture_cross_crate_dep::Widget::greet");
    assert!(dep_greet.definition.is_some());
    let root_greet_stub =
        symbol_by_qualified_name(&root_batch, "fixture_cross_crate_dep::Widget::greet");
    assert!(root_greet_stub.definition.is_none());
    assert_eq!(dep_greet.stable_key, root_greet_stub.stable_key);

    // --- The root crate's own calls must point at these stubs, not vanish.
    assert_eq!(
        caller_qualified_names_for_target(&root_batch, root_free_stub),
        vec!["fixture_cross_crate_root::call_free_helper".to_owned()]
    );
    assert_eq!(
        caller_qualified_names_for_target(&root_batch, root_double_stub),
        vec!["fixture_cross_crate_root::call_inherent_method".to_owned()]
    );
    assert_eq!(
        caller_qualified_names_for_target(&root_batch, root_greet_stub),
        vec!["fixture_cross_crate_root::call_trait_method".to_owned()]
    );

    // The inherent/trait-static dispatch kinds are preserved for a
    // cross-crate target exactly as for a local one.
    let free_call_site = root_batch
        .call_sites
        .iter()
        .find(|site| {
            root_batch
                .call_targets
                .iter()
                .any(|ct| ct.call_site == site.id && ct.target == root_free_stub.id)
        })
        .expect("call site for free_helper");
    assert_eq!(free_call_site.dispatch, DispatchKind::Direct);

    let double_call_site = root_batch
        .call_sites
        .iter()
        .find(|site| {
            root_batch
                .call_targets
                .iter()
                .any(|ct| ct.call_site == site.id && ct.target == root_double_stub.id)
        })
        .expect("call site for double");
    assert_eq!(double_call_site.dispatch, DispatchKind::RustInherentMethod);

    let greet_call_site = root_batch
        .call_sites
        .iter()
        .find(|site| {
            root_batch
                .call_targets
                .iter()
                .any(|ct| ct.call_site == site.id && ct.target == root_greet_stub.id)
        })
        .expect("call site for greet");
    assert_eq!(greet_call_site.dispatch, DispatchKind::RustTraitStatic);

    // Dedup: each stub is created exactly once per session even though
    // `foreign_function_stub` is reachable from more than one code path for
    // the trait-static case (once via the `Impl` branch's own
    // `functions_by_def`-or-stub lookup, once via `trait_method_symbol`'s
    // `declared_target` lookup for the trait's own `greet` declaration --
    // a *different* symbol from the impl's `greet`, so this is not the same
    // stub, but confirms the impl's own stub was not accidentally
    // duplicated).
    let greet_impl_stub_count = root_batch
        .symbols
        .iter()
        .filter(|s| s.qualified_name == "fixture_cross_crate_dep::Widget::greet")
        .count();
    assert_eq!(greet_impl_stub_count, 1, "exactly one stub per callee");

    // No relation kind is fabricated for a plain cross-crate call: only the
    // call-site/call-target facts above should exist for these three call
    // sites (a sanity check that the fix does not also start emitting
    // spurious effect relations, which would break `tests/effects.rs`'s
    // Option::unwrap/spawn assertions if it did).
    assert!(
        !root_batch
            .relations
            .iter()
            .any(|r| r.kind == RelationKind::Panics || r.kind == RelationKind::Spawns),
        "a plain function/method/trait-method call must not fabricate an effect relation"
    );
}
