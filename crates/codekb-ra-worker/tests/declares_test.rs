//! Regression test for dogfooding item 14 (plan/codekb.md, "cfg(test) code
//! is invisible to the index"): runs the real `codekb-ra-worker` against a
//! throwaway temp-dir cargo project -- not a `fixtures/rust/` project, per
//! the same rationale `tests/effects.rs`/`tests/features_and_active_cfgs.rs`
//! document -- with a `pub fn` whose only caller lives inside a
//! `#[cfg(test)] mod tests { #[test] fn ... }`.
//!
//! Before `workspace::load_workspace`'s `set_test: true` fix, the whole
//! `tests` module was invisible to rust-analyzer's own crate graph (`cfg(test)`
//! evaluated false), so this worker emitted no symbol for the module or its
//! `#[test]` function, no `declares_test` relation, and no call edge into
//! `only_called_from_tests` at all -- exactly the false "dead code" signal
//! `query callers` gave for `codekb_store::store::Store::shard_batch`
//! (`reuse.rs`'s own `#[cfg(test)] mod tests`) that this bug report was
//! filed against. This test is the reproduction, generalized into a
//! hermetic scratch crate: it must show all three symptoms fixed at once.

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
use codekb_schema::{BuildContextId, FactBatch, RelationKind, SymbolFact};

const CARGO_TOML: &str = r#"[package]
name = "fixture_declares_test"
version = "0.1.0"
edition = "2021"

[workspace]
"#;

const LIB_RS: &str = r"//! Scratch crate for `codekb-ra-worker`'s `declares_test`/`cfg(test)`
//! indexing test (see `tests/declares_test.rs`).

pub fn only_called_from_tests() -> i32 {
    42
}

#[cfg(test)]
mod tests {
    use super::only_called_from_tests;

    #[test]
    fn it_calls_the_pub_fn() {
        assert_eq!(only_called_from_tests(), 42);
    }
}
";

/// A fresh scratch cargo project under the system temp dir -- never under
/// `fixtures/`, per this test's module doc comment.
fn scratch_project() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-declares-test-test-{}",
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

fn extract_scratch_project(dir: &std::path::Path) -> RustExtraction {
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
        "fixture_declares_test",
        &RustTarget::Lib,
        &[],
        false,
        None,
        &[],
    )
    .expect("run_worker completes a protocol session")
}

fn symbol_by_display_name<'a>(batch: &'a FactBatch, display_name: &str) -> &'a SymbolFact {
    let matches: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.display_name == display_name)
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one symbol with display_name {display_name:?}, got {matches:#?}"
    );
    matches[0]
}

fn has_relation(batch: &FactBatch, kind: RelationKind, subject: u32, object: u32) -> bool {
    batch.relations.iter().any(|relation| {
        relation.kind == kind && relation.subject.0 == subject && relation.object.0 == object
    })
}

/// Whether some call site in `batch` has `caller` as its caller and a call
/// target naming `target`.
fn has_call_edge(batch: &FactBatch, caller: u32, target: u32) -> bool {
    batch.call_sites.iter().any(|site| {
        site.caller.0 == caller
            && batch.call_targets.iter().any(|call_target| {
                call_target.call_site == site.id && call_target.target.0 == target
            })
    })
}

#[test]
fn cfg_test_module_is_indexed_declares_test_is_emitted_and_the_call_edge_is_recorded() {
    let dir = scratch_project();
    let extraction = extract_scratch_project(&dir);
    assert!(
        !extraction.summary.failed,
        "the scratch crate is valid Rust and must not be reported failed: {:?}",
        extraction.summary
    );
    assert!(
        extraction.header.active_cfgs.contains(&"test".to_owned()),
        "active_cfgs must report the `test` flag atom: {:?}",
        extraction.header.active_cfgs
    );

    let batch = FactBatch {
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
    };

    // Symptom 1: the `#[cfg(test)] mod tests { ... }` module and its
    // `#[test]` function are indexed at all.
    let tests_module = symbol_by_display_name(&batch, "tests");
    let test_fn = symbol_by_display_name(&batch, "it_calls_the_pub_fn");
    let pub_fn = symbol_by_display_name(&batch, "only_called_from_tests");

    // Symptom 2: `declares_test` (module -> test fn, docs/semantic-model.md
    // section 5.5).
    assert!(
        has_relation(
            &batch,
            RelationKind::DeclaresTest,
            tests_module.id.0,
            test_fn.id.0,
        ),
        "expected declares_test(tests -> it_calls_the_pub_fn), relations: {:?}",
        batch.relations
    );

    // Symptom 3: the exact dogfooding reproduction -- the pub fn's callers
    // include the test function, so `query callers` on a test-only-called
    // pub fn no longer reports zero results with clean coverage.
    assert!(
        has_call_edge(&batch, test_fn.id.0, pub_fn.id.0),
        "expected a call edge from it_calls_the_pub_fn to only_called_from_tests; \
         call_sites: {:?}, call_targets: {:?}",
        batch.call_sites,
        batch.call_targets
    );
}
