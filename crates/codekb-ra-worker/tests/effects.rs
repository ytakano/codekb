//! Integration test for Phase 13a's Rust effect relations
//! (`contains_unsafe_operation`, `spawns`, `panics`,
//! `accesses_global_state`; docs/semantic-model.md section 5.7 and
//! `codekb_schema::RelationKind`'s doc comment): runs the real
//! `codekb-ra-worker` against a throwaway temp-dir cargo project -- not a
//! `fixtures/rust/` project, since the task that added these relations was
//! explicit that no fixture should be extended to cover them -- exercising
//! an `unsafe fn`, a caller's `unsafe` block, `std::thread::spawn` of a
//! closure literal, `panic!`, `Option::unwrap`, and a `static mut` access,
//! all in one crate so the slow (~40s) workspace load happens exactly once.
//!
//! This complements `tests/integration.rs`, which covers the pre-existing
//! relation kinds against the checked-in fixture matrix.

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
name = "fixture_effects_phase13a"
version = "0.1.0"
edition = "2021"

[workspace]
"#;

const LIB_RS: &str = r#"//! Scratch crate for `codekb-ra-worker`'s Phase 13a effect-relation test
//! (see `tests/effects.rs`).

pub unsafe fn danger() -> i32 {
    2
}

pub fn use_unsafe_block() -> i32 {
    unsafe { danger() }
}

pub fn spawn_worker() {
    std::thread::spawn(|| {
        let _ = 1 + 1;
    });
}

pub fn might_panic(value: Option<i32>) -> i32 {
    if value.is_none() {
        panic!("no value provided");
    }
    value.unwrap()
}

static mut COUNTER: i32 = 0;

pub fn bump_counter() {
    unsafe {
        COUNTER += 1;
    }
}
"#;

/// A fresh scratch cargo project under the system temp dir -- never under
/// `fixtures/`, per this test's module doc comment.
fn scratch_project() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-effects-test-{}",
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
        "fixture_effects_phase13a",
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

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one scratch-project run asserting every Phase 13a effect relation \
              kind, kept in one test so the ~40s workspace load happens once"
)]
fn effects_scratch_crate_extracts_unsafe_spawns_panics_and_global_state() {
    let dir = scratch_project();
    let extraction = extract_scratch_project(&dir);
    assert!(
        !extraction.summary.failed,
        "the scratch effects crate is valid Rust and must not be reported failed: {:?}",
        extraction.summary
    );
    assert!(
        !extraction.batches.is_empty(),
        "expected at least one Facts batch"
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
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: Vec::new(),
    };

    let danger = symbol_by_display_name(&batch, "danger");
    let use_unsafe_block = symbol_by_display_name(&batch, "use_unsafe_block");
    let bump_counter = symbol_by_display_name(&batch, "bump_counter");
    let spawn_worker = symbol_by_display_name(&batch, "spawn_worker");
    let might_panic = symbol_by_display_name(&batch, "might_panic");
    let counter = symbol_by_display_name(&batch, "COUNTER");
    let closure = symbol_by_display_name(&batch, "{closure#0}");
    let unwrap_stub = symbol_by_display_name(&batch, "unwrap");
    assert_eq!(unwrap_stub.qualified_name, "core::option::Option::unwrap");

    // `contains_unsafe_operation`: the `unsafe fn` itself, and each
    // caller's own `unsafe` block (`use_unsafe_block` wraps its call to
    // `danger`; `bump_counter` wraps its access to `COUNTER`).
    assert!(
        has_relation(
            &batch,
            RelationKind::ContainsUnsafeOperation,
            danger.id.0,
            danger.id.0,
        ),
        "expected contains_unsafe_operation self-edge on `danger` (unsafe fn), \
         relations: {:?}",
        batch.relations
    );
    assert!(
        has_relation(
            &batch,
            RelationKind::ContainsUnsafeOperation,
            use_unsafe_block.id.0,
            use_unsafe_block.id.0,
        ),
        "expected contains_unsafe_operation self-edge on `use_unsafe_block` \
         (unsafe block), relations: {:?}",
        batch.relations
    );
    assert!(
        has_relation(
            &batch,
            RelationKind::ContainsUnsafeOperation,
            bump_counter.id.0,
            bump_counter.id.0,
        ),
        "expected contains_unsafe_operation self-edge on `bump_counter` \
         (unsafe block), relations: {:?}",
        batch.relations
    );

    // `spawns`: `std::thread::spawn(|| ...)` targets the closure literal's
    // own symbol, not the `spawn` stub.
    assert!(
        has_relation(
            &batch,
            RelationKind::Spawns,
            spawn_worker.id.0,
            closure.id.0,
        ),
        "expected spawns(spawn_worker -> {{closure#0}}), relations: {:?}",
        batch.relations
    );

    // `panics`: the `panic!` macro (self-edge) and the `.unwrap()` call
    // (edge to the `core::option::Option::unwrap` stub).
    assert!(
        has_relation(
            &batch,
            RelationKind::Panics,
            might_panic.id.0,
            might_panic.id.0,
        ),
        "expected panics self-edge on `might_panic` (panic! macro), \
         relations: {:?}",
        batch.relations
    );
    assert!(
        has_relation(
            &batch,
            RelationKind::Panics,
            might_panic.id.0,
            unwrap_stub.id.0,
        ),
        "expected panics(might_panic -> core::option::Option::unwrap), \
         relations: {:?}",
        batch.relations
    );

    // `accesses_global_state`: `bump_counter`'s `COUNTER += 1`.
    assert!(
        has_relation(
            &batch,
            RelationKind::AccessesGlobalState,
            bump_counter.id.0,
            counter.id.0,
        ),
        "expected accesses_global_state(bump_counter -> COUNTER), relations: {:?}",
        batch.relations
    );
}
