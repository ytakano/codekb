//! Store-backed end-to-end test for the SCIP import path (`plan/codekb.md`
//! item 22): an in-memory SCIP index goes through
//! [`codekb_scip::ScipIndex::import`], the checked
//! [`codekb_store::Store::ingest_session`] (not the `_unchecked` escape
//! hatch), [`codekb_normalize::normalize_snapshot`], and finally
//! [`codekb_validate::validate_snapshot`] -- proving that real importer
//! output actually satisfies the checked ingest path's per-family density
//! and intra-shard reference-range invariants, not just that the importer's
//! own unit tests believe it does.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::collections::HashMap;

use codekb_schema::{FileId, Language, SnapshotState};
use codekb_scip::{FileResolver, ScipImportAbort, from_index};
use codekb_store::Store;
use protobuf::{Enum, MessageField};
use scip::types::symbol_information::Kind as ScipKind;
use scip::types::{Document, Index, Metadata, Occurrence, SymbolInformation, SymbolRole, ToolInfo};

/// A [`FileResolver`] that mirrors `codekb-cli`'s production
/// `SnapshotFileResolver`: it records every resolved document into the
/// snapshot's discovery-time file table (`Store::record_file`) instead of
/// just returning a fixed id, so this test exercises the same "discovery
/// records a path, the importer's own batch-local table references it
/// separately" shape production code produces.
struct StoreFileResolver<'a> {
    store: &'a Store,
    snapshot: codekb_schema::SnapshotId,
    hashes: HashMap<&'static str, &'static str>,
}

impl FileResolver for StoreFileResolver<'_> {
    fn resolve(&mut self, relative_path: &str) -> Result<Option<FileId>, ScipImportAbort> {
        let Some(hash) = self.hashes.get(relative_path) else {
            return Ok(None);
        };
        self.store
            .record_file(self.snapshot, relative_path, hash)
            .map(Some)
            .map_err(ScipImportAbort::new)
    }
}

fn sample_index() -> Index {
    let lib_rs = Document {
        language: "rust".to_owned(),
        relative_path: "src/lib.rs".to_owned(),
        symbols: vec![SymbolInformation {
            symbol: "rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#".to_owned(),
            kind: ScipKind::Struct.into(),
            display_name: "MyStruct".to_owned(),
            ..Default::default()
        }],
        occurrences: vec![Occurrence {
            range: vec![0, 7, 15],
            symbol: "rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#".to_owned(),
            symbol_roles: SymbolRole::Definition.value(),
            ..Default::default()
        }],
        ..Default::default()
    };

    Index {
        metadata: MessageField::some(Metadata {
            tool_info: MessageField::some(ToolInfo {
                name: "test-indexer".to_owned(),
                version: "1.0.0".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        documents: vec![lib_rs],
        ..Default::default()
    }
}

#[test]
fn scip_import_ingests_checked_normalizes_and_validates_with_zero_violations() {
    let path = std::env::temp_dir().join(format!(
        "codekb-scip-e2e-store-test-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");

    let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Rust, "scip-hash", "{}")
        .expect("intern build context");

    let index = from_index(sample_index()).expect("group SCIP index by language");
    let mut resolver = StoreFileResolver {
        store: &store,
        snapshot,
        hashes: HashMap::from([("src/lib.rs", "hash1")]),
    };
    let tool_identity = index.tool_identity();
    let import = index
        .import(Language::Rust, build_context, &mut resolver)
        .expect("import SCIP index");

    // The point of this test: the checked path, not the `_unchecked` escape
    // hatch `codekb-cli` used before plan/codekb.md item 22 fixed the
    // importer's file-id handling.
    store
        .ingest_session(snapshot, &import.batch, &tool_identity, None)
        .expect("checked ingest_session must accept the importer's own output");

    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    codekb_normalize::normalize_snapshot(&store, snapshot).expect("normalize");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");

    let report = codekb_validate::validate_snapshot(&store, snapshot).expect("validate");
    assert!(
        report.violations.is_empty(),
        "expected zero violations, got {:#?}",
        report.violations
    );
}
