#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::path::PathBuf;

use codekb_schema::{BuildContextId, FileId, Language, SnapshotId, SnapshotState};

use crate::{ExtractorRunStatus, Store, StoreError};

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
    assert_eq!(version, 1);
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
            assert_eq!(supported, 1);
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
