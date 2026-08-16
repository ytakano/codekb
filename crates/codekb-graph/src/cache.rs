//! An on-disk cache for [`CallGraph`] (plan/codekb.md item 18, Phase C-1):
//! a per-snapshot serialized copy of [`load_call_graph`]'s result, so a
//! cold `codekb query` invocation or daemon (re)start on an unchanged
//! snapshot can load the graph from disk instead of rebuilding it from the
//! store's raw call-site/call-target facts.
//!
//! The cache is purely an optimization: [`load_call_graph_cached`] with
//! `cache_dir: None` behaves exactly like [`load_call_graph`], and any
//! problem reading or writing the cache -- a missing file, corrupt bytes, a
//! version/snapshot mismatch, or an I/O failure -- falls back to (or
//! degrades to) rebuilding the graph from the store rather than failing the
//! query path.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use codekb_schema::SnapshotId;
use codekb_store::Store;
use serde::{Deserialize, Serialize};

use crate::error::GraphError;
use crate::graph::{CallGraph, load_call_graph};

/// On-disk layout version of `CachedGraph`/[`CallGraph`]. Bump this
/// whenever a change to `CallGraph` or a type it contains would change what
/// an old cache file decodes into -- [`load_call_graph_cached`] rejects any
/// cache file whose `format_version` does not match the running build's,
/// treating it as a cache miss rather than an error.
///
/// Version 2 added `created_at` (plan/codekb.md item 41), so every v1 file
/// is invalidated once.
pub const GRAPH_CACHE_FORMAT_VERSION: u32 = 2;

/// The unit written to (and read from) one `graph-<snapshot>.rmp` cache
/// file: [`CallGraph`] plus the header fields [`load_call_graph_cached`]
/// validates before trusting the cached graph.
///
/// `created_at` is the fingerprint that makes the numeric snapshot id safe
/// to key on (plan/codekb.md item 41): snapshot ids are plain
/// `INTEGER PRIMARY KEY`s that SQLite reissues after the highest row is
/// garbage-collected, so "same id" does not mean "same snapshot". The
/// snapshot's millisecond-precision `created_at` string does -- a reissued
/// id would have to be created in the same millisecond as the snapshot it
/// replaced to collide, which cannot happen across a GC-then-reindex cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedGraph {
    format_version: u32,
    schema_version: u32,
    snapshot: u64,
    created_at: String,
    graph: CallGraph,
}

/// Like [`load_call_graph`], but backed by a per-snapshot on-disk cache
/// under `cache_dir` (plan/codekb.md item 18, Phase C-1).
///
/// `cache_dir: None` is exactly [`load_call_graph`] -- no cache is
/// consulted or written. `cache_dir: Some(dir)` looks for
/// `dir.join("graph-<snapshot>.rmp")`: a decodable file whose
/// `format_version`, `schema_version`, `snapshot`, AND the snapshot's
/// `created_at` fingerprint all match is returned directly; anything else
/// (the file does not exist, fails to decode, or carries a mismatched
/// header) is treated as a cache miss, not an error. On a miss, this builds
/// the graph with [`load_call_graph`] and makes a best-effort attempt to
/// write it back to the cache (creating `cache_dir` if needed, writing a
/// temp file in the same directory, then renaming it into place so
/// concurrent readers never observe a torn file) before returning it -- a
/// write failure never fails this call; see this module's doc comment.
///
/// Even a cache hit performs one point read of the snapshot's metadata
/// (`Store::snapshot_meta`) to obtain the `created_at` fingerprint --
/// without it, a numeric snapshot id reissued after garbage collection
/// would silently serve the PREVIOUS snapshot's graph (plan/codekb.md
/// item 41, observed live: a post-fix `update --full` reused id 4 and
/// `query callers` answered from the pre-fix snapshot's cached graph).
///
/// # Errors
///
/// Returns [`GraphError`] if the snapshot does not exist (the metadata
/// read), and whatever [`load_call_graph`] returns when the cache is
/// missing, stale, or unreadable.
pub fn load_call_graph_cached(
    store: &Store,
    snapshot: SnapshotId,
    cache_dir: Option<&Path>,
) -> Result<CallGraph, GraphError> {
    let Some(dir) = cache_dir else {
        return load_call_graph(store, snapshot);
    };
    let created_at = store.snapshot_meta(snapshot)?.created_at;
    let cache_path = cache_file_path(dir, snapshot);
    if let Some(graph) = read_cached_graph(&cache_path, snapshot, &created_at) {
        return Ok(graph);
    }
    let graph = load_call_graph(store, snapshot)?;
    write_cached_graph_best_effort(dir, &cache_path, snapshot, &created_at, &graph);
    Ok(graph)
}

/// The on-disk cache file path for `snapshot` inside `dir`.
fn cache_file_path(dir: &Path, snapshot: SnapshotId) -> PathBuf {
    dir.join(format!("graph-{}.rmp", snapshot.0))
}

/// Reads and validates `cache_path` as a cache for `snapshot`.
///
/// Returns `None` -- a cache miss, never an error -- if the file does not
/// exist, its bytes do not decode as a [`CachedGraph`], or its
/// `format_version`/`schema_version`/`snapshot` header does not match this
/// build and this snapshot. See this module's doc comment for why a corrupt
/// or stale cache is silently rebuilt rather than surfaced as a failure --
/// this function's contract (an `Option`, not a `Result`) is precisely
/// "give me a trustworthy cached graph if one exists", so an I/O or decode
/// failure here is a normal `None`, not an eroded error.
fn read_cached_graph(
    cache_path: &Path,
    snapshot: SnapshotId,
    created_at: &str,
) -> Option<CallGraph> {
    let bytes = std::fs::read(cache_path).ok()?;
    let cached: CachedGraph = rmp_serde::from_slice(&bytes).ok()?;
    if cached.format_version != GRAPH_CACHE_FORMAT_VERSION
        || cached.schema_version != codekb_schema::SCHEMA_VERSION
        || cached.snapshot != snapshot.0
        || cached.created_at != created_at
    {
        return None;
    }
    Some(cached.graph)
}

/// Source of unique temp-file suffixes for [`try_write_cached_graph`],
/// combined with the writing process's id so concurrent writers (the
/// resident daemon and a directly-invoked `codekb` CLI, say) never collide
/// on the same temp file name.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Best-effort write of `graph` to `cache_path` (via a same-directory temp
/// file and rename, so concurrent readers never see a torn write).
///
/// Every failure inside [`try_write_cached_graph`] -- creating `dir`,
/// encoding `graph`, writing the temp file, or the final rename -- is
/// deliberately dropped here rather than propagated: by the time this is
/// called, [`load_call_graph_cached`] already has the graph it needs to
/// return, and a cache write is purely an optimization for the *next*
/// load. This is the one boundary in this crate exempted from the
/// project's no-swallowed-failures rule (`CLAUDE.md`'s rust-hardening gate
/// 5) -- every other failure path in this module propagates as
/// `Result`/`Option`.
fn write_cached_graph_best_effort(
    dir: &Path,
    cache_path: &Path,
    snapshot: SnapshotId,
    created_at: &str,
    graph: &CallGraph,
) {
    if let Err(_ignored) = try_write_cached_graph(dir, cache_path, snapshot, created_at, graph) {
        // Intentionally dropped -- see this function's doc comment.
    }
}

/// The fallible part of [`write_cached_graph_best_effort`], kept separate
/// so every step can use `?` and the "drop the error" decision lives in
/// exactly one place (that function).
fn try_write_cached_graph(
    dir: &Path,
    cache_path: &Path,
    snapshot: SnapshotId,
    created_at: &str,
    graph: &CallGraph,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let cached = CachedGraph {
        format_version: GRAPH_CACHE_FORMAT_VERSION,
        schema_version: codekb_schema::SCHEMA_VERSION,
        snapshot: snapshot.0,
        created_at: created_at.to_owned(),
        graph: graph.clone(),
    };
    let bytes = rmp_serde::to_vec(&cached).map_err(std::io::Error::other)?;
    let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        "graph-{}.rmp.tmp-{}-{unique}",
        snapshot.0,
        std::process::id()
    ));
    std::fs::write(&tmp_path, &bytes)?;
    match std::fs::rename(&tmp_path, cache_path) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Best-effort cleanup of the now-orphaned temp file. Its own
            // failure is not worth reporting separately: the rename error
            // below already tells the caller (which drops it -- see
            // `write_cached_graph_best_effort`) that the cache write did
            // not complete.
            if std::fs::remove_file(&tmp_path).is_err() {
                // ignored: cleanup is itself best-effort
            }
            Err(err)
        }
    }
}
