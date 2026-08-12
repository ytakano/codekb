//! Phase 11 incremental-update decision logic (plan/codekb.md Phase 11:
//! "Incremental Semantic Updates"): which build-context shards from the
//! previous active snapshot can be reused unmodified in a new snapshot, and
//! copying a reused shard's facts across.
//!
//! A child module of `update.rs` (Rust's file-plus-directory module
//! convention: `update.rs` declares `mod incremental;`, and this file lives
//! at `update/incremental.rs`), kept separate purely to keep the already-long
//! extraction orchestration in `update.rs` readable. Every item here is
//! `pub(super)` and reaches back into `update.rs` (`IngestSink`, `increment`,
//! `hash_repo_relative_file`) as an ordinary parent-module privacy
//! relationship, not a public API of this crate.

use codekb_core::RepoRoot;
use codekb_schema::{BuildContextId, Language, SnapshotId};
use codekb_store::{ExtractorRunStatus, Store};

use super::{IngestSink, hash_repo_relative_file, increment};
use crate::error::CliError;

/// The outcome of planning one discovered build context against the
/// previous active snapshot (if any): reuse its previous shard's facts
/// verbatim, or extract it fresh, with a human-readable reason recorded
/// either way. `plan/codekb.md` Phase 11 asks only that *failed* shard
/// extraction stay visible in coverage metadata; this goes a little further
/// and records a reason for every fresh extraction, reused or not, so
/// `codekb update`'s own summary explains itself.
pub(super) enum ShardDecision {
    /// Reuse the facts already ingested for `prev_context` in
    /// `prev_snapshot`. `extractor_version`/`protocol_version` are copied
    /// from the `Succeeded` run that made this shard eligible for reuse, so
    /// [`reuse_shard`] can record a matching extractor run without a second,
    /// separately-racing lookup.
    Reuse {
        prev_snapshot: SnapshotId,
        prev_context: BuildContextId,
        extractor_version: String,
        protocol_version: Option<u32>,
    },
    /// Extract this context fresh, for `reason`.
    Extract { reason: String },
}

/// Per-update cache of [`hash_repo_relative_file`]'s results, keyed by the
/// repo-relative path passed to it (plan/codekb.md Phase 11 O-2).
///
/// [`decide_shard`] is called once per discovered build context, and two
/// contexts can reference the same file (a shared header, a shared module,
/// or simply the same crate root read by more than one shard's file list).
/// Without this cache, such a file is re-read and re-hashed from disk once
/// per context that references it within the *same* `codekb update` run,
/// even though its content cannot change between those reads: this is the
/// same single-read TOCTOU stance [`reuse_shard`]'s doc comment already
/// gives for not re-hashing a reused shard's files a second time, applied
/// one level up (across shards, not just within one).
///
/// One instance is created per [`super::extract_into_snapshot`] call and
/// threaded `&mut` through every [`decide_shard`] call for both languages
/// (`decide_cxx`/`decide_rust`), so a file's hash is read from disk at most
/// once across the whole update, however many shards' decisions touch it.
///
/// A file that fails to hash (`hash_repo_relative_file` returns `None`) is
/// cached as `None`: a file unreadable once is unreadable for the rest of
/// this update (matching [`hash_repo_relative_file`]'s own documented
/// single-read TOCTOU stance), so re-attempting the read would not learn
/// anything a second decision could act on differently.
#[derive(Debug, Default)]
pub(super) struct FileHashCache(std::collections::HashMap<String, Option<String>>);

impl FileHashCache {
    /// Returns `repo`-relative `path`'s content hash, reading and hashing
    /// it from disk at most once per cache instance; every subsequent call
    /// for the same `path` (through this same cache) returns the stored
    /// value without touching the filesystem again -- see this type's doc
    /// comment.
    fn get_or_hash(&mut self, repo: &RepoRoot, path: &str) -> Option<String> {
        if let Some(cached) = self.0.get(path) {
            return cached.clone();
        }
        let hash = hash_repo_relative_file(repo, path);
        self.0.insert(path.to_owned(), hash.clone());
        hash
    }
}

/// The running tally of shard-level decisions across one `codekb update`
/// run, folded into [`super::UpdateSummary`] once extraction finishes.
#[derive(Debug, Default)]
pub(super) struct ShardPlan {
    /// New-snapshot [`BuildContextId`]s whose facts were reused verbatim
    /// from the previous active snapshot.
    pub(super) reused: Vec<BuildContextId>,
    /// New-snapshot [`BuildContextId`]s that were extracted fresh.
    pub(super) extracted: Vec<BuildContextId>,
    /// Every `extracted` entry's reason, keyed by its
    /// [`BuildContextId`]'s `.0` (a plain `u32`, so the map's key type does
    /// not need `BuildContextId` to grow an `Ord`/`Display` impl of its own
    /// just for this).
    pub(super) invalidation_reasons: std::collections::BTreeMap<u32, String>,
}

/// Decides whether the build context identified by `(language,
/// identity_hash)` -- already interned into the snapshot currently being
/// extracted -- can reuse `prev_snapshot`'s matching shard, per the plan's
/// three reuse conditions: a previous context with the same identity hash
/// exists, its shard's last extractor run succeeded, and every file that
/// shard's facts referenced still hashes the same on disk.
///
/// `full` forces [`ShardDecision::Extract`] unconditionally (`codekb update
/// --full`): the plan's Phase 6 equivalence gate needs both an incremental
/// and a from-scratch path available on demand, not merely as an emergent
/// property of an empty repository.
///
/// `cache` memoizes every file hash this call reads (plan/codekb.md Phase
/// 11 O-2): pass the same [`FileHashCache`] instance across every
/// `decide_shard` call within one `codekb update` run so a file referenced
/// by more than one shard is hashed from disk at most once -- see that
/// type's doc comment.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads can produce.
pub(super) fn decide_shard(
    store: &Store,
    repo: &RepoRoot,
    prev_snapshot: Option<SnapshotId>,
    language: Language,
    identity_hash: &str,
    full: bool,
    cache: &mut FileHashCache,
) -> Result<ShardDecision, CliError> {
    if full {
        return Ok(ShardDecision::Extract {
            reason: "full update requested".to_owned(),
        });
    }
    let Some(prev_snapshot) = prev_snapshot else {
        return Ok(ShardDecision::Extract {
            reason: "new context".to_owned(),
        });
    };

    let prev_context = store
        .build_contexts(prev_snapshot)?
        .into_iter()
        .find(|(_, prev_language, prev_hash)| {
            *prev_language == language && prev_hash == identity_hash
        })
        .map(|(id, _, _)| id);
    let Some(prev_context) = prev_context else {
        return Ok(ShardDecision::Extract {
            reason: "new context".to_owned(),
        });
    };

    let prev_run = store
        .extractor_runs(prev_snapshot)?
        .into_iter()
        .find(|run| {
            run.build_context == Some(prev_context) && run.status == ExtractorRunStatus::Succeeded
        });
    let Some(prev_run) = prev_run else {
        return Ok(ShardDecision::Extract {
            reason: "previous shard failed".to_owned(),
        });
    };

    // A succeeded run does NOT guarantee a registered shard: an extraction
    // that produced no ingestible facts registers nothing (e.g. an
    // external-main-file TU under the C++ --repo-root filter -- the
    // Autoware gtest_main.cc case, plan item 24). Choosing Reuse here
    // would make reuse_session fail hard with ShardNotFound, so downgrade
    // to a fresh extraction instead.
    if !store.has_registered_shard(prev_snapshot, prev_context)? {
        return Ok(ShardDecision::Extract {
            reason: "previous run registered no shard".to_owned(),
        });
    }

    let prev_files = store.shard_file_paths(prev_snapshot, prev_context)?;
    for relative_path in &prev_files {
        let Some(prev_hash) = store.file_hash(prev_snapshot, relative_path)? else {
            // Never recorded (or recorded outside `prev_snapshot`, which
            // cannot happen): treat exactly like an unreadable file, since
            // there is nothing to compare against.
            return Ok(ShardDecision::Extract {
                reason: format!("unreadable file {relative_path}"),
            });
        };
        match cache.get_or_hash(repo, relative_path) {
            Some(current_hash) if current_hash == prev_hash => {}
            Some(_) => {
                return Ok(ShardDecision::Extract {
                    reason: format!("changed file {relative_path}"),
                });
            }
            None => {
                return Ok(ShardDecision::Extract {
                    reason: format!("unreadable file {relative_path}"),
                });
            }
        }
    }

    Ok(ShardDecision::Reuse {
        prev_snapshot,
        prev_context,
        extractor_version: prev_run.extractor_version,
        protocol_version: prev_run.protocol_version,
    })
}

/// Copies `prev_context`'s shard from `prev_snapshot` into `sink.snapshot`
/// under `new_context`, returning the number of symbols/relations/call
/// sites it carried (for [`super::UpdateSummary::cxx_facts`]/
/// [`super::UpdateSummary::rust_facts`]).
///
/// Steps: copy the shard entirely inside SQLite
/// ([`codekb_store::Store::reuse_session`], which derives the id offset it
/// needs itself instead of this caller threading one -- plan/codekb.md's
/// O-3 shard-sharing redesign, commit 1), record every file it referenced,
/// and record a `"shard-reuse"` extractor run. This used to reconstruct the
/// shard as a [`codekb_schema::FactBatch`] ([`Store::shard_batch`]), retag
/// its build context, shift it, and re-`ingest_batch` it -- a full
/// decode/re-encode of every fact row through Rust, and `shard_batch` alone
/// rescans the whole snapshot every time it is called (dogfooding on this
/// repository found this was the dominant cost of a no-op `codekb update`:
/// dozens of shards, each rescanning every fact already in the previous
/// snapshot). `reuse_session` does the same copy as one `INSERT ... SELECT`
/// per fact family, so no fact from this shard ever crosses into Rust here.
///
/// [`Store::fact_files`] (not [`Store::shard_batch`]) supplies the file list
/// to record: [`codekb_store::ReuseStats::file_id_start`]/
/// [`codekb_store::ReuseStats::file_id_end`] name exactly the file ids this
/// shard's copy wrote, so the files whose id falls in that half-open range
/// in `sink.snapshot`'s `fact_files` table are exactly (and only) this
/// shard's -- no other call ever writes into that range, since a snapshot's
/// file ids only ever advance across the calls made into it. `fact_files`
/// reads `sink.snapshot`'s session-wide file table (bounded by the
/// repository's file count), not the whole fact set, so this stays cheap.
///
/// Each file's hash is recorded using the value [`decide_shard`] already
/// read from `prev_snapshot` -- *not* re-read and re-hashed from disk here.
/// That is deliberate, not a shortcut: [`decide_shard`] already proved this
/// exact path currently hashes the same as `prev_snapshot`'s record;
/// re-reading it a second time within the same single-threaded,
/// single-process update would not catch anything that check did not
/// already catch (any change between the two reads is the same TOCTOU
/// window that exists between any other two lines of this pipeline), so it
/// would only cost an extra read per file for no additional safety.
///
/// `codekb status --semantic`'s coverage logic already counts any
/// `Succeeded` run as indexed regardless of `extractor_name`, so recording
/// this reused shard's run as `"shard-reuse"` / `Succeeded` (rather than
/// inventing a status [`codekb_store::ExtractorRunStatus`] has no variant
/// for) makes a fully-reused update report the same coverage as a freshly
/// extracted one.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads/writes can
/// produce.
pub(super) fn reuse_shard(
    prev_snapshot: SnapshotId,
    prev_context: BuildContextId,
    new_context: BuildContextId,
    extractor_version: &str,
    protocol_version: Option<u32>,
    sink: &mut IngestSink<'_>,
) -> Result<usize, CliError> {
    let reuse =
        sink.store
            .reuse_session(prev_snapshot, prev_context, sink.snapshot, new_context)?;
    let facts = reuse
        .copy
        .symbols
        .checked_add(reuse.copy.relations)
        .and_then(|total| total.checked_add(reuse.copy.call_sites))
        .ok_or(CliError::CountOverflow)?;

    for file in sink.store.fact_files(sink.snapshot)? {
        if file.id.0 < reuse.file_id_start.0 || file.id.0 >= reuse.file_id_end.0 {
            continue;
        }
        if let Some(hash) = sink.store.file_hash(prev_snapshot, &file.relative_path)? {
            sink.store
                .record_file(sink.snapshot, &file.relative_path, &hash)?;
            increment(&mut sink.summary.files_recorded)?;
        }
    }

    sink.store.record_extractor_run(
        sink.snapshot,
        Some(new_context),
        "shard-reuse",
        extractor_version,
        protocol_version,
        ExtractorRunStatus::Succeeded,
        Some(&format!("reused from snapshot {}", prev_snapshot.0)),
    )?;

    Ok(facts)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::fs;

    use super::*;
    use codekb_core::{Config, init_repository};
    use codekb_schema::{
        Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, SemanticAuthority,
        SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
    };

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-incremental-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        init_repository(&root, &Config::default_for(tag)).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    fn open_store(repo: &RepoRoot) -> Store {
        Store::open(&repo.db_path()).unwrap()
    }

    fn stable_key(path: &str) -> StableSymbolKey {
        StableSymbolKey {
            schema_version: 1,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: path.to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: u128::try_from(path.len()).unwrap_or(0),
        }
    }

    /// A minimal one-file, one-symbol [`FactBatch`] for `build_context`,
    /// whose single tracked file is `relative_path`. The symbol's
    /// definition span points into that file: [`Store::shard_file_paths`]
    /// (which [`decide_shard`] reads) determines a shard's tracked files
    /// from symbol-definition/evidence/call-site span file ids, not merely
    /// from `FactBatch::files`, so a symbol with no definition span would
    /// leave this shard with no tracked files at all.
    fn one_file_batch(
        build_context: BuildContextId,
        relative_path: &str,
        symbol_path: &str,
    ) -> FactBatch {
        let file = FileFact {
            id: FileId(0),
            relative_path: relative_path.to_owned(),
        };
        let definition = SourceSpan {
            file: FileId(0),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 2,
        };
        let symbol = SymbolFact {
            id: SymbolId(0),
            stable_key: stable_key(symbol_path),
            language: Language::Cxx,
            kind: SymbolKind::Function,
            display_name: symbol_path.to_owned(),
            qualified_name: symbol_path.to_owned(),
            definition: Some(definition),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(0),
        };
        let evidence = Evidence {
            id: EvidenceId(0),
            source_span: Some(definition),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        FactBatch {
            files: vec![file],
            types: Vec::new(),
            symbols: vec![symbol],
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: vec![evidence],
        }
    }

    /// Regression (plan item 24, Autoware): a build context can carry a
    /// SUCCEEDED extractor run and yet have no registered shard (an
    /// extraction that produced no ingestible facts registers nothing).
    /// `decide_shard` must downgrade that context to `Extract` instead of
    /// choosing `Reuse` -- which would make `reuse_session` fail the whole
    /// update with `ShardNotFound`.
    #[test]
    fn decide_shard_extracts_when_a_succeeded_run_registered_no_shard() {
        let repo = temp_repo("succeeded-no-shard");
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-empty", "{}")
            .unwrap();
        // Succeeded run, but NO ingest_batch call: no shard exists.
        store
            .record_extractor_run(
                prev_snapshot,
                Some(context),
                "test-extractor",
                "1.0.0",
                None,
                ExtractorRunStatus::Succeeded,
                None,
            )
            .unwrap();

        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &store,
            &repo,
            Some(prev_snapshot),
            Language::Cxx,
            "hash-empty",
            false,
            &mut cache,
        )
        .unwrap();
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, "previous run registered no shard");
            }
            ShardDecision::Reuse { .. } => panic!("expected Extract, got Reuse"),
        }
    }

    #[test]
    fn file_hash_cache_returns_the_stored_hash_without_re_reading() {
        let repo = temp_repo("cache-no-reread");
        let path = repo.path().join("watched.txt");
        fs::write(&path, b"version one").unwrap();

        let mut cache = FileHashCache::default();
        let first = cache.get_or_hash(&repo, "watched.txt");
        assert!(first.is_some());

        fs::write(&path, b"version two, a longer replacement body").unwrap();

        // Same cache instance: still the stale, cached value -- the whole
        // point of the cache is that this does not re-read the file.
        let second = cache.get_or_hash(&repo, "watched.txt");
        assert_eq!(second, first, "a cache hit must not re-read the file");

        // A fresh cache has never seen this path, so it reads the current
        // (changed) content.
        let mut fresh_cache = FileHashCache::default();
        let third = fresh_cache.get_or_hash(&repo, "watched.txt");
        assert_ne!(
            third, first,
            "a fresh cache must see the file's current content"
        );
    }

    #[test]
    fn file_hash_cache_caches_an_unreadable_file_as_none() {
        let repo = temp_repo("cache-unreadable");
        // Never written: `hash_repo_relative_file` returns `None`.
        let mut cache = FileHashCache::default();
        assert_eq!(cache.get_or_hash(&repo, "does/not/exist.txt"), None);
        // A second lookup through the same cache is still `None`, served
        // from the cache rather than re-attempting the read.
        assert_eq!(cache.get_or_hash(&repo, "does/not/exist.txt"), None);
    }

    /// plan/codekb.md Phase 11 O-2's acceptance case: a file shared by two
    /// build contexts changes on disk. Both contexts' `decide_shard` calls
    /// -- sharing one [`FileHashCache`] -- must independently decide
    /// `Extract` for the changed file: the cache must share the file's
    /// freshly-read *content hash*, never a *comparison verdict*, so a
    /// "changed" result for one context's `prev_hash` can never mask a
    /// different (or the same) verdict for another context checking the
    /// same path against its own recorded `prev_hash`.
    #[test]
    fn decide_shard_detects_a_changed_shared_file_for_both_contexts_through_one_cache() {
        let repo = temp_repo("cache-shared-changed");
        let shared_path = "shared.txt";
        let absolute = repo.path().join(shared_path);
        fs::write(&absolute, b"original content").unwrap();
        let original_hash = hash_repo_relative_file(&repo, shared_path)
            .expect("the file was just written and must hash");

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context_a = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-a", "{}")
            .unwrap();
        let context_b = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-b", "{}")
            .unwrap();

        // Each context's batch becomes its own shard (plan/codekb.md's O-3
        // shard-sharing redesign): every shard's ids are shard-local, so
        // both batches reusing raw id `0` for their symbol/evidence/file no
        // longer needs an offset shift to avoid colliding.
        let batch_a = one_file_batch(context_a, shared_path, "app::a");
        store
            .ingest_batch(prev_snapshot, &batch_a, "1.0.0", Some(1))
            .unwrap();
        let batch_b = one_file_batch(context_b, shared_path, "app::b");
        store
            .ingest_batch(prev_snapshot, &batch_b, "1.0.0", Some(1))
            .unwrap();

        store
            .record_file(prev_snapshot, shared_path, &original_hash)
            .unwrap();
        for context in [context_a, context_b] {
            store
                .record_extractor_run(
                    prev_snapshot,
                    Some(context),
                    "test-extractor",
                    "1.0.0",
                    None,
                    ExtractorRunStatus::Succeeded,
                    None,
                )
                .unwrap();
        }

        // Change the shared file on disk after both shards were recorded.
        fs::write(&absolute, b"changed content, definitely different now").unwrap();

        let mut cache = FileHashCache::default();

        let decision_a = decide_shard(
            &store,
            &repo,
            Some(prev_snapshot),
            Language::Cxx,
            "hash-a",
            false,
            &mut cache,
        )
        .unwrap();
        match decision_a {
            ShardDecision::Extract { reason } => {
                assert!(reason.starts_with("changed file"), "{reason}");
            }
            ShardDecision::Reuse { .. } => panic!("context_a must detect the changed file"),
        }

        let decision_b = decide_shard(
            &store,
            &repo,
            Some(prev_snapshot),
            Language::Cxx,
            "hash-b",
            false,
            &mut cache,
        )
        .unwrap();
        match decision_b {
            ShardDecision::Extract { reason } => {
                assert!(reason.starts_with("changed file"), "{reason}");
            }
            ShardDecision::Reuse { .. } => {
                panic!("context_b must also detect the changed file through the shared cache")
            }
        }
    }
}
