//! Worker-level test for plan/codekb.md Remaining-work item 15: `query
//! references` used to be blind to type-position usage (a struct literal,
//! a signature parameter/return type, a `dyn Trait` bound) because
//! `codekb-ra-worker`'s body walk only ever emitted `references` for
//! `accesses_global_state`-style static accesses, never for a type itself.
//! `crate::body::emit_signature_references`/`emit_path_type_reference`/
//! `handle_record_expr` now emit `constructs` for struct/record-variant
//! literals and `references` for ADT/trait/type-alias paths found in a
//! function's own signature or body, and `crate::emit::Emitter`'s new
//! `adt_symbol_or_stub`/`trait_symbol_or_stub`/`type_alias_symbol_or_stub`
//! stub cross-crate targets exactly like `foreign_function_stub` already
//! did for call targets.
//!
//! Like `tests/cross_crate.rs` (whose scratch-workspace/pooling helpers this
//! duplicates rather than shares, since each `tests/*.rs` file is its own
//! compilation unit), this runs the real worker binary twice against a
//! throwaway two-crate Cargo workspace and checks that:
//!
//! * a struct literal for a cross-crate ADT emits `constructs`, and the
//!   ADT's stub in the constructing session has a `StableSymbolKey`
//!   identical to the defining session's own symbol;
//! * a signature parameter/return type naming a cross-crate ADT or trait
//!   emits `references`, with the same stub-unification property;
//! * a signature parameter of a sysroot type (`String`) produces no edge at
//!   all -- the documented pragmatic volume bound.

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

const WORKSPACE_CARGO_TOML: &str = r#"[workspace]
members = ["dep_crate", "root_crate"]
resolver = "2"
"#;

const DEP_CARGO_TOML: &str = r#"[package]
name = "fixture_type_refs_dep"
version = "0.1.0"
edition = "2021"
"#;

const DEP_LIB_RS: &str = r"//! Dependency crate for `codekb-ra-worker`'s type-position-reference test.

pub struct S {
    pub value: i32,
}

pub trait T {
    fn describe(&self) -> String;
}
";

const ROOT_CARGO_TOML: &str = r#"[package]
name = "fixture_type_refs_root"
version = "0.1.0"
edition = "2021"

[dependencies]
fixture_type_refs_dep = { path = "../dep_crate" }
"#;

const ROOT_LIB_RS: &str = r"//! Root crate for `codekb-ra-worker`'s type-position-reference test:
//! constructs and signature-references types defined in
//! `fixture_type_refs_dep`.

use fixture_type_refs_dep::{S, T};

pub fn build() -> S {
    S { value: 1 }
}

pub fn sig(s: &S, t: &dyn T, name: String) -> String {
    let _ = s;
    let _ = t;
    name
}
";

/// A fresh scratch two-crate cargo workspace under the system temp dir.
fn scratch_workspace() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-type-refs-test-{}",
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
        call_sites: Vec::new(),
        call_targets: Vec::new(),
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

fn qualified_name(batch: &FactBatch, id: codekb_schema::SymbolId) -> String {
    batch.symbols.iter().find(|s| s.id == id).map_or_else(
        || "<unknown symbol>".to_owned(),
        |s| s.qualified_name.clone(),
    )
}

#[test]
fn struct_literal_and_signature_types_emit_constructs_and_references() {
    let dir = scratch_workspace();

    let dep_extraction = extract(&dir, 0, "fixture_type_refs_dep");
    assert!(
        !dep_extraction.summary.failed,
        "the dep crate is valid Rust: {:?}",
        dep_extraction.summary
    );
    let root_extraction = extract(&dir, 1, "fixture_type_refs_root");
    assert!(
        !root_extraction.summary.failed,
        "the root crate is valid Rust: {:?}",
        root_extraction.summary
    );

    let dep_batch = pooled_batch(&dep_extraction);
    let root_batch = pooled_batch(&root_extraction);

    // --- Stub unification: S and T ------------------------------------
    let dep_s = symbol_by_qualified_name(&dep_batch, "fixture_type_refs_dep::S");
    assert!(dep_s.definition.is_some());
    let root_struct_stub = symbol_by_qualified_name(&root_batch, "fixture_type_refs_dep::S");
    assert!(
        root_struct_stub.definition.is_none(),
        "the constructing/referencing session's stub must be declaration-only: {root_struct_stub:#?}"
    );
    assert_eq!(
        dep_s.stable_key, root_struct_stub.stable_key,
        "S's stable key must be identical across sessions so normalization unifies them"
    );

    let dep_t = symbol_by_qualified_name(&dep_batch, "fixture_type_refs_dep::T");
    assert!(dep_t.definition.is_some());
    let root_trait_stub = symbol_by_qualified_name(&root_batch, "fixture_type_refs_dep::T");
    assert!(root_trait_stub.definition.is_none());
    assert_eq!(dep_t.stable_key, root_trait_stub.stable_key);

    // --- `build` constructs S ------------------------------------------
    let build_fn = symbol_by_qualified_name(&root_batch, "fixture_type_refs_root::build");
    let constructs_build_to_s = root_batch.relations.iter().any(|r| {
        r.kind == RelationKind::Constructs
            && r.subject == build_fn.id
            && r.object == root_struct_stub.id
    });
    assert!(
        constructs_build_to_s,
        "expected a constructs edge build -> S, relations: {:#?}",
        root_batch
            .relations
            .iter()
            .filter(|r| r.subject == build_fn.id)
            .collect::<Vec<_>>()
    );

    // --- `sig`'s own signature references S and T ----------------------
    let sig_fn = symbol_by_qualified_name(&root_batch, "fixture_type_refs_root::sig");
    let sig_references: Vec<&codekb_schema::RelationFact> = root_batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::References && r.subject == sig_fn.id)
        .collect();
    let referenced_names: Vec<String> = sig_references
        .iter()
        .map(|r| qualified_name(&root_batch, r.object))
        .collect();
    assert!(
        sig_references
            .iter()
            .any(|r| r.object == root_struct_stub.id),
        "expected sig -> S references edge, got: {referenced_names:?}"
    );
    assert!(
        sig_references
            .iter()
            .any(|r| r.object == root_trait_stub.id),
        "expected sig -> T references edge, got: {referenced_names:?}"
    );

    // --- Sysroot skip: `String` produces no edge at all -----------------
    let mentions_string_target = root_batch.relations.iter().any(|r| {
        (r.kind == RelationKind::References || r.kind == RelationKind::Constructs)
            && qualified_name(&root_batch, r.object).contains("String")
    });
    assert!(
        !mentions_string_target,
        "a sysroot type (String) must not produce a references/constructs edge: {:#?}",
        root_batch
            .relations
            .iter()
            .filter(|r| r.kind == RelationKind::References || r.kind == RelationKind::Constructs)
            .collect::<Vec<_>>()
    );
    // Exactly two references edges out of `sig` (S and T) -- confirms the
    // sysroot skip is the reason `String`/`str` are absent, not a stub
    // build failure that would also have hidden a real edge for them.
    assert_eq!(
        sig_references.len(),
        2,
        "sig should reference exactly S and T: {referenced_names:?}"
    );
}
