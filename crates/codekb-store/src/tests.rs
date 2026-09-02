#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, EdgeProvenance, Evidence, EvidenceId, FactBatch, FactOrigin, FileId, Language,
    RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotId,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, TypeId,
    Visibility,
};

use crate::facts::{NormalizationSymbol, authority_lookup_map, offset_i64};
use crate::{
    ExtractorRunStatus, FactCounts, IngestStats, NormSymbol, SessionPlacement, ShardGroup,
    ShardRegistration, Store, StoreError, ValidationEvidence, ValidationSymbol,
};

/// The schema version [`Store::open`] migrates a fresh database to, kept as
/// an independent oracle here (rather than derived from the migration list)
/// so a test asserting against it actually checks the implementation against
/// the number of migrations shipped, instead of against itself. Bump this
/// alongside `migrations.rs`'s `MIGRATIONS` whenever a new migration lands.
const CURRENT_SCHEMA_VERSION: u32 = 15;

const ALL_STATES: [SnapshotState; 8] = [
    SnapshotState::Creating,
    SnapshotState::Extracting,
    SnapshotState::Normalizing,
    SnapshotState::Validating,
    SnapshotState::Ready,
    SnapshotState::Active,
    SnapshotState::Failed,
    SnapshotState::GarbageCollectable,
];

/// Exactly the `(from, to)` pairs `advance_snapshot` must accept, kept as
/// an independent oracle here rather than reused from `store.rs` so the
/// test actually checks the implementation against the plan's state
/// diagram instead of against itself.
const EXPECTED_LEGAL_TRANSITIONS: &[(SnapshotState, SnapshotState)] = &[
    (SnapshotState::Creating, SnapshotState::Extracting),
    (SnapshotState::Extracting, SnapshotState::Normalizing),
    (SnapshotState::Normalizing, SnapshotState::Validating),
    (SnapshotState::Validating, SnapshotState::Ready),
    (SnapshotState::Creating, SnapshotState::Failed),
    (SnapshotState::Extracting, SnapshotState::Failed),
    (SnapshotState::Normalizing, SnapshotState::Failed),
    (SnapshotState::Validating, SnapshotState::Failed),
    (SnapshotState::Ready, SnapshotState::GarbageCollectable),
    (SnapshotState::Failed, SnapshotState::GarbageCollectable),
];

fn temp_db_path(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "codekb-store-test-{tag}-{}.sqlite3",
        std::process::id()
    ));
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let candidate = PathBuf::from(format!("{}{suffix}", path.display()));
        if fs::remove_file(&candidate).is_err() {
            // first run: nothing to clean up
        }
    }
    path
}

fn open_store(tag: &str) -> (Store, PathBuf) {
    let path = temp_db_path(tag);
    let store = Store::open(&path).expect("open store");
    (store, path)
}

/// Walk a freshly created snapshot all the way to `Ready`.
fn make_ready(store: &Store) -> SnapshotId {
    let snapshot = store
        .create_snapshot(1, "test-tool")
        .expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("normalizing -> validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("validating -> ready");
    snapshot
}

#[test]
fn full_lifecycle_walk_creating_to_active() {
    let (store, _path) = open_store("lifecycle");
    let snapshot = store.create_snapshot(1, "0.1.0").expect("create snapshot");
    assert_eq!(
        store.snapshot_state(snapshot).expect("state"),
        SnapshotState::Creating
    );

    for state in [
        SnapshotState::Extracting,
        SnapshotState::Normalizing,
        SnapshotState::Validating,
        SnapshotState::Ready,
    ] {
        store.advance_snapshot(snapshot, state).expect("advance");
        assert_eq!(store.snapshot_state(snapshot).expect("state"), state);
    }

    store.activate_snapshot(snapshot).expect("activate");
    assert_eq!(
        store.snapshot_state(snapshot).expect("state"),
        SnapshotState::Active
    );
    assert_eq!(store.active_snapshot().expect("active"), Some(snapshot));
}

#[test]
fn advance_snapshot_accepts_exactly_the_legal_transition_set() {
    let (store, _path) = open_store("transition-matrix");

    for &from in &ALL_STATES {
        for &to in &ALL_STATES {
            let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
            store
                .force_state_for_test(snapshot, from)
                .expect("force state");

            let result = store.advance_snapshot(snapshot, to);
            let expected_legal = EXPECTED_LEGAL_TRANSITIONS.contains(&(from, to));

            if expected_legal {
                assert!(
                    result.is_ok(),
                    "expected {from:?} -> {to:?} to be accepted, got {result:?}"
                );
                assert_eq!(store.snapshot_state(snapshot).expect("state"), to);
            } else {
                match result {
                    Err(StoreError::IllegalTransition {
                        snapshot: err_snapshot,
                        from: err_from,
                        to: err_to,
                    }) => {
                        assert_eq!(err_snapshot, snapshot);
                        assert_eq!(err_from, from);
                        assert_eq!(err_to, to);
                    }
                    other => panic!("expected {from:?} -> {to:?} to be rejected, got {other:?}"),
                }
                // Rejected transitions must leave the snapshot's state untouched.
                assert_eq!(store.snapshot_state(snapshot).expect("state"), from);
            }
        }
    }
}

#[test]
fn activation_demotes_previous_active_snapshot() {
    let (store, _path) = open_store("activate-demote");

    let first = make_ready(&store);
    store.activate_snapshot(first).expect("activate first");
    assert_eq!(store.active_snapshot().expect("active"), Some(first));

    let second = make_ready(&store);
    store.activate_snapshot(second).expect("activate second");

    assert_eq!(store.active_snapshot().expect("active"), Some(second));
    assert_eq!(
        store.snapshot_state(first).expect("state"),
        SnapshotState::GarbageCollectable
    );
    assert_eq!(
        store.snapshot_state(second).expect("state"),
        SnapshotState::Active
    );
}

#[test]
fn activating_non_ready_snapshot_leaves_active_snapshot_unchanged() {
    let (store, _path) = open_store("activate-guard");

    let active = make_ready(&store);
    store.activate_snapshot(active).expect("activate");

    let not_ready = store.create_snapshot(1, "t").expect("create snapshot");
    let err = store
        .activate_snapshot(not_ready)
        .expect_err("activating a Creating snapshot must fail");
    match err {
        StoreError::NotReady { snapshot, state } => {
            assert_eq!(snapshot, not_ready);
            assert_eq!(state, SnapshotState::Creating);
        }
        other => panic!("expected NotReady, got {other:?}"),
    }

    // The failed activation attempt must not have touched the active snapshot.
    assert_eq!(store.active_snapshot().expect("active"), Some(active));
    assert_eq!(
        store.snapshot_state(active).expect("state"),
        SnapshotState::Active
    );
}

#[test]
fn incomplete_snapshots_are_never_active() {
    let (store, _path) = open_store("incomplete-never-active");

    for state in [
        SnapshotState::Creating,
        SnapshotState::Extracting,
        SnapshotState::Normalizing,
        SnapshotState::Validating,
        SnapshotState::Ready,
        SnapshotState::Failed,
        SnapshotState::GarbageCollectable,
    ] {
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        store
            .force_state_for_test(snapshot, state)
            .expect("force state");
    }

    assert_eq!(store.active_snapshot().expect("active"), None);
}

#[test]
fn intern_build_context_dedups_by_identity_hash_and_ids_are_dense() {
    let (store, _path) = open_store("build-context-dedup");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let first = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern first");
    assert_eq!(first, BuildContextId(0));

    let first_again = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern same identity hash again");
    assert_eq!(first_again, first);

    let second = store
        .intern_build_context(snapshot, Language::Rust, "hash-b", "{\"x\":1}")
        .expect("intern second");
    assert_eq!(second, BuildContextId(1));

    let err = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{\"different\":true}")
        .expect_err("payload mismatch must error");
    match err {
        StoreError::BuildContextPayloadMismatch {
            snapshot: err_snapshot,
            identity_hash,
        } => {
            assert_eq!(err_snapshot, snapshot);
            assert_eq!(identity_hash, "hash-a");
        }
        other => panic!("expected BuildContextPayloadMismatch, got {other:?}"),
    }

    let contexts = store.build_contexts(snapshot).expect("list build contexts");
    assert_eq!(
        contexts,
        vec![
            (BuildContextId(0), Language::Cxx, "hash-a".to_owned()),
            (BuildContextId(1), Language::Rust, "hash-b".to_owned()),
        ]
    );
}

#[test]
fn build_context_payload_reads_back_the_interned_json() {
    let (store, _path) = open_store("build-context-payload");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let bc = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{\"x\":1}")
        .expect("intern");

    let payload = store
        .build_context_payload(snapshot, bc)
        .expect("read payload back");
    assert_eq!(payload, "{\"x\":1}");

    let err = store
        .build_context_payload(snapshot, BuildContextId(99))
        .expect_err("unknown build context must error");
    match err {
        StoreError::BuildContextNotFound {
            snapshot: err_snapshot,
            build_context,
        } => {
            assert_eq!(err_snapshot, snapshot);
            assert_eq!(build_context, BuildContextId(99));
        }
        other => panic!("expected BuildContextNotFound, got {other:?}"),
    }
}

#[test]
fn record_file_dedups_by_path_and_rejects_hash_conflicts() {
    let (store, _path) = open_store("file-dedup");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let first = store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("record first");
    assert_eq!(first, FileId(0));

    let first_again = store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("record same path and hash again");
    assert_eq!(first_again, first);

    let second = store
        .record_file(snapshot, "src/main.rs", "hash-2")
        .expect("record second");
    assert_eq!(second, FileId(1));

    let err = store
        .record_file(snapshot, "src/lib.rs", "hash-changed")
        .expect_err("hash conflict must error");
    match err {
        StoreError::FileHashMismatch {
            snapshot: err_snapshot,
            path,
        } => {
            assert_eq!(err_snapshot, snapshot);
            assert_eq!(path, "src/lib.rs");
        }
        other => panic!("expected FileHashMismatch, got {other:?}"),
    }
}

#[test]
fn file_hash_looks_up_recorded_content_hash_by_path() {
    let (store, _path) = open_store("file-hash");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("record file");

    assert_eq!(
        store.file_hash(snapshot, "src/lib.rs").expect("file_hash"),
        Some("hash-1".to_owned())
    );
    assert_eq!(
        store
            .file_hash(snapshot, "src/missing.rs")
            .expect("file_hash missing"),
        None
    );
}

#[test]
fn record_files_matches_sequential_record_file_calls() {
    let (store, _path) = open_store("record-files-matches-sequential");
    let snapshot_batched = store.create_snapshot(1, "t").expect("create snapshot");
    let snapshot_sequential = store.create_snapshot(1, "t").expect("create snapshot");

    let entries = vec![
        ("src/lib.rs".to_owned(), "hash-1".to_owned()),
        ("src/main.rs".to_owned(), "hash-2".to_owned()),
        ("src/util.rs".to_owned(), "hash-3".to_owned()),
    ];

    let batched_ids = store
        .record_files(snapshot_batched, &entries)
        .expect("record_files");

    let mut sequential_ids = Vec::new();
    for (path, hash) in &entries {
        sequential_ids.push(
            store
                .record_file(snapshot_sequential, path, hash)
                .expect("record_file"),
        );
    }

    assert_eq!(
        batched_ids, sequential_ids,
        "record_files must assign exactly the ids sequential record_file calls would"
    );
    for (path, hash) in &entries {
        assert_eq!(
            store.file_hash(snapshot_batched, path).expect("file_hash"),
            Some(hash.clone())
        );
    }
}

#[test]
fn record_files_resolves_a_duplicate_path_in_the_same_batch_to_one_id() {
    let (store, _path) = open_store("record-files-duplicate");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let entries = vec![
        ("src/lib.rs".to_owned(), "hash-1".to_owned()),
        ("src/lib.rs".to_owned(), "hash-1".to_owned()),
        ("src/main.rs".to_owned(), "hash-2".to_owned()),
    ];
    let ids = store
        .record_files(snapshot, &entries)
        .expect("record_files");

    assert_eq!(ids[0], ids[1], "the same path must resolve to the same id");
    assert_ne!(ids[0], ids[2]);
}

#[test]
fn record_files_already_recorded_with_the_same_hash_is_a_no_op() {
    let (store, _path) = open_store("record-files-idempotent");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let first = store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("record_file");

    let ids = store
        .record_files(snapshot, &[("src/lib.rs".to_owned(), "hash-1".to_owned())])
        .expect("record_files");

    assert_eq!(ids, vec![first]);
}

#[test]
fn record_files_rolls_back_the_whole_batch_on_a_hash_mismatch() {
    let (store, _path) = open_store("record-files-rollback");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("seed a recorded file with a fixed hash");

    let entries = vec![
        ("src/new_one.rs".to_owned(), "hash-new".to_owned()),
        ("src/new_two.rs".to_owned(), "hash-new-2".to_owned()),
        // Conflicts with the already-recorded hash for this path.
        ("src/lib.rs".to_owned(), "hash-changed".to_owned()),
        (
            "src/never_reached.rs".to_owned(),
            "hash-unreached".to_owned(),
        ),
    ];

    let err = store
        .record_files(snapshot, &entries)
        .expect_err("a hash conflict must fail the whole batch");
    match err {
        StoreError::FileHashMismatch {
            snapshot: err_snapshot,
            path,
        } => {
            assert_eq!(err_snapshot, snapshot);
            assert_eq!(path, "src/lib.rs");
        }
        other => panic!("expected FileHashMismatch, got {other:?}"),
    }

    // Every entry before the conflicting one must have been rolled back
    // along with it: nothing this batch tried to insert is visible.
    assert_eq!(
        store
            .file_hash(snapshot, "src/new_one.rs")
            .expect("file_hash"),
        None,
        "an earlier entry in the failed batch must not have been committed"
    );
    assert_eq!(
        store
            .file_hash(snapshot, "src/new_two.rs")
            .expect("file_hash"),
        None
    );
    assert_eq!(
        store
            .file_hash(snapshot, "src/never_reached.rs")
            .expect("file_hash"),
        None
    );
    // The pre-existing row is untouched by the rolled-back batch.
    assert_eq!(
        store.file_hash(snapshot, "src/lib.rs").expect("file_hash"),
        Some("hash-1".to_owned())
    );
}

#[test]
fn record_files_with_an_empty_slice_is_a_no_op() {
    let (store, _path) = open_store("record-files-empty");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let ids = store.record_files(snapshot, &[]).expect("record_files");
    assert!(ids.is_empty());

    // No file table row exists at all -- confirmed indirectly: recording a
    // brand-new path afterward must still start dense ids at `FileId(0)`,
    // which would not be true if the empty batch had allocated anything.
    let first = store
        .record_file(snapshot, "src/lib.rs", "hash-1")
        .expect("record_file after an empty batch");
    assert_eq!(first, FileId(0));
}

#[test]
fn record_files_on_a_frozen_snapshot_is_rejected() {
    let (store, _path) = open_store("record-files-frozen");
    let snapshot = make_ready(&store);

    let err = store
        .record_files(snapshot, &[("a.rs".to_owned(), "hash".to_owned())])
        .expect_err("record_files on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));
}

#[test]
fn mutation_on_ready_snapshot_is_rejected() {
    let (store, _path) = open_store("mutation-frozen");
    let snapshot = make_ready(&store);

    let err = store
        .intern_build_context(snapshot, Language::Cxx, "h", "{}")
        .expect_err("intern_build_context on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));

    let err = store
        .record_file(snapshot, "a.rs", "hash")
        .expect_err("record_file on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));

    let err = store
        .record_extractor_run(
            snapshot,
            None,
            "extractor",
            "1.0.0",
            None,
            ExtractorRunStatus::Succeeded,
            None,
        )
        .expect_err("record_extractor_run on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));
}

#[test]
fn record_extractor_run_is_listed_with_its_fields() {
    let (store, _path) = open_store("extractor-runs");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    store
        .record_extractor_run(
            snapshot,
            Some(build_context),
            "clang-driver",
            "1.2.3",
            Some(7),
            ExtractorRunStatus::Succeeded,
            None,
        )
        .expect("record run 1");
    store
        .record_extractor_run(
            snapshot,
            None,
            "ra-worker",
            "0.9.0",
            None,
            ExtractorRunStatus::Failed,
            Some("boom"),
        )
        .expect("record run 2");

    let runs = store.extractor_runs(snapshot).expect("list runs");
    assert_eq!(runs.len(), 2);

    assert_eq!(runs[0].id, 0);
    assert_eq!(runs[0].build_context, Some(build_context));
    assert_eq!(runs[0].extractor_name, "clang-driver");
    assert_eq!(runs[0].extractor_version, "1.2.3");
    assert_eq!(runs[0].protocol_version, Some(7));
    assert_eq!(runs[0].status, ExtractorRunStatus::Succeeded);
    assert_eq!(runs[0].diagnostics, None);

    assert_eq!(runs[1].id, 1);
    assert_eq!(runs[1].build_context, None);
    assert_eq!(runs[1].extractor_name, "ra-worker");
    assert_eq!(runs[1].protocol_version, None);
    assert_eq!(runs[1].status, ExtractorRunStatus::Failed);
    assert_eq!(runs[1].diagnostics.as_deref(), Some("boom"));
}

#[test]
fn excluded_target_kinds_round_trips_sorted_by_kind() {
    let (store, _path) = open_store("excluded-target-kinds-round-trip");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    store
        .record_excluded_target_kinds(
            snapshot,
            &[
                ("test".to_string(), 12),
                ("bench".to_string(), 1),
                ("example".to_string(), 3),
            ],
        )
        .expect("record excluded target kinds");

    let counts = store
        .excluded_target_kinds(snapshot)
        .expect("read excluded target kinds");
    assert_eq!(
        counts,
        vec![
            ("bench".to_string(), 1),
            ("example".to_string(), 3),
            ("test".to_string(), 12),
        ]
    );
}

#[test]
fn excluded_target_kinds_empty_slice_is_a_no_op() {
    let (store, _path) = open_store("excluded-target-kinds-empty");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    store
        .record_excluded_target_kinds(snapshot, &[])
        .expect("recording an empty slice must succeed");

    assert_eq!(
        store
            .excluded_target_kinds(snapshot)
            .expect("read excluded target kinds"),
        Vec::new()
    );
}

#[test]
fn excluded_target_kinds_re_recording_replaces_the_stored_count() {
    let (store, _path) = open_store("excluded-target-kinds-replace");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    store
        .record_excluded_target_kinds(snapshot, &[("test".to_string(), 4)])
        .expect("record excluded target kinds");
    store
        .record_excluded_target_kinds(snapshot, &[("test".to_string(), 9)])
        .expect("re-record excluded target kinds");

    assert_eq!(
        store
            .excluded_target_kinds(snapshot)
            .expect("read excluded target kinds"),
        vec![("test".to_string(), 9)]
    );
}

#[test]
fn record_excluded_target_kinds_on_a_frozen_snapshot_fails() {
    let (store, _path) = open_store("excluded-target-kinds-frozen");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .force_state_for_test(snapshot, SnapshotState::Ready)
        .expect("force ready state");

    let err = store
        .record_excluded_target_kinds(snapshot, &[("test".to_string(), 1)])
        .expect_err("record_excluded_target_kinds on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));
}

#[test]
fn collect_garbage_removes_garbage_collectable_snapshots_and_cascades_rows() {
    let (store, _path) = open_store("gc");

    let doomed = store
        .create_snapshot(1, "t")
        .expect("create doomed snapshot");
    store
        .intern_build_context(doomed, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    store
        .record_file(doomed, "a.rs", "hash")
        .expect("record file");
    store
        .record_extractor_run(
            doomed,
            None,
            "extractor",
            "1.0.0",
            None,
            ExtractorRunStatus::Succeeded,
            None,
        )
        .expect("record extractor run");
    store
        .record_excluded_target_kinds(doomed, &[("test".to_string(), 3)])
        .expect("record excluded target kinds");
    store
        .force_state_for_test(doomed, SnapshotState::GarbageCollectable)
        .expect("force gc state");

    let kept = store.create_snapshot(1, "t").expect("create kept snapshot");

    let deleted = store.collect_garbage().expect("collect garbage");
    assert_eq!(deleted, vec![doomed]);

    assert!(matches!(
        store.snapshot_state(doomed),
        Err(StoreError::SnapshotNotFound(id)) if id == doomed
    ));
    assert_eq!(
        store
            .build_contexts(doomed)
            .expect("build contexts after gc"),
        Vec::new()
    );
    assert_eq!(
        store
            .extractor_runs(doomed)
            .expect("extractor runs after gc"),
        Vec::new()
    );
    assert_eq!(
        store
            .excluded_target_kinds(doomed)
            .expect("excluded target kinds after gc"),
        Vec::new()
    );

    let remaining: Vec<SnapshotId> = store
        .list_snapshots()
        .expect("list snapshots")
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(remaining, vec![kept]);
}

#[test]
fn reopen_preserves_state_and_runs_no_migration() {
    let path = temp_db_path("reopen");
    let snapshot;
    {
        let store = Store::open(&path).expect("open store");
        snapshot = store.create_snapshot(7, "9.9.9").expect("create snapshot");
        store
            .advance_snapshot(snapshot, SnapshotState::Extracting)
            .expect("advance");
    }

    // Reopening a database whose schema is already current must not try to
    // re-run migration 1 (which would fail on `CREATE TABLE snapshots`,
    // since the table already exists) and must not lose prior data.
    let store = Store::open(&path).expect("reopen store");
    assert_eq!(
        store.snapshot_state(snapshot).expect("state"),
        SnapshotState::Extracting
    );
    let meta = store.snapshot_meta(snapshot).expect("meta");
    assert_eq!(meta.schema_version, 7);
    assert_eq!(meta.tool_version, "9.9.9");
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
}

/// `Store::open` sets the durability pragmas documented on its own doc
/// comment (plan/codekb.md item 18, Phase C-1): WAL, foreign keys on,
/// `synchronous = NORMAL`, and a 5-second `busy_timeout`.
#[test]
fn open_sets_the_documented_durability_pragmas() {
    let (store, _path) = open_store("pragmas");
    let guard = store.lock().expect("lock connection");

    let journal_mode: String = guard
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .expect("read journal_mode");
    assert_eq!(journal_mode.to_ascii_uppercase(), "WAL");

    let foreign_keys: i64 = guard
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .expect("read foreign_keys");
    assert_eq!(foreign_keys, 1);

    let synchronous: i64 = guard
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .expect("read synchronous");
    // SQLite reports `synchronous` back as its numeric level: 1 == NORMAL.
    assert_eq!(synchronous, 1);

    let busy_timeout: i64 = guard
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .expect("read busy_timeout");
    assert_eq!(busy_timeout, 5000);
}

#[test]
fn newer_schema_version_is_rejected_without_downgrading() {
    let path = temp_db_path("newer-schema");
    {
        let store = Store::open(&path).expect("initial open");
        drop(store);
    }
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.pragma_update(None, "user_version", 999_i64)
            .expect("bump user_version");
    }

    let err = Store::open(&path).expect_err("opening a newer schema must fail");
    match err {
        StoreError::NewerSchema { found, supported } => {
            assert_eq!(found, 999);
            assert_eq!(supported, CURRENT_SCHEMA_VERSION);
        }
        other => panic!("expected NewerSchema, got {other:?}"),
    }

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, 999, "a rejected open must not modify user_version");
}

#[test]
fn snapshot_meta_reports_stored_schema_and_tool_version() {
    let (store, _path) = open_store("meta");
    let snapshot = store
        .create_snapshot(42, "codekb-0.3.1")
        .expect("create snapshot");

    let meta = store.snapshot_meta(snapshot).expect("snapshot meta");
    assert_eq!(meta.id, snapshot);
    assert_eq!(meta.state, SnapshotState::Creating);
    assert_eq!(meta.schema_version, 42);
    assert_eq!(meta.tool_version, "codekb-0.3.1");
    assert_eq!(meta.activated_at, None);
    assert!(!meta.created_at.is_empty());
}

#[test]
fn snapshot_state_of_unknown_id_errors() {
    let (store, _path) = open_store("not-found");
    let unknown = SnapshotId(999_999);
    let err = store
        .snapshot_state(unknown)
        .expect_err("unknown snapshot id must error");
    assert!(matches!(err, StoreError::SnapshotNotFound(id) if id == unknown));
}

// --- Phase 2: semantic fact storage (migration 2) ---

fn sample_span(file: u32, line: u32) -> SourceSpan {
    SourceSpan {
        file: FileId(file),
        start_line: line,
        start_col: 1,
        end_line: line,
        end_col: 10,
    }
}

fn sample_key(semantic_path: &str, fingerprint: u128) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: semantic_path.to_owned(),
        kind: SymbolKind::Function,
        signature_fingerprint: fingerprint,
    }
}

fn sample_evidence(id: u64, build_context: BuildContextId) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(sample_span(0, 10)),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

fn sample_symbol(
    id: u32,
    semantic_path: &str,
    fingerprint: u128,
    build_context: BuildContextId,
    evidence: u64,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: sample_key(semantic_path, fingerprint),
        language: Language::Cxx,
        kind: SymbolKind::Function,
        display_name: semantic_path.to_owned(),
        qualified_name: semantic_path.to_owned(),
        definition: Some(sample_span(0, 10)),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(evidence),
    }
}

/// Builds the fact batch the task spec asks the happy-path ingest test to
/// exercise: 2 evidence, 2 symbols, 2 relations, one exact call site with one
/// `Must` target, one `candidate_set` call site (completeness
/// `repository_local`) with two `May` targets, and one unresolved call site
/// carrying `ResolutionFailure::Other("weird")`.
///
/// Every family's ids are dense and `0`-based (`SymbolId(0)`/`SymbolId(1)`,
/// `CallSiteId(0..=2)`, `EvidenceId(0)`/`EvidenceId(1)`) -- required as of
/// the O-3 shard-sharing redesign's write-time density check (`plan/
/// codekb.md`: every shard's ids must be exactly `0..count`), and exactly
/// what a real extractor session already produces.
fn full_fact_batch(build_context: BuildContextId) -> FactBatch {
    let symbol_foo = sample_symbol(0, "app::foo", 0x1111, build_context, 0);
    let symbol_bar = sample_symbol(1, "app::bar", 0x2222, build_context, 1);

    let relation_contains = RelationFact {
        subject: SymbolId(0),
        kind: RelationKind::Contains,
        object: SymbolId(1),
        build_context,
        evidence: EvidenceId(0),
    };
    let relation_references = RelationFact {
        subject: SymbolId(1),
        kind: RelationKind::References,
        object: SymbolId(0),
        build_context,
        evidence: EvidenceId(1),
    };

    let call_site_exact = CallSiteFact {
        id: CallSiteId(0),
        caller: SymbolId(0),
        span: sample_span(0, 30),
        dispatch: DispatchKind::Direct,
        declared_target: Some(SymbolId(1)),
        receiver_type: None,
        resolution: Resolution::Exact,
        build_context,
        evidence: EvidenceId(0),
    };
    let call_target_exact = CallTargetFact {
        call_site: CallSiteId(0),
        target: SymbolId(1),
        modality: EdgeModality::Must,
        evidence: EvidenceId(0),
    };

    let call_site_candidate = CallSiteFact {
        id: CallSiteId(1),
        caller: SymbolId(1),
        span: sample_span(0, 40),
        dispatch: DispatchKind::RustTraitObject,
        declared_target: None,
        receiver_type: Some(TypeId(0)),
        resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
        build_context,
        evidence: EvidenceId(1),
    };
    let call_target_candidate_1 = CallTargetFact {
        call_site: CallSiteId(1),
        target: SymbolId(0),
        modality: EdgeModality::May,
        evidence: EvidenceId(1),
    };
    let call_target_candidate_2 = CallTargetFact {
        call_site: CallSiteId(1),
        target: SymbolId(1),
        modality: EdgeModality::May,
        evidence: EvidenceId(1),
    };

    let call_site_unresolved = CallSiteFact {
        id: CallSiteId(2),
        caller: SymbolId(0),
        span: sample_span(0, 50),
        dispatch: DispatchKind::Unknown,
        declared_target: None,
        receiver_type: None,
        resolution: Resolution::Unresolved(ResolutionFailure::Other("weird".to_owned())),
        build_context,
        evidence: EvidenceId(0),
    };

    FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: vec![codekb_schema::TypeFact {
            id: TypeId(0),
            name: "app::Base".to_owned(),
            symbol: Some(SymbolId(0)),
        }],
        symbols: vec![symbol_foo, symbol_bar],
        relations: vec![relation_contains, relation_references],
        call_sites: vec![call_site_exact, call_site_candidate, call_site_unresolved],
        call_targets: vec![
            call_target_exact,
            call_target_candidate_1,
            call_target_candidate_2,
        ],
        evidence: vec![
            sample_evidence(0, build_context),
            sample_evidence(1, build_context),
        ],
    }
}

/// Ingests `batch` into `snapshot` via [`Store::ingest_batch`] with a fixed
/// `("test-extractor", Some(1))` version pair -- the exact version values
/// never matter to any test in this module, only that a `shards` row gets
/// written with *some* well-formed pair.
fn ingest(
    store: &Store,
    snapshot: SnapshotId,
    batch: &FactBatch,
) -> Result<IngestStats, StoreError> {
    store.ingest_batch(snapshot, batch, "test-extractor", Some(1))
}

#[test]
fn ingest_batch_round_trips_the_full_fact_set() {
    let (store, _path) = open_store("ingest-round-trip");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);

    let stats = ingest(&store, snapshot, &batch).expect("ingest batch");
    assert_eq!(
        stats,
        IngestStats {
            files: 1,
            types: 1,
            symbols: 2,
            relations: 2,
            call_sites: 3,
            call_targets: 3,
            evidence: 2,
        }
    );

    let counts = store.fact_counts(snapshot).expect("fact counts");
    assert_eq!(
        counts,
        FactCounts {
            files: 1,
            types: 1,
            symbols: 2,
            relations: 2,
            call_sites: 3,
            call_targets: 3,
            evidence: 2,
        }
    );

    assert_eq!(
        store
            .symbol_by_qualified_name(snapshot, "app::foo")
            .expect("lookup foo"),
        vec![batch.symbols[0].clone()]
    );
    assert_eq!(
        store
            .symbol_by_qualified_name(snapshot, "app::bar")
            .expect("lookup bar"),
        vec![batch.symbols[1].clone()]
    );
    assert_eq!(
        store
            .symbol_by_qualified_name(snapshot, "app::missing")
            .expect("lookup missing"),
        Vec::new()
    );

    assert_eq!(
        store
            .relations_of(snapshot, SymbolId(0))
            .expect("relations of foo"),
        vec![batch.relations[0]]
    );
    assert_eq!(
        store
            .relations_of(snapshot, SymbolId(1))
            .expect("relations of bar"),
        vec![batch.relations[1]]
    );

    assert_eq!(
        store
            .call_sites_by_caller(snapshot, SymbolId(0))
            .expect("call sites of foo"),
        vec![batch.call_sites[0].clone(), batch.call_sites[2].clone()]
    );
    assert_eq!(
        store
            .call_sites_by_caller(snapshot, SymbolId(1))
            .expect("call sites of bar"),
        vec![batch.call_sites[1].clone()]
    );

    assert_eq!(
        store
            .call_targets_of(snapshot, CallSiteId(0))
            .expect("targets of exact call site"),
        vec![batch.call_targets[0]]
    );
    assert_eq!(
        store
            .call_targets_of(snapshot, CallSiteId(1))
            .expect("targets of candidate call site"),
        vec![batch.call_targets[1], batch.call_targets[2]]
    );
    assert_eq!(
        store
            .call_targets_of(snapshot, CallSiteId(2))
            .expect("targets of unresolved call site"),
        Vec::new()
    );
}

/// [`Store::relations_between`] (plan/codekb.md item 32: `codekb-query`'s
/// explain-step rendering needs one relation's evidence for exactly one
/// `(subject, object)` pair, without indexing every relation's evidence
/// eagerly) must find the relation between two symbols and its evidence's
/// build context and source span, and must return an empty `Vec` -- never an
/// error -- for a pair with no relation between them or an unknown symbol.
#[test]
fn relations_between_finds_the_relation_and_its_evidence_span() {
    let (store, _path) = open_store("relations-between");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch");

    // `bar`(1) --references--> `foo`(0), evidence 1 (`sample_evidence`'s
    // fixed span, `sample_span(0, 10)`).
    assert_eq!(
        store
            .relations_between(snapshot, SymbolId(1), SymbolId(0))
            .expect("relations between bar and foo"),
        vec![(
            RelationKind::References,
            build_context,
            Some(sample_span(0, 10))
        )]
    );
    // `foo`(0) --contains--> `bar`(1), evidence 0 (the same fixed span).
    assert_eq!(
        store
            .relations_between(snapshot, SymbolId(0), SymbolId(1))
            .expect("relations between foo and bar"),
        vec![(
            RelationKind::Contains,
            build_context,
            Some(sample_span(0, 10))
        )]
    );

    // No relation the other way around `references`' own direction.
    assert_eq!(
        store
            .relations_between(snapshot, SymbolId(0), SymbolId(0))
            .expect("relations between foo and itself"),
        Vec::new()
    );
    // An unknown symbol resolves to no shard at all.
    assert_eq!(
        store
            .relations_between(snapshot, SymbolId(99), SymbolId(0))
            .expect("relations between an unknown symbol and foo"),
        Vec::new()
    );
}

/// Two symbols that resolve to different shards can never have a relation
/// between them (relation rows are always shard-local), so
/// [`Store::relations_between`] must report an empty `Vec` rather than
/// mixing up the two shards' local id spaces.
#[test]
fn relations_between_is_empty_across_shards() {
    let (store, _path) = open_store("relations-between-cross-shard");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
        .expect("intern build context b");

    ingest(&store, snapshot, &full_fact_batch(build_context_a)).expect("ingest first batch");
    ingest(&store, snapshot, &full_fact_batch(build_context_b)).expect("ingest second batch");

    let symbols = store.all_symbols(snapshot).expect("all symbols");
    let mut foo_ids: Vec<SymbolId> = symbols
        .iter()
        .filter(|s| s.qualified_name == "app::foo")
        .map(|s| s.id)
        .collect();
    foo_ids.sort_unstable();
    assert_eq!(foo_ids.len(), 2, "one `foo` per shard");

    assert_eq!(
        store
            .relations_between(snapshot, foo_ids[0], foo_ids[1])
            .expect("relations between two different shards' foo symbols"),
        Vec::new()
    );
}

/// Regression test for the id-collision hazard the O-3 shard-sharing
/// redesign's virtual-id offsetting exists to prevent: two extractor
/// sessions (mirroring, for example, a Rust package's `lib` and `bin`
/// targets, or two C++ translation units) that each start their own id
/// counters at zero must both survive ingestion into the same snapshot as
/// two separate shards, with every cross-reference (relation subject/
/// object, call site `caller`/`declared_target`, call target `call_site`/
/// `target`) still pointing at the right fact once each shard's virtual ids
/// are synthesized.
#[test]
fn ingesting_two_shards_into_one_snapshot_never_collides() {
    let (store, _path) = open_store("two-shards-no-collision");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
        .expect("intern build context b");

    // Both sessions independently allocate the same raw ids, exactly like
    // two real extractor invocations would -- this is the collision the
    // test regresses against.
    assert_eq!(
        full_fact_batch(build_context_a).symbols[0].id,
        full_fact_batch(build_context_b).symbols[0].id
    );

    let first = full_fact_batch(build_context_a);
    ingest(&store, snapshot, &first).expect("ingest first batch");
    let second = full_fact_batch(build_context_b);
    ingest(&store, snapshot, &second).expect("ingest second batch");

    let counts = store.fact_counts(snapshot).expect("fact counts");
    assert_eq!(counts.symbols, 4);
    assert_eq!(counts.relations, 4);
    assert_eq!(counts.call_sites, 6);
    assert_eq!(counts.call_targets, 6);
    assert_eq!(counts.evidence, 4);

    let symbols = store.all_symbols(snapshot).expect("all symbols");
    assert_eq!(symbols.len(), 4);
    // Each shard's own raw id 0 must have been synthesized into a distinct
    // virtual id -- the collision this test regresses against.
    let symbol_ids: std::collections::HashSet<_> = symbols.iter().map(|s| s.id).collect();
    assert_eq!(symbol_ids.len(), 4, "no two symbols share a virtual id");

    // Every relation's subject and object must resolve to a symbol that was
    // actually ingested -- proof the virtual-id translation is not merely
    // unique but internally consistent.
    let relations = store.all_relations(snapshot).expect("all relations");
    assert_eq!(relations.len(), 4);
    for relation in &relations {
        assert!(symbol_ids.contains(&relation.subject));
        assert!(symbol_ids.contains(&relation.object));
    }

    let call_sites = store.all_call_sites(snapshot).expect("all call sites");
    assert_eq!(call_sites.len(), 6);
    let call_site_ids: std::collections::HashSet<_> = call_sites.iter().map(|c| c.id).collect();
    assert_eq!(
        call_site_ids.len(),
        6,
        "no two call sites share a virtual id"
    );
    for call_site in &call_sites {
        assert!(symbol_ids.contains(&call_site.caller));
        if let Some(declared) = call_site.declared_target {
            assert!(symbol_ids.contains(&declared));
        }
    }

    let call_targets = store.all_call_targets(snapshot).expect("all call targets");
    assert_eq!(call_targets.len(), 6);
    for target in &call_targets {
        assert!(call_site_ids.contains(&target.call_site));
        assert!(symbol_ids.contains(&target.target));
    }

    assert_eq!(store.all_evidence(snapshot).expect("all evidence").len(), 4);

    // Both sessions declared a symbol named "app::foo"; per-name lookup must
    // see both, and the second session's own call sites must be reachable
    // by its own (virtual-id) caller, not the first session's.
    assert_eq!(
        store
            .symbol_by_qualified_name(snapshot, "app::foo")
            .expect("lookup foo")
            .len(),
        2
    );
    let second_foo_virtual_id = store
        .all_symbols(snapshot)
        .expect("all symbols")
        .into_iter()
        .find(|symbol| {
            symbol.build_context == build_context_b && symbol.qualified_name == "app::foo"
        })
        .expect("second batch's foo")
        .id;
    assert_eq!(
        store
            .call_sites_by_caller(snapshot, second_foo_virtual_id)
            .expect("call sites of second batch's foo")
            .len(),
        2
    );
}

/// [`Store::session_placements`]'s no-join projection must report exactly
/// the same `(build_context, visibility, definition)` triple
/// [`Store::all_symbols`]'s full read does, for every symbol, in the same
/// virtual-id order -- proving the projection's independent `SELECT` (no
/// `stable_keys`/`strings` joins, see `facts.rs`'s `SessionPlacement` doc
/// comment) is not silently dropping or misaligning a column. Ingests two
/// shards (two build contexts) so the comparison exercises a nonzero
/// second-shard offset, not just the trivial zero-offset case, and mixes
/// visibility and a symbol with no recorded definition so a hardcoded or
/// swapped field would be caught rather than passing vacuously.
#[test]
fn session_placements_matches_all_symbols_projection_across_shards() {
    let (store, _path) = open_store("session-placements-projection");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Rust, "hash-b", "{}")
        .expect("intern build context b");

    let file0 = FileId(0);
    let mut public_defined = sample_symbol(0, "app::pub_fn", 0x10, build_context_a, 0);
    public_defined.visibility = Visibility::Public;
    let mut private_undefined = sample_symbol(1, "app::priv_fn", 0x11, build_context_a, 1);
    private_undefined.visibility = Visibility::Private;
    private_undefined.definition = None;
    let batch_a = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/a.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![public_defined, private_undefined],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, build_context_a),
            sample_evidence(1, build_context_a),
        ],
    };
    ingest(&store, snapshot, &batch_a).expect("ingest shard a");

    let mut crate_visible = sample_symbol(0, "app::crate_fn", 0x20, build_context_b, 0);
    crate_visible.visibility = Visibility::Crate;
    let batch_b = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/b.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![crate_visible],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context_b)],
    };
    ingest(&store, snapshot, &batch_b).expect("ingest shard b");

    let all_symbols = store.all_symbols(snapshot).expect("all symbols");
    let placements = store
        .session_placements(snapshot)
        .expect("session placements");

    assert_eq!(all_symbols.len(), 3);
    assert_eq!(placements.len(), all_symbols.len());
    for (symbol, placement) in all_symbols.iter().zip(placements.iter()) {
        assert_eq!(
            placement.id, symbol.id,
            "both readers must agree on virtual-id order"
        );
        assert_eq!(placement.build_context, symbol.build_context);
        assert_eq!(placement.visibility, symbol.visibility);
        assert_eq!(placement.definition, symbol.definition);
    }

    // Sanity: the mix above must actually exercise more than one visibility
    // and both `Some`/`None` definitions, or the equality checks above would
    // pass vacuously.
    let visibilities: std::collections::HashSet<_> = placements
        .iter()
        .map(|placement| placement.visibility)
        .collect();
    assert!(visibilities.len() > 1, "fixture must mix visibilities");
    assert!(
        placements
            .iter()
            .any(|placement| placement.definition.is_none())
    );
    assert!(
        placements
            .iter()
            .any(|placement| placement.definition.is_some())
    );
}

/// [`Store::validation_symbols`]'s no-join projection must report exactly
/// the same `(build_context, definition, evidence, language)` quadruple
/// [`Store::all_symbols`]'s full read does, for every symbol, in the same
/// virtual-id order -- the same proof [`session_placements_matches_all_symbols_projection_across_shards`]
/// runs for [`Store::session_placements`], applied to `codekb-validate`'s own
/// projection instead (see `facts.rs`'s `ValidationSymbol` doc comment).
/// Ingests two shards (two build contexts, two languages) so the comparison
/// exercises a nonzero second-shard offset and mixes a symbol with no
/// recorded definition, so a hardcoded or swapped field would be caught
/// rather than passing vacuously.
#[test]
fn validation_symbols_matches_all_symbols_projection_across_shards() {
    let (store, _path) = open_store("validation-symbols-projection");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Rust, "hash-b", "{}")
        .expect("intern build context b");

    let file0 = FileId(0);
    let defined = sample_symbol(0, "app::pub_fn", 0x10, build_context_a, 0);
    let mut undefined = sample_symbol(1, "app::priv_fn", 0x11, build_context_a, 1);
    undefined.definition = None;
    let batch_a = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/a.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![defined, undefined],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, build_context_a),
            sample_evidence(1, build_context_a),
        ],
    };
    ingest(&store, snapshot, &batch_a).expect("ingest shard a");

    let mut rust_symbol = sample_symbol(0, "app::rust_fn", 0x20, build_context_b, 0);
    rust_symbol.language = Language::Rust;
    let batch_b = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/b.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![rust_symbol],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context_b)],
    };
    ingest(&store, snapshot, &batch_b).expect("ingest shard b");

    let all_symbols = store.all_symbols(snapshot).expect("all symbols");
    let validation_symbols = store
        .validation_symbols(snapshot)
        .expect("validation symbols");

    assert_eq!(all_symbols.len(), 3);
    assert_eq!(validation_symbols.len(), all_symbols.len());
    for (symbol, projected) in all_symbols.iter().zip(validation_symbols.iter()) {
        assert_eq!(
            projected.id, symbol.id,
            "both readers must agree on virtual-id order"
        );
        assert_eq!(projected.build_context, symbol.build_context);
        assert_eq!(projected.definition, symbol.definition);
        assert_eq!(projected.evidence, symbol.evidence);
        assert_eq!(projected.language, symbol.language);
    }

    // Sanity: the mix above must actually exercise both languages and both
    // `Some`/`None` definitions, or the equality checks above would pass
    // vacuously.
    let languages: std::collections::HashSet<_> = validation_symbols
        .iter()
        .map(|symbol| symbol.language)
        .collect();
    assert!(languages.len() > 1, "fixture must mix languages");
    assert!(
        validation_symbols
            .iter()
            .any(|symbol| symbol.definition.is_none())
    );
    assert!(
        validation_symbols
            .iter()
            .any(|symbol| symbol.definition.is_some())
    );
}

/// [`Store::validation_evidence`]'s no-join projection must report exactly
/// the same `(source_span, expansion_span, build_context)` triple
/// [`Store::all_evidence`]'s full read does, for every evidence record, in
/// the same virtual-id order (see `facts.rs`'s `ValidationEvidence` doc
/// comment). Ingests two shards and mixes a record with an expansion span
/// against one without, so a hardcoded or swapped column would be caught
/// rather than passing vacuously.
#[test]
fn validation_evidence_matches_all_evidence_projection_across_shards() {
    let (store, _path) = open_store("validation-evidence-projection");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Rust, "hash-b", "{}")
        .expect("intern build context b");

    let file0 = FileId(0);
    let mut expanded = sample_evidence(0, build_context_a);
    expanded.expansion_span = Some(sample_span(0, 20));
    let mut no_source_span = sample_evidence(1, build_context_a);
    no_source_span.source_span = None;
    let batch_a = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/a.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(0, "app::a", 0x10, build_context_a, 0),
            sample_symbol(1, "app::b", 0x11, build_context_a, 1),
        ],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![expanded, no_source_span],
    };
    ingest(&store, snapshot, &batch_a).expect("ingest shard a");

    let batch_b = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: file0,
            relative_path: "src/b.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![sample_symbol(0, "app::c", 0x20, build_context_b, 0)],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context_b)],
    };
    ingest(&store, snapshot, &batch_b).expect("ingest shard b");

    let all_evidence = store.all_evidence(snapshot).expect("all evidence");
    let validation_evidence = store
        .validation_evidence(snapshot)
        .expect("validation evidence");

    assert_eq!(all_evidence.len(), 3);
    assert_eq!(validation_evidence.len(), all_evidence.len());
    for (record, projected) in all_evidence.iter().zip(validation_evidence.iter()) {
        assert_eq!(
            projected.id, record.id,
            "both readers must agree on virtual-id order"
        );
        assert_eq!(projected.source_span, record.source_span);
        assert_eq!(projected.expansion_span, record.expansion_span);
        assert_eq!(projected.build_context, record.build_context);
    }

    // Sanity: the mix above must actually exercise both `Some`/`None`
    // expansion spans and both `Some`/`None` source spans, or the equality
    // checks above would pass vacuously.
    assert!(
        validation_evidence
            .iter()
            .any(|record| record.expansion_span.is_some())
    );
    assert!(
        validation_evidence
            .iter()
            .any(|record| record.expansion_span.is_none())
    );
    assert!(
        validation_evidence
            .iter()
            .any(|record| record.source_span.is_none())
    );
    assert!(
        validation_evidence
            .iter()
            .any(|record| record.source_span.is_some())
    );
}

/// A single [`FactBatch`]/[`Store::ingest_batch`] call spanning *two* build
/// contexts at once (as opposed to two separate `ingest_batch` calls, which
/// every other multi-shard test in this module uses): `group_by_build_context`
/// partitions it into per-context shards, and -- since more than one group
/// exists -- `prepare_shards` takes its `referenced_file_ids`/
/// `referenced_type_ids` + `resolve_files`/`resolve_types` path instead of
/// the single-group identity shortcut, renumbering each shard's own
/// referenced files/types into a compact, shard-local id space carved out of
/// the batch-wide raw id pool. This path had no test coverage at all before
/// this test: every other ingest test uses one build context per batch.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one fixture batch plus its round-trip assertions for both shards"
)]
fn ingest_batch_spanning_two_build_contexts_resolves_each_shards_own_files_and_types() {
    let (store, _path) = open_store("multi-context-single-batch");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Rust, "hash-multi-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Rust, "hash-multi-b", "{}")
        .expect("intern build context b");

    // Batch-wide raw file/type id pool: context A references file 0 and
    // type 0 only, context B references file 1 only -- disjoint raw ids, as
    // a real multi-TU/multi-crate-instance session would assign.
    let files = vec![
        codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "crate_a/lib.rs".to_owned(),
        },
        codekb_schema::FileFact {
            id: FileId(1),
            relative_path: "crate_b/lib.rs".to_owned(),
        },
    ];
    let types = vec![codekb_schema::TypeFact {
        id: TypeId(0),
        name: "crate_a::Trait".to_owned(),
        symbol: None,
    }];

    let symbol_a = SymbolFact {
        id: SymbolId(0),
        stable_key: sample_key("crate_a::Foo", 0xA00),
        language: Language::Rust,
        kind: SymbolKind::Function,
        display_name: "crate_a::Foo".to_owned(),
        qualified_name: "crate_a::Foo".to_owned(),
        definition: Some(sample_span(0, 1)),
        build_context: build_context_a,
        visibility: Visibility::Public,
        evidence: EvidenceId(0),
    };
    let evidence_a = Evidence {
        id: EvidenceId(0),
        source_span: Some(sample_span(0, 1)),
        expansion_span: None,
        origin: FactOrigin::RustAnalyzer,
        extractor_version: "1.0.0".to_owned(),
        build_context: build_context_a,
        semantic_authority: SemanticAuthority::CompilerResolved,
    };
    let call_site_a = CallSiteFact {
        id: CallSiteId(0),
        caller: symbol_a.id,
        span: sample_span(0, 2),
        dispatch: DispatchKind::RustTraitObject,
        declared_target: None,
        receiver_type: Some(TypeId(0)),
        resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
        build_context: build_context_a,
        evidence: EvidenceId(0),
    };

    let symbol_b = SymbolFact {
        id: SymbolId(0),
        stable_key: sample_key("crate_b::Bar", 0xB00),
        language: Language::Rust,
        kind: SymbolKind::Function,
        display_name: "crate_b::Bar".to_owned(),
        qualified_name: "crate_b::Bar".to_owned(),
        definition: Some(sample_span(1, 1)),
        build_context: build_context_b,
        visibility: Visibility::Public,
        evidence: EvidenceId(0),
    };
    let evidence_b = Evidence {
        id: EvidenceId(0),
        source_span: Some(sample_span(1, 1)),
        expansion_span: None,
        origin: FactOrigin::RustAnalyzer,
        extractor_version: "1.0.0".to_owned(),
        build_context: build_context_b,
        semantic_authority: SemanticAuthority::CompilerResolved,
    };

    let batch = FactBatch {
        files,
        types,
        symbols: vec![symbol_a, symbol_b],
        relations: Vec::new(),
        call_sites: vec![call_site_a],
        call_targets: Vec::new(),
        evidence: vec![evidence_a, evidence_b],
    };

    let stats = ingest(&store, snapshot, &batch).expect("ingest a two-context batch in one call");
    assert_eq!(stats.symbols, 2);
    assert_eq!(stats.evidence, 2);
    assert_eq!(stats.call_sites, 1);

    let symbols = store.all_symbols(snapshot).expect("all symbols");
    assert_eq!(symbols.len(), 2);
    let foo = symbols
        .iter()
        .find(|s| s.qualified_name == "crate_a::Foo")
        .expect("crate_a::Foo present");
    let bar = symbols
        .iter()
        .find(|s| s.qualified_name == "crate_b::Bar")
        .expect("crate_b::Bar present");
    assert_eq!(foo.build_context, build_context_a);
    assert_eq!(bar.build_context, build_context_b);

    // Each symbol's definition must resolve to *its own* context's file --
    // proof that the shard-local file renumbering did not cross-wire context
    // A's file 0 with context B's file 1 (the exact bug a naive shared
    // renumbering, or an off-by-one in `resolve_files`, would produce).
    let foo_def_file = foo.definition.as_ref().expect("foo has a definition").file;
    let bar_def_file = bar.definition.as_ref().expect("bar has a definition").file;
    assert_ne!(
        foo_def_file, bar_def_file,
        "each shard's file must resolve independently, not collide"
    );
    let fact_files = store.fact_files(snapshot).expect("all fact files");
    let foo_file_path = fact_files
        .iter()
        .find(|file| file.id == foo_def_file)
        .map(|file| file.relative_path.as_str())
        .expect("foo's file recorded");
    let bar_file_path = fact_files
        .iter()
        .find(|file| file.id == bar_def_file)
        .map(|file| file.relative_path.as_str())
        .expect("bar's file recorded");
    assert_eq!(foo_file_path, "crate_a/lib.rs");
    assert_eq!(bar_file_path, "crate_b/lib.rs");

    // Context A's call site must still resolve its `receiver_type` to the
    // one type context A declared (`resolve_types`'s multi-group path).
    let call_sites = store.all_call_sites(snapshot).expect("all call sites");
    assert_eq!(call_sites.len(), 1);
    let call_site = call_sites.first().expect("exactly one call site");
    assert!(call_site.receiver_type.is_some());
    assert_eq!(call_site.caller, foo.id);
}

/// Registration offset assignment matches `MAX(offset + count)` semantics
/// (`plan/codekb.md`'s O-3 shard-sharing redesign) across a mix of
/// freshly-ingested and reused shards, in call order: the second shard
/// registered into a snapshot -- whether via [`Store::ingest_batch`] or
/// [`Store::reuse_session`] -- must land immediately past whatever the
/// first shard already occupies, for every fact family.
#[test]
fn registration_offsets_advance_by_max_plus_count_across_mixed_reuse_and_ingest() {
    let (store, _path) = open_store("registration-offsets-mixed");

    // A one-shard "previous generation" snapshot, to reuse from.
    let prev = store.create_snapshot(1, "t").expect("create prev");
    let prev_context = store
        .intern_build_context(prev, Language::Cxx, "hash-reused", "{}")
        .expect("intern prev context");
    let reused_batch = full_fact_batch(prev_context);
    ingest(&store, prev, &reused_batch).expect("ingest prev batch");

    // New snapshot: register the reused shard FIRST, then ingest a second,
    // freshly-extracted shard -- call order is registration order.
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let reused_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-reused", "{}")
        .expect("intern reused context");
    store
        .reuse_session(prev, prev_context, snapshot, reused_context)
        .expect("reuse_session");

    let fresh_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-fresh", "{}")
        .expect("intern fresh context");
    let fresh_batch = full_fact_batch(fresh_context);
    ingest(&store, snapshot, &fresh_batch).expect("ingest fresh batch");

    // The reused shard (registered first) keeps offset 0: its virtual ids
    // equal its own raw ids exactly.
    let reused_symbol = store
        .symbol_by_qualified_name(snapshot, "app::foo")
        .expect("lookup foo")
        .into_iter()
        .find(|symbol| symbol.build_context == reused_context)
        .expect("reused foo");
    assert_eq!(reused_symbol.id, SymbolId(0));

    // The freshly-ingested shard (registered second) must land immediately
    // past the reused shard's own counts for every family: 2 symbols, 3
    // call sites, 2 evidence records, 1 file, 1 type.
    let fresh_symbol = store
        .symbol_by_qualified_name(snapshot, "app::foo")
        .expect("lookup foo")
        .into_iter()
        .find(|symbol| symbol.build_context == fresh_context)
        .expect("fresh foo");
    assert_eq!(fresh_symbol.id, SymbolId(2));

    let fresh_call_sites = store
        .call_sites_by_caller(snapshot, fresh_symbol.id)
        .expect("fresh call sites");
    let min_call_site_id = fresh_call_sites
        .iter()
        .map(|call_site| call_site.id.0)
        .min()
        .expect("fresh batch has call sites");
    assert_eq!(
        min_call_site_id, 3,
        "call_site_offset must equal the reused shard's call_site_count"
    );

    let fresh_files = store.fact_files(snapshot).expect("fact_files");
    assert!(
        fresh_files.iter().any(|file| file.id == FileId(1)),
        "fact_file_offset must equal the reused shard's fact_file_count: {fresh_files:?}"
    );
}

/// A shard whose symbol ids are not exactly `0..count` (here, `{0, 2}` --
/// missing `1`) must be rejected as [`StoreError::NonDenseShard`], and the
/// whole batch (including its otherwise-valid facts) must not be committed.
#[test]
fn non_dense_symbol_ids_are_rejected() {
    let (store, _path) = open_store("non-dense-symbols");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/a.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            sample_symbol(0, "app::a", 0x1, build_context, 0),
            // Skips id 1: `{0, 2}` has `max + 1 == 3 != count (2)`.
            sample_symbol(2, "app::b", 0x2, build_context, 0),
        ],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context)],
    };

    let err = ingest(&store, snapshot, &batch).expect_err("non-dense symbol ids must be rejected");
    assert!(matches!(
        err,
        StoreError::NonDenseShard {
            snapshot: s,
            build_context: bc,
            family: "symbols",
        } if s == snapshot && bc == build_context
    ));
    assert_eq!(
        store.fact_counts(snapshot).expect("fact counts"),
        FactCounts::default(),
        "a rejected batch must not commit any of its facts"
    );
}

/// A [`codekb_schema::TypeFact`] whose `symbol` points outside its shard's
/// own dense symbol range must be rejected as
/// [`StoreError::OutOfRangeReference`] -- the O-3 shard-sharing redesign's
/// replacement for `copy_shard`'s old behavior of silently narrowing such a
/// reference to `None`.
#[test]
fn out_of_range_fact_type_symbol_is_rejected() {
    let (store, _path) = open_store("out-of-range-type-symbol");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let symbol = sample_symbol(0, "app::a", 0x1, build_context, 0);
    let call_site = CallSiteFact {
        id: CallSiteId(0),
        caller: SymbolId(0),
        span: sample_span(0, 10),
        dispatch: DispatchKind::CxxVirtual,
        declared_target: None,
        receiver_type: Some(TypeId(0)),
        resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
        build_context,
        evidence: EvidenceId(0),
    };
    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/a.rs".to_owned(),
        }],
        // This shard has exactly one symbol (id 0); a type claiming id 99
        // as its interning symbol is out of range for it.
        types: vec![codekb_schema::TypeFact {
            id: TypeId(0),
            name: "app::Receiver".to_owned(),
            symbol: Some(SymbolId(99)),
        }],
        symbols: vec![symbol],
        relations: Vec::new(),
        call_sites: vec![call_site],
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context)],
    };

    let err = ingest(&store, snapshot, &batch)
        .expect_err("an out-of-range fact_types.symbol_id must be rejected");
    assert!(matches!(
        err,
        StoreError::OutOfRangeReference {
            snapshot: s,
            build_context: bc,
            family: "fact_types",
            field: "symbol_id",
        } if s == snapshot && bc == build_context
    ));
}

/// Builds a minimal, internally-consistent one-symbol shard batch: symbol 0
/// (defined in file 0, evidence 0), evidence 0 (spans file 0), file 0, type
/// 0 (unowned), one self-relation, one call site referencing every family
/// exactly once, and one call target -- so each of the fields
/// [`validate_shard`]'s cross-reference pass checks can be corrupted one at
/// a time by a caller without disturbing every other check.
fn minimal_valid_shard_batch(build_context: BuildContextId) -> FactBatch {
    let symbol = sample_symbol(0, "app::a", 0x1, build_context, 0);
    let relation = RelationFact {
        subject: SymbolId(0),
        kind: RelationKind::Contains,
        object: SymbolId(0),
        build_context,
        evidence: EvidenceId(0),
    };
    let call_site = CallSiteFact {
        id: CallSiteId(0),
        caller: SymbolId(0),
        span: sample_span(0, 10),
        dispatch: DispatchKind::CxxVirtual,
        declared_target: Some(SymbolId(0)),
        receiver_type: Some(TypeId(0)),
        resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
        build_context,
        evidence: EvidenceId(0),
    };
    let call_target = CallTargetFact {
        call_site: CallSiteId(0),
        target: SymbolId(0),
        modality: EdgeModality::May,
        evidence: EvidenceId(0),
    };
    FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/a.rs".to_owned(),
        }],
        types: vec![codekb_schema::TypeFact {
            id: TypeId(0),
            name: "app::Receiver".to_owned(),
            symbol: None,
        }],
        symbols: vec![symbol],
        relations: vec![relation],
        call_sites: vec![call_site],
        call_targets: vec![call_target],
        evidence: vec![sample_evidence(0, build_context)],
    }
}

/// [`validate_shard`]'s intra-shard cross-reference pass rejects an
/// out-of-range id in every family/field it checks, not merely the one
/// `fact_types.symbol_id` case the test above happens to cover. Table-driven
/// over [`minimal_valid_shard_batch`]: each case corrupts exactly one
/// reference to id 99 (never in range for a one-symbol/one-file/one-type/
/// one-evidence/one-call-site shard) and expects the matching
/// `(family, field)` pair, proving `codekb-store` rejects malformed
/// extractor output at every one of these boundaries instead of writing a
/// dangling reference into the database.
/// `(family, field, corruption)` -- one [`validate_shard_rejects_an_out_of_range_reference_in_every_checked_field`]
/// table row.
type ShardCorruptionCase = (&'static str, &'static str, fn(&mut FactBatch));

#[test]
fn validate_shard_rejects_an_out_of_range_reference_in_every_checked_field() {
    let cases: Vec<ShardCorruptionCase> = vec![
        ("symbols", "def_file", |batch| {
            if let Some(symbol) = batch.symbols.first_mut()
                && let Some(definition) = symbol.definition.as_mut()
            {
                definition.file = FileId(99);
            }
        }),
        ("symbols", "evidence", |batch| {
            if let Some(symbol) = batch.symbols.first_mut() {
                symbol.evidence = EvidenceId(99);
            }
        }),
        ("relations", "subject/object", |batch| {
            if let Some(relation) = batch.relations.first_mut() {
                relation.subject = SymbolId(99);
            }
        }),
        ("call_sites", "caller", |batch| {
            if let Some(call_site) = batch.call_sites.first_mut() {
                call_site.caller = SymbolId(99);
            }
        }),
        ("call_sites", "declared_target", |batch| {
            if let Some(call_site) = batch.call_sites.first_mut() {
                call_site.declared_target = Some(SymbolId(99));
            }
        }),
        ("call_sites", "span_file", |batch| {
            if let Some(call_site) = batch.call_sites.first_mut() {
                call_site.span.file = FileId(99);
            }
        }),
        ("call_sites", "receiver_type", |batch| {
            if let Some(call_site) = batch.call_sites.first_mut() {
                call_site.receiver_type = Some(TypeId(99));
            }
        }),
        ("evidence", "source_file", |batch| {
            if let Some(evidence) = batch.evidence.first_mut()
                && let Some(span) = evidence.source_span.as_mut()
            {
                span.file = FileId(99);
            }
        }),
        ("call_targets", "target", |batch| {
            if let Some(call_target) = batch.call_targets.first_mut() {
                call_target.target = SymbolId(99);
            }
        }),
        ("call_targets", "evidence", |batch| {
            if let Some(call_target) = batch.call_targets.first_mut() {
                call_target.evidence = EvidenceId(99);
            }
        }),
    ];

    for (family, field, corrupt) in cases {
        let tag = format!("validate-shard-{family}-{field}").replace('/', "-");
        let (store, _path) = open_store(&tag);
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let build_context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern build context");
        let mut batch = minimal_valid_shard_batch(build_context);
        corrupt(&mut batch);

        let err = ingest(&store, snapshot, &batch).unwrap_err();
        match err {
            StoreError::OutOfRangeReference {
                snapshot: s,
                build_context: bc,
                family: got_family,
                field: got_field,
            } => {
                assert_eq!(s, snapshot, "case {family}.{field}: wrong snapshot");
                assert_eq!(
                    bc, build_context,
                    "case {family}.{field}: wrong build context"
                );
                assert_eq!(got_family, family, "case {family}.{field}: wrong family");
                assert_eq!(got_field, field, "case {family}.{field}: wrong field");
            }
            other => panic!("case {family}.{field}: expected OutOfRangeReference, got {other:?}"),
        }
    }
}

/// The narrow readers ([`Store::call_sites_by_caller`], [`Store::
/// relations_of`], [`Store::call_targets_of`]) must translate a virtual-id
/// query back to the same facts [`Store::shard_batch`]'s verbatim,
/// untranslated read of the same shard reports, once the shard's own
/// offset is added back on -- proving the readers' `+ offset`/locate-shard
/// arithmetic round-trips against the store's own oracle. Ingesting a
/// second, unrelated shard first gives the shard under test a nonzero
/// offset, so this is not a vacuous check at offset zero.
#[test]
fn narrow_readers_round_trip_against_the_shard_batch_oracle() {
    let (store, _path) = open_store("narrow-readers-round-trip");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");

    let leading_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-leading", "{}")
        .expect("intern leading context");
    ingest(&store, snapshot, &full_fact_batch(leading_context)).expect("ingest leading batch");

    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-under-test", "{}")
        .expect("intern build context under test");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch under test");

    let raw = store
        .shard_batch(snapshot, build_context)
        .expect("shard_batch oracle");
    assert_eq!(raw, batch, "shard_batch must read the shard back verbatim");

    // Every virtual id this shard's own facts carry must be offset by the
    // same nonzero amount (the leading shard's own family counts).
    let all_symbols = store.all_symbols(snapshot).expect("all_symbols");
    let this_shard_symbols: Vec<_> = all_symbols
        .iter()
        .filter(|symbol| symbol.build_context == build_context)
        .collect();
    assert_eq!(this_shard_symbols.len(), raw.symbols.len());
    let symbol_offset = this_shard_symbols
        .iter()
        .map(|symbol| symbol.id.0)
        .min()
        .expect("shard has symbols")
        - raw
            .symbols
            .iter()
            .map(|symbol| symbol.id.0)
            .min()
            .expect("raw has symbols");
    assert_ne!(
        symbol_offset, 0,
        "the shard under test must have a nonzero offset"
    );

    for raw_symbol in &raw.symbols {
        let virtual_id = SymbolId(raw_symbol.id.0 + symbol_offset);
        let via_relations = store
            .relations_of(snapshot, virtual_id)
            .expect("relations_of");
        let expected_relations: Vec<_> = raw
            .relations
            .iter()
            .filter(|relation| relation.subject == raw_symbol.id)
            .collect();
        assert_eq!(via_relations.len(), expected_relations.len());

        let via_call_sites = store
            .call_sites_by_caller(snapshot, virtual_id)
            .expect("call_sites_by_caller");
        let expected_call_sites: Vec<_> = raw
            .call_sites
            .iter()
            .filter(|call_site| call_site.caller == raw_symbol.id)
            .collect();
        assert_eq!(via_call_sites.len(), expected_call_sites.len());
        for (translated, expected) in via_call_sites.iter().zip(expected_call_sites.iter()) {
            let via_call_targets = store
                .call_targets_of(snapshot, translated.id)
                .expect("call_targets_of");
            let expected_targets: Vec<_> = raw
                .call_targets
                .iter()
                .filter(|target| target.call_site == expected.id)
                .collect();
            assert_eq!(via_call_targets.len(), expected_targets.len());
        }
    }
}

/// `Store::ingest_session` must still reject ingestion into a frozen
/// snapshot, exactly like [`Store::ingest_batch`] -- the mutability guard
/// runs before offsets are even derived.
#[test]
fn ingest_session_on_ready_snapshot_is_rejected() {
    let (store, _path) = open_store("ingest-session-frozen");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash", "{}")
        .expect("intern build context");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("advance to extracting");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("advance to normalizing");
    store
        .advance_snapshot(snapshot, SnapshotState::Validating)
        .expect("advance to validating");
    store
        .advance_snapshot(snapshot, SnapshotState::Ready)
        .expect("advance to ready");

    let err = store
        .ingest_session(snapshot, &full_fact_batch(build_context), "1.0.0", Some(1))
        .expect_err("ingest_session on a Ready snapshot must fail");
    assert!(matches!(err, StoreError::FrozenSnapshot { .. }));
    assert_eq!(
        store.fact_counts(snapshot).expect("fact counts").symbols,
        0,
        "a rejected ingest_session must not have committed anything"
    );
}

#[test]
fn duplicate_symbol_id_in_batch_rolls_back_the_whole_batch() {
    let (store, _path) = open_store("ingest-duplicate");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    // Both symbols use raw id `1`: coincidentally still dense by the
    // `max + 1 == count` check (`max = 1`, `count = 2`), so this batch
    // reaches the primary-key insert -- which is exactly what this test
    // means to exercise (density is necessary, not sufficient, to prove a
    // family has no duplicate ids; `INSERT`'s own uniqueness constraint is
    // what actually catches a repeated value).
    let symbol_a = sample_symbol(1, "app::a", 0x1, build_context, 0);
    let symbol_dup = SymbolFact {
        qualified_name: "app::a_dup".to_owned(),
        ..symbol_a.clone()
    };

    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/a.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol_a, symbol_dup],
        relations: vec![],
        call_sites: vec![],
        call_targets: vec![],
        evidence: vec![sample_evidence(0, build_context)],
    };

    let err = ingest(&store, snapshot, &batch).expect_err("duplicate symbol id must fail");
    assert!(matches!(
        err,
        StoreError::DuplicateFact {
            table: "symbols",
            snapshot: s,
        } if s == snapshot
    ));

    assert_eq!(
        store.fact_counts(snapshot).expect("fact counts"),
        FactCounts::default()
    );
}

#[test]
fn ingest_batch_on_ready_snapshot_is_rejected() {
    let (store, _path) = open_store("ingest-frozen");
    let snapshot = make_ready(&store);

    let empty = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![],
        relations: vec![],
        call_sites: vec![],
        call_targets: vec![],
        evidence: vec![],
    };
    let err = ingest(&store, snapshot, &empty).expect_err("ingest on a Ready snapshot must fail");
    assert!(matches!(
        err,
        StoreError::FrozenSnapshot {
            snapshot: s,
            state: SnapshotState::Ready,
        } if s == snapshot
    ));
}

#[test]
fn corrupted_candidate_set_resolution_is_reported_as_corruption() {
    let (store, _path) = open_store("resolution-corruption");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let symbol = sample_symbol(0, "app::a", 0x1, build_context, 0);
    let call_site = CallSiteFact {
        id: CallSiteId(0),
        caller: SymbolId(0),
        span: sample_span(0, 10),
        dispatch: DispatchKind::Direct,
        declared_target: None,
        receiver_type: None,
        resolution: Resolution::Exact,
        build_context,
        evidence: EvidenceId(0),
    };
    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/a.rs".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol],
        relations: vec![],
        call_sites: vec![call_site],
        call_targets: vec![],
        evidence: vec![sample_evidence(0, build_context)],
    };
    ingest(&store, snapshot, &batch).expect("ingest batch");

    // Reach past the public API to corrupt the row directly: `candidate_set`
    // with a `NULL` completeness is not a representable `Resolution`, so the
    // read side must report it as corruption rather than panicking or
    // silently picking an arbitrary completeness. `call_sites` is now keyed
    // by `shard_id`, not `snapshot_id`, so the shard this batch landed in is
    // resolved first, via the same `snapshot_shards` join every reader uses.
    {
        let guard = store.lock().expect("lock connection");
        let shard_id: i64 = guard
            .query_row(
                "SELECT shard_id FROM snapshot_shards WHERE snapshot_id = ?1 AND build_context_id = ?2",
                rusqlite::params![
                    i64::try_from(snapshot.0).expect("snapshot id fits i64"),
                    i64::from(build_context.0),
                ],
                |row| row.get(0),
            )
            .expect("resolve shard id");
        guard
            .execute(
                "UPDATE call_sites SET resolution_state = 'candidate_set', completeness = NULL \
                 WHERE shard_id = ?1 AND id = ?2",
                rusqlite::params![shard_id, 0_i64],
            )
            .expect("corrupt row");
    }

    let err = store
        .call_sites_by_caller(snapshot, SymbolId(0))
        .expect_err("corrupted resolution must be reported");
    assert!(matches!(err, StoreError::Corruption(_)));
}

#[test]
fn database_created_at_version_1_upgrades_cleanly_to_current() {
    let path = temp_db_path("upgrade-1-to-2");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch(crate::migrations::MIGRATION_1)
            .expect("apply migration 1");
        raw.pragma_update(None, "user_version", 1_i64)
            .expect("set user_version to 1");
    }

    let store = Store::open(&path).expect("open must upgrade from version 1 cleanly");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    assert_eq!(
        store.fact_counts(snapshot).expect("fact counts"),
        FactCounts::default()
    );
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
}

#[test]
fn a_failing_migration_statement_reports_migration_error_and_rolls_back_atomically() {
    // Regression/gap coverage: `StoreError::Migration` had no test forcing it,
    // and `apply_migration`'s whole reason for wrapping a migration's SQL in
    // one transaction (migrations.rs's module doc) was unverified. Simulate
    // migration 2 failing partway through by pre-creating a `relations` table
    // with a foreign schema, so migration 2's own `CREATE TABLE evidence` and
    // `CREATE TABLE symbols` succeed first, then its `CREATE TABLE relations`
    // collides and fails -- the whole migration must roll back, leaving
    // neither `evidence` nor `symbols` behind.
    let path = temp_db_path("migration-failure-rollback");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch(crate::migrations::MIGRATION_1)
            .expect("apply migration 1");
        raw.execute_batch("CREATE TABLE relations (marker INTEGER NOT NULL);")
            .expect("pre-create a colliding relations table");
        raw.pragma_update(None, "user_version", 1_i64)
            .expect("set user_version to 1");
    }

    let err = Store::open(&path).expect_err("colliding relations table must fail migration 2");
    match err {
        StoreError::Migration { from, to, .. } => {
            assert_eq!(from, 1, "migration 2 starts from schema version 1");
            assert_eq!(to, 2, "the failing step is migration 2");
        }
        other => panic!("expected StoreError::Migration, got {other:?}"),
    }

    // The failed migration must not have left partial DDL behind, and
    // `PRAGMA user_version` must still read the pre-migration value.
    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(
        version, 1,
        "a rolled-back migration must not bump user_version"
    );

    let symbols_exists: bool = raw
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'symbols'",
            [],
            |row| row.get(0),
        )
        .expect("check for symbols table");
    assert!(
        !symbols_exists,
        "CREATE TABLE symbols ran before the failing statement and must be rolled back"
    );

    // The pre-existing `relations` table must be untouched by the aborted
    // `CREATE TABLE relations` statement.
    let relations_columns: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('relations')",
            [],
            |row| row.get(0),
        )
        .expect("inspect relations schema");
    assert_eq!(
        relations_columns, 1,
        "the pre-existing relations table's own schema must survive the failed migration"
    );
}

#[test]
fn collect_garbage_cascades_fact_tables_and_fact_counts_reports_not_found() {
    let (store, _path) = open_store("gc-facts");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch");

    let before = store.fact_counts(snapshot).expect("fact counts before gc");
    assert!(before.symbols > 0);

    store
        .force_state_for_test(snapshot, SnapshotState::GarbageCollectable)
        .expect("force gc state");
    let deleted = store.collect_garbage().expect("collect garbage");
    assert_eq!(deleted, vec![snapshot]);

    let err = store
        .fact_counts(snapshot)
        .expect_err("fact_counts on a collected snapshot must fail");
    assert!(matches!(err, StoreError::SnapshotNotFound(id) if id == snapshot));
}

// --- Phase 5 normalization tables (plan/codekb.md Phase 5) ---
//
// The grouping/canonical-selection *logic* is `codekb-normalize`'s to test;
// these tests only cover the store-level contract `codekb-normalize`
// depends on: the write is rejected outside `Normalizing`, round-trips
// through the read-back APIs, and the reader that joins symbols to their
// evidence authority.

#[test]
fn write_normalization_requires_normalizing_state() {
    let (store, _path) = open_store("norm-wrong-state");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let err = store
        .write_normalization(snapshot, &[])
        .expect_err("write_normalization must reject a non-Normalizing snapshot");
    match err {
        StoreError::NotNormalizing {
            snapshot: id,
            state,
        } => {
            assert_eq!(id, snapshot);
            assert_eq!(state, SnapshotState::Extracting);
        }
        other => panic!("expected NotNormalizing, got {other:?}"),
    }
}

#[test]
fn norm_tables_round_trip_through_store_read_back_apis() {
    let (store, _path) = open_store("norm-round-trip");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    // Two session symbols deliberately sharing one stable key (the same
    // header-declared function observed twice) -- as of migration 11, a
    // norm row's mapping to its member session symbols is derived from
    // `symbols.stable_key_id`, so the fixture itself must make that key
    // genuinely shared instead of relying on an arbitrary, hand-written
    // symbol_map the way this test did before `write_normalization` dropped
    // that parameter.
    let canonical = sample_symbol(0, "app::shared", 0x9999, build_context, 0);
    let other = sample_symbol(1, "app::shared", 0x9999, build_context, 1);
    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![canonical.clone(), other.clone()],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, build_context),
            sample_evidence(1, build_context),
        ],
    };
    ingest(&store, snapshot, &batch).expect("ingest batch");
    let _matched_file = store
        .record_file(snapshot, "src/app.cpp", "hash1")
        .expect("record file");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let norm_row = NormSymbol {
        id: 0,
        stable_key: canonical.stable_key.clone(),
        display_name: canonical.display_name.clone(),
        qualified_name: canonical.qualified_name.clone(),
        kind: canonical.kind,
        canonical_symbol_id: canonical.id,
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 2,
        corroborated_by_lower_authority: false,
    };
    store
        .write_normalization(snapshot, std::slice::from_ref(&norm_row))
        .expect("write normalization");

    assert_eq!(
        store.norm_symbols(snapshot).expect("norm_symbols"),
        vec![norm_row.clone()]
    );
    assert_eq!(
        store
            .norm_id_of(snapshot, canonical.id)
            .expect("norm_id_of canonical"),
        Some(0)
    );
    assert_eq!(
        store
            .norm_id_of(snapshot, other.id)
            .expect("norm_id_of other"),
        Some(0),
        "a session symbol sharing the canonical's stable key must derive to the same norm id"
    );
    assert_eq!(
        store
            .norm_id_of(snapshot, SymbolId(999))
            .expect("norm_id_of unmapped"),
        None
    );
    assert_eq!(
        store
            .session_symbols_of(snapshot, 0)
            .expect("session_symbols_of"),
        vec![canonical.id, other.id]
    );
    // `norm_files` was dropped by migration 15 (plan/codekb.md item 53):
    // nothing in production read it, and it cost 4.78M row inserts per
    // kernel update. `write_normalization` now writes `norm_symbols` only.

    // Re-running the write into the same snapshot conflicts with the
    // existing primary key: `write_normalization` never silently overwrites
    // a prior run's output.
    let err = store
        .write_normalization(snapshot, std::slice::from_ref(&norm_row))
        .expect_err("a repeat write_normalization call must be rejected");
    assert!(matches!(err, StoreError::DuplicateFact { .. }));
}

#[test]
fn all_norm_symbol_map_reads_the_whole_map_in_one_call() {
    let (store, _path) = open_store("norm-all-symbol-map");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    // Two session symbols deliberately sharing one stable key -- see
    // `norm_tables_round_trip_through_store_read_back_apis`'s comment for
    // why: the derived map (migration 11) has no separate symbol_map to
    // hand-construct out of order any more, so this test instead relies on
    // `all_norm_symbol_map`'s own `ORDER BY` over the two virtual ids the
    // ingested symbols were actually given.
    let canonical = sample_symbol(0, "app::shared", 0x9999, build_context, 0);
    let other = sample_symbol(1, "app::shared", 0x9999, build_context, 1);
    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![canonical.clone(), other.clone()],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, build_context),
            sample_evidence(1, build_context),
        ],
    };
    ingest(&store, snapshot, &batch).expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    // Empty before any normalization has run.
    assert_eq!(
        store
            .all_norm_symbol_map(snapshot)
            .expect("all_norm_symbol_map before write"),
        Vec::new()
    );

    let norm_row = NormSymbol {
        id: 0,
        stable_key: canonical.stable_key.clone(),
        display_name: canonical.display_name.clone(),
        qualified_name: canonical.qualified_name.clone(),
        kind: canonical.kind,
        canonical_symbol_id: canonical.id,
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 2,
        corroborated_by_lower_authority: false,
    };
    store
        .write_normalization(snapshot, std::slice::from_ref(&norm_row))
        .expect("write normalization");

    assert_eq!(
        store
            .all_norm_symbol_map(snapshot)
            .expect("all_norm_symbol_map"),
        vec![(canonical.id, 0), (other.id, 0)]
    );
}

#[test]
fn normalization_symbols_reads_stable_key_authority_and_definition() {
    let (store, _path) = open_store("norm-normalization-symbols");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch");

    let symbols = store
        .normalization_symbols(snapshot)
        .expect("normalization_symbols");
    assert_eq!(symbols.len(), batch.symbols.len());
    for row in &symbols {
        assert_eq!(row.authority, SemanticAuthority::CompilerResolved);
        let expected = batch
            .symbols
            .iter()
            .find(|expected| expected.id == row.id)
            .expect("every returned row must correspond to an ingested symbol");
        assert_eq!(row.has_definition, expected.definition.is_some());
    }

    // Every returned row's `stable_key_id` must resolve back to the exact
    // stable key the corresponding symbol was ingested with.
    let ids: std::collections::BTreeSet<u32> =
        symbols.iter().map(|row| row.stable_key_id).collect();
    let keys = store.stable_keys_by_id(&ids).expect("stable_keys_by_id");
    for row in &symbols {
        let expected = batch
            .symbols
            .iter()
            .find(|expected| expected.id == row.id)
            .expect("matching ingested symbol");
        let resolved = keys
            .get(&row.stable_key_id)
            .expect("stable_keys_by_id must resolve every id normalization_symbols returned");
        assert_eq!(*resolved, expected.stable_key);
    }
}

#[test]
fn files_reader_lists_recorded_files() {
    let (store, _path) = open_store("norm-files-reader");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let file_id = store
        .record_file(snapshot, "src/lib.rs", "hash1")
        .expect("record file");

    assert_eq!(
        store.files(snapshot).expect("files"),
        vec![(file_id, "src/lib.rs".to_owned())]
    );
}

// --- Migration 6: the merge-time candidate-set widening overlay
// (`widened_call_targets`/`effective_completeness`). The widening/degradation
// *logic* is `codekb-normalize`'s to test; these tests only cover the
// store-level contract it depends on: writes are guarded to `Normalizing`
// and round-trip through the read-back APIs, mirroring the `norm.rs` tests
// above.

#[test]
fn write_widened_call_targets_requires_normalizing_state() {
    let (store, _path) = open_store("widen-wrong-state");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let err = store
        .write_widened_call_targets(snapshot, &[])
        .expect_err("write_widened_call_targets must reject a non-Normalizing snapshot");
    match err {
        StoreError::NotNormalizing {
            snapshot: id,
            state,
        } => {
            assert_eq!(id, snapshot);
            assert_eq!(state, SnapshotState::Extracting);
        }
        other => panic!("expected NotNormalizing, got {other:?}"),
    }
}

#[test]
fn write_effective_completeness_requires_normalizing_state() {
    let (store, _path) = open_store("effective-wrong-state");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");

    let err = store
        .write_effective_completeness(snapshot, &[])
        .expect_err("write_effective_completeness must reject a non-Normalizing snapshot");
    assert!(matches!(err, StoreError::NotNormalizing { .. }));
}

#[test]
fn widen_tables_round_trip_through_store_read_back_apis() {
    let (store, _path) = open_store("widen-round-trip");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    // Absent before any write: absence means "inherit the base value", not
    // "widening/degradation never ran".
    assert_eq!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets before write"),
        Vec::new()
    );
    assert_eq!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness before write"),
        Vec::new()
    );

    let call_site = CallSiteId(2);
    store
        .write_widened_call_targets(
            snapshot,
            &[
                (call_site, 3, EdgeProvenance::CrossContext),
                (call_site, 1, EdgeProvenance::CrossContext),
            ],
        )
        .expect("write widened call targets");
    store
        .write_effective_completeness(snapshot, &[(call_site, CandidateCompleteness::Partial)])
        .expect("write effective completeness");

    // Ordered by `(call_site_id, target_norm_id)` regardless of write order.
    assert_eq!(
        store
            .all_widened_call_targets(snapshot)
            .expect("all_widened_call_targets"),
        vec![
            (call_site, 1, EdgeProvenance::CrossContext),
            (call_site, 3, EdgeProvenance::CrossContext),
        ]
    );
    assert_eq!(
        store
            .all_effective_completeness(snapshot)
            .expect("all_effective_completeness"),
        vec![(call_site, CandidateCompleteness::Partial)]
    );

    // A repeat write conflicts with the existing primary key: neither
    // overlay table is ever silently overwritten.
    let err = store
        .write_widened_call_targets(snapshot, &[(call_site, 1, EdgeProvenance::CrossContext)])
        .expect_err("a repeat write_widened_call_targets call must be rejected");
    assert!(matches!(err, StoreError::DuplicateFact { .. }));
    let err = store
        .write_effective_completeness(snapshot, &[(call_site, CandidateCompleteness::Unknown)])
        .expect_err("a repeat write_effective_completeness call must be rejected");
    assert!(matches!(err, StoreError::DuplicateFact { .. }));
}

// ---------------------------------------------------------------------
// Interning (plan/codekb.md item 7, Stage 1+2): `stable_keys`/`strings`
// ---------------------------------------------------------------------

/// The measured caveat that shapes the whole interning schema: 100 of
/// 109,746 real stable keys (Autoware `src/core`) have more than one
/// distinct `qualified_name`/`display_name`/`kind`/`language` among their
/// session symbols. Reproduces that shape directly -- two session symbols
/// that share one `StableSymbolKey` byte-for-byte but disagree on all four
/// of those columns -- and asserts both symbols still come back distinct
/// and byte-for-byte correct: folding them into `stable_keys` (rather than
/// interning the key alone) would have silently lost this data.
#[test]
fn interning_keeps_divergent_symbols_sharing_one_stable_key_distinct() {
    let (store, _path) = open_store("intern-divergent-symbols");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");

    let shared_key = sample_key("app::shared", 0xABCD);
    let symbol_a = SymbolFact {
        id: SymbolId(0),
        stable_key: shared_key.clone(),
        language: Language::Cxx,
        kind: SymbolKind::Function,
        display_name: "shared (free function)".to_owned(),
        qualified_name: "app::shared_free".to_owned(),
        definition: Some(sample_span(0, 10)),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(0),
    };
    let symbol_b = SymbolFact {
        id: SymbolId(1),
        stable_key: shared_key,
        language: Language::Rust,
        kind: SymbolKind::Method,
        display_name: "shared (method)".to_owned(),
        qualified_name: "app::Widget::shared_method".to_owned(),
        definition: Some(sample_span(0, 20)),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(1),
    };
    let batch = FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol_a.clone(), symbol_b.clone()],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![
            sample_evidence(0, build_context),
            sample_evidence(1, build_context),
        ],
    };
    ingest(&store, snapshot, &batch).expect("ingest batch");

    let mut symbols = store.all_symbols(snapshot).expect("all symbols");
    symbols.sort_by_key(|s| s.id.0);
    assert_eq!(
        symbols,
        vec![symbol_a, symbol_b],
        "divergent qualified_name/display_name/kind/language must survive byte-for-byte, \
         even though both symbols share one stable key"
    );

    let guard = store.lock().expect("lock connection");
    let stable_key_rows: i64 = guard
        .query_row("SELECT COUNT(*) FROM stable_keys", [], |row| row.get(0))
        .expect("count stable_keys");
    assert_eq!(
        stable_key_rows, 1,
        "one shared stable key must still intern to exactly one stable_keys row"
    );
}

/// The same stable key and the same string, each referenced by symbols in
/// two DIFFERENT shards (ingested via two separate [`Store::ingest_batch`]
/// calls, not one batch spanning two build contexts), must intern to
/// exactly one `stable_keys`/`strings` row apiece -- proving the
/// process-lifetime `InternCache` on [`Store`] itself does the deduplicating
/// across calls, not just within one.
#[test]
fn interning_shares_one_row_across_shards_from_separate_ingest_calls() {
    let (store, _path) = open_store("intern-across-shards");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context_a = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context a");
    let build_context_b = store
        .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
        .expect("intern build context b");

    let key = sample_key("app::shared", 0xBEEF);
    let make_symbol = |build_context: BuildContextId| SymbolFact {
        id: SymbolId(0),
        stable_key: key.clone(),
        language: Language::Cxx,
        kind: SymbolKind::Function,
        display_name: "shared".to_owned(),
        qualified_name: "app::shared".to_owned(),
        definition: Some(sample_span(0, 10)),
        build_context,
        visibility: Visibility::Public,
        evidence: EvidenceId(0),
    };
    let make_batch = |build_context: BuildContextId, path: &str| FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: path.to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![make_symbol(build_context)],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context)],
    };

    ingest(&store, snapshot, &make_batch(build_context_a, "src/a.cpp")).expect("ingest batch a");
    ingest(&store, snapshot, &make_batch(build_context_b, "src/b.cpp")).expect("ingest batch b");

    let guard = store.lock().expect("lock connection");
    let stable_key_rows: i64 = guard
        .query_row("SELECT COUNT(*) FROM stable_keys", [], |row| row.get(0))
        .expect("count stable_keys");
    assert_eq!(
        stable_key_rows, 1,
        "the same stable key ingested via two separate calls (two shards) must share one row"
    );
    let shared_string_rows: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM strings WHERE text = 'app::shared'",
            [],
            |row| row.get(0),
        )
        .expect("count strings");
    assert_eq!(
        shared_string_rows, 1,
        "the same qualified/display name across two shards must share one strings row"
    );
    let distinct_stable_key_ids: i64 = guard
        .query_row(
            "SELECT COUNT(DISTINCT stable_key_id) FROM symbols",
            [],
            |row| row.get(0),
        )
        .expect("count distinct stable_key_id");
    assert_eq!(distinct_stable_key_ids, 1);
}

/// Within one [`Store::ingest_batch`] call, every row that references the
/// same value gets the same id: `full_fact_batch`'s two evidence records
/// share one `origin`/`extractor_version`/`semantic_authority` triple
/// ([`sample_evidence`]), so all of `evidence`'s interned columns must
/// collapse to one distinct value apiece.
#[test]
fn interning_assigns_one_id_per_distinct_value_within_one_ingest_call() {
    let (store, _path) = open_store("intern-within-call");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");

    let guard = store.lock().expect("lock connection");
    for column in ["origin_id", "extractor_version_id", "semantic_authority_id"] {
        let distinct: i64 = guard
            .query_row(
                &format!("SELECT COUNT(DISTINCT {column}) FROM evidence"),
                [],
                |row| row.get(0),
            )
            .expect("count distinct interned evidence column");
        assert_eq!(
            distinct, 1,
            "both evidence rows share one {column} value, so it must intern to one id"
        );
    }
}

/// `symbols`' bulk-read join (`SYMBOL_JOINS`/`SYMBOL_COLUMNS` in `facts.rs`)
/// must resolve `stable_keys`/`strings` through point lookups on their own
/// `INTEGER PRIMARY KEY`, driven by `symbols` itself as the outer loop --
/// never a `TEMP B-TREE` sort of the whole result, which would defeat the
/// entire reason `all_symbols`/`symbol_by_qualified_name`/
/// `symbols_with_authority` scope every query to one shard at a time (see
/// `SYMBOL_COLUMNS`'s doc comment). Pinned here with `EXPLAIN QUERY PLAN`
/// directly against the real schema so a future SQLite upgrade that changed
/// this optimizer behavior could not do so silently.
#[test]
fn symbol_reads_use_no_temp_btree_sort() {
    let (store, _path) = open_store("explain-query-plan");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");

    let guard = store.lock().expect("lock connection");
    let mut stmt = guard
        .prepare(
            "EXPLAIN QUERY PLAN \
             SELECT s.id, sk.schema_version, sk.language, sk.package, sk.semantic_path, \
                    sk.kind, sk.fingerprint, s.language, s.kind, dn.text, qn.text, \
                    s.def_file_id, s.def_start_line, s.def_start_col, s.def_end_line, \
                    s.def_end_col, s.visibility, s.evidence_id \
             FROM symbols s \
             CROSS JOIN stable_keys sk ON sk.id = s.stable_key_id \
             CROSS JOIN strings dn ON dn.id = s.display_name_id \
             CROSS JOIN strings qn ON qn.id = s.qualified_name_id \
             WHERE s.shard_id = 1 ORDER BY s.id",
        )
        .expect("prepare explain query plan");
    let plan_lines: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(3))
        .expect("query explain plan")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect explain plan rows");
    let plan = plan_lines.join("\n");
    assert!(
        !plan.to_uppercase().contains("TEMP B-TREE"),
        "symbol bulk read must not force a temp b-tree sort, got plan:\n{plan}"
    );
    assert!(
        plan.contains("SEARCH s USING PRIMARY KEY"),
        "symbols must be the driving/outer table, got plan:\n{plan}"
    );
}

fn explain_query_plan(guard: &rusqlite::Connection, sql: &str) -> String {
    let mut stmt = guard
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("prepare explain query plan");
    let plan_lines: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(3))
        .expect("query explain plan")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect explain plan rows");
    plan_lines.join("\n")
}

/// [`Store::normalization_symbols`]'s compact scan (the replacement for the
/// old `symbols_with_authority` reader) must show the exact same shape as
/// every other `symbols`-driven bulk reader: `symbols` as the driving/outer
/// table via its own primary key, no `TEMP B-TREE` sort -- see
/// [`symbol_reads_use_no_temp_btree_sort`]'s doc comment for why this
/// matters and stays pinned with `EXPLAIN QUERY PLAN` directly.
#[test]
fn normalization_symbols_scan_uses_no_temp_btree_sort() {
    let (store, _path) = open_store("explain-query-plan-normalization-symbols");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");

    let guard = store.lock().expect("lock connection");
    let plan = explain_query_plan(
        &guard,
        "SELECT s.id, s.stable_key_id, e.semantic_authority_id, s.def_file_id IS NOT NULL \
         FROM symbols s \
         CROSS JOIN evidence e ON e.shard_id = s.shard_id AND e.id = s.evidence_id \
         WHERE s.shard_id = 1 ORDER BY s.id",
    );
    assert!(
        !plan.to_uppercase().contains("TEMP B-TREE"),
        "the compact normalization scan must not force a temp b-tree sort, got plan:\n{plan}"
    );
    assert!(
        plan.contains("SEARCH s USING PRIMARY KEY"),
        "symbols must be the driving/outer table, got plan:\n{plan}"
    );
}

/// [`Store::norm_id_of`]'s derived join -- `symbols.stable_key_id` into
/// `norm_symbols` via its `UNIQUE (snapshot_id, stable_key_id)` index
/// (migration 11) -- must be a pure index-probe chain, never a full scan of
/// `norm_symbols`: that index is exactly what makes the derived design
/// affordable at the per-symbol granularity `norm_id_of` is called at.
#[test]
fn norm_id_of_derived_join_uses_index_search() {
    let (store, _path) = open_store("explain-query-plan-norm-id-of");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    store
        .advance_snapshot(snapshot, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    let batch = full_fact_batch(build_context);
    ingest(&store, snapshot, &batch).expect("ingest batch");
    store
        .advance_snapshot(snapshot, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let canonical = batch.symbols.first().expect("full_fact_batch has symbols");
    let norm_row = NormSymbol {
        id: 0,
        stable_key: canonical.stable_key.clone(),
        display_name: canonical.display_name.clone(),
        qualified_name: canonical.qualified_name.clone(),
        kind: canonical.kind,
        canonical_symbol_id: canonical.id,
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 1,
        corroborated_by_lower_authority: false,
    };
    store
        .write_normalization(snapshot, std::slice::from_ref(&norm_row))
        .expect("write normalization");

    let guard = store.lock().expect("lock connection");
    let plan = explain_query_plan(
        &guard,
        "SELECT ns.id FROM symbols s \
         CROSS JOIN norm_symbols ns \
             ON ns.stable_key_id = s.stable_key_id AND ns.snapshot_id = 1 \
         WHERE s.shard_id = 1 AND s.id = 0",
    );
    assert!(
        !plan.to_uppercase().contains("SCAN NS"),
        "the norm_symbols side of the join must be an index search, not a table scan, got plan:\n{plan}"
    );
    assert!(
        plan.to_uppercase().contains("SEARCH NS USING INDEX")
            || plan
                .to_uppercase()
                .contains("SEARCH NS USING COVERING INDEX"),
        "the norm_symbols side of the join must use its stable_key_id index, got plan:\n{plan}"
    );
}

/// A schema-9 database (pre-dating migration 10's destructive symbols/
/// evidence interning rewrite) must migrate cleanly to the current schema,
/// following migration 7's own precedent
/// ([`database_created_at_version_1_upgrades_cleanly_to_current`]): every
/// existing snapshot is discarded (exactly like migration 7's own
/// `DELETE FROM snapshots`), and the database ends on the new schema with
/// the new interning tables present.
#[test]
fn database_created_at_version_9_upgrades_to_10_and_discards_snapshots() {
    let path = temp_db_path("upgrade-9-to-10");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_9 {
            raw.execute_batch(sql).expect("apply migration through 9");
        }
        raw.execute(
            "INSERT INTO snapshots (id, state, schema_version, tool_version, created_at) \
             VALUES (1, 'ready', 1, 't', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("insert legacy snapshot row");
        raw.pragma_update(None, "user_version", 9_i64)
            .expect("set user_version to 9");
    }

    let store = Store::open(&path).expect("open must upgrade from version 9 cleanly");
    assert_eq!(
        store.list_snapshots().expect("list snapshots"),
        Vec::new(),
        "migration 10 must discard every existing snapshot, exactly like migration 7"
    );

    // The new schema is fully usable: a fresh ingest round-trips normally.
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));

    for table in ["stable_keys", "strings"] {
        let exists: bool = raw
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                rusqlite::params![table],
                |row| row.get(0),
            )
            .expect("check table exists");
        assert!(exists, "{table} must exist after migration 10");
    }
}

/// A schema-10 database (pre-dating migration 11's destructive
/// `norm_symbols`/`norm_symbol_map` rewrite) must migrate cleanly to the
/// current schema, following migrations 7 and 10's own precedent: every
/// existing snapshot is discarded, `norm_symbol_map` is dropped outright
/// (never recreated), and `norm_symbols` ends up with a `stable_key_id`
/// column instead of the six denormalized `stable_*` columns.
#[test]
fn database_created_at_version_10_upgrades_to_11_and_discards_snapshots() {
    let path = temp_db_path("upgrade-10-to-11");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_10 {
            raw.execute_batch(sql).expect("apply migration through 10");
        }
        raw.execute(
            "INSERT INTO snapshots (id, state, schema_version, tool_version, created_at) \
             VALUES (1, 'ready', 1, 't', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("insert legacy snapshot row");
        raw.pragma_update(None, "user_version", 10_i64)
            .expect("set user_version to 10");
    }

    let store = Store::open(&path).expect("open must upgrade from version 10 cleanly");
    assert_eq!(
        store.list_snapshots().expect("list snapshots"),
        Vec::new(),
        "migration 11 must discard every existing snapshot, exactly like migrations 7 and 10"
    );

    // The new schema is fully usable: a fresh ingest round-trips normally.
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));

    let norm_symbol_map_exists: bool = raw
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'norm_symbol_map'",
            [],
            |row| row.get(0),
        )
        .expect("check norm_symbol_map absence");
    assert!(
        !norm_symbol_map_exists,
        "migration 11 must drop norm_symbol_map outright and never recreate it"
    );

    let norm_symbols_columns: Vec<String> = {
        let mut stmt = raw
            .prepare("SELECT name FROM pragma_table_info('norm_symbols')")
            .expect("inspect norm_symbols schema");
        stmt.query_map([], |row| row.get::<_, String>(0))
            .expect("query norm_symbols columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect norm_symbols columns")
    };
    assert!(
        norm_symbols_columns.contains(&"stable_key_id".to_owned()),
        "norm_symbols must carry stable_key_id after migration 11, got {norm_symbols_columns:?}"
    );
    assert!(
        !norm_symbols_columns.contains(&"stable_semantic_path".to_owned()),
        "norm_symbols must no longer carry the denormalized stable_* columns, \
         got {norm_symbols_columns:?}"
    );
}

/// A schema-11 database (pre-dating migration 12's destructive
/// `snapshot_shards` primary-key widening) must migrate cleanly to the
/// current schema, following migrations 7/10/11's own precedent: every
/// existing snapshot is discarded, and `snapshot_shards` ends up with the
/// wider `(snapshot_id, build_context_id, shard_id)` primary key that lets
/// one build context register more than one shard, and one shard be
/// registered under more than one build context in the same snapshot
/// (plan/codekb.md's per-header-dedup design, Stage 1).
#[test]
fn database_created_at_version_11_upgrades_to_12_and_discards_snapshots() {
    let path = temp_db_path("upgrade-11-to-12");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_11 {
            raw.execute_batch(sql).expect("apply migration through 11");
        }
        raw.execute(
            "INSERT INTO snapshots (id, state, schema_version, tool_version, created_at) \
             VALUES (1, 'ready', 1, 't', '2024-01-01T00:00:00Z')",
            [],
        )
        .expect("insert legacy snapshot row");
        raw.pragma_update(None, "user_version", 11_i64)
            .expect("set user_version to 11");
    }

    let store = Store::open(&path).expect("open must upgrade from version 11 cleanly");
    assert_eq!(
        store.list_snapshots().expect("list snapshots"),
        Vec::new(),
        "migration 12 must discard every existing snapshot, exactly like migrations 7, 10, and 11"
    );

    // The new schema is fully usable: a fresh ingest round-trips normally.
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));

    // The chain now continues through migration 14 (plan item 52), which
    // replaces the migration-12 table with the compressed registration
    // model: the name survives as the compatibility VIEW.
    let snapshot_shards_type: String = raw
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = 'snapshot_shards'",
            [],
            |row| row.get(0),
        )
        .expect("read snapshot_shards schema kind");
    assert_eq!(
        snapshot_shards_type, "view",
        "after the full chain, snapshot_shards must be migration 14's compatibility view"
    );
}

/// A schema-12 database (pre-dating migration 13's additive
/// `idx_shards_identity_hash` index) must migrate cleanly to the current
/// schema: unlike migrations 7/10/11/12, migration 13 is non-destructive
/// (plan/codekb.md's per-header-dedup design, Stage 3), so an existing
/// snapshot must survive the upgrade rather than being discarded.
#[test]
fn database_created_at_version_12_upgrades_to_13_without_discarding_snapshots() {
    let path = temp_db_path("upgrade-12-to-13");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_12 {
            raw.execute_batch(sql).expect("apply migration through 12");
        }
        raw.pragma_update(None, "user_version", 12_i64)
            .expect("set user_version to 12");
    }

    let store = Store::open(&path).expect("open must upgrade from version 12 cleanly");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));

    let index_sql: String = raw
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_shards_identity_hash'",
            [],
            |row| row.get(0),
        )
        .expect("migration 13 must add idx_shards_identity_hash on shards(identity_hash)");
    assert!(
        index_sql.contains("shards") && index_sql.contains("identity_hash"),
        "expected an index on shards(identity_hash), got: {index_sql}"
    );
}

/// A schema-13 database (pre-dating migration 14's destructive
/// registration-compression rewrite, plan/codekb.md item 52) must migrate
/// cleanly to the current schema: the per-registration `snapshot_shards`
/// TABLE is replaced by `registration_lists`/`registration_list_entries`/
/// `snapshot_registrations` plus a compatibility `snapshot_shards` VIEW,
/// and -- per migrations 7/10/11/12's destructive precedent -- every
/// existing snapshot is discarded for the next update to re-extract.
#[test]
fn database_created_at_version_13_upgrades_to_14_with_the_compressed_registrations() {
    let path = temp_db_path("upgrade-13-to-14");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_13 {
            raw.execute_batch(sql).expect("apply migration through 13");
        }
        raw.pragma_update(None, "user_version", 13_i64)
            .expect("set user_version to 13");
        // A pre-existing snapshot the destructive migration must discard.
        raw.execute_batch(
            "INSERT INTO snapshots (id, state, schema_version, tool_version, created_at) \
             VALUES (1, 'active', 13, 't', '2026-01-01T00:00:00Z')",
        )
        .expect("seed a snapshot");
    }

    let store = Store::open(&path).expect("open must upgrade from version 13 cleanly");
    // The migration is destructive: nothing survives.
    assert!(
        store.active_snapshot().expect("active_snapshot").is_none(),
        "migration 14 must discard every pre-existing snapshot"
    );
    // The new model works end to end: ingest + read back through the
    // registration-derived readers.
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
    let view_type: String = raw
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = 'snapshot_shards'",
            [],
            |row| row.get(0),
        )
        .expect("snapshot_shards must still exist by name");
    assert_eq!(
        view_type, "view",
        "snapshot_shards must be the compatibility VIEW after migration 14"
    );
    for table in [
        "registration_lists",
        "registration_list_entries",
        "snapshot_registrations",
    ] {
        let kind: String = raw
            .query_row(
                "SELECT type FROM sqlite_master WHERE name = ?1",
                [table],
                |row| row.get(0),
            )
            .expect("compressed-registration table must exist");
        assert_eq!(kind, "table", "{table} must be a real table");
    }
}

/// A schema-14 database must migrate cleanly to 15 (plan/codekb.md item
/// 53): unlike migrations 7/10/11/12/14, dropping the unreferenced
/// `norm_files` table cannot invalidate any snapshot, so an existing
/// snapshot must SURVIVE the upgrade -- an existing kernel/Autoware index
/// keeps working without a re-extract.
#[test]
fn database_created_at_version_14_upgrades_to_15_without_discarding_snapshots() {
    let path = temp_db_path("upgrade-14-to-15");
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        for sql in crate::migrations::MIGRATIONS_THROUGH_14 {
            raw.execute_batch(sql).expect("apply migration through 14");
        }
        raw.pragma_update(None, "user_version", 14_i64)
            .expect("set user_version to 14");
    }

    let store = Store::open(&path).expect("open must upgrade from version 14 cleanly");
    let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
    let build_context = store
        .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
        .expect("intern build context");
    ingest(&store, snapshot, &full_fact_batch(build_context)).expect("ingest batch");
    assert_eq!(store.all_symbols(snapshot).expect("all symbols").len(), 2);
    drop(store);

    let raw = rusqlite::Connection::open(&path).expect("reopen raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
    let norm_files_rows: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'norm_files'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(
        norm_files_rows, 0,
        "migration 15 must drop the norm_files table"
    );
}

/// [`Store::collect_garbage`]'s best-effort `PRAGMA incremental_vacuum` step
/// (plan/codekb.md item 7) must leave the database readable and queryable,
/// with identical results for a snapshot that survives garbage collection.
#[test]
fn garbage_collection_incremental_vacuum_leaves_a_queryable_database() {
    let (store, path) = open_store("gc-incremental-vacuum");

    let snapshot_1 = store.create_snapshot(1, "t").expect("create snapshot 1");
    let build_context_1 = store
        .intern_build_context(snapshot_1, Language::Cxx, "hash-a", "{}")
        .expect("intern build context 1");
    ingest(&store, snapshot_1, &full_fact_batch(build_context_1)).expect("ingest batch 1");
    for state in [
        SnapshotState::Extracting,
        SnapshotState::Normalizing,
        SnapshotState::Validating,
        SnapshotState::Ready,
    ] {
        store
            .advance_snapshot(snapshot_1, state)
            .expect("advance snapshot 1");
    }
    store
        .activate_snapshot(snapshot_1)
        .expect("activate snapshot 1");

    // Activating a second snapshot demotes the first to `GarbageCollectable`,
    // giving `collect_garbage` something real to remove.
    let snapshot_2 = store.create_snapshot(1, "t").expect("create snapshot 2");
    let build_context_2 = store
        .intern_build_context(snapshot_2, Language::Cxx, "hash-b", "{}")
        .expect("intern build context 2");
    let batch_2 = full_fact_batch(build_context_2);
    ingest(&store, snapshot_2, &batch_2).expect("ingest batch 2");
    for state in [
        SnapshotState::Extracting,
        SnapshotState::Normalizing,
        SnapshotState::Validating,
        SnapshotState::Ready,
    ] {
        store
            .advance_snapshot(snapshot_2, state)
            .expect("advance snapshot 2");
    }
    store
        .activate_snapshot(snapshot_2)
        .expect("activate snapshot 2");

    let removed = store.collect_garbage().expect("collect garbage");
    assert_eq!(removed, vec![snapshot_1]);

    // The surviving snapshot's facts must be byte-identical after GC + the
    // incremental vacuum that follows it.
    assert_eq!(
        store.all_symbols(snapshot_2).expect("all symbols after gc"),
        batch_2.symbols
    );

    drop(store);
    let reopened = Store::open(&path).expect("reopen after gc + incremental vacuum");
    let integrity: String = reopened
        .lock()
        .expect("lock connection")
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity check");
    assert_eq!(integrity, "ok");
    assert_eq!(
        reopened.active_snapshot().expect("active snapshot"),
        Some(snapshot_2)
    );
    assert_eq!(
        reopened
            .all_symbols(snapshot_2)
            .expect("all symbols after reopen"),
        batch_2.symbols
    );
}

// ---------------------------------------------------------------------
// Plan/codekb.md item 43 Stage 6a: physical per-shard readers
// ---------------------------------------------------------------------

fn off_symbol(id: SymbolId, offset: i64) -> SymbolId {
    SymbolId(u32::try_from(offset_i64(i64::from(id.0), offset).unwrap()).unwrap())
}

fn off_evidence(id: EvidenceId, offset: i64) -> EvidenceId {
    let local = i64::try_from(id.0).unwrap();
    EvidenceId(u64::try_from(offset_i64(local, offset).unwrap()).unwrap())
}

fn off_call_site(id: CallSiteId, offset: i64) -> CallSiteId {
    CallSiteId(u32::try_from(offset_i64(i64::from(id.0), offset).unwrap()).unwrap())
}

fn off_type(id: TypeId, offset: i64) -> TypeId {
    TypeId(u32::try_from(offset_i64(i64::from(id.0), offset).unwrap()).unwrap())
}

fn off_file(id: FileId, offset: i64) -> FileId {
    FileId(u32::try_from(offset_i64(i64::from(id.0), offset).unwrap()).unwrap())
}

fn off_span(span: SourceSpan, file_offset: i64) -> SourceSpan {
    SourceSpan {
        file: off_file(span.file, file_offset),
        ..span
    }
}

fn off_span_opt(span: Option<SourceSpan>, file_offset: i64) -> Option<SourceSpan> {
    span.map(|value| off_span(value, file_offset))
}

/// Builds `dest`, a snapshot with exactly the shape plan/codekb.md item 43
/// Stage 6a's equivalence tests need: one PHYSICAL shard (`full_fact_batch`,
/// two symbols/three call sites/two relations/three call targets/two
/// evidence records/one file/one type) registered under TWO contexts
/// (`context_a`, `context_b` -- mirroring `reuse.rs`'s
/// `reuse_sessions_batch_does_not_inflate_counts_for_a_shard_shared_across_contexts`),
/// plus a second, unshared shard registered under a third context
/// (`context_c`). Returns `dest` and its registrations flattened in (group
/// order, registration order) -- identical to `dest`'s own registration
/// order in this fixture, since it never interleaves two different shards'
/// registrations.
fn setup_shared_and_unshared_shard_fixture(
    tag: &str,
) -> (Store, SnapshotId, Vec<(i64, ShardRegistration)>) {
    let (store, _path) = open_store(tag);

    let source = store.create_snapshot(1, "t").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-shared", "{}")
        .expect("intern source context");
    ingest(&store, source, &full_fact_batch(source_context)).expect("ingest shared shard");

    let dest = store.create_snapshot(1, "t").expect("create dest");
    let context_a = store
        .intern_build_context(dest, Language::Cxx, "hash-shared", "{}")
        .expect("intern context a");
    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-shared-2", "{}")
        .expect("intern context b");
    store
        .reuse_session(source, source_context, dest, context_a)
        .expect("reuse into context a");
    store
        .reuse_session(source, source_context, dest, context_b)
        .expect("reuse into context b, same shard as context a");

    let context_c = store
        .intern_build_context(dest, Language::Cxx, "hash-unshared", "{}")
        .expect("intern context c");
    ingest(&store, dest, &full_fact_batch(context_c)).expect("ingest unshared shard");

    let groups: Vec<ShardGroup> = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    let flat: Vec<(i64, ShardRegistration)> = groups
        .iter()
        .flat_map(|group| {
            group
                .registrations
                .iter()
                .map(move |registration| (group.shard_id, *registration))
        })
        .collect();
    (store, dest, flat)
}

/// [`Store::distinct_shard_groups`] must group `dest`'s three registrations
/// (two contexts sharing one physical shard, one unshared shard) into
/// exactly two groups -- one per PHYSICAL shard, not one per registration --
/// ordered by first appearance, with each group's own registrations ordered
/// ascending by `symbol_offset`.
#[test]
fn distinct_shard_groups_groups_by_physical_shard_not_registration() {
    let (store, dest, _flat) = setup_shared_and_unshared_shard_fixture("distinct-shard-groups");
    let groups: Vec<ShardGroup> = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");

    assert_eq!(
        groups.len(),
        2,
        "one group per PHYSICAL shard, not one per registration"
    );
    assert_eq!(
        groups[0].registrations.len(),
        2,
        "the shared shard's group must hold both its registrations"
    );
    assert_eq!(groups[1].registrations.len(), 1);
    assert!(
        groups[0].registrations[0].symbol_offset < groups[0].registrations[1].symbol_offset,
        "registrations within a group are ordered ascending by symbol_offset"
    );
    assert!(
        groups[0].registrations[0].symbol_offset < groups[1].registrations[0].symbol_offset,
        "groups are ordered by first appearance"
    );
    assert_ne!(
        groups[0].shard_id, groups[1].shard_id,
        "the two groups must name two different physical shards"
    );
}

/// [`Store::shard_symbols`], applied per registration through
/// [`Store::distinct_shard_groups`], must reconstruct exactly what
/// [`Store::all_symbols`] returns.
#[test]
fn shard_symbols_reconstructs_all_symbols_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-symbols");
    let expected = store.all_symbols(dest).expect("all symbols");
    assert_eq!(expected.len(), 6, "2 symbols x 3 registrations");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_symbols(*shard_id, registration.build_context_id)
            .expect("shard symbols")
        {
            got.push(SymbolFact {
                id: off_symbol(local.id, registration.symbol_offset),
                definition: off_span_opt(local.definition, registration.fact_file_offset),
                evidence: off_evidence(local.evidence, registration.evidence_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_placements`], applied per registration, must reconstruct
/// exactly what [`Store::session_placements`] returns.
#[test]
fn shard_placements_reconstructs_session_placements_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-placements");
    let expected = store.session_placements(dest).expect("session placements");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_placements(*shard_id, registration.build_context_id)
            .expect("shard placements")
        {
            got.push(SessionPlacement {
                id: off_symbol(local.id, registration.symbol_offset),
                definition: off_span_opt(local.definition, registration.fact_file_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_validation_symbols`], applied per registration, must
/// reconstruct exactly what [`Store::validation_symbols`] returns.
#[test]
fn shard_validation_symbols_reconstructs_validation_symbols_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-validation-symbols");
    let expected = store.validation_symbols(dest).expect("validation symbols");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_validation_symbols(*shard_id, registration.build_context_id)
            .expect("shard validation symbols")
        {
            got.push(ValidationSymbol {
                id: off_symbol(local.id, registration.symbol_offset),
                definition: off_span_opt(local.definition, registration.fact_file_offset),
                evidence: off_evidence(local.evidence, registration.evidence_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_validation_evidence`], applied per registration, must
/// reconstruct exactly what [`Store::validation_evidence`] returns.
#[test]
fn shard_validation_evidence_reconstructs_validation_evidence_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-validation-evidence");
    let expected = store
        .validation_evidence(dest)
        .expect("validation evidence");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_validation_evidence(*shard_id, registration.build_context_id)
            .expect("shard validation evidence")
        {
            got.push(ValidationEvidence {
                id: off_evidence(local.id, registration.evidence_offset),
                source_span: off_span_opt(local.source_span, registration.fact_file_offset),
                expansion_span: off_span_opt(local.expansion_span, registration.fact_file_offset),
                build_context: local.build_context,
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_relations`], applied per registration, must reconstruct
/// exactly what [`Store::all_relations`] returns.
#[test]
fn shard_relations_reconstructs_all_relations_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-relations");
    let expected = store.all_relations(dest).expect("all relations");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_relations(*shard_id, registration.build_context_id)
            .expect("shard relations")
        {
            got.push(RelationFact {
                subject: off_symbol(local.subject, registration.symbol_offset),
                object: off_symbol(local.object, registration.symbol_offset),
                evidence: off_evidence(local.evidence, registration.evidence_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_call_sites`], applied per registration, must reconstruct
/// exactly what [`Store::all_call_sites`] returns -- exercising every
/// `Resolution` variant and both the `Some`/`None` shapes of
/// `declared_target`/`receiver_type` that `full_fact_batch` mixes.
#[test]
fn shard_call_sites_reconstructs_all_call_sites_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-call-sites");
    let expected = store.all_call_sites(dest).expect("all call sites");
    assert_eq!(expected.len(), 9, "3 call sites x 3 registrations");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_call_sites(*shard_id, registration.build_context_id)
            .expect("shard call sites")
        {
            got.push(CallSiteFact {
                id: off_call_site(local.id, registration.call_site_offset),
                caller: off_symbol(local.caller, registration.symbol_offset),
                span: off_span(local.span, registration.fact_file_offset),
                declared_target: local
                    .declared_target
                    .map(|id| off_symbol(id, registration.symbol_offset)),
                receiver_type: local
                    .receiver_type
                    .map(|id| off_type(id, registration.fact_type_offset)),
                evidence: off_evidence(local.evidence, registration.evidence_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_call_targets`], applied per registration, must reconstruct
/// exactly what [`Store::all_call_targets`] returns. Unlike every other
/// `shard_*` reader, it needs no `build_context` argument at all
/// ([`CallTargetFact`] carries no such field).
#[test]
fn shard_call_targets_reconstructs_all_call_targets_across_shared_and_unshared_shards() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-call-targets");
    let expected = store.all_call_targets(dest).expect("all call targets");

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_call_targets(*shard_id)
            .expect("shard call targets")
        {
            got.push(CallTargetFact {
                call_site: off_call_site(local.call_site, registration.call_site_offset),
                target: off_symbol(local.target, registration.symbol_offset),
                evidence: off_evidence(local.evidence, registration.evidence_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_normalization_symbols`], applied per registration, must
/// reconstruct exactly what [`Store::normalization_symbols`] returns.
#[test]
fn shard_normalization_symbols_reconstructs_normalization_symbols_across_shared_and_unshared_shards()
 {
    let (store, dest, flat) =
        setup_shared_and_unshared_shard_fixture("shard-normalization-symbols");
    let expected = store
        .normalization_symbols(dest)
        .expect("normalization symbols");
    let authorities = {
        let guard = store.lock().expect("lock connection");
        authority_lookup_map(&guard).expect("authority lookup map")
    };

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for local in store
            .shard_normalization_symbols(*shard_id, &authorities)
            .expect("shard normalization symbols")
        {
            got.push(NormalizationSymbol {
                id: off_symbol(local.id, registration.symbol_offset),
                ..local
            });
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::shard_symbol_stable_keys`], applied per registration, must
/// reconstruct exactly the `(id, stable_key_id)` pairs
/// [`Store::normalization_symbols`] reports -- the oracle used here instead
/// of `norm.rs`'s `all_norm_symbol_map`, since the latter additionally
/// requires a `write_normalization` pass to populate `norm_symbols` before
/// it reports anything, which is already exercised end-to-end (through the
/// very `all_norm_symbol_map` call this stage refactored) by
/// `codekb-normalize`'s own test suite. Comparing against
/// `normalization_symbols` instead directly proves the thing this stage
/// actually changed -- the shard-local-plus-offset reconstruction of
/// `symbols.id`/`symbols.stable_key_id` -- without needing that unrelated
/// setup.
#[test]
fn shard_symbol_stable_keys_reconstructs_normalization_symbols_stable_keys() {
    let (store, dest, flat) = setup_shared_and_unshared_shard_fixture("shard-symbol-stable-keys");
    let expected: Vec<(SymbolId, u32)> = store
        .normalization_symbols(dest)
        .expect("normalization symbols")
        .iter()
        .map(|symbol| (symbol.id, symbol.stable_key_id))
        .collect();

    let mut got = Vec::new();
    for (shard_id, registration) in &flat {
        for (local_symbol_id, stable_key_id) in store
            .shard_symbol_stable_keys(*shard_id)
            .expect("shard symbol stable keys")
        {
            let symbol_id = off_symbol(
                SymbolId(u32::try_from(local_symbol_id).unwrap()),
                registration.symbol_offset,
            );
            got.push((symbol_id, u32::try_from(stable_key_id).unwrap()));
        }
    }
    assert_eq!(got, expected);
}

/// [`Store::build_symbol_norm_resolver`], built over `dest`'s shared-and-
/// unshared-shard fixture, must resolve every session symbol's virtual id to
/// EXACTLY the norm id [`Store::all_norm_symbol_map`] reports for it --
/// proving the O(physical + registrations) resolver answers the same
/// question the O(synthesized) derived map does, including across a shard
/// shared by two registrations (plan/codekb.md item 43 Stage 6b).
#[test]
fn build_symbol_norm_resolver_matches_all_norm_symbol_map_across_shared_and_unshared_shards() {
    let (store, dest, _flat) =
        setup_shared_and_unshared_shard_fixture("resolver-vs-all-norm-symbol-map");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    // `full_fact_batch`'s two symbols (`app::foo` local id 0, `app::bar`
    // local id 1) carry the exact same stable key in EVERY registration
    // (shared shard and unshared shard alike), so one hand-built pair of
    // `NormSymbol` rows covers the whole fixture.
    let all_symbols = store.all_symbols(dest).expect("all symbols");
    let foo = all_symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "app::foo")
        .cloned()
        .expect("app::foo symbol");
    let bar = all_symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "app::bar")
        .cloned()
        .expect("app::bar symbol");

    let norm_rows = vec![
        NormSymbol {
            id: 0,
            stable_key: foo.stable_key.clone(),
            display_name: foo.display_name.clone(),
            qualified_name: foo.qualified_name.clone(),
            kind: foo.kind,
            canonical_symbol_id: foo.id,
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 3,
            corroborated_by_lower_authority: false,
        },
        NormSymbol {
            id: 1,
            stable_key: bar.stable_key.clone(),
            display_name: bar.display_name.clone(),
            qualified_name: bar.qualified_name.clone(),
            kind: bar.kind,
            canonical_symbol_id: bar.id,
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 3,
            corroborated_by_lower_authority: false,
        },
    ];
    store
        .write_normalization(dest, &norm_rows)
        .expect("write normalization");

    let expected = store
        .all_norm_symbol_map(dest)
        .expect("all_norm_symbol_map");

    // Build the `stable_key_id -> norm_id` map `build_symbol_norm_resolver`
    // needs the same way `codekb-normalize`'s own aggregation would: read
    // back ONE shard's own `(local_id, stable_key_id)` pairs (every shard in
    // this fixture shares the same two stable keys, at the same local ids --
    // `full_fact_batch`'s fixed layout) and assign norm ids matching
    // `norm_rows` above (local id 0 -> `app::foo` -> norm 0, local id 1 ->
    // `app::bar` -> norm 1).
    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    let first_group = groups.first().expect("at least one shard group");
    let mut stable_key_to_norm: HashMap<u32, u32> = HashMap::new();
    for (local_id, stable_key_id) in store
        .shard_symbol_stable_keys(first_group.shard_id)
        .expect("shard symbol stable keys")
    {
        let norm_id = u32::from(local_id != 0);
        stable_key_to_norm.insert(u32::try_from(stable_key_id).unwrap(), norm_id);
    }

    let resolver = store
        .build_symbol_norm_resolver(&groups, &stable_key_to_norm)
        .expect("build symbol norm resolver");

    let mut got: Vec<(SymbolId, u32)> = Vec::new();
    for symbol in &all_symbols {
        if let Some(norm) = resolver.resolve(symbol.id) {
            got.push((symbol.id, norm));
        }
    }
    got.sort_by_key(|(symbol, _)| symbol.0);

    assert_eq!(got, expected);
}

/// A shard with ZERO symbols but SOME other content (one file, one
/// symbol-less type, one evidence row): a minimal, but not
/// `ShardCounts::ZERO`, physical shard whose registrations never advance a
/// snapshot's running `symbol_offset` -- the shape a real
/// forward-declaration-only C++ header (a type alias, no symbols of its
/// own) produces, and the shape needed to reproduce the offset-tie hazard
/// [`Store::build_symbol_norm_resolver`]'s doc comment describes. Carries
/// one [`Evidence`] row (referencing nothing else in the batch) purely so
/// `group_by_build_context` -- which groups a batch by the `build_context`
/// field on symbols/relations/call sites/evidence, the only four families
/// that carry one -- has something to key this shard's `build_context` on;
/// a batch with none of those four is prepared into zero shards and never
/// registered at all.
fn symbol_free_batch(build_context: BuildContextId, tag: &str) -> FactBatch {
    FactBatch {
        files: vec![codekb_schema::FileFact {
            id: FileId(0),
            relative_path: format!("src/{tag}.h"),
        }],
        types: vec![codekb_schema::TypeFact {
            id: codekb_schema::TypeId(0),
            name: format!("app::{tag}::Alias"),
            symbol: None,
        }],
        symbols: Vec::new(),
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![sample_evidence(0, build_context)],
    }
}

/// Builds the exact offset-tie shape [`Store::build_symbol_norm_resolver`]'s
/// doc comment (and [`PlacementIndex`](crate)'s twin in `codekb-query`, and
/// `CallSiteResolver`'s twin in `codekb-validate`) describes, via public
/// store APIs only:
///
/// 1. A "source" snapshot ingests shard A ([`full_fact_batch`]: nonzero
///    counts in every family) under `source_context`.
/// 2. The destination snapshot [`Store::reuse_session`]s shard A in as its
///    FIRST registration (`context_a1`) -- this is shard A's group's first
///    appearance, so `distinct_shard_groups` places it at group index `0`.
/// 3. The destination snapshot then freshly ingests shard B
///    ([`symbol_free_batch`]: zero symbols), under `context_b` -- shard B's
///    only registration, and its group's first appearance, landing at group
///    index `1` (strictly after shard A's).
/// 4. The destination snapshot [`Store::reuse_session`]s shard A in a
///    SECOND time (`context_a2`). Shard A's fixed, nonzero symbol count
///    means step 2's registration already advanced the running symbol
///    offset past shard B's zero contribution in step 3, so this second
///    registration's `symbol_offset` lands exactly on the value shard B's
///    registration also recorded -- the tie.
///
/// Flattened GROUP-major (`distinct_shard_groups`' order: shard A's group,
/// both its registrations, then shard B's group), a plain stable sort by
/// `symbol_offset` alone would put shard B's zero-count registration AFTER
/// shard A's real, nonzero-count second registration at the tied offset,
/// even though shard B was registered chronologically BEFORE it --
/// reproducing the bug shape before the fix, and proving it stays fixed
/// afterward.
fn setup_symbol_offset_tie_fixture(tag: &str) -> (Store, SnapshotId) {
    let (store, _path) = open_store(tag);

    let source = store.create_snapshot(1, "t").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-a", "{}")
        .expect("intern source context");
    ingest(&store, source, &full_fact_batch(source_context)).expect("ingest shard A");

    let dest = store.create_snapshot(1, "t").expect("create dest");
    let context_a1 = store
        .intern_build_context(dest, Language::Cxx, "hash-a", "{}")
        .expect("intern context a1");
    store
        .reuse_session(source, source_context, dest, context_a1)
        .expect("reuse shard A into dest as its first registration");

    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-b", "{}")
        .expect("intern context b");
    ingest(&store, dest, &symbol_free_batch(context_b, tag))
        .expect("ingest shard B (zero symbols)");

    let context_a2 = store
        .intern_build_context(dest, Language::Cxx, "hash-a-again", "{}")
        .expect("intern context a2");
    store
        .reuse_session(source, source_context, dest, context_a2)
        .expect("reuse shard A into dest a second time, tying shard B's offset");

    (store, dest)
}

/// Confirms [`setup_symbol_offset_tie_fixture`] actually built the tie
/// shape its own doc comment claims, independent of anything
/// [`SymbolNormResolver`](crate::SymbolNormResolver) does with it -- so a
/// future refactor of the fixture that accidentally stops reproducing the
/// hazard fails loudly here instead of the resolver tests below silently
/// passing for the wrong reason.
#[test]
fn symbol_offset_tie_fixture_actually_ties() {
    let (store, dest) = setup_symbol_offset_tie_fixture("tie-fixture-shape");
    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    assert_eq!(
        groups.len(),
        2,
        "shard A and shard B must be two distinct physical shards"
    );
    let covering_group = groups.first().expect("shard A's group");
    let tied_group = groups.get(1).expect("shard B's group");
    assert_eq!(
        covering_group.registrations.len(),
        2,
        "shard A must be registered twice"
    );
    assert_eq!(
        tied_group.registrations.len(),
        1,
        "shard B must be registered once"
    );
    let a_second = covering_group
        .registrations
        .get(1)
        .expect("shard A's second registration");
    let b_first = tied_group
        .registrations
        .first()
        .expect("shard B's only registration");
    assert_eq!(
        a_second.symbol_offset, b_first.symbol_offset,
        "shard A's second registration must tie shard B's only registration on symbol_offset"
    );
}

/// [`Store::build_symbol_norm_resolver`], built over
/// [`setup_symbol_offset_tie_fixture`]'s tied shards, must resolve EVERY
/// virtual symbol id in the snapshot to exactly the norm id
/// [`Store::all_norm_symbol_map`] reports for it -- an exhaustive sweep,
/// not just the tied ids, so a resolver that got the tie right but broke
/// something else would still fail this test. Before the fix, shard A's
/// second registration's ids resolved to `None` (shadowed by shard B's
/// zero-count tied registration); this proves they resolve correctly now.
#[test]
fn build_symbol_norm_resolver_resolves_every_id_across_a_reused_shards_offset_tie() {
    let (store, dest) = setup_symbol_offset_tie_fixture("resolver-offset-tie");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");

    let all_symbols = store.all_symbols(dest).expect("all symbols");
    // `full_fact_batch`'s two symbols (`app::foo` local id 0, `app::bar`
    // local id 1) carry the same stable key at every registration of shard
    // A (both registrations share the same physical rows); shard B
    // contributes no symbols at all.
    let foo = all_symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "app::foo")
        .cloned()
        .expect("app::foo symbol");
    let bar = all_symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "app::bar")
        .cloned()
        .expect("app::bar symbol");

    let norm_rows = vec![
        NormSymbol {
            id: 0,
            stable_key: foo.stable_key.clone(),
            display_name: foo.display_name.clone(),
            qualified_name: foo.qualified_name.clone(),
            kind: foo.kind,
            canonical_symbol_id: foo.id,
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 2,
            corroborated_by_lower_authority: false,
        },
        NormSymbol {
            id: 1,
            stable_key: bar.stable_key.clone(),
            display_name: bar.display_name.clone(),
            qualified_name: bar.qualified_name.clone(),
            kind: bar.kind,
            canonical_symbol_id: bar.id,
            authority: SemanticAuthority::CompilerResolved,
            representative_count: 2,
            corroborated_by_lower_authority: false,
        },
    ];
    store
        .write_normalization(dest, &norm_rows)
        .expect("write normalization");

    let expected = store
        .all_norm_symbol_map(dest)
        .expect("all_norm_symbol_map");
    assert_eq!(
        expected.len(),
        4,
        "shard A's two symbols, each from two registrations"
    );

    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    let covering_group = groups.first().expect("shard A's group");
    let mut stable_key_to_norm: HashMap<u32, u32> = HashMap::new();
    for (local_id, stable_key_id) in store
        .shard_symbol_stable_keys(covering_group.shard_id)
        .expect("shard symbol stable keys")
    {
        let norm_id = u32::from(local_id != 0);
        stable_key_to_norm.insert(u32::try_from(stable_key_id).unwrap(), norm_id);
    }

    let resolver = store
        .build_symbol_norm_resolver(&groups, &stable_key_to_norm)
        .expect("build symbol norm resolver");

    let mut got: Vec<(SymbolId, u32)> = Vec::new();
    for symbol in &all_symbols {
        if let Some(norm) = resolver.resolve(symbol.id) {
            got.push((symbol.id, norm));
        }
    }
    got.sort_by_key(|(symbol, _)| symbol.0);

    assert_eq!(
        got, expected,
        "every virtual symbol id, including shard A's tied second \
         registration, must resolve to the same norm id all_norm_symbol_map reports"
    );
}

/// Audit finding (task: "audit `symbols_by_id`/`locate_symbol` for the same
/// tie hazard `SymbolNormResolver` had"): unlike `SymbolNormResolver` and
/// `PlacementIndex`, `Store::symbols_by_id` binary-searches
/// `snapshot_shard_entries`'s list, which is produced by a SQL `ORDER BY
/// symbol_offset` query (`facts.rs`) over an index
/// (`idx_snapshot_shards_snapshot_symbol_offset`) added specifically to
/// satisfy it -- NOT by this crate's Rust-side group-major flatten-then-sort
/// (`distinct_shard_groups` groups by shard, `SymbolNormResolver`/
/// `PlacementIndex`/`CallSiteResolver` then flatten those groups). A
/// non-unique SQLite index disambiguates equal keys by the table's own
/// rowid, and `snapshot_shards` rows are appended in registration order
/// with no deletions in this flow, so ties on `symbol_offset` come back in
/// true chronological registration order -- exactly the order the "at most
/// one nonzero-count row, and it is chronologically last" argument this
/// module's doc comments make needs, with no group-major reshuffling to
/// break it. This test exercises `symbols_by_id` (directly) and
/// `Store::norm_id_of` (which calls the crate-private `locate_symbol`,
/// built from the very same SQL list) against the identical tied fixture
/// the resolver tests above use, and both come back correct: **not
/// affected** by this bug class, on the current implementation, for this
/// structural reason -- not by coincidence of this particular fixture.
#[test]
fn symbols_by_id_and_locate_symbol_are_not_affected_by_the_offset_tie() {
    let (store, dest) = setup_symbol_offset_tie_fixture("symbols-by-id-audit");

    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    let covering_group = groups.first().expect("shard A's group");
    let a_second = covering_group
        .registrations
        .get(1)
        .expect("shard A's second (tied) registration");

    // Shard A's second registration's own two virtual symbol ids -- the
    // exact ids `SymbolNormResolver` shadowed pre-fix.
    let tied_foo = offset_i64(0, a_second.symbol_offset).expect("offset foo id");
    let tied_bar = offset_i64(1, a_second.symbol_offset).expect("offset bar id");
    let tied_ids = [
        SymbolId(u32::try_from(tied_foo).expect("foo id fits u32")),
        SymbolId(u32::try_from(tied_bar).expect("bar id fits u32")),
    ];

    let by_id = store.symbols_by_id(dest, &tied_ids).expect("symbols_by_id");
    assert_eq!(
        by_id.len(),
        2,
        "symbols_by_id must return both of shard A's tied-offset ids, not shadow them"
    );
    let mut names: Vec<&str> = by_id
        .iter()
        .map(|symbol| symbol.qualified_name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["app::bar", "app::foo"]);

    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    let norm_rows = vec![NormSymbol {
        id: 0,
        stable_key: sample_key("app::foo", 0x1111),
        display_name: "app::foo".to_owned(),
        qualified_name: "app::foo".to_owned(),
        kind: SymbolKind::Function,
        canonical_symbol_id: tied_ids[0],
        authority: SemanticAuthority::CompilerResolved,
        representative_count: 2,
        corroborated_by_lower_authority: false,
    }];
    store
        .write_normalization(dest, &norm_rows)
        .expect("write normalization");

    let norm_id = store
        .norm_id_of(dest, tied_ids[0])
        .expect("norm_id_of (uses locate_symbol internally)");
    assert_eq!(
        norm_id,
        Some(0),
        "locate_symbol must resolve shard A's tied-offset id to its own physical row, \
         not shadow it with shard B's zero-symbol registration"
    );
}
