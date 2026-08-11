//! Integration-style tests exercising [`crate::ScipIndex`]'s public API
//! against an in-memory SCIP index, plus a file round-trip through
//! [`crate::load_index`] (`plan/codekb.md` Phase 2 TESTS: "construct an
//! in-memory `scip::types::Index` ... call the grouping/import directly").

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use codekb_schema::{
    BuildContextId, FactBatch, FileFact, FileId, Language, RelationKind, SymbolFact, SymbolKind,
};
use protobuf::{Enum, Message, MessageField};
use scip::types::symbol_information::Kind as ScipKind;
use scip::types::{
    Document, Index, Metadata, Occurrence, Relationship, SymbolInformation, SymbolRole, ToolInfo,
};

use crate::{FileResolver, ScipImportAbort, from_index, load_index};

/// SCIP symbol strings used across the fixture, named for readability.
const MY_STRUCT: &str = "rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#";
const MY_FN: &str = "rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#myfn().";
const LOCAL_1: &str = "local 1";
const OTHER_TRAIT_FN: &str = "rust-analyzer cargo mypkg 1.0.0 mymod/OtherTrait#myfn().";
const SOME_MARKER: &str = "rust-analyzer cargo mypkg 1.0.0 marker/SomeMarker#";
const THING: &str = "rust-analyzer cargo mypkg 1.0.0 other/Thing#";
const CPP_FOO: &str = "scip-clang . cpppkg . ns/Foo#";

fn symbol_info(symbol: &str, kind: ScipKind, display_name: &str) -> SymbolInformation {
    SymbolInformation {
        symbol: symbol.to_owned(),
        kind: kind.into(),
        display_name: display_name.to_owned(),
        ..Default::default()
    }
}

fn occurrence(range: Vec<i32>, symbol: &str, roles: i32) -> Occurrence {
    Occurrence {
        range,
        symbol: symbol.to_owned(),
        symbol_roles: roles,
        ..Default::default()
    }
}

/// Builds the fixture SCIP index used across this module's tests:
///
/// * `src/lib.rs` (rust): defines `MyStruct` and `MyStruct::myfn`, defines
///   and references a `local 1` local, references `MyStruct` twice (a
///   dedup case), and has one occurrence with an empty symbol (ignored).
///   `myfn` `is_implementation`-relates to `OtherTrait::myfn` and
///   `is_reference`-relates to `SomeMarker` -- neither related symbol
///   otherwise appears, so both must still get a (definition-less)
///   `SymbolFact`.
/// * `src/other.rs` (rust): defines `Thing`, but this path is deliberately
///   left out of the test [`FileResolver`]'s map, so it exercises the
///   unresolved-file path.
/// * `src/foo.cpp` (cpp): defines `Foo`.
/// * `main.go` (go): not cpp/rust, must be skipped entirely.
fn sample_index() -> Index {
    let lib_rs = Document {
        language: "rust".to_owned(),
        relative_path: "src/lib.rs".to_owned(),
        symbols: vec![
            symbol_info(MY_STRUCT, ScipKind::Struct, "MyStruct"),
            SymbolInformation {
                relationships: vec![
                    Relationship {
                        symbol: OTHER_TRAIT_FN.to_owned(),
                        is_implementation: true,
                        ..Default::default()
                    },
                    Relationship {
                        symbol: SOME_MARKER.to_owned(),
                        is_reference: true,
                        ..Default::default()
                    },
                ],
                ..symbol_info(MY_FN, ScipKind::Method, "myfn")
            },
        ],
        occurrences: vec![
            occurrence(vec![0, 7, 15], MY_STRUCT, SymbolRole::Definition.value()),
            occurrence(vec![2, 4, 2, 10], MY_FN, SymbolRole::Definition.value()),
            occurrence(vec![5, 0, 5, 8], LOCAL_1, SymbolRole::Definition.value()),
            occurrence(vec![6, 0, 6, 8], LOCAL_1, 0),
            occurrence(vec![7, 0, 7, 9], MY_STRUCT, SymbolRole::ReadAccess.value()),
            occurrence(vec![8, 0, 8, 9], MY_STRUCT, SymbolRole::ReadAccess.value()),
            occurrence(vec![9, 0, 9, 1], "", 0),
        ],
        ..Default::default()
    };

    let other_rs = Document {
        language: "rust".to_owned(),
        relative_path: "src/other.rs".to_owned(),
        symbols: vec![symbol_info(THING, ScipKind::Struct, "Thing")],
        occurrences: vec![occurrence(
            vec![0, 0, 0, 5],
            THING,
            SymbolRole::Definition.value(),
        )],
        ..Default::default()
    };

    let foo_cpp = Document {
        language: "cpp".to_owned(),
        relative_path: "src/foo.cpp".to_owned(),
        symbols: vec![symbol_info(CPP_FOO, ScipKind::Class, "Foo")],
        occurrences: vec![occurrence(
            vec![0, 0, 0, 10],
            CPP_FOO,
            SymbolRole::Definition.value(),
        )],
        ..Default::default()
    };

    let main_go = Document {
        language: "go".to_owned(),
        relative_path: "main.go".to_owned(),
        occurrences: vec![occurrence(
            vec![0, 0, 5],
            "gopls mod pkg v1 main/Foo#",
            SymbolRole::Definition.value(),
        )],
        ..Default::default()
    };

    Index {
        metadata: MessageField::some(Metadata {
            tool_info: MessageField::some(ToolInfo {
                name: "test-indexer".to_owned(),
                version: "1.2.3".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        documents: vec![lib_rs, other_rs, foo_cpp, main_go],
        ..Default::default()
    }
}

/// A [`FileResolver`] backed by a fixed map, for tests.
struct MapResolver {
    files: HashMap<String, FileId>,
}

impl MapResolver {
    fn new(files: impl IntoIterator<Item = (&'static str, FileId)>) -> Self {
        Self {
            files: files.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        }
    }
}

impl FileResolver for MapResolver {
    fn resolve(&mut self, relative_path: &str) -> Result<Option<FileId>, ScipImportAbort> {
        Ok(self.files.get(relative_path).copied())
    }
}

fn rust_resolver() -> MapResolver {
    MapResolver::new([("src/lib.rs", FileId(10))])
}

fn cpp_resolver() -> MapResolver {
    MapResolver::new([("src/foo.cpp", FileId(20))])
}

/// Finds the one [`SymbolFact`] whose `qualified_name` is `semantic_path`.
///
/// Panics (test code) if there isn't exactly one, since every semantic path
/// used in these tests is constructed to be unique.
fn find_symbol<'a>(batch: &'a FactBatch, semantic_path: &str) -> &'a SymbolFact {
    let mut matches = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == semantic_path);
    let found = matches
        .next()
        .unwrap_or_else(|| panic!("no symbol with qualified_name {semantic_path:?} in {batch:#?}"));
    assert!(
        matches.next().is_none(),
        "more than one symbol with qualified_name {semantic_path:?}"
    );
    found
}

/// Asserts every fact's `evidence` field names an [`Evidence`] actually
/// present in `batch.evidence`, and every relation's `subject`/`object`
/// names a [`SymbolFact`] actually present in `batch.symbols` -- the
/// "malformed extractor output cannot corrupt a snapshot" contract applied
/// to this crate's own output (`plan/codekb.md` Phase 2 acceptance
/// criteria).
fn assert_batch_internally_consistent(batch: &FactBatch) {
    let evidence_ids: HashSet<_> = batch.evidence.iter().map(|e| e.id).collect();
    let symbol_ids: HashSet<_> = batch.symbols.iter().map(|s| s.id).collect();

    for symbol in &batch.symbols {
        assert!(
            evidence_ids.contains(&symbol.evidence),
            "symbol {:?} references missing evidence {:?}",
            symbol.id,
            symbol.evidence
        );
    }
    for relation in &batch.relations {
        assert!(
            evidence_ids.contains(&relation.evidence),
            "relation {relation:?} references missing evidence"
        );
        assert!(
            symbol_ids.contains(&relation.subject),
            "relation {relation:?} has an unknown subject"
        );
        assert!(
            symbol_ids.contains(&relation.object),
            "relation {relation:?} has an unknown object"
        );
    }
    assert!(
        batch.call_sites.is_empty(),
        "SCIP import never produces call sites"
    );
    assert!(
        batch.call_targets.is_empty(),
        "SCIP import never produces call targets"
    );
}

#[test]
fn languages_reports_only_cpp_and_rust_in_a_fixed_order() {
    let index = from_index(sample_index()).unwrap();
    assert_eq!(index.languages(), vec![Language::Cxx, Language::Rust]);
}

#[test]
fn skipped_documents_counts_the_go_document() {
    let index = from_index(sample_index()).unwrap();
    // Reported the same regardless of which language is imported.
    let rust = index
        .import(Language::Rust, BuildContextId(1), &mut rust_resolver())
        .unwrap();
    let cpp = index
        .import(Language::Cxx, BuildContextId(2), &mut cpp_resolver())
        .unwrap();
    assert_eq!(rust.skipped_documents, 1);
    assert_eq!(cpp.skipped_documents, 1);
}

#[test]
fn tool_identity_is_name_and_version() {
    let index = from_index(sample_index()).unwrap();
    assert_eq!(index.tool_identity(), "test-indexer 1.2.3");
}

#[test]
fn rust_import_produces_expected_symbols_definitions_and_relations() {
    let index = from_index(sample_index()).unwrap();
    let import = index
        .import(Language::Rust, BuildContextId(7), &mut rust_resolver())
        .unwrap();

    assert_eq!(import.language, Language::Rust);
    assert_eq!(
        import.unresolved_files, 1,
        "src/other.rs is not in the resolver's map"
    );

    // Distinct SCIP symbols: MyStruct, myfn, local:1, OtherTrait::myfn
    // (implementation-relationship target), Thing (defined in the
    // unresolved file), SomeMarker (reference-relationship target).
    // Plus one File symbol for the one resolvable document.
    assert_eq!(import.batch.symbols.len(), 7);
    assert_eq!(
        import.symbols_without_definition, 3,
        "OtherTrait::myfn, Thing, and SomeMarker never get a resolvable definition"
    );

    let my_struct = find_symbol(&import.batch, "mymod/MyStruct#");
    assert_eq!(my_struct.kind, SymbolKind::Struct);
    assert_eq!(my_struct.display_name, "MyStruct");
    assert!(my_struct.definition.is_some());
    assert_eq!(my_struct.stable_key.package_or_crate, "cargo mypkg 1.0.0");
    assert_eq!(my_struct.stable_key.semantic_path, "mymod/MyStruct#");

    let my_fn = find_symbol(&import.batch, "mymod/MyStruct#myfn().");
    assert_eq!(my_fn.kind, SymbolKind::Method);
    assert!(my_fn.definition.is_some());

    let local = find_symbol(&import.batch, "local:1");
    assert!(local.definition.is_some());
    assert_eq!(local.stable_key.package_or_crate, ".");

    let other_trait_fn = find_symbol(&import.batch, "mymod/OtherTrait#myfn().");
    assert!(other_trait_fn.definition.is_none());
    assert_eq!(
        other_trait_fn.kind,
        SymbolKind::Function,
        "heuristic: trailing '().'"
    );

    let thing = find_symbol(&import.batch, "other/Thing#");
    assert!(thing.definition.is_none(), "Thing's file never resolved");

    let some_marker = find_symbol(&import.batch, "marker/SomeMarker#");
    assert!(some_marker.definition.is_none());
    assert_eq!(
        some_marker.kind,
        SymbolKind::Class,
        "heuristic: trailing '#'"
    );

    let file_symbol = find_symbol(&import.batch, "src/lib.rs");
    assert_eq!(file_symbol.kind, SymbolKind::File);
    assert!(file_symbol.definition.is_none());

    // Defines: MyStruct, myfn, local:1 (Thing's Definition occurrence is in
    // the unresolved file and produces no edge).
    let defines: Vec<_> = import
        .batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::Defines)
        .collect();
    assert_eq!(defines.len(), 3);
    assert!(defines.iter().all(|r| r.subject == file_symbol.id));
    let defined_objects: HashSet<_> = defines.iter().map(|r| r.object).collect();
    assert_eq!(
        defined_objects,
        HashSet::from([my_struct.id, my_fn.id, local.id])
    );

    // File-scoped References: local:1 (one non-Definition occurrence) and
    // MyStruct (two non-Definition occurrences, deduplicated to one edge).
    let file_references: Vec<_> = import
        .batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::References && r.subject == file_symbol.id)
        .collect();
    assert_eq!(
        file_references.len(),
        2,
        "MyStruct's two reference occurrences dedup to one edge"
    );
    let referenced_objects: HashSet<_> = file_references.iter().map(|r| r.object).collect();
    assert_eq!(referenced_objects, HashSet::from([my_struct.id, local.id]));

    // Implements: myfn -> OtherTrait::myfn.
    let implements: Vec<_> = import
        .batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::Implements)
        .collect();
    assert_eq!(implements.len(), 1);
    assert_eq!(implements[0].subject, my_fn.id);
    assert_eq!(implements[0].object, other_trait_fn.id);

    // Symbol-to-symbol References (from is_reference): myfn -> SomeMarker.
    let symbol_references: Vec<_> = import
        .batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::References && r.subject != file_symbol.id)
        .collect();
    assert_eq!(symbol_references.len(), 1);
    assert_eq!(symbol_references[0].subject, my_fn.id);
    assert_eq!(symbol_references[0].object, some_marker.id);

    assert_batch_internally_consistent(&import.batch);
}

/// `plan/codekb.md` item 22: `batch.files` must be 1:1 with the resolved
/// documents (dense, 0-based, in `resolve_documents`' order), and every
/// span the import emits must reference one of those local ids -- never the
/// resolver's own discovery-time [`FileId`] (`rust_resolver` returns
/// `FileId(10)` for `src/lib.rs`, which must not appear anywhere in the
/// batch). `src/other.rs` is deliberately absent from `rust_resolver`'s map,
/// so it must get no `batch.files` entry at all.
#[test]
fn batch_files_is_dense_local_and_excludes_unresolved_documents() {
    let index = from_index(sample_index()).unwrap();
    let import = index
        .import(Language::Rust, BuildContextId(1), &mut rust_resolver())
        .unwrap();

    assert_eq!(
        import.batch.files,
        vec![FileFact {
            id: FileId(0),
            relative_path: "src/lib.rs".to_owned(),
        }],
        "only src/lib.rs resolves; its local id must be dense (0), not the \
         resolver's discovery-time FileId(10)"
    );

    let declared: HashSet<_> = import.batch.files.iter().map(|f| f.id).collect();
    let mut spans_checked = 0;
    for symbol in &import.batch.symbols {
        if let Some(span) = symbol.definition {
            assert!(
                declared.contains(&span.file),
                "symbol {:?} definition references undeclared file {:?}",
                symbol.id,
                span.file
            );
            spans_checked += 1;
        }
    }
    for evidence in &import.batch.evidence {
        if let Some(span) = evidence.source_span {
            assert!(
                declared.contains(&span.file),
                "evidence {:?} source span references undeclared file {:?}",
                evidence.id,
                span.file
            );
            spans_checked += 1;
        }
    }
    assert!(spans_checked > 0, "test would be vacuous with no spans");
}

/// A second resolved document (`src/other.rs`, left unresolved by
/// `rust_resolver` above) must extend `batch.files` densely at the next id
/// (1), in document order -- not, say, at an id derived from whatever
/// discovery-time [`FileId`] the resolver happens to return for it.
#[test]
fn batch_files_stays_dense_when_multiple_documents_resolve() {
    let index = from_index(sample_index()).unwrap();
    let mut resolver =
        MapResolver::new([("src/lib.rs", FileId(100)), ("src/other.rs", FileId(200))]);
    let import = index
        .import(Language::Rust, BuildContextId(1), &mut resolver)
        .unwrap();

    assert_eq!(import.unresolved_files, 0);
    assert_eq!(
        import.batch.files,
        vec![
            FileFact {
                id: FileId(0),
                relative_path: "src/lib.rs".to_owned(),
            },
            FileFact {
                id: FileId(1),
                relative_path: "src/other.rs".to_owned(),
            },
        ]
    );
}

#[test]
fn three_element_range_is_converted_relative_to_the_definition_occurrence() {
    let index = from_index(sample_index()).unwrap();
    let import = index
        .import(Language::Rust, BuildContextId(1), &mut rust_resolver())
        .unwrap();
    let my_struct = find_symbol(&import.batch, "mymod/MyStruct#");
    let span = my_struct.definition.unwrap();
    // Occurrence range was `[0, 7, 15]` (3-element, 0-based): line 0 -> 1,
    // cols 7/15 -> 8/16, end line inferred equal to start line.
    assert_eq!(span.start_line, 1);
    assert_eq!(span.end_line, 1);
    assert_eq!(span.start_col, 8);
    assert_eq!(span.end_col, 16);
}

#[test]
fn cpp_import_is_independent_of_the_rust_import() {
    let index = from_index(sample_index()).unwrap();
    let import = index
        .import(Language::Cxx, BuildContextId(3), &mut cpp_resolver())
        .unwrap();

    assert_eq!(import.language, Language::Cxx);
    assert_eq!(import.unresolved_files, 0);
    assert_eq!(import.symbols_without_definition, 0);
    // One File symbol plus Foo.
    assert_eq!(import.batch.symbols.len(), 2);

    let foo = find_symbol(&import.batch, "ns/Foo#");
    assert_eq!(foo.kind, SymbolKind::Class);
    assert_eq!(foo.stable_key.package_or_crate, ". cpppkg .");
    assert!(foo.definition.is_some());

    let defines: Vec<_> = import
        .batch
        .relations
        .iter()
        .filter(|r| r.kind == RelationKind::Defines)
        .collect();
    assert_eq!(defines.len(), 1);
    assert_eq!(defines[0].object, foo.id);

    assert_batch_internally_consistent(&import.batch);
}

#[test]
fn repeated_imports_are_deterministic() {
    let index = from_index(sample_index()).unwrap();
    let first = index
        .import(Language::Rust, BuildContextId(1), &mut rust_resolver())
        .unwrap();
    let second = index
        .import(Language::Rust, BuildContextId(1), &mut rust_resolver())
        .unwrap();
    assert_eq!(first, second);
}

#[test]
fn file_round_trip_through_protobuf_matches_the_in_memory_import() {
    let index = sample_index();
    let bytes = index.write_to_bytes().expect("encode SCIP index");

    let dir = std::env::temp_dir().join(format!(
        "codekb-scip-round-trip-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path: PathBuf = dir.join("index.scip");
    std::fs::write(&path, &bytes).unwrap();

    let from_file = load_index(&path).unwrap();
    let from_memory = from_index(sample_index()).unwrap();

    assert_eq!(from_file.languages(), from_memory.languages());
    assert_eq!(from_file.tool_identity(), from_memory.tool_identity());

    let file_import = from_file
        .import(Language::Rust, BuildContextId(9), &mut rust_resolver())
        .unwrap();
    let memory_import = from_memory
        .import(Language::Rust, BuildContextId(9), &mut rust_resolver())
        .unwrap();
    assert_eq!(file_import, memory_import);
}

#[test]
fn missing_index_file_is_an_io_error() {
    let path = std::env::temp_dir().join(format!(
        "codekb-scip-missing-index-{}.scip",
        std::process::id()
    ));
    if path.exists() {
        std::fs::remove_file(&path).unwrap();
    }
    let err = load_index(&path).unwrap_err();
    assert!(matches!(err, crate::ScipError::Io { .. }));
}
