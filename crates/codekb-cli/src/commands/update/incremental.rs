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
//! `hash_input_file`, `is_pseudo_file_path`) as an ordinary parent-module
//! privacy relationship, not a public API of this crate.

use std::collections::{HashMap, HashSet};

use codekb_core::RepoRoot;
use codekb_schema::{BuildContextId, Language, SnapshotId};
use codekb_store::{ExtractorRunRecord, ExtractorRunStatus, StatCacheEntry, Store};

use super::{IngestSink, hash_input_file, increment, is_pseudo_file_path};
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
    /// [`reuse_shards_batch`] can record a matching extractor run without a
    /// second, separately-racing lookup.
    Reuse {
        prev_snapshot: SnapshotId,
        prev_context: BuildContextId,
        extractor_version: String,
        protocol_version: Option<u32>,
    },
    /// Extract this context fresh, for `reason`.
    Extract { reason: String },
}

/// Per-update cache of [`hash_input_file`]'s results, keyed by the path
/// passed to it (repo-relative or absolute -- plan/codekb.md Phase 11 O-2).
///
/// [`decide_shard`] is called once per discovered build context, and two
/// contexts can reference the same file (a shared header, a shared module,
/// or simply the same crate root read by more than one shard's file list).
/// Without this cache, such a file is re-read and re-hashed from disk once
/// per context that references it within the *same* `codekb update` run,
/// even though its content cannot change between those reads: this is the
/// same single-read TOCTOU stance the old per-shard `reuse_shard` helper's
/// doc comment gave for not re-hashing a reused shard's files a second time,
/// applied one level up (across shards, not just within one).
///
/// One instance is created per [`super::extract_into_snapshot`] call and
/// threaded `&mut` through every [`decide_shard`] call for both languages
/// (`decide_cxx`/`decide_rust`), so a file's hash is read from disk at most
/// once across the whole update, however many shards' decisions touch it.
///
/// A file that fails to hash (`hash_input_file` returns `None`) is cached
/// as `None`: a file unreadable once is unreadable for the rest of this
/// update (matching [`hash_input_file`]'s own documented single-read
/// TOCTOU stance), so re-attempting the read would not learn anything a
/// second decision could act on differently.
///
/// # Persistent stat-based hash cache (plan/codekb.md's incremental-update
/// performance work, Part A)
///
/// This type also owns the *persistent*, cross-run stat cache
/// (`codekb_store::StatCacheEntry`/`file_stat_cache`): a file whose current
/// `stat(2)` identity (size, mtime in nanoseconds, inode) matches an entry
/// [`Self::new`] already loaded from the store can reuse that entry's hash
/// without ever being read, even on the *first* [`decide_shard`] call that
/// touches it in this run -- unlike the in-memory `content` map above, which
/// only ever helps a file referenced by more than one shard within the same
/// `codekb update`. [`super::prehash_input_files`] is the only caller that
/// consults the stat cache directly (via [`Self::stat_lookup`]/
/// [`Self::record_stat_hit`]/[`Self::record_stat_miss`]/
/// [`Self::queue_stat_upsert`]) and warms `content` with the result either
/// way, so [`Self::get_or_hash`]'s callers (`decide_shard`) never need to
/// know which layer answered a hit.
#[derive(Debug, Default)]
pub(super) struct FileHashCache {
    content: HashMap<String, Option<String>>,
    /// The whole persistent stat cache, loaded once by [`Self::new`].
    /// Read-only for the lifetime of this instance: every path that turns
    /// out to need a fresh entry is recorded in `pending_upserts` instead,
    /// and only written back to the store by [`Self::flush_stat_cache`].
    stat_cache: HashMap<String, StatCacheEntry>,
    /// New or changed stat-cache entries, accumulated across every
    /// [`super::prehash_input_files`] call this update makes and written
    /// back in one [`codekb_store::Store::upsert_stat_cache`] call by
    /// [`Self::flush_stat_cache`].
    pending_upserts: HashMap<String, StatCacheEntry>,
    stat_hits: usize,
    stat_misses: usize,
    /// Set from `CODEKB_NO_STAT_CACHE=1` (checked once, in [`Self::new`]):
    /// bypasses both reads (`stat_cache` is never loaded) and writes
    /// (`flush_stat_cache` never upserts) of the persistent cache, without
    /// touching the per-run `content` memoization above.
    stat_cache_disabled: bool,
}

impl FileHashCache {
    /// Creates a cache for one `codekb update` run: loads the persistent
    /// stat cache from `store` up front (one query --
    /// [`codekb_store::Store::load_stat_cache`]), unless `no_stat_cache` is
    /// set, in which case the persistent cache is neither loaded here nor
    /// written back by [`Self::flush_stat_cache`] -- the
    /// `CODEKB_NO_STAT_CACHE=1` escape hatch, checked once by
    /// [`super::extract_into_snapshot`] and threaded through as this plain
    /// `bool` rather than re-reading the environment at every call site.
    ///
    /// # Errors
    ///
    /// Propagates [`CliError`] from [`codekb_store::Store::load_stat_cache`].
    pub(super) fn new(store: &Store, no_stat_cache: bool) -> Result<Self, CliError> {
        if no_stat_cache {
            return Ok(Self {
                stat_cache_disabled: true,
                ..Self::default()
            });
        }
        let stat_cache = store.load_stat_cache()?;
        Ok(Self {
            stat_cache,
            ..Self::default()
        })
    }

    /// Returns `repo`-relative `path`'s content hash, reading and hashing
    /// it from disk at most once per cache instance; every subsequent call
    /// for the same `path` (through this same cache) returns the stored
    /// value without touching the filesystem again -- see this type's doc
    /// comment.
    fn get_or_hash(&mut self, repo: &RepoRoot, path: &str) -> Option<String> {
        if let Some(cached) = self.content.get(path) {
            return cached.clone();
        }
        let hash = hash_input_file(repo, path);
        self.content.insert(path.to_owned(), hash.clone());
        hash
    }

    /// Inserts every `(path, hash)` pair a parallel hashing pre-pass
    /// ([`super::prehash_input_files`], plan/codekb.md item 24, O-B) already
    /// computed, so the sequential [`decide_shard`] loop that follows hits
    /// a warm cache via [`Self::get_or_hash`] instead of reading the file
    /// itself. A path already present (from an earlier pre-pass batch, or
    /// from a `get_or_hash` call before this one) is left untouched: this
    /// type's cached hash for one path is only ever read from disk once
    /// per cache instance (see this type's doc comment), and every
    /// pre-pass result for the same path is the same content hash anyway,
    /// so overwriting would be equally correct -- skipping is simply
    /// cheaper.
    pub(super) fn warm(&mut self, results: impl IntoIterator<Item = (String, Option<String>)>) {
        for (path, hash) in results {
            self.content.entry(path).or_insert(hash);
        }
    }

    /// Whether the persistent stat cache is active this run -- `false` only
    /// when `CODEKB_NO_STAT_CACHE=1` was set (see [`Self::new`]).
    pub(super) fn stat_cache_enabled(&self) -> bool {
        !self.stat_cache_disabled
    }

    /// The persistent cache's entry for `path`, if any -- `None` either
    /// because `path` was never recorded, or because the cache is disabled
    /// (which loads nothing in the first place, so every lookup misses).
    pub(super) fn stat_lookup(&self, path: &str) -> Option<&StatCacheEntry> {
        self.stat_cache.get(path)
    }

    /// Records that a candidate path's current stat identity matched a
    /// loaded [`StatCacheEntry`] (its hash was reused without a read).
    ///
    /// # Errors
    ///
    /// Returns [`CliError::CountOverflow`] if the running tally would
    /// overflow `usize`.
    pub(super) fn record_stat_hit(&mut self) -> Result<(), CliError> {
        self.stat_hits = self
            .stat_hits
            .checked_add(1)
            .ok_or(CliError::CountOverflow)?;
        Ok(())
    }

    /// Records that a candidate path needed a full read+hash: either it had
    /// no matching (or no) stat-cache entry, or its metadata could not even
    /// be read.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::CountOverflow`] if the running tally would
    /// overflow `usize`.
    pub(super) fn record_stat_miss(&mut self) -> Result<(), CliError> {
        self.stat_misses = self
            .stat_misses
            .checked_add(1)
            .ok_or(CliError::CountOverflow)?;
        Ok(())
    }

    /// Queues `(path, entry)` to be written back by [`Self::flush_stat_cache`].
    /// A later call for the same `path` (impossible within one
    /// [`super::prehash_input_files`] call, since each candidate path is
    /// hashed at most once, but harmless either way) simply replaces the
    /// earlier queued entry.
    pub(super) fn queue_stat_upsert(&mut self, path: String, entry: StatCacheEntry) {
        self.pending_upserts.insert(path, entry);
    }

    /// This run's cumulative `(hits, misses)` against the persistent stat
    /// cache, for [`super::UpdateSummary::stat_cache_hits`]/
    /// [`super::UpdateSummary::stat_cache_misses`]. Both stay `0` when the
    /// cache is disabled (see [`Self::stat_cache_enabled`]): a disabled
    /// cache is never consulted at all, rather than being consulted and
    /// always missing.
    pub(super) fn stat_counts(&self) -> (usize, usize) {
        (self.stat_hits, self.stat_misses)
    }

    /// Writes every entry queued by [`Self::queue_stat_upsert`] back to the
    /// persistent stat cache in one transaction
    /// ([`codekb_store::Store::upsert_stat_cache`]), then clears the queue.
    /// A no-op when the cache is disabled, or when nothing was queued.
    ///
    /// # Errors
    ///
    /// Propagates [`CliError`] from [`codekb_store::Store::upsert_stat_cache`].
    pub(super) fn flush_stat_cache(&mut self, store: &Store) -> Result<(), CliError> {
        if self.stat_cache_disabled || self.pending_upserts.is_empty() {
            return Ok(());
        }
        let entries: Vec<(String, StatCacheEntry)> = self.pending_upserts.drain().collect();
        store.upsert_stat_cache(&entries)?;
        Ok(())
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

/// The outcome of [`find_reusable_shard`]'s lookup against `prev_snapshot`
/// for one `(language, identity_hash)` pair: either a previous shard is
/// eligible for reuse (a matching context, a succeeded run, and a
/// registered shard all exist), carrying that shard's tracked file list,
/// or it is not, for a human-readable reason.
///
/// Factored out of [`decide_shard`] so [`collect_hashable_paths`]'s
/// hashing pre-pass (plan/codekb.md item 24's O-B decide-phase
/// hashing-parallelism follow-up) can perform *exactly* the same
/// eligibility lookup `decide_shard` itself uses to decide whether a
/// shard's files matter at all -- sharing one implementation instead of
/// two independently-written copies that could silently drift apart.
enum ReusableShard {
    /// `files` is the eligible shard's tracked file list
    /// ([`codekb_store::Store::shard_file_paths`]), still possibly
    /// containing pseudo-paths -- callers filter those themselves (see
    /// [`is_pseudo_file_path`]), matching [`decide_shard`]'s own loop.
    Eligible {
        prev_context: BuildContextId,
        extractor_version: String,
        protocol_version: Option<u32>,
        files: Vec<String>,
    },
    /// No previous shard is eligible for reuse, for `reason`.
    Ineligible { reason: String },
}

/// A whole-snapshot, precomputed view of `prev_snapshot`'s build contexts,
/// their most recent *succeeded* extractor run, and their registered
/// shard's tracked file list -- everything [`find_reusable_shard`] needs,
/// loaded with exactly three queries total
/// ([`codekb_store::Store::build_contexts`],
/// [`codekb_store::Store::extractor_runs`],
/// [`codekb_store::Store::all_shard_file_paths`]) instead of the same three
/// queries repeated once per candidate build context.
///
/// # Why this exists (plan/codekb.md's incremental-update performance work, Part B)
///
/// Before this type existed, [`find_reusable_shard`] took `store` and
/// `prev_snapshot` directly and called `build_contexts(prev_snapshot)` /
/// `extractor_runs(prev_snapshot)` -- each a full read of that *entire*
/// table -- itself, once per call. It is called (via
/// [`collect_hashable_paths`] and [`decide_shard`]) once per discovered
/// build context, twice over: on a repository the size of Autoware (2,592
/// C++ contexts alone), that meant thousands of calls each re-reading and
/// re-parsing the same thousands-of-rows tables from scratch just to answer
/// one context's "is your previous shard reusable" question -- an
/// `O(contexts * total_rows)` cost, measured at roughly 16s of `codekb
/// update`'s decide phase. [`Self::load_timed`] pays for those two whole-table reads exactly once
/// per update (shared across both `decide_cxx` and `decide_rust`, since both
/// query the same `prev_snapshot`), and every per-context lookup after that
/// is an in-memory `HashMap` lookup.
///
/// This is purely a data-source change: [`find_reusable_shard`]'s decision
/// for any given `(language, identity_hash)` is identical to what it always
/// was, built from the exact same three conditions (a previous context with
/// this identity hash exists, its shard's last extractor run succeeded, and
/// it registered a shard) -- see that function's doc comment.
pub(super) struct PrevSnapshotIndex {
    /// `(language, identity_hash) -> build context id`, from
    /// [`codekb_store::Store::build_contexts`].
    contexts: HashMap<(Language, String), BuildContextId>,
    /// `build context id -> (extractor_version, protocol_version)` for its
    /// FIRST `Succeeded` run, in id order -- matching the old per-context
    /// `find_reusable_shard`'s `.find()` over
    /// [`codekb_store::Store::extractor_runs`], which likewise stopped at
    /// the first `Succeeded` match rather than the most recent one. In
    /// practice each build context gets at most one extractor run per
    /// snapshot, so "first" and "only" coincide.
    succeeded_runs: HashMap<BuildContextId, (String, Option<u32>)>,
    /// `build context id -> tracked file list`, from
    /// [`codekb_store::Store::all_shard_file_paths`]. A key's ABSENCE means
    /// no shard is registered for that build context at all (see that
    /// method's doc comment); a key present with an empty `Vec` means a
    /// shard is registered but tracks zero files.
    shard_files: HashMap<BuildContextId, Vec<String>>,
    /// `path -> content hash` for every file `prev_snapshot` recorded, from
    /// [`codekb_store::Store::file_hashes`] -- one whole-table read instead
    /// of [`decide_shard`]'s former per-tracked-file
    /// `Store::file_hash` point query: on the kernel the decide loop visits
    /// ~2M tracked-file entries (3,018 contexts x ~660 each), and paying a
    /// SQLite point lookup for every visit measured at ~33s of an otherwise
    /// ~4s no-change update (plan/codekb.md item 50); this map is ~7k
    /// entries.
    file_hashes: HashMap<String, String>,
}

/// Wall time of each of [`PrevSnapshotIndex::load_timed`]'s four
/// whole-snapshot reads, reported as phase-timing lines by `run_update`.
#[derive(Debug, Clone, Copy)]
pub(super) struct PrevIndexLoadTimings {
    /// `Store::build_contexts`.
    pub(super) contexts: std::time::Duration,
    /// `Store::extractor_runs`.
    pub(super) runs: std::time::Duration,
    /// `Store::all_shard_file_paths` -- the `snapshot_shards`-sized one.
    pub(super) shard_files: std::time::Duration,
    /// `Store::file_hashes` -- the whole `files` table, one row per unique
    /// recorded file.
    pub(super) file_hashes: std::time::Duration,
}

impl PrevSnapshotIndex {
    /// Loads every piece of `prev_snapshot` [`find_reusable_shard`] can ever
    /// need, in four whole-snapshot queries -- see this type's doc comment.
    /// Test-only convenience over [`Self::load_timed`] (production's one
    /// call site wants the timings for the phase report).
    ///
    /// # Errors
    ///
    /// Propagates any [`CliError`] the underlying store reads can produce.
    #[cfg(test)]
    pub(super) fn load(store: &Store, prev_snapshot: SnapshotId) -> Result<Self, CliError> {
        Ok(Self::load_timed(store, prev_snapshot)?.0)
    }

    /// The index plus each of its four whole-snapshot reads' own wall time,
    /// for the update-pipeline phase report (the item 48/50 ingest-CPU
    /// measurement surface: on the kernel the shard-files read walks ~2M
    /// `snapshot_shards` registrations and was previously invisible in any
    /// phase bucket).
    ///
    /// # Errors
    ///
    /// Propagates any [`CliError`] the underlying store reads can produce.
    pub(super) fn load_timed(
        store: &Store,
        prev_snapshot: SnapshotId,
    ) -> Result<(Self, PrevIndexLoadTimings), CliError> {
        let contexts_started = std::time::Instant::now();
        let mut contexts = HashMap::new();
        for (id, language, identity_hash) in store.build_contexts(prev_snapshot)? {
            contexts.insert((language, identity_hash), id);
        }
        let contexts_time = contexts_started.elapsed();

        let runs_started = std::time::Instant::now();
        let mut succeeded_runs: HashMap<BuildContextId, (String, Option<u32>)> = HashMap::new();
        for run in store.extractor_runs(prev_snapshot)? {
            if run.status != ExtractorRunStatus::Succeeded {
                continue;
            }
            let Some(build_context) = run.build_context else {
                continue;
            };
            succeeded_runs
                .entry(build_context)
                .or_insert((run.extractor_version, run.protocol_version));
        }
        let runs_time = runs_started.elapsed();

        let shard_files_started = std::time::Instant::now();
        let shard_files = store.all_shard_file_paths(prev_snapshot)?;
        let shard_files_time = shard_files_started.elapsed();

        let file_hashes_started = std::time::Instant::now();
        let file_hashes = store.file_hashes(prev_snapshot)?;
        let file_hashes_time = file_hashes_started.elapsed();

        Ok((
            Self {
                contexts,
                succeeded_runs,
                shard_files,
                file_hashes,
            },
            PrevIndexLoadTimings {
                contexts: contexts_time,
                runs: runs_time,
                shard_files: shard_files_time,
                file_hashes: file_hashes_time,
            },
        ))
    }

    /// The previous snapshot's recorded content hash for `path`, or `None`
    /// when it recorded none -- [`decide_shard`]'s in-memory replacement for
    /// a per-file `Store::file_hash` point query (this type's `file_hashes`
    /// field doc).
    pub(super) fn file_hash(&self, path: &str) -> Option<&str> {
        self.file_hashes.get(path).map(String::as_str)
    }

    /// True when at least one context in this index recorded a `Succeeded`
    /// run whose `extractor_version` differs from the probed
    /// currently-installed extractor's version for its language --
    /// `current_cxx_version` for [`Language::Cxx`]/[`Language::C`],
    /// `current_rust_version` for [`Language::Rust`].
    ///
    /// Used by [`super::compute_unchanged_snapshot`] as an explicit,
    /// independent guard against the O-1 no-change short-circuit applying
    /// after an extractor upgrade (plan/codekb.md's live extractor-version
    /// staleness fix): a per-context version mismatch already makes
    /// [`find_reusable_shard`] decide `Extract` (making `plan.extracted`
    /// non-empty) for every context [`super::decide_cxx`]/
    /// [`super::decide_rust`] actually discovers and decides on this run, but
    /// this re-checks the previous snapshot's own contexts directly,
    /// independent of discovery, as defense in depth.
    ///
    /// A language whose probe is `None` (the extractor could not be probed)
    /// is never compared for that language, mirroring
    /// [`find_reusable_shard`]'s own "skip the comparison" behavior.
    pub(super) fn extractor_version_changed(
        &self,
        current_cxx_version: Option<&str>,
        current_rust_version: Option<&str>,
    ) -> bool {
        for (&(language, _), build_context) in &self.contexts {
            let Some((extractor_version, _)) = self.succeeded_runs.get(build_context) else {
                continue;
            };
            let current = match language {
                Language::Cxx | Language::C => current_cxx_version,
                Language::Rust => current_rust_version,
            };
            if let Some(current) = current
                && extractor_version != current
            {
                return true;
            }
        }
        false
    }
}

/// Looks up whether `(language, identity_hash)` has a previous shard in
/// `index`'s snapshot eligible for reuse, per the plan's three reuse
/// conditions: a previous context with the same identity hash exists, its
/// shard's last extractor run succeeded, and it registered a shard (a
/// succeeded run does NOT guarantee a registered shard: an extraction that
/// produced no ingestible facts registers nothing, e.g. an
/// external-main-file TU under the C++ `--repo-root` filter -- the
/// Autoware `gtest_main.cc` case, plan item 24. Choosing `Eligible` there
/// would make `reuse_session` fail hard with `ShardNotFound`, so this
/// downgrades to `Ineligible` instead).
///
/// Does not compare any file's content -- see [`decide_shard`] and
/// [`collect_hashable_paths`], this lookup's two callers, for what each
/// does with `Eligible`'s file list. Purely an in-memory lookup against
/// `index` (see [`PrevSnapshotIndex`]'s doc comment): this used to read the
/// store directly and could fail, but every failure mode moved into
/// [`PrevSnapshotIndex::load_timed`], so this function cannot fail at all.
///
/// # Extractor-version invalidation (live-staleness fix)
///
/// `current_extractor_version`, when `Some`, is the version the
/// currently-installed extractor for `language` reports right now (probed
/// once per update -- see `codekb_extract_cxx::probe_extractor_version`/
/// `codekb_extract_rust::probe_extractor_version`). If the previous
/// `Succeeded` run's `extractor_version` differs from it, the shard is
/// `Ineligible` regardless of whether its files are otherwise unchanged: an
/// upgraded extractor can emit different facts for byte-identical input (a
/// new relation kind, a fixed resolution bug, ...), so a shard extracted by
/// an older version must never be silently carried forward as if nothing
/// changed. `None` (the extractor could not be probed -- e.g. it is not
/// installed at all) skips this comparison entirely, preserving today's
/// behavior; the existing missing-extractor handling elsewhere already
/// covers "extraction is needed but the extractor is unavailable".
fn find_reusable_shard(
    index: &PrevSnapshotIndex,
    language: Language,
    identity_hash: &str,
    current_extractor_version: Option<&str>,
) -> ReusableShard {
    let key = (language, identity_hash.to_owned());
    let Some(&prev_context) = index.contexts.get(&key) else {
        return ReusableShard::Ineligible {
            reason: "new context".to_owned(),
        };
    };

    let Some((extractor_version, protocol_version)) = index.succeeded_runs.get(&prev_context)
    else {
        return ReusableShard::Ineligible {
            reason: "previous shard failed".to_owned(),
        };
    };

    if let Some(current_version) = current_extractor_version
        && extractor_version != current_version
    {
        return ReusableShard::Ineligible {
            reason: format!("extractor version changed ({extractor_version} -> {current_version})"),
        };
    }

    let Some(files) = index.shard_files.get(&prev_context) else {
        return ReusableShard::Ineligible {
            reason: "previous run registered no shard".to_owned(),
        };
    };

    ReusableShard::Eligible {
        prev_context,
        extractor_version: extractor_version.clone(),
        protocol_version: *protocol_version,
        files: files.clone(),
    }
}

/// Collects the unique, non-pseudo file paths [`decide_shard`] would read
/// from disk for every `(language, identity_hash)` pair in `discovered`
/// that currently has a shard eligible for reuse (plan/codekb.md item 24, O-B):
/// exactly the paths a hashing pre-pass should warm a [`FileHashCache`]
/// with before the (still sequential) `decide_shard` loop consults it. A
/// `(language, identity_hash)` pair [`find_reusable_shard`] reports
/// `Ineligible` for contributes nothing here -- `decide_shard` would
/// return `Extract` for that same context before ever reaching its
/// file-comparison loop, so nothing this function could hash for it would
/// be consulted anyway. `current_extractor_version` is forwarded verbatim to
/// [`find_reusable_shard`] (see that function's own doc comment): a shard
/// [`find_reusable_shard`] would invalidate on a version mismatch
/// contributes nothing here either, for the same reason.
///
/// # Determinism
///
/// This only reads from the already-loaded `index` (see
/// [`FileHashCache`]'s doc comment for why the *result* of hashing those
/// paths is likewise order-independent); it never touches the store or
/// assigns an id. The arbitrary order a [`std::collections::HashSet`]
/// yields `discovered`'s paths in, and the arbitrary order a caller's
/// worker threads hash them in, can therefore never affect a fact id:
/// every path's hash is a pure function of its content, independent of
/// when or by which thread it was computed.
pub(super) fn collect_hashable_paths<'a>(
    index: &PrevSnapshotIndex,
    discovered: impl IntoIterator<Item = (Language, &'a str)>,
    current_extractor_version: Option<&str>,
) -> std::collections::HashSet<String> {
    let mut paths = std::collections::HashSet::new();
    for (language, identity_hash) in discovered {
        let files =
            match find_reusable_shard(index, language, identity_hash, current_extractor_version) {
                ReusableShard::Eligible { files, .. } => files,
                ReusableShard::Ineligible { .. } => continue,
            };
        for path in files {
            if !is_pseudo_file_path(&path) {
                paths.insert(path);
            }
        }
    }
    paths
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
/// type's doc comment. As of plan item 24's O-B, `cache` may already have been
/// warmed in parallel by [`collect_hashable_paths`] plus a caller-side
/// hashing pre-pass before this function is ever called; either way,
/// `cache.get_or_hash` below is the only thing that can tell the
/// difference, and it behaves identically (a hit instead of a disk read).
///
/// `prev` bundles the previous active snapshot together with its
/// precomputed [`PrevSnapshotIndex`] (plan/codekb.md's incremental-update
/// performance work, Part B) so the two can never desync: `None` means
/// either there is no previous snapshot at all, or the caller chose not to
/// build an index for it (both cases [`super::extract_into_snapshot`]
/// already treats identically -- see its own construction of this value),
/// and either way this decides `Extract` for reason `"new context"` exactly
/// as the old plain `prev_snapshot: Option<SnapshotId>` parameter did.
///
/// `current_extractor_version` is forwarded verbatim to
/// [`find_reusable_shard`] -- see that function's own doc comment for the
/// live-staleness invalidation it performs when this is `Some` and differs
/// from the previous succeeded run's recorded version.
///
/// Infallible since plan item 50: every input it consults -- the
/// [`PrevSnapshotIndex`] (including the preloaded `files`-table hashes) and
/// the [`FileHashCache`] -- is in memory; the per-file `Store::file_hash`
/// point query that used to make this fallible is gone (it also cost ~33s
/// per kernel no-change update, ~2M point lookups).
pub(super) fn decide_shard(
    repo: &RepoRoot,
    prev: Option<(SnapshotId, &PrevSnapshotIndex)>,
    language: Language,
    identity_hash: &str,
    full: bool,
    cache: &mut FileHashCache,
    current_extractor_version: Option<&str>,
) -> ShardDecision {
    if full {
        return ShardDecision::Extract {
            reason: "full update requested".to_owned(),
        };
    }
    let Some((prev_snapshot, prev_index)) = prev else {
        return ShardDecision::Extract {
            reason: "new context".to_owned(),
        };
    };

    let (prev_context, extractor_version, protocol_version, prev_files) = match find_reusable_shard(
        prev_index,
        language,
        identity_hash,
        current_extractor_version,
    ) {
        ReusableShard::Ineligible { reason } => {
            return ShardDecision::Extract { reason };
        }
        ReusableShard::Eligible {
            prev_context,
            extractor_version,
            protocol_version,
            files,
        } => (prev_context, extractor_version, protocol_version, files),
    };

    for relative_path in &prev_files {
        if is_pseudo_file_path(relative_path) {
            // A Clang scratch-buffer name like `<built-in>`: never recorded
            // by `record_shard_files`, and has no content to compare, so it
            // can never invalidate this shard.
            continue;
        }
        // In-memory lookup against the index's preloaded `files` table, not
        // a `Store::file_hash` point query: the kernel decide loop visits
        // ~2M tracked-file entries and the per-visit SQLite lookup measured
        // at ~33s of an otherwise ~4s no-change update (plan/codekb.md
        // item 50).
        let Some(prev_hash) = prev_index.file_hash(relative_path) else {
            // No hash row for this tracked file in `prev_snapshot`: nothing
            // to compare against, so the shard must re-extract. Reported
            // under its own reason (not "unreadable file"): the 2026-08-20
            // ingest-CPU experiment (plan/codekb.md item 48) hit this branch
            // for EVERY kernel shard -- a snapshot built with 100% reused
            // header blocks records no file rows for block-tracked headers
            // (`ingest_cxx_extraction` only records retained batches' files)
            // -- and the old "unreadable file" wording sent the diagnosis
            // toward filesystem permissions instead of the missing rows.
            return ShardDecision::Extract {
                reason: format!("no recorded hash for file {relative_path}"),
            };
        };
        match cache.get_or_hash(repo, relative_path) {
            Some(current_hash) if current_hash == prev_hash => {}
            Some(_) => {
                return ShardDecision::Extract {
                    reason: format!("changed file {relative_path}"),
                };
            }
            None => {
                return ShardDecision::Extract {
                    reason: format!("unreadable file {relative_path}"),
                };
            }
        }
    }

    ShardDecision::Reuse {
        prev_snapshot,
        prev_context,
        extractor_version,
        protocol_version,
    }
}

/// One reused shard's registration input for [`reuse_shards_batch`]: the
/// previous snapshot's context whose shard is being reused, the new
/// snapshot's context it is registered under, and the extractor identity
/// [`ShardDecision::Reuse`] carried for it (copied from the `Succeeded` run
/// that made the shard eligible in the first place -- see that variant's
/// doc comment).
pub(super) struct ReuseBatchEntry {
    pub(super) prev_context: BuildContextId,
    pub(super) new_context: BuildContextId,
    pub(super) extractor_version: String,
    pub(super) protocol_version: Option<u32>,
}

/// Batched form of what used to be a per-shard `reuse_shard` helper: copies
/// every entry in `entries` -- all reused from the SAME `prev_snapshot` --
/// into `sink.snapshot` in one [`codekb_store::Store::reuse_sessions_batch`]
/// transaction, records every referenced file's hash from the preloaded
/// `file_hashes` map, and records one batched `"shard-reuse"` extractor run
/// per entry.
///
/// # `UpdateSummary::cxx_facts`/`rust_facts` are computed elsewhere (DEFECT-B)
///
/// This used to return each entry's the old per-pair reuse stats' fact
/// count (symbols + relations + call sites) for the caller to fold into
/// [`super::UpdateSummary::cxx_facts`]/[`super::UpdateSummary::rust_facts`]
/// directly. That summed once PER REUSED REGISTRATION -- correct for
/// [`codekb_store::Store::reuse_sessions_batch`]'s own per-pair contract
/// (each pair reported exactly what an independent
/// `reuse_session` call would have), but wrong once accumulated across a
/// batch that reuses one shared BLOCK shard (plan/codekb.md item 43's
/// per-header-dedup design) into more than one new build context: the
/// shard's own facts got counted once per context sharing it, inflating the
/// summary by that shard's registration multiplicity (measured on the Linux
/// kernel, 22x fan-out: "C++ facts ingested: 296,801,418" against a true
/// total of roughly 52,897,361). A from-scratch extraction never has this
/// problem -- it counts a physical shard once, when first ingested (see
/// `ingest_cxx_extraction`'s known-BLOCK fast path) -- so the reuse path must
/// match that same physical-shard-once semantics rather than its own
/// per-pair one. `super::materialize_cxx`/`super::materialize_rust` now each
/// compute their own language's total once, after all extraction/reuse work
/// finishes, via [`codekb_store::Store::language_fact_total`] (deduped by
/// physical shard id directly against the finished snapshot), so the
/// extract and reuse paths always agree for identical content regardless of
/// how many contexts share a shard.
///
/// # Why batched (plan/codekb.md's incremental-update performance work, Part A)
///
/// This is the third instance of the defect class plan items 25 and 36
/// already fixed once each: a per-reused-shard round trip to the store, run
/// once per shard in a loop. Measured on Autoware, a single-file incremental
/// `codekb update` reuses roughly 2,591 shards; the OLD per-shard path paid,
/// for each one, its own [`codekb_store::Store::reuse_session`] transaction
/// (itself five round trips), a [`codekb_store::Store::shard_file_paths`]
/// query, and a [`codekb_store::Store::file_hash`] point query per tracked
/// file (~78,000 total) -- roughly 5.22s of the update's "cxx extraction"
/// bucket. This function pays, for the WHOLE batch:
///
/// - one [`codekb_store::Store::reuse_sessions_batch`] transaction (in place
///   of `entries.len()` `reuse_session` transactions -- see that method's
///   own doc comment for what it does in one transaction),
/// - one [`codekb_store::Store::all_shard_file_paths`] query for every
///   reused context's tracked files (in place of `entries.len()`
///   `shard_file_paths` calls),
/// - zero `file_hash` point queries: every hash comes from the `file_hashes`
///   map the caller preloaded once via
///   [`codekb_store::Store::file_hashes`]`(prev_snapshot)`,
/// - one [`codekb_store::Store::record_extractor_runs_batch`] transaction
///   (in place of `entries.len()` `record_extractor_run` transactions).
///
/// # Caller obligation: contiguous runs only
///
/// `entries` must be exactly one maximal contiguous run of `Reuse` decisions
/// from the materialize loop's own decision order -- see
/// [`codekb_store::Store::reuse_sessions_batch`]'s doc comment on why
/// interleaving with other registrations (a `codekb_store::Store::
/// ingest_batch`/`ingest_session` call for an `Extract`-decided entry)
/// requires a separate call per run, to keep virtual-id/offset assignment
/// byte-for-byte identical to the old fully-sequential path.
///
/// # Errors
///
/// Propagates any [`CliError`] the underlying store reads/writes can
/// produce.
pub(super) fn reuse_shards_batch(
    prev_snapshot: SnapshotId,
    entries: &[ReuseBatchEntry],
    sink: &mut IngestSink<'_>,
    file_hashes: &HashMap<String, String>,
) -> Result<(), CliError> {
    if entries.is_empty() {
        return Ok(());
    }

    let pairs: Vec<(BuildContextId, BuildContextId)> = entries
        .iter()
        .map(|entry| (entry.prev_context, entry.new_context))
        .collect();
    // Registers every reused shard into `sink.snapshot`. Since plan item 51
    // this returns no per-pair stats at all: nothing consumed them (fact
    // totals moved to post-hoc snapshot queries, DEFECT-B -- this function's
    // doc comment), and computing them cost two whole-table GROUP BYs.
    sink.store
        .reuse_sessions_batch(prev_snapshot, sink.snapshot, &pairs)?;

    // Every reused context's tracked file list, in one whole-snapshot query
    // -- `shard_file_paths` per shard would be `entries.len()` point
    // queries (see this function's doc comment).
    let all_paths = sink.store.all_shard_file_paths(sink.snapshot)?;
    // Deduplicated by path before recording (plan/codekb.md item 51): the
    // reused contexts' tracked lists repeat the same shared headers once per
    // registration (~2M visits naming ~7k unique paths on the kernel), and
    // cloning + re-recording each repeat both wasted time and inflated the
    // `files_recorded` counter (the item 48 accounting note).
    let mut seen_paths: HashSet<&str> = HashSet::new();
    let mut file_entries: Vec<(String, String)> = Vec::new();
    for entry in entries {
        let Some(paths) = all_paths.get(&entry.new_context) else {
            continue;
        };
        for path in paths {
            if !seen_paths.insert(path.as_str()) {
                continue;
            }
            if let Some(hash) = file_hashes.get(path) {
                file_entries.push((path.clone(), hash.clone()));
            }
        }
    }
    let recorded = file_entries.len();
    sink.store.record_files(sink.snapshot, &file_entries)?;
    for _ in 0..recorded {
        increment(&mut sink.summary.files_recorded)?;
    }

    // `codekb status --semantic`'s coverage logic already counts any
    // `Succeeded` run as indexed regardless of `extractor_name`, so
    // recording every reused shard's run as `"shard-reuse"` / `Succeeded`
    // makes a fully-reused update report the same coverage as a freshly
    // extracted one -- unchanged from the old per-shard `reuse_shard`.
    let diagnostics: Vec<String> = entries
        .iter()
        .map(|_| format!("reused from snapshot {}", prev_snapshot.0))
        .collect();
    let runs: Vec<ExtractorRunRecord<'_>> = entries
        .iter()
        .zip(&diagnostics)
        .map(|(entry, diagnostic)| ExtractorRunRecord {
            build_context: Some(entry.new_context),
            extractor_name: "shard-reuse",
            extractor_version: &entry.extractor_version,
            protocol_version: entry.protocol_version,
            status: ExtractorRunStatus::Succeeded,
            diagnostics: Some(diagnostic.as_str()),
        })
        .collect();
    sink.store
        .record_extractor_runs_batch(sink.snapshot, &runs)?;

    Ok(())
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

    /// Like [`one_file_batch`], but with a *second* tracked file
    /// (`second_path`) that also has its own symbol definition pointing
    /// into it -- so both files end up referenced by a span, and therefore
    /// both end up in [`Store::shard_file_paths`]'s result (see
    /// [`one_file_batch`]'s doc comment on how that set is determined).
    /// Used to test a shard whose `fact_files` mixes a real file with a
    /// Clang scratch-buffer name like `<built-in>` (plan/codekb.md item
    /// O-A).
    fn two_file_batch(
        build_context: BuildContextId,
        first_path: &str,
        first_symbol_path: &str,
        second_path: &str,
        second_symbol_path: &str,
    ) -> FactBatch {
        let mut batch = one_file_batch(build_context, first_path, first_symbol_path);
        let file = FileFact {
            id: FileId(1),
            relative_path: second_path.to_owned(),
        };
        let definition = SourceSpan {
            file: FileId(1),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 2,
        };
        let symbol = SymbolFact {
            id: SymbolId(1),
            stable_key: stable_key(second_symbol_path),
            language: Language::Cxx,
            kind: SymbolKind::Function,
            display_name: second_symbol_path.to_owned(),
            qualified_name: second_symbol_path.to_owned(),
            definition: Some(definition),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(1),
        };
        let evidence = Evidence {
            id: EvidenceId(1),
            source_span: Some(definition),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        batch.files.push(file);
        batch.symbols.push(symbol);
        batch.evidence.push(evidence);
        batch
    }

    /// Ingests `batch` as `context`'s shard into `prev_snapshot`, records
    /// every real (non-pseudo) tracked file's current hash via
    /// [`hash_input_file`] (mirroring what `record_shard_files` does during
    /// a real `codekb update`), and records a `Succeeded` extractor run for
    /// `context` -- the common setup every [`decide_shard`] reuse test
    /// below needs.
    fn ingest_and_record_shard(
        store: &Store,
        repo: &RepoRoot,
        prev_snapshot: SnapshotId,
        context: BuildContextId,
        batch: &FactBatch,
    ) {
        store
            .ingest_batch(prev_snapshot, batch, "1.0.0", Some(1))
            .unwrap();
        for file in &batch.files {
            if is_pseudo_file_path(&file.relative_path) {
                continue;
            }
            let hash = hash_input_file(repo, &file.relative_path)
                .unwrap_or_else(|| panic!("test file must hash: {}", file.relative_path));
            store
                .record_file(prev_snapshot, &file.relative_path, &hash)
                .unwrap();
        }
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

    /// plan/codekb.md item O-A, regression (1/3): a shard whose
    /// `fact_files` include an absolute path outside the repository (a
    /// system header, modeled here as a file in a sibling directory) must
    /// still be eligible for reuse when nothing has changed.
    /// `hash_repo_relative_file`'s old repo-containment rejection made
    /// [`hash_input_file`]'s predecessor return `None` for any such path,
    /// so `decide_shard` treated it as permanently unreadable and
    /// re-extracted the shard on every single update.
    #[test]
    fn decide_shard_reuses_when_an_external_absolute_file_is_unchanged() {
        let repo = temp_repo("external-reuse");
        // A sibling directory, not inside `repo` at all -- modeling a
        // system header include path like `/usr/include`.
        let external_dir = repo
            .path()
            .parent()
            .unwrap()
            .join(format!("codekb-cli-external-{}", std::process::id()));
        fs::create_dir_all(&external_dir).unwrap();
        let external_file = external_dir.join("system.h");
        fs::write(&external_file, b"external content").unwrap();
        let external_path = external_file.to_str().unwrap().to_owned();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-external", "{}")
            .unwrap();
        let batch = one_file_batch(context, &external_path, "app::external");
        ingest_and_record_shard(&store, &repo, prev_snapshot, context, &batch);

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-external",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Reuse { .. } => {}
            ShardDecision::Extract { reason } => {
                panic!("expected Reuse for an unchanged external file, got Extract: {reason}")
            }
        }

        fs::remove_dir_all(&external_dir).unwrap();
    }

    /// plan/codekb.md item O-A, regression (2/3): editing the external file
    /// from the previous test invalidates the shard with a "changed file"
    /// reason naming its absolute path, exactly like an in-repo file would.
    #[test]
    fn decide_shard_extracts_when_an_external_absolute_file_changes() {
        let repo = temp_repo("external-changed");
        let external_dir = repo.path().parent().unwrap().join(format!(
            "codekb-cli-external-changed-{}",
            std::process::id()
        ));
        fs::create_dir_all(&external_dir).unwrap();
        let external_file = external_dir.join("system.h");
        fs::write(&external_file, b"original external content").unwrap();
        let external_path = external_file.to_str().unwrap().to_owned();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-external-changed", "{}")
            .unwrap();
        let batch = one_file_batch(context, &external_path, "app::external");
        ingest_and_record_shard(&store, &repo, prev_snapshot, context, &batch);

        fs::write(&external_file, b"edited external content, now different").unwrap();

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-external-changed",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, format!("changed file {external_path}"));
            }
            ShardDecision::Reuse { .. } => panic!("expected Extract for a changed external file"),
        }

        fs::remove_dir_all(&external_dir).unwrap();
    }

    /// plan/codekb.md item O-A, regression (3/3): deleting the external
    /// file invalidates the shard with an "unreadable file" reason -- the
    /// same reason a genuinely-unreadable in-repo file gets, since from
    /// `decide_shard`'s point of view the two cases are indistinguishable.
    #[test]
    fn decide_shard_extracts_when_an_external_absolute_file_is_deleted() {
        let repo = temp_repo("external-deleted");
        let external_dir = repo.path().parent().unwrap().join(format!(
            "codekb-cli-external-deleted-{}",
            std::process::id()
        ));
        fs::create_dir_all(&external_dir).unwrap();
        let external_file = external_dir.join("system.h");
        fs::write(&external_file, b"soon to be deleted").unwrap();
        let external_path = external_file.to_str().unwrap().to_owned();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-external-deleted", "{}")
            .unwrap();
        let batch = one_file_batch(context, &external_path, "app::external");
        ingest_and_record_shard(&store, &repo, prev_snapshot, context, &batch);

        fs::remove_file(&external_file).unwrap();

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-external-deleted",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, format!("unreadable file {external_path}"));
            }
            ShardDecision::Reuse { .. } => panic!("expected Extract for a deleted external file"),
        }

        fs::remove_dir_all(&external_dir).unwrap();
    }

    /// plan/codekb.md item O-A, part 2 regression: a shard whose
    /// `fact_files` include a Clang scratch-buffer name like `<built-in>`
    /// (no backing file at all) must still be eligible for reuse when its
    /// real files are unchanged -- `<built-in>` must be excluded from
    /// `decide_shard`'s comparison loop entirely
    /// ([`is_pseudo_file_path`]), not treated as an always-unreadable file
    /// that would invalidate the shard forever.
    #[test]
    fn decide_shard_reuses_when_fact_files_include_a_pseudo_file() {
        let repo = temp_repo("pseudo-file-reuse");
        let real_path = "src/real.cpp";
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join(real_path), b"real file content").unwrap();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-pseudo", "{}")
            .unwrap();
        let batch = two_file_batch(
            context,
            real_path,
            "app::real",
            "<built-in>",
            "app::builtin",
        );
        ingest_and_record_shard(&store, &repo, prev_snapshot, context, &batch);

        // Confirm the pseudo file really did make it into this shard's
        // tracked files (otherwise this test would pass trivially without
        // ever exercising the skip).
        let tracked = store.shard_file_paths(prev_snapshot, context).unwrap();
        assert!(tracked.iter().any(|path| path == "<built-in>"));

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-pseudo",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Reuse { .. } => {}
            ShardDecision::Extract { reason } => panic!(
                "expected Reuse: a pseudo file must never invalidate a shard, got Extract: {reason}"
            ),
        }
    }

    /// Third member of the invalidate-forever class (plan item 24): a
    /// shard whose `fact_files` contain an EMPTY path (clang scratch buffers
    /// can report an empty filename) must still reuse -- the empty string
    /// is a pseudo-file, not an unreadable input.
    #[test]
    fn decide_shard_reuses_a_shard_whose_files_include_an_empty_path() {
        let repo = temp_repo("empty-path-reuse");
        let real = "src/real.cpp";
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join(real), b"int main() { return 0; }").unwrap();
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-empty-path", "{}")
            .unwrap();
        let batch = two_file_batch(context, real, "app::main", "", "app::phantom");
        store
            .ingest_batch(prev_snapshot, &batch, "1.0.0", Some(1))
            .unwrap();
        let hash = hash_input_file(&repo, real).expect("hash the real file");
        store.record_file(prev_snapshot, real, &hash).unwrap();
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

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-empty-path",
            false,
            &mut cache,
            None,
        );
        assert!(
            matches!(decision, ShardDecision::Reuse { .. }),
            "an empty pseudo-path must not block reuse"
        );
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

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-empty",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, "previous run registered no shard");
            }
            ShardDecision::Reuse { .. } => panic!("expected Extract, got Reuse"),
        }
    }

    /// A build context whose *last* extractor run in the previous snapshot
    /// failed (as opposed to succeeding-but-registering-no-shard, the case
    /// above, or never existing at all) must be reported `Ineligible` with
    /// its own distinct reason -- `find_reusable_shard`'s "previous shard
    /// failed" branch had no test coverage before this one, and the
    /// corresponding `ShardDecision::Extract` result is the only thing
    /// standing between a genuinely stale/incomplete previous shard and a
    /// silently reused one.
    #[test]
    fn decide_shard_extracts_when_the_previous_run_failed() {
        let repo = temp_repo("previous-run-failed");
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-failed", "{}")
            .unwrap();
        store
            .record_extractor_run(
                prev_snapshot,
                Some(context),
                "test-extractor",
                "1.0.0",
                None,
                ExtractorRunStatus::Failed,
                Some("boom"),
            )
            .unwrap();

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-failed",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, "previous shard failed");
            }
            ShardDecision::Reuse { .. } => panic!("expected Extract, got Reuse"),
        }
    }

    /// A `(language, identity_hash)` pair with no matching build context at
    /// all in the previous snapshot (a genuinely new context discovered in
    /// a *later* update, as opposed to [`decide_shard`]'s own separate
    /// "no previous snapshot exists yet" top-level check) must also decide
    /// `Extract` for reason `"new context"`, sourced from
    /// `find_reusable_shard` rather than `decide_shard` itself -- both
    /// branches produce the same reason string from different code paths,
    /// and only the top-level `prev_snapshot: None` one was exercised by
    /// this module's own unit tests before this one (every integration test
    /// touching a first-ever `codekb update` happens to hit only that path).
    #[test]
    fn decide_shard_extracts_with_reason_new_context_when_absent_from_a_real_previous_snapshot() {
        let repo = temp_repo("new-context-later-update");
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        // A previous snapshot exists, but has no context at all matching
        // this identity hash.
        store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-unrelated", "{}")
            .unwrap();

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();
        let decision = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-brand-new",
            false,
            &mut cache,
            None,
        );
        match decision {
            ShardDecision::Extract { reason } => {
                assert_eq!(reason, "new context");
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
        // Never written: `hash_input_file` returns `None`.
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
        let original_hash =
            hash_input_file(&repo, shared_path).expect("the file was just written and must hash");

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

        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let mut cache = FileHashCache::default();

        let decision_a = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-a",
            false,
            &mut cache,
            None,
        );
        match decision_a {
            ShardDecision::Extract { reason } => {
                assert!(reason.starts_with("changed file"), "{reason}");
            }
            ShardDecision::Reuse { .. } => panic!("context_a must detect the changed file"),
        }

        let decision_b = decide_shard(
            &repo,
            Some((prev_snapshot, &prev_index)),
            Language::Cxx,
            "hash-b",
            false,
            &mut cache,
            None,
        );
        match decision_b {
            ShardDecision::Extract { reason } => {
                assert!(reason.starts_with("changed file"), "{reason}");
            }
            ShardDecision::Reuse { .. } => {
                panic!("context_b must also detect the changed file through the shared cache")
            }
        }
    }

    /// plan/codekb.md item 24 (O-B, decide-phase hashing parallelism): the
    /// pre-pass collector must gather exactly the union of every eligible
    /// shard's tracked files, deduplicated -- a file two contexts both
    /// reference contributes only one entry.
    #[test]
    fn collect_hashable_paths_dedups_a_file_shared_by_two_eligible_shards() {
        let repo = temp_repo("collect-shared");
        let shared_path = "shared.txt";
        fs::write(repo.path().join(shared_path), b"shared content").unwrap();
        let only_a_path = "only_a.txt";
        fs::write(repo.path().join(only_a_path), b"only a").unwrap();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context_a = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-a", "{}")
            .unwrap();
        let context_b = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-b", "{}")
            .unwrap();

        let batch_a = two_file_batch(context_a, shared_path, "app::a1", only_a_path, "app::a2");
        ingest_and_record_shard(&store, &repo, prev_snapshot, context_a, &batch_a);
        let batch_b = one_file_batch(context_b, shared_path, "app::b");
        ingest_and_record_shard(&store, &repo, prev_snapshot, context_b, &batch_b);

        let discovered = [(Language::Cxx, "hash-a"), (Language::Cxx, "hash-b")];
        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let paths = collect_hashable_paths(&prev_index, discovered, None);

        assert_eq!(
            paths,
            std::collections::HashSet::from([shared_path.to_owned(), only_a_path.to_owned()]),
            "the shared file must appear exactly once despite being tracked by both shards"
        );
    }

    /// plan item 24 (O-B): a pseudo-path (a Clang scratch-buffer name, or the
    /// empty-path variant of the same class) in an eligible shard's file
    /// list must never be collected -- it has no content to hash, matching
    /// `decide_shard`'s own skip.
    #[test]
    fn collect_hashable_paths_excludes_pseudo_and_empty_paths() {
        let repo = temp_repo("collect-pseudo");
        let real_path = "src/real.cpp";
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join(real_path), b"real content").unwrap();

        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-pseudo", "{}")
            .unwrap();
        let batch = two_file_batch(
            context,
            real_path,
            "app::real",
            "<built-in>",
            "app::builtin",
        );
        ingest_and_record_shard(&store, &repo, prev_snapshot, context, &batch);

        let discovered = [(Language::Cxx, "hash-pseudo")];
        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let paths = collect_hashable_paths(&prev_index, discovered, None);

        assert_eq!(
            paths,
            std::collections::HashSet::from([real_path.to_owned()]),
            "the pseudo file must be excluded, leaving only the real tracked file"
        );
    }

    /// plan item 24 (O-B): a context with no matching previous context (a brand
    /// new context) contributes nothing -- `find_reusable_shard` reports
    /// `Ineligible` before any file list is even fetched.
    #[test]
    fn collect_hashable_paths_contributes_nothing_for_a_new_context() {
        let repo = temp_repo("collect-new-context");
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();

        let discovered = [(Language::Cxx, "never-seen-before")];
        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let paths = collect_hashable_paths(&prev_index, discovered, None);

        assert!(
            paths.is_empty(),
            "a context with no matching previous context must contribute no paths"
        );
    }

    /// plan item 24 (O-B): a context whose previous run succeeded but registered
    /// no shard (plan item 24's Autoware `gtest_main.cc` case) contributes
    /// nothing either -- exactly the case `decide_shard` itself downgrades
    /// to `Extract` without ever consulting a file list.
    #[test]
    fn collect_hashable_paths_contributes_nothing_when_no_shard_was_registered() {
        let repo = temp_repo("collect-no-shard");
        let store = open_store(&repo);
        let prev_snapshot = store.create_snapshot(1, "test").unwrap();
        let context = store
            .intern_build_context(prev_snapshot, Language::Cxx, "hash-empty", "{}")
            .unwrap();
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

        let discovered = [(Language::Cxx, "hash-empty")];
        let prev_index = PrevSnapshotIndex::load(&store, prev_snapshot).unwrap();
        let paths = collect_hashable_paths(&prev_index, discovered, None);

        assert!(
            paths.is_empty(),
            "a succeeded run with no registered shard must contribute no paths"
        );
    }

    #[test]
    fn file_hash_cache_warm_inserts_every_result() {
        let repo = temp_repo("cache-warm");
        let mut cache = FileHashCache::default();
        cache.warm([
            ("a.txt".to_owned(), Some("hash-a".to_owned())),
            ("b.txt".to_owned(), None),
        ]);

        // A warmed hit never touches the filesystem: both paths return the
        // warmed value even though neither file exists on disk.
        assert_eq!(cache.get_or_hash(&repo, "a.txt"), Some("hash-a".to_owned()));
        assert_eq!(cache.get_or_hash(&repo, "b.txt"), None);
    }

    #[test]
    fn file_hash_cache_warm_does_not_overwrite_an_existing_entry() {
        let repo = temp_repo("cache-warm-no-overwrite");
        let path = repo.path().join("watched.txt");
        fs::write(&path, b"version one").unwrap();

        let mut cache = FileHashCache::default();
        let original = cache.get_or_hash(&repo, "watched.txt");
        assert!(original.is_some());

        // A pre-pass result for the same path, computed after the file
        // changed, must not clobber the value already cached.
        cache.warm([("watched.txt".to_owned(), Some("stale-or-wrong".to_owned()))]);
        assert_eq!(
            cache.get_or_hash(&repo, "watched.txt"),
            original,
            "warm must not overwrite a path already present in the cache"
        );
    }
}
