//! Semantic fact storage: evidence, symbols, relations, call sites, and call
//! targets (plan/codekb.md Phase 2, migration 2 in `migrations.rs`; re-keyed
//! to be shard-scoped by migration 7, plan/codekb.md's O-3 shard-sharing
//! redesign).
//!
//! [`Store::ingest_batch`]/[`Store::ingest_session`] write one [`FactBatch`]:
//! every fact in it is grouped by the [`codekb_schema::BuildContextId`] it
//! (directly or transitively) belongs to, and each resulting group becomes
//! one *shard* -- one `shards` row plus its own `evidence`/`symbols`/
//! `relations`/`call_sites`/`call_targets`/`fact_files`/`fact_types` rows,
//! keyed by that shard's id, immediately registered into `snapshot` (see
//! [`crate::reuse::register_shard`]). A shard's own rows never move again:
//! a later snapshot that reuses this same shard ([`Store::reuse_session`])
//! adds another `snapshot_shards` row pointing at it instead of copying any
//! fact. This is why the two entry points now do exactly the same thing --
//! see their shared doc comment below.
//!
//! # Fact IDs are shard-local, not global
//!
//! Every id a shard's own fact rows carry (`symbols.id`, `evidence.id`,
//! `call_sites.id`, and the `fact_files.id`/`fact_types.id` a shard's own
//! rows reference) is stored exactly as given in `batch` for the common
//! case -- one build context per call, which is what every real extractor
//! session produces (a `codekb-clang-driver` translation unit, a
//! `codekb-ra-worker` crate instance, or a SCIP import) -- with no
//! shifting or renumbering at all. [`Store::ingest_batch`]/
//! [`Store::ingest_session`] enforce that these ids are exactly `0..count`
//! (dense, `0`-based) for each of the symbol/evidence/call-site families,
//! rejecting the write with [`StoreError::NonDenseShard`] otherwise: every
//! extractor already allocates its ids this way, so this check exists
//! purely to catch malformed extractor output before it can corrupt the
//! virtual-id translation every reader below performs.
//!
//! A handful of test fixtures across this workspace hand-build a *multi*
//! build-context batch in one call, purely for convenience (most often to
//! set up a cross-context stable-key group). For that rarer shape, a
//! group's own `fact_files`/`fact_types` slice is derived from which files
//! and declared types its own symbols/call sites/evidence actually
//! reference (mirroring [`Store::shard_batch`]'s membership rule) and
//! renumbered locally, since one flat `batch.files`/`batch.types` list
//! cannot otherwise be split across build contexts that each restart their
//! own file/type counters at `0` -- but `symbols`/`relations`/`call_sites`/
//! `evidence` are still taken verbatim per build context, so a fixture
//! whose own multi-context batch violates the density invariant needs
//! fixing in the fixture, never a store-side renumbering (a fixture's raw
//! references must stay intra-context for the split to be sound at all).
//!
//! Reading a snapshot's facts back ([`Store::all_symbols`] and friends)
//! synthesizes a *virtual* id for every family: `shard_local_id +
//! snapshot_shards.<family>_offset`, where the offset is whatever
//! [`crate::reuse::register_shard`] assigned this shard when it was
//! registered into this particular snapshot (plan/codekb.md's O-3
//! shard-sharing redesign: two different snapshots referencing the same
//! shard synthesize two different, independently-offset virtual id spaces
//! from the exact same stored rows). `relations` and `call_targets` carry
//! no dense id of their own (a relation is identified by its whole
//! `(subject, kind, object)` tuple, a call target by `(call_site,
//! target)`), so nothing about them needs a family offset beyond
//! translating the `symbol`/`call_site` ids they reference.
//!
//! # Enum-to-`TEXT` encoding
//!
//! Two different techniques are used for the enums stored as `TEXT` columns,
//! matching the split the task called for:
//!
//! * [`SnapshotState`](codekb_schema::SnapshotState) and
//!   [`Language`](codekb_schema::Language) (in `store.rs`/`contexts.rs`) use
//!   an explicit `match`, because there are few variants and the on-disk
//!   vocabulary is worth seeing at a glance.
//! * The larger fact vocabularies here (`SymbolKind`, `RelationKind`,
//!   `DispatchKind`, `FactOrigin`, `SemanticAuthority`, `Visibility`,
//!   `EdgeModality`, `CandidateCompleteness`) go through [`enum_to_text`] /
//!   [`enum_from_text`], which round-trip through `serde_json` instead of a
//!   hand-maintained match table. Every one of these enums serializes to a
//!   bare `snake_case` JSON string (`#[serde(rename_all = "snake_case")]`, no
//!   variant carries data), so this is exactly the wire vocabulary
//!   `docs/semantic-model.md` and the extractor protocol already define --
//!   going through `serde_json` guarantees the on-disk text can never drift
//!   from that vocabulary, which a hand-written match table for eight
//!   variants apiece could.
//!
//! [`Resolution`](codekb_schema::Resolution) is the one exception: its
//! `Unresolved` variant carries a [`ResolutionFailure`], which itself carries
//! an arbitrary `Other(String)` reason. That can't be squeezed into a bare
//! `TEXT` enum tag, so [`resolution_to_sql`]/[`resolution_from_sql`] persist
//! the full `serde_json` encoding of the failure (a JSON string for the fixed
//! reasons, a JSON object for `Other`) in the `failure` column instead.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, Evidence, EvidenceId, FactBatch,
    FileFact, Language, RelationFact, RelationKind, Resolution, ResolutionFailure,
    SemanticAuthority, SnapshotId, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, TypeFact,
    TypeId, Visibility,
};
use rusqlite::{Connection, OptionalExtension, named_params, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::contexts::{ensure_mutable, language_from_text, language_to_text};
use crate::error::StoreError;
use crate::reuse::register_shard;
use crate::store::{
    Store, build_context_id_to_sql, i64_to_u32, snapshot_id_to_sql, snapshot_state_conn,
    sql_to_build_context_id, sql_to_file_id,
};

/// Counts of facts in one ingested [`FactBatch`], as returned by
/// [`Store::ingest_batch`]/[`Store::ingest_session`].
///
/// These are the batch's own totals, not per-shard: a caller ingesting a
/// (real-world) single-context batch gets one shard's worth of counts, and a
/// test fixture ingesting a hand-built multi-context batch gets the sum
/// across however many shards that batch split into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IngestStats {
    /// Number of file-table entries inserted.
    pub files: usize,
    /// Number of type-table entries inserted.
    pub types: usize,
    /// Number of symbols inserted.
    pub symbols: usize,
    /// Number of relations inserted.
    pub relations: usize,
    /// Number of call sites inserted.
    pub call_sites: usize,
    /// Number of call targets inserted.
    pub call_targets: usize,
    /// Number of evidence records inserted.
    pub evidence: usize,
}

/// Counts of fact rows currently stored for one snapshot, as reported by
/// [`Store::fact_counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FactCounts {
    /// Number of extractor file-table entries stored.
    pub files: usize,
    /// Number of extractor type-table entries stored.
    pub types: usize,
    /// Number of symbols stored.
    pub symbols: usize,
    /// Number of relations stored.
    pub relations: usize,
    /// Number of call sites stored.
    pub call_sites: usize,
    /// Number of call targets stored.
    pub call_targets: usize,
    /// Number of evidence records stored.
    pub evidence: usize,
}

/// One session symbol's per-build-context placement: the subset of a
/// [`SymbolFact`] actually read outside `codekb-validate`/`codekb-viz`/
/// `codekb-logic`/`codekb-normalize` in production (those four crates
/// legitimately need the full fact and keep reading [`Store::all_symbols`]).
/// An exhaustive audit of every reader of a session `SymbolFact` (see
/// `codekb-query`'s `service.rs` module docs) found exactly `build_context`,
/// `visibility`, and `definition` ever read; `display_name`, `qualified_name`,
/// and the stable key are never read from a session symbol, since every
/// name-bearing query surface gets names from the much smaller `norm_symbols`
/// table instead.
///
/// [`Store::session_placements`] reads this with **no joins at all**:
/// `visibility` and the `def_*` columns are plain columns on `symbols`, and
/// `build_context` comes from `snapshot_shards` the same way
/// [`Store::all_symbols`]'s `:bc` parameter does -- unlike `SYMBOL_COLUMNS`,
/// which additionally joins `stable_keys` and `strings` twice to populate the
/// name/kind/stable-key fields this projection omits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPlacement {
    /// This session symbol's virtual id within the queried snapshot.
    pub id: SymbolId,
    /// Build context this session symbol was extracted in.
    pub build_context: BuildContextId,
    /// Visibility recorded for this session symbol.
    pub visibility: Visibility,
    /// Definition site recorded for this session symbol, when it has one.
    pub definition: Option<SourceSpan>,
}

/// One session symbol's validation-relevant projection: the subset of a
/// [`SymbolFact`] `codekb-validate`'s invariant rules and metrics actually
/// read -- `id`, `build_context`, `definition`, `evidence`, and `language`
/// (`language` backs `codekb-validate`'s per-language symbol-count metric;
/// every rule reads only the first four). An exhaustive audit of every
/// `codekb-validate` rule found `stable_key`, `kind`, `display_name`,
/// `qualified_name`, and `visibility` read by none of them -- exactly the
/// fields [`Store::all_symbols`] pays two extra `stable_keys`/`strings`
/// joins to materialize, 4.5 million times on the Autoware index.
///
/// Deliberately a separate type from [`SessionPlacement`], not a union of
/// both projections' fields: [`SessionPlacement`] is paid on every single
/// query -- including in the resident daemon's warm model -- and adding
/// `evidence` there would cost that always-resident structure roughly 36MB
/// it would never read. `codekb-validate` runs once per `codekb update`, not
/// per query, so its own projection can afford the one field
/// [`SessionPlacement`] cannot; conversely `codekb-validate` never reads
/// `visibility`, so a union type would carry it there too, unread, for
/// every one of the same 4.5 million rows this projection exists to shrink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationSymbol {
    /// This session symbol's virtual id within the queried snapshot.
    pub id: SymbolId,
    /// Build context this session symbol was extracted in.
    pub build_context: BuildContextId,
    /// Definition site recorded for this session symbol, when it has one.
    pub definition: Option<SourceSpan>,
    /// This session symbol's evidence reference.
    pub evidence: EvidenceId,
    /// Language recorded for this session symbol.
    pub language: Language,
}

/// One evidence record's validation-relevant projection: the subset of an
/// [`Evidence`] record `codekb-validate`'s rules actually read -- `id`,
/// `source_span`, `expansion_span`, and `build_context`. An exhaustive audit
/// of every `codekb-validate` rule found `origin`, `extractor_version`, and
/// `semantic_authority` read by none of them -- and, since plan/codekb.md
/// item 7's interning, those three are the only reason [`Store::all_evidence`]
/// needs `EVIDENCE_JOINS`'s three `CROSS JOIN`s into `strings` at all. This
/// projection skips those joins entirely, which matters at the scale a
/// validation pass reads evidence at (6.78 million rows on the Autoware
/// index): each join exists only to materialize a `TEXT` value validation
/// never looks at.
///
/// Kept as a separate type/reader from [`Store::all_evidence`], never a
/// replacement for it: every other caller of [`Store::all_evidence`]
/// (`codekb doctor`, golden-fixture read-back tests, ...) genuinely needs
/// `origin`/`extractor_version`/`semantic_authority`, so that method keeps
/// materializing them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationEvidence {
    /// This evidence record's virtual id within the queried snapshot.
    pub id: EvidenceId,
    /// The evidence's own source span, when it has one.
    pub source_span: Option<SourceSpan>,
    /// The evidence's macro-expansion span, when it has one.
    pub expansion_span: Option<SourceSpan>,
    /// Build context this evidence was extracted in.
    pub build_context: BuildContextId,
}

// ---------------------------------------------------------------------
// Interning (plan/codekb.md item 7, Stage 1+2): `stable_keys`/`strings`
// ---------------------------------------------------------------------

/// One `stable_keys` row's content, as a plain hashable/orderable tuple --
/// the already-`TEXT`/hex-encoded shape [`insert_symbol`] used to write
/// directly into `symbols` before this migration, now the cache key and the
/// bind parameters for [`insert_or_lookup_stable_key`].
///
/// `pub(crate)` (rather than private) solely so `norm.rs`'s
/// [`crate::Store::write_normalization`] can build the same tuple shape from
/// a [`crate::NormSymbol::stable_key`] and resolve it to a `stable_keys.id`
/// via [`lookup_stable_key_id`] -- see that function's doc comment for why
/// normalization time only ever looks up a key, never interns a new one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct StableKeyTuple {
    schema_version: i64,
    language: String,
    package: String,
    semantic_path: String,
    kind: String,
    fingerprint: String,
}

pub(crate) fn stable_key_tuple(key: &StableSymbolKey) -> Result<StableKeyTuple, StoreError> {
    Ok(StableKeyTuple {
        schema_version: i64::from(key.schema_version),
        language: language_to_text(key.language).to_owned(),
        package: key.package_or_crate.clone(),
        semantic_path: key.semantic_path.clone(),
        kind: enum_to_text(&key.kind)?,
        fingerprint: format!("{:032x}", key.signature_fingerprint),
    })
}

/// The persistent, cross-call intern cache one [`Store`] owns for the
/// lifetime of the process: `(text -> strings.id)` and `(stable key tuple ->
/// stable_keys.id)`.
///
/// Sound to reuse across every future [`Store::ingest_batch`]/
/// [`Store::ingest_session`] call precisely because `strings` and
/// `stable_keys` rows are append-only and immutable -- nothing in this crate
/// ever updates or deletes one -- so a `(value -> id)` mapping this cache
/// learned from one successful, committed write remains valid for the rest
/// of the process's lifetime. A cache over an append-only, immutable table
/// can only ever be *incomplete* (a value this process has not yet
/// interned), never *wrong* (a stale mapping to a row that has since
/// changed or vanished); the only way it could go wrong is caching an id
/// from a transaction that later rolled back, which is exactly why callers
/// must merge into this cache only after the writing transaction commits
/// (see [`InternDelta`] and [`Store::ingest`]).
///
/// A second, independent field on [`Store`] (never nested inside
/// `Store::conn`'s own `Mutex`): every lookup happens while `conn`'s guard
/// is already held (`Store::ingest` takes it first), so the lock order is
/// always conn-then-intern, never the reverse -- reversing it anywhere would
/// risk a deadlock against a caller that (legitimately) takes them in the
/// documented order.
#[derive(Debug, Default)]
pub(crate) struct InternCache {
    stable_keys: HashMap<StableKeyTuple, i64>,
    strings: HashMap<String, i64>,
}

/// One [`Store::ingest`] call's own newly-interned `(value -> id)` pairs,
/// consulted alongside (and, once its transaction commits, merged into) the
/// shared, persistent [`InternCache`].
///
/// Kept separate from [`InternCache`] for exactly the soundness reason that
/// struct's doc comment gives: a value first seen (and `INSERT`ed) partway
/// through an [`Store::ingest`] call must not become visible to any *other*
/// call until this call's transaction actually commits -- if it aborted
/// instead, the row this delta points at would never have existed. Within
/// this one call, though, the delta is consulted just like the shared cache
/// (a later shard in the same batch reusing an id a prior shard in the same
/// batch just interned), so every intern lookup checks the delta first, then
/// the shared cache, and only then falls back to the database.
#[derive(Debug, Default)]
struct InternDelta {
    stable_keys: HashMap<StableKeyTuple, i64>,
    strings: HashMap<String, i64>,
}

/// Locks `cache`, recovering the guard even if the mutex is poisoned.
///
/// Poisoning means some other thread panicked while holding this lock; the
/// standard library's response is to make every future `lock()` fail, since
/// in general there is no way to know whether the protected data was left
/// mid-mutation and therefore inconsistent. `InternCache` is a narrow
/// exception where that caution can safely be skipped: every mutation of it
/// is a sequence of independent `HashMap` inserts (see [`Store::ingest`]'s
/// `cache.stable_keys.extend(...)`/`cache.strings.extend(...)`), and each
/// individual insert either completes as one atomic, correct `(value -> id)`
/// pair or it does not happen at all -- there is no intermediate state in
/// which a key could map to the wrong id. A panic mid-`extend` therefore
/// leaves the cache with a subset of its intended entries, never a corrupt
/// one, which is exactly the "incomplete, never wrong" invariant
/// [`InternCache`]'s own doc comment already relies on. Treating the cache
/// as merely unavailable (falling through to the database, which remains
/// authoritative either way) is therefore sound, and preferable to failing
/// an otherwise-successful fact ingest over a poisoned *optional*
/// accelerator.
fn lock_intern_cache(cache: &Mutex<InternCache>) -> std::sync::MutexGuard<'_, InternCache> {
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Interns `key` into `stable_keys`, once [`intern_stable_keys_batch`] has
/// already checked `pending`/`cache` and found it missing from both: the
/// database round trip is a single `INSERT ... ON CONFLICT DO NOTHING
/// RETURNING id`, falling back to a plain `SELECT` only on the rarer path
/// where a conflict means some other writer (a concurrent process, or an
/// earlier `Store::open` in this one whose interning this process's
/// in-memory cache does not yet know about) already interned this exact key
/// -- `RETURNING` has nothing to return for a `DO NOTHING` conflict, so
/// that case needs the extra read. `DO UPDATE SET ... RETURNING id` was
/// considered and rejected: it would return a row unconditionally, but it
/// also unconditionally *writes* (dirtying a page) even when the value
/// already exists, which defeats the point of caching in the overwhelmingly
/// common repeat case. Both statements are `prepare_cached`, reused across
/// every call this process ever makes rather than re-parsed -- see
/// [`intern_strings_batch`]'s doc comment for why that matters more than it
/// might look.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn insert_or_lookup_stable_key(
    tx: &Connection,
    pending: &mut InternDelta,
    key: StableKeyTuple,
) -> Result<i64, StoreError> {
    let mut insert_stmt = tx.prepare_cached(
        "INSERT INTO stable_keys (schema_version, language, package, semantic_path, kind, fingerprint) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (schema_version, language, package, semantic_path, kind, fingerprint) DO NOTHING \
         RETURNING id",
    )?;
    let inserted: Option<i64> = insert_stmt
        .query_row(
            params![
                key.schema_version,
                key.language,
                key.package,
                key.semantic_path,
                key.kind,
                key.fingerprint,
            ],
            |row| row.get(0),
        )
        .optional()?;
    let id = if let Some(id) = inserted {
        id
    } else {
        let mut select_stmt = tx.prepare_cached(
            "SELECT id FROM stable_keys WHERE schema_version = ?1 AND language = ?2 \
             AND package = ?3 AND semantic_path = ?4 AND kind = ?5 AND fingerprint = ?6",
        )?;
        select_stmt.query_row(
            params![
                key.schema_version,
                key.language,
                key.package,
                key.semantic_path,
                key.kind,
                key.fingerprint,
            ],
            |row| row.get(0),
        )?
    };
    pending.stable_keys.insert(key, id);
    Ok(id)
}

/// The read-only sibling of [`insert_or_lookup_stable_key`]: looks up
/// `key`'s `stable_keys.id` through the same six-column `UNIQUE` index,
/// never inserting a new row.
///
/// Used by `norm.rs`'s `insert_norm_symbol` (plan/codekb.md item 7 follow-on:
/// deriving symbol -> norm mappings from `symbols.stable_key_id`): a
/// [`crate::NormSymbol::stable_key`] passed to
/// [`crate::Store::write_normalization`] names a stable key that
/// `codekb-normalize` read back from a session symbol `codekb-store` ingest
/// already interned, so a miss here means that key was never interned at
/// all -- an internal invariant violation ([`StoreError::Corruption`]), not
/// something normalization-time interning should silently paper over by
/// creating a fresh row.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
pub(crate) fn lookup_stable_key_id(
    conn: &Connection,
    key: &StableKeyTuple,
) -> Result<Option<i64>, StoreError> {
    conn.query_row(
        "SELECT id FROM stable_keys WHERE schema_version = ?1 AND language = ?2 \
         AND package = ?3 AND semantic_path = ?4 AND kind = ?5 AND fingerprint = ?6",
        params![
            key.schema_version,
            key.language,
            key.package,
            key.semantic_path,
            key.kind,
            key.fingerprint,
        ],
        |row| row.get(0),
    )
    .optional()
    .map_err(StoreError::from)
}

/// Interns `text` into `strings`, exactly like [`insert_or_lookup_stable_key`]
/// but for the generic string intern table, once
/// [`intern_strings_batch`] has already checked `pending`/`cache`.
///
/// # Errors
///
/// Same as [`insert_or_lookup_stable_key`].
fn insert_or_lookup_string(
    tx: &Connection,
    pending: &mut InternDelta,
    text: &str,
) -> Result<i64, StoreError> {
    let mut insert_stmt = tx.prepare_cached(
        "INSERT INTO strings (text) VALUES (?1) ON CONFLICT (text) DO NOTHING RETURNING id",
    )?;
    let inserted: Option<i64> = insert_stmt
        .query_row(params![text], |row| row.get(0))
        .optional()?;
    let id = if let Some(id) = inserted {
        id
    } else {
        let mut select_stmt = tx.prepare_cached("SELECT id FROM strings WHERE text = ?1")?;
        select_stmt.query_row(params![text], |row| row.get(0))?
    };
    pending.strings.insert(text.to_owned(), id);
    Ok(id)
}

/// Interns every value in `values` into `strings`, taking one
/// [`InternCache`] lock for the whole set instead of one lock per value: a
/// single pass resolves every value
/// already known (from `pending`, this call's own prior shards, or `cache`,
/// every earlier successful [`Store::ingest`] call in this process) while
/// holding the lock exactly once, and only a genuine miss falls through to
/// [`insert_or_lookup_string`]'s per-value, but statement-cached, database
/// round trip.
///
/// A first cut of this pre-pass batched the *database* side too (chunked,
/// dynamically-built multi-row `SELECT ... IN (...)`/`INSERT ... VALUES
/// (...), (...), ...` statements) on the theory that fewer, larger
/// statements beat many small ones. Measured on `codekb-bench`'s
/// `store_ingest` metric -- 20,000 synthetic symbols, deliberately each
/// globally unique (the worst case for interning: zero cross-shard
/// duplication, so every value is a cache miss) -- that made things
/// *worse* (48% regressed, versus 41% for the naive per-value version this
/// function replaces): `codekb-store` is an embedded, in-process database,
/// not a client-server one, so there is no per-statement network round trip
/// to amortize away by batching rows into one statement. What batching
/// bought in fewer `Connection::prepare` calls, it spent right back (with
/// interest) on parsing and query-planning a freshly `format!`-built,
/// multi-hundred-parameter SQL string on every chunk, since a *dynamic*
/// statement text can never hit `prepare_cached`'s cache the way this
/// module's other single-row statements do. The one part of the original
/// per-value design that genuinely was wasteful -- taking `cache`'s
/// [`Mutex`] once per value even on the memory-only path -- is what this
/// version fixes, without touching the database side's shape at all.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn intern_strings_batch(
    tx: &Connection,
    cache: &Mutex<InternCache>,
    pending: &mut InternDelta,
    values: &BTreeSet<String>,
) -> Result<(), StoreError> {
    let mut unresolved: Vec<&String> = Vec::new();
    {
        let guard = lock_intern_cache(cache);
        for value in values {
            if pending.strings.contains_key(value.as_str()) {
                continue;
            }
            if let Some(id) = guard.strings.get(value.as_str()) {
                pending.strings.insert(value.clone(), *id);
            } else {
                unresolved.push(value);
            }
        }
    }
    for value in unresolved {
        insert_or_lookup_string(tx, pending, value)?;
    }
    Ok(())
}

/// Like [`intern_strings_batch`], for `stable_keys` -- see that function's
/// doc comment for why this stays a single-lock memory pass followed by
/// [`insert_or_lookup_stable_key`]'s per-value, statement-cached database
/// path, rather than a batched multi-row SQL statement.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn intern_stable_keys_batch(
    tx: &Connection,
    cache: &Mutex<InternCache>,
    pending: &mut InternDelta,
    keys: &BTreeSet<StableKeyTuple>,
) -> Result<(), StoreError> {
    let mut unresolved: Vec<&StableKeyTuple> = Vec::new();
    {
        let guard = lock_intern_cache(cache);
        for key in keys {
            if pending.stable_keys.contains_key(key) {
                continue;
            }
            if let Some(id) = guard.stable_keys.get(key) {
                pending.stable_keys.insert(key.clone(), *id);
            } else {
                unresolved.push(key);
            }
        }
    }
    for key in unresolved {
        insert_or_lookup_stable_key(tx, pending, key.clone())?;
    }
    Ok(())
}

/// Interns every distinct stable key and string one [`PreparedShard`]
/// references, in sorted order (a [`BTreeSet`], for determinism -- the same
/// stable input must always intern its values in the same order), before any
/// of that shard's `symbols`/`evidence` rows are written, via
/// [`intern_stable_keys_batch`]/[`intern_strings_batch`] (bulk, chunked
/// lookups/inserts, not one database round trip per distinct value -- see
/// their own doc comments and [`INTERN_BATCH_SIZE`]'s for why that matters).
/// Doing this as one pre-pass, rather than interning lazily inside the
/// row-insert loop, means [`insert_symbol`]/[`insert_evidence`] never need a
/// fallible database round trip at all: by the time they run, `pending`
/// already holds every id they will look up, so their own lookups are pure,
/// infallible-looking hash-map reads (a [`StoreError::Corruption`] only if
/// this pre-pass somehow missed a value the row loop then asks for, which
/// would be an internal invariant violation, not something caused by the
/// shard's data).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn intern_shard_values(
    tx: &Connection,
    cache: &Mutex<InternCache>,
    pending: &mut InternDelta,
    shard: &PreparedShard<'_>,
) -> Result<(), StoreError> {
    let mut stable_keys: BTreeSet<StableKeyTuple> = BTreeSet::new();
    let mut strings: BTreeSet<String> = BTreeSet::new();
    for symbol in &shard.symbols {
        stable_keys.insert(stable_key_tuple(&symbol.stable_key)?);
        strings.insert(symbol.display_name.clone());
        strings.insert(symbol.qualified_name.clone());
    }
    for evidence in &shard.evidence {
        strings.insert(enum_to_text(&evidence.origin)?);
        strings.insert(evidence.extractor_version.clone());
        strings.insert(enum_to_text(&evidence.semantic_authority)?);
    }
    intern_stable_keys_batch(tx, cache, pending, &stable_keys)?;
    intern_strings_batch(tx, cache, pending, &strings)?;
    Ok(())
}

/// Looks up a value [`intern_shard_values`] must already have interned into
/// `pending`. A miss means that pre-pass did not cover every value the row
/// loop needs -- an internal invariant violation, reported as
/// [`StoreError::Corruption`] rather than panicking, since the rust-hardening
/// gates this crate follows ban `unwrap`/`expect`/indexing even for a
/// locally-proven invariant.
fn interned_string(pending: &InternDelta, text: &str) -> Result<i64, StoreError> {
    pending.strings.get(text).copied().ok_or_else(|| {
        StoreError::Corruption(format!(
            "string {text:?} was not interned before row insert"
        ))
    })
}

/// Like [`interned_string`], for a stable key.
fn interned_stable_key(pending: &InternDelta, key: &StableKeyTuple) -> Result<i64, StoreError> {
    pending.stable_keys.get(key).copied().ok_or_else(|| {
        StoreError::Corruption(format!(
            "stable key {key:?} was not interned before row insert"
        ))
    })
}

impl Store {
    /// Ingest `batch` into `snapshot`, as one or more shards (see the module
    /// docs): every fact is grouped by the build context it belongs to,
    /// each group becomes a `shards` row plus its own fact rows, and every
    /// resulting shard is immediately registered into `snapshot`.
    ///
    /// Kept as its own entry point (identical in behavior to
    /// [`Store::ingest_session`] as of `plan/codekb.md`'s O-3 shard-sharing
    /// redesign) for callers -- almost entirely test fixtures -- that ingest
    /// exactly one batch into a freshly created snapshot and never need to
    /// think about offsets at all.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::NonDenseShard`] if a resulting shard's
    /// symbol/evidence/call-site/file/type ids are not exactly `0..count`,
    /// [`StoreError::OutOfRangeReference`] if a resulting shard has an
    /// intra-shard cross-reference (or a call target) that does not resolve
    /// within it, [`StoreError::DuplicateFact`] if any shard row collides
    /// with an existing primary key, and [`StoreError::IdOverflow`] if an id
    /// or offset does not fit its storage width. In every error case,
    /// nothing from `batch` is committed.
    pub fn ingest_batch(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
        extractor_version: &str,
        protocol_version: Option<u32>,
    ) -> Result<IngestStats, StoreError> {
        self.ingest(snapshot, batch, extractor_version, protocol_version, true)
    }

    /// Ingest `batch` into `snapshot`, exactly like [`Store::ingest_batch`].
    ///
    /// Before `plan/codekb.md`'s O-3 shard-sharing redesign, this method
    /// existed to shift a batch's ids past whatever a snapshot already held
    /// for that fact family, so a caller ingesting more than one extractor
    /// session's batch into one snapshot (`codekb-cli`'s update
    /// orchestration) never collided. Now that every ingested batch becomes
    /// its own shard with its own shard-local ids (see the module docs),
    /// that shifting is unnecessary -- a snapshot's *virtual* id space is
    /// synthesized at read time from however many shards it references, not
    /// from anything ingestion itself has to track -- so this method and
    /// [`Store::ingest_batch`] do the same thing. It stays a separate name
    /// because every production call site (`codekb-cli`'s extraction
    /// orchestration) already spells it this way, and the distinction is
    /// still meaningful documentation: this is the entry point for a caller
    /// that ingests more than one extractor session's batch into the same
    /// snapshot over time.
    ///
    /// # Errors
    ///
    /// Same as [`Store::ingest_batch`].
    pub fn ingest_session(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
        extractor_version: &str,
        protocol_version: Option<u32>,
    ) -> Result<IngestStats, StoreError> {
        self.ingest(snapshot, batch, extractor_version, protocol_version, true)
    }

    /// Ingest `batch` into `snapshot` exactly like [`Store::ingest_batch`],
    /// but *without* the write-time density/reference-range checks that
    /// method documents.
    ///
    /// This exists solely so a downstream crate's test suite can construct
    /// a snapshot with a deliberately dangling reference (a symbol whose
    /// `evidence` id was never ingested, a call site whose `caller` was
    /// never ingested, ...) to exercise the corresponding rule in
    /// `codekb-validate` -- a distinct concern from this crate's own
    /// integrity checks. Before `plan/codekb.md`'s O-3 shard-sharing
    /// redesign, [`Store::ingest_batch`] performed no such checks at all
    /// (only a primary-key collision could fail it), so building those
    /// fixtures needed no special entry point; now that real ingestion
    /// enforces intra-shard reference validity, this method is the escape
    /// hatch that keeps that existing, valid testing strategy possible.
    ///
    /// **No production code calls this.** The SCIP import path
    /// (`codekb-cli`'s `extract_scip`) used to be its one sanctioned
    /// caller, back when a SCIP batch declared no `files` of its own while
    /// its spans carried discovery-time file ids (plan/codekb.md item 20's
    /// SCIP note); `codekb_scip::import` now assigns its own batch-local
    /// file table like every other extractor, so `extract_scip` ingests
    /// through [`Store::ingest_session`] like the rest (plan/codekb.md item
    /// 22). This method's only remaining callers are `codekb-validate`'s
    /// test fixtures, which use it to build deliberately-dangling snapshots
    /// (a symbol whose `evidence` was never ingested, a span referencing a
    /// file id that exists nowhere, ...) that exercise the corresponding
    /// rule without a checked ingest path rejecting the fixture before the
    /// rule even runs. Any new production call site would reintroduce
    /// exactly the malformed-extractor-output risk the checked entry
    /// points close off.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::BuildContextNotFound`] if a fact names a
    /// build context that was never interned in `snapshot` (unlike the
    /// density/range checks, this one is a hard database constraint --
    /// `snapshot_shards`'s foreign key into `build_contexts` -- that no
    /// ingestion path can bypass), [`StoreError::DuplicateFact`] if any
    /// shard row collides with an existing primary key, and
    /// [`StoreError::IdOverflow`] if an id or offset does not fit its
    /// storage width.
    pub fn ingest_batch_unchecked(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
        extractor_version: &str,
        protocol_version: Option<u32>,
    ) -> Result<IngestStats, StoreError> {
        self.ingest(snapshot, batch, extractor_version, protocol_version, false)
    }

    fn ingest(
        &self,
        snapshot: SnapshotId,
        batch: &FactBatch,
        extractor_version: &str,
        protocol_version: Option<u32>,
        validate: bool,
    ) -> Result<IngestStats, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;

        let shards = prepare_shards(snapshot, batch)?;
        // This call's own newly-interned values: consulted alongside
        // `self.intern` during writing, merged into it only once `tx.commit()`
        // below actually succeeds (see `InternDelta`'s doc comment for why
        // that ordering is load-bearing, not incidental).
        let mut pending = InternDelta::default();
        for shard in &shards {
            if validate {
                validate_shard(snapshot, shard)?;
            }
            write_shard(
                &tx,
                snapshot,
                shard,
                extractor_version,
                protocol_version,
                &self.intern,
                &mut pending,
            )?;
        }
        tx.commit()?;

        {
            let mut cache = lock_intern_cache(&self.intern);
            cache.stable_keys.extend(pending.stable_keys);
            cache.strings.extend(pending.strings);
        }

        Ok(IngestStats {
            files: batch.files.len(),
            types: batch.types.len(),
            symbols: batch.symbols.len(),
            relations: batch.relations.len(),
            call_sites: batch.call_sites.len(),
            call_targets: batch.call_targets.len(),
            evidence: batch.evidence.len(),
        })
    }

    /// Count the fact rows currently stored for `snapshot` (summed across
    /// every shard it references).
    ///
    /// Available regardless of `snapshot`'s lifecycle state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_counts(&self, snapshot: SnapshotId) -> Result<FactCounts, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;

        let (files, types, symbols, call_sites, evidence): (i64, i64, i64, i64, i64) = guard
            .query_row(
                "SELECT
                    COALESCE(SUM(rl.fact_file_total), 0),
                    COALESCE(SUM(rl.fact_type_total), 0),
                    COALESCE(SUM(rl.symbol_total), 0),
                    COALESCE(SUM(rl.call_site_total), 0),
                    COALESCE(SUM(rl.evidence_total), 0)
                 FROM snapshot_registrations sr JOIN registration_lists rl ON rl.id = sr.list_id
                 WHERE sr.snapshot_id = ?1",
                params![snapshot_sql],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )?;
        let relations = count_shard_scoped(&guard, "relations", snapshot_sql)?;
        let call_targets = count_shard_scoped(&guard, "call_targets", snapshot_sql)?;

        Ok(FactCounts {
            files: usize_from_i64(files)?,
            types: usize_from_i64(types)?,
            symbols: usize_from_i64(symbols)?,
            relations,
            call_sites: usize_from_i64(call_sites)?,
            call_targets,
            evidence: usize_from_i64(evidence)?,
        })
    }

    /// Number of DISTINCT physical `shards` rows `snapshot` references --
    /// unlike [`Store::fact_counts`] (which sums a shard's own counts once
    /// per REGISTRATION, i.e. once per build context that includes it, the
    /// "virtual"/session-level view every query surface reads), this counts
    /// each underlying `shards` row exactly once regardless of how many
    /// contexts share it.
    ///
    /// Exists primarily to make the per-header-dedup design's actual
    /// storage saving (plan/codekb.md item 43) directly assertable: N build
    /// contexts that all include the same header must leave this number at
    /// `N` (one main shard per context) `+ 1` (one shared block shard), not
    /// `N * 2`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn distinct_shard_count(&self, snapshot: SnapshotId) -> Result<usize, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let count: i64 = guard.query_row(
            "SELECT COUNT(DISTINCT e.shard_id) FROM snapshot_registrations sr \
             JOIN registration_list_entries e ON e.list_id = sr.list_id \
             WHERE sr.snapshot_id = ?1",
            params![snapshot_sql],
            |row| row.get(0),
        )?;
        usize_from_i64(count)
    }

    /// Sum of `symbols + relations + call_sites` across every DISTINCT
    /// physical `shards` row of `language` that `snapshot` references --
    /// counting each physical shard exactly ONCE regardless of how many
    /// build contexts register it.
    ///
    /// This is the semantics `codekb-cli`'s `UpdateSummary::cxx_facts`/
    /// `rust_facts` ("`C++`/Rust facts ingested") need (plan/codekb.md item
    /// 43's incremental/reuse accounting record, DEFECT-B): a from-scratch
    /// extraction already counts a physical shard once -- a header BLOCK
    /// shared by many translation units (plan item 43's per-header-dedup
    /// design) contributes to the tally only the first time it is ingested,
    /// since every later translation unit that references the same
    /// already-KNOWN block registers it without re-ingesting anything (see
    /// `codekb-cli`'s `ingest_cxx_extraction`). An incremental update that
    /// REUSES such a shard into N build contexts must report that same
    /// physical-shard-once total, not `N` times it -- which is exactly what
    /// summing the old per-pair reuse stats once per reused registration used to do
    /// (correct for that type's own per-pair contract -- see
    /// [`Store::reuse_sessions_batch`]'s doc comment -- but wrong once summed
    /// across a batch that reuses a shared shard into more than one new
    /// context). Querying the resulting snapshot directly, deduped by shard
    /// id, gives the same answer regardless of how many registrations
    /// (fresh or reused) produced it, so a full reindex and an all-reuse
    /// incremental update over identical content always agree.
    ///
    /// Unlike [`Store::fact_counts`] (deliberately per-REGISTRATION, for a
    /// per-context virtual-view total -- see its own doc comment) and like
    /// [`Store::distinct_shard_count`], this is per-PHYSICAL-SHARD, scoped
    /// to `language` since `UpdateSummary` tracks C++ and Rust totals
    /// separately.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist,
    /// or [`StoreError::IdOverflow`] if the summed total does not fit
    /// `usize`.
    pub fn language_fact_total(
        &self,
        snapshot: SnapshotId,
        language: Language,
    ) -> Result<usize, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let language_sql = language_to_text(language);

        let (symbols, call_sites): (i64, i64) = guard.query_row(
            "SELECT COALESCE(SUM(sh.symbol_count), 0), COALESCE(SUM(sh.call_site_count), 0)
             FROM (SELECT DISTINCT e.shard_id FROM snapshot_registrations sr
                   JOIN registration_list_entries e ON e.list_id = sr.list_id
                   JOIN shards s ON s.id = e.shard_id
                   WHERE sr.snapshot_id = ?1 AND s.language = ?2) dshard
             JOIN shards sh ON sh.id = dshard.shard_id",
            params![snapshot_sql, language_sql],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let relations: i64 = guard.query_row(
            "SELECT COUNT(*) FROM relations f
             JOIN (SELECT DISTINCT e.shard_id FROM snapshot_registrations sr
                   JOIN registration_list_entries e ON e.list_id = sr.list_id
                   JOIN shards s ON s.id = e.shard_id
                   WHERE sr.snapshot_id = ?1 AND s.language = ?2) dshard
             ON dshard.shard_id = f.shard_id",
            params![snapshot_sql, language_sql],
            |row| row.get(0),
        )?;

        let total = symbols
            .checked_add(relations)
            .and_then(|subtotal| subtotal.checked_add(call_sites))
            .ok_or(StoreError::IdOverflow)?;
        usize_from_i64(total)
    }

    /// The extractor file table of every shard `snapshot` references,
    /// ordered by `(fact_file_offset, id)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_files(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<codekb_schema::FileFact>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(
            "SELECT id + :off, relative_path FROM fact_files \
             WHERE shard_id = :shard ORDER BY id",
        )?;
        let mut files = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! { ":off": shard.fact_file_offset, ":shard": shard.shard_id },
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )?;
            for row in rows {
                let (id, relative_path) = row?;
                files.push(codekb_schema::FileFact {
                    id: sql_to_file_id(id)?,
                    relative_path,
                });
            }
        }
        Ok(files)
    }

    /// The extractor type table of every shard `snapshot` references,
    /// ordered by `(fact_type_offset, id)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not exist.
    pub fn fact_types(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<codekb_schema::TypeFact>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(
            "SELECT id + :toff, name, symbol_id + :soff FROM fact_types \
             WHERE shard_id = :shard ORDER BY id",
        )?;
        let mut types = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":toff": shard.fact_type_offset,
                    ":soff": shard.symbol_offset,
                    ":shard": shard.shard_id,
                },
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )?;
            for row in rows {
                let (id, name, symbol_sql) = row?;
                let symbol = symbol_sql.map(sql_to_symbol_id).transpose()?;
                types.push(codekb_schema::TypeFact {
                    id: sql_to_type_id(id)?,
                    name,
                    symbol,
                });
            }
        }
        Ok(types)
    }

    /// Look up every symbol in `snapshot` with qualified name `name`.
    ///
    /// More than one symbol may share a qualified name (overloads); results
    /// are ordered by virtual id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn symbol_by_qualified_name(
        &self,
        snapshot: SnapshotId,
        name: &str,
    ) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        // Resolve `name` to its `strings.id` first, through `strings`' own
        // unique index, rather than joining on text equality: this is
        // exactly what `idx_symbols_qualified_name` (now on `symbols`'s
        // `qualified_name_id` column, migration 10) is for. A name that was
        // never interned cannot belong to any symbol, so this can return
        // early without touching `symbols` at all.
        let Some(qualified_name_id) = lookup_string_id(&guard, name)? else {
            return Ok(Vec::new());
        };
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS} FROM {SYMBOL_JOINS} \
             WHERE s.shard_id = :shard AND s.qualified_name_id = :qnid ORDER BY s.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":qnid": qualified_name_id,
                    ":soff": shard.symbol_offset,
                    ":foff": shard.fact_file_offset,
                    ":eoff": shard.evidence_offset,
                    ":bc": shard.build_context_id,
                },
                read_symbol_row,
            )?;
            for row in rows {
                out.push(symbol_from_row(row?)?);
            }
        }
        Ok(out)
    }

    /// List every call site in `snapshot` whose caller is `caller`, ordered
    /// by virtual id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallSiteFact`] (including an unrepresentable
    /// `Resolution`/completeness/failure combination).
    pub fn call_sites_by_caller(
        &self,
        snapshot: SnapshotId,
        caller: SymbolId,
    ) -> Result<Vec<CallSiteFact>, StoreError> {
        let guard = self.lock()?;
        let Some((shard, local_caller)) = locate_symbol(&guard, snapshot, caller)? else {
            return Ok(Vec::new());
        };
        let mut stmt = guard.prepare(&format!(
            "SELECT {CALL_SITE_COLUMNS} FROM call_sites cs \
             WHERE cs.shard_id = :shard AND cs.caller_id = :caller ORDER BY cs.id"
        ))?;
        let rows = stmt.query_map(
            named_params! {
                ":shard": shard.shard_id,
                ":caller": local_caller,
                ":csoff": shard.call_site_offset,
                ":soff": shard.symbol_offset,
                ":foff": shard.fact_file_offset,
                ":toff": shard.fact_type_offset,
                ":eoff": shard.evidence_offset,
                ":bc": shard.build_context_id,
            },
            read_call_site_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(call_site_from_row(row?)?);
        }
        Ok(out)
    }

    /// List every call target of `call_site` in `snapshot`, ordered by
    /// virtual target id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallTargetFact`].
    pub fn call_targets_of(
        &self,
        snapshot: SnapshotId,
        call_site: CallSiteId,
    ) -> Result<Vec<CallTargetFact>, StoreError> {
        let guard = self.lock()?;
        let Some((shard, local_call_site)) = locate_call_site(&guard, snapshot, call_site)? else {
            return Ok(Vec::new());
        };
        let mut stmt = guard.prepare(
            "SELECT ct.call_site_id + :csoff, ct.target_id + :soff, \
                    ct.modality, ct.evidence_id + :eoff \
             FROM call_targets ct WHERE ct.shard_id = :shard AND ct.call_site_id = :cs \
             ORDER BY ct.target_id",
        )?;
        let rows = stmt.query_map(
            named_params! {
                ":shard": shard.shard_id,
                ":cs": local_call_site,
                ":csoff": shard.call_site_offset,
                ":soff": shard.symbol_offset,
                ":eoff": shard.evidence_offset,
            },
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (call_site_id, target_id, modality, evidence_id) = row?;
            out.push(CallTargetFact {
                call_site: sql_to_call_site_id(call_site_id)?,
                target: sql_to_symbol_id(target_id)?,
                modality: enum_from_text(&modality)?,
                evidence: sql_to_evidence_id(evidence_id)?,
            });
        }
        Ok(out)
    }

    /// List every relation in `snapshot` whose subject is `subject`, ordered
    /// by `(kind, object)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn relations_of(
        &self,
        snapshot: SnapshotId,
        subject: SymbolId,
    ) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        let Some((shard, local_subject)) = locate_symbol(&guard, snapshot, subject)? else {
            return Ok(Vec::new());
        };
        let mut stmt = guard.prepare(
            "SELECT r.subject_id + :soff, r.kind, r.object_id + :soff, :bc, r.evidence_id + :eoff \
             FROM relations r WHERE r.shard_id = :shard AND r.subject_id = :subject \
             ORDER BY r.kind, r.object_id",
        )?;
        let rows = stmt.query_map(
            named_params! {
                ":shard": shard.shard_id,
                ":subject": local_subject,
                ":soff": shard.symbol_offset,
                ":eoff": shard.evidence_offset,
                ":bc": shard.build_context_id,
            },
            read_relation_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(relation_from_row(row?)?);
        }
        Ok(out)
    }

    /// Every relation between `subject` and `object` in `snapshot`, together
    /// with each relation's build context and evidence source span, ordered
    /// by kind.
    ///
    /// A targeted point lookup for exactly one `(subject, object)` pair --
    /// unlike [`Store::relations_of`] (every relation for one subject) or
    /// [`Store::all_relations`]/[`Store::all_evidence`] (whole-snapshot
    /// scans). Built for `codekb-query`'s explain-step rendering
    /// (`crates/codekb-query/src/explain.rs`), which needs a
    /// `references`/`constructs` relation's evidence for exactly one
    /// witness-chain step, rather than every relation's evidence pre-indexed
    /// in memory (`QueryService::open` deliberately does not do that -- real
    /// memory cost on a large snapshot, for a query that runs rarely). Joins
    /// `relations` and `evidence` directly, in one query -- both are
    /// shard-local (see this module's "Fact IDs are shard-local" docs), so
    /// `evidence_id` needs no offset translation to join against `evidence.id`
    /// within the same shard.
    ///
    /// Returns an empty `Vec` (not an error) when `subject` or `object` does
    /// not resolve to a shard-local id in `snapshot`, or when they resolve to
    /// different shards: a relation's subject and object are always stored
    /// local to the same shard, so two symbols in different shards can never
    /// have a relation between them.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn relations_between(
        &self,
        snapshot: SnapshotId,
        subject: SymbolId,
        object: SymbolId,
    ) -> Result<Vec<(RelationKind, BuildContextId, Option<SourceSpan>)>, StoreError> {
        let guard = self.lock()?;
        let Some((subject_shard, local_subject)) = locate_symbol(&guard, snapshot, subject)? else {
            return Ok(Vec::new());
        };
        let Some((object_shard, local_object)) = locate_symbol(&guard, snapshot, object)? else {
            return Ok(Vec::new());
        };
        if subject_shard.shard_id != object_shard.shard_id {
            return Ok(Vec::new());
        }
        let build_context = sql_to_build_context_id(subject_shard.build_context_id)?;
        let mut stmt = guard.prepare(
            "SELECT r.kind, e.source_file_id + :foff, e.source_start_line, e.source_start_col, \
                    e.source_end_line, e.source_end_col \
             FROM relations r JOIN evidence e ON e.shard_id = r.shard_id AND e.id = r.evidence_id \
             WHERE r.shard_id = :shard AND r.subject_id = :subject AND r.object_id = :object \
             ORDER BY r.kind",
        )?;
        let rows = stmt.query_map(
            named_params! {
                ":shard": subject_shard.shard_id,
                ":subject": local_subject,
                ":object": local_object,
                ":foff": subject_shard.fact_file_offset,
            },
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (kind, file, start_line, start_col, end_line, end_col) = row?;
            let span = sql_to_span_opt(file, start_line, start_col, end_line, end_col)?;
            out.push((enum_from_text(&kind)?, build_context, span));
        }
        Ok(out)
    }

    /// Every symbol stored in `snapshot`, ordered by virtual id, regardless
    /// of qualified name.
    ///
    /// Unlike [`Store::symbol_by_qualified_name`], this is not scoped to one
    /// name: it is meant for callers that reconstruct a whole snapshot's
    /// facts (for example, a golden-fixture harness checking store
    /// read-back), not for interactive symbol lookup.
    ///
    /// **Memory warning**: this materializes one row per SYNTHESIZED session
    /// (physical row x registration count), not once per physical shard --
    /// on a snapshot with a shard shared across many build contexts (plan/
    /// codekb.md item 43's header-BLOCK shards), that can be orders of
    /// magnitude larger than the snapshot's physical fact volume. Superseded
    /// for production use by the physical shard-local readers plus
    /// registration-offset arithmetic (plan/codekb.md item 43 Stage 6 --
    /// `codekb-normalize`/`-validate`/`-logic`/`-graph`/`-query` all read
    /// this way now); kept only as a cross-crate equivalence oracle for
    /// tests, never called from production code (verified by grep at Stage
    /// 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn all_symbols(&self, snapshot: SnapshotId) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_symbols_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_symbol_fact(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every session symbol's [`SessionPlacement`] in `snapshot`, ordered by
    /// virtual id -- the projected counterpart of [`Store::all_symbols`] for
    /// callers that only need `build_context`/`visibility`/`definition`
    /// (`codekb-query`'s `QueryService::open`, chiefly). Reads with no join
    /// at all (see [`SessionPlacement`]'s doc comment), so this cuts both the
    /// memory and the I/O/CPU `all_symbols` spends materializing the names
    /// and stable key nobody here reads.
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by the physical shard-local placement reader plus
    /// registration-offset arithmetic (`codekb-query`'s `PlacementIndex`,
    /// plan/codekb.md item 43 Stage 6d); kept only as a cross-crate
    /// equivalence oracle for tests, never called from production code
    /// (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn session_placements(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<SessionPlacement>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_placements_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_session_placement(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every session symbol's [`ValidationSymbol`] in `snapshot`, ordered by
    /// virtual id -- `codekb-validate`'s own projected counterpart of
    /// [`Store::all_symbols`], parallel to [`Store::session_placements`] on
    /// the query side (see [`ValidationSymbol`]'s doc comment for why the
    /// two projections are separate types rather than one union). Reads with
    /// no join at all, exactly like [`Store::session_placements`].
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by `codekb-validate`'s physical shard-local pass 1
    /// scan plus registration-multiplicity arithmetic (plan/codekb.md item
    /// 43 Stage 6e); kept only as a cross-crate equivalence oracle for
    /// tests, never called from production code (verified by grep at Stage
    /// 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn validation_symbols(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<ValidationSymbol>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_validation_symbols_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_validation_symbol(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every evidence record's [`ValidationEvidence`] in `snapshot`, ordered
    /// by virtual id -- see [`ValidationEvidence`]'s doc comment for why this
    /// reads with no join into `strings` at all, unlike [`Store::all_evidence`].
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by `codekb-validate`'s physical shard-local pass 1
    /// scan plus registration-multiplicity arithmetic (plan/codekb.md item
    /// 43 Stage 6e); kept only as a cross-crate equivalence oracle for
    /// tests, never called from production code (verified by grep at Stage
    /// 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn validation_evidence(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<ValidationEvidence>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_validation_evidence_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_validation_evidence(&local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every relation stored in `snapshot`, ordered by
    /// `(symbol_offset, subject, kind, object)`.
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by `codekb-normalize`/`-logic`/`-query`'s physical
    /// shard-local relation scans (a relation's endpoints resolve to
    /// registration-invariant norm ids, so a once-per-shard scan suffices;
    /// plan/codekb.md item 43 Stages 6b/6c/6d); kept only as a cross-crate
    /// equivalence oracle for tests, never called from production code
    /// (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn all_relations(&self, snapshot: SnapshotId) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_relations_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_relation_fact(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every call site stored in `snapshot`, ordered by virtual id,
    /// regardless of caller.
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by `codekb-graph`/`-query`'s physical shard-local
    /// call-site scans (plan/codekb.md item 43 Stages 6c/6d; note that a
    /// call site's own virtual id/span/evidence/`build_context` are
    /// genuinely per-registration, so those scans still expand one
    /// [`CallSiteFact`] per registration -- the win over this reader is
    /// reading each physical shard's rows only once, not re-reading them
    /// from the store once per registration); kept only as a cross-crate
    /// equivalence oracle for tests, never called from production code
    /// (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallSiteFact`] (including an unrepresentable
    /// `Resolution`/completeness/failure combination).
    pub fn all_call_sites(&self, snapshot: SnapshotId) -> Result<Vec<CallSiteFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            let build_context = sql_to_build_context_id(shard.build_context_id)?;
            for local in shard_call_sites_conn(&guard, shard.shard_id, build_context)? {
                out.push(offset_call_site_fact(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every call target stored in `snapshot`, ordered by
    /// `(call_site_offset, call_site, target)`, regardless of which call
    /// site it belongs to.
    ///
    /// **Memory warning**: still one row per SYNTHESIZED session (physical
    /// row x registration count), not once per physical shard -- superseded
    /// for production use by `codekb-graph`/`-query`'s physical shard-local
    /// call-target scans (plan/codekb.md item 43 Stages 6c/6d); kept only as
    /// a cross-crate equivalence oracle for tests, never called from
    /// production code (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallTargetFact`].
    pub fn all_call_targets(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<CallTargetFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut out = Vec::new();
        for shard in &shards {
            for local in shard_call_targets_conn(&guard, shard.shard_id)? {
                out.push(offset_call_target_fact(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Every evidence record stored in `snapshot`, ordered by virtual id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into an [`Evidence`] record.
    pub fn all_evidence(&self, snapshot: SnapshotId) -> Result<Vec<Evidence>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {EVIDENCE_COLUMNS} FROM {EVIDENCE_JOINS} WHERE e.shard_id = :shard ORDER BY e.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":eoff": shard.evidence_offset,
                    ":foff": shard.fact_file_offset,
                    ":bc": shard.build_context_id,
                },
                read_evidence_row,
            )?;
            for row in rows {
                out.push(evidence_from_row(row?)?);
            }
        }
        Ok(out)
    }

    /// The compact per-symbol projection Phase 5 normalization streams to
    /// group session symbols by stable key (plan/codekb.md item 7
    /// follow-on: deriving symbol -> norm mappings from
    /// `symbols.stable_key_id` instead of materializing them), ordered by
    /// virtual symbol id.
    ///
    /// Reads only what `codekb-normalize`'s `normalize_snapshot` grouping
    /// pass needs to rank a stable-key group's members and pick a canonical
    /// representative (docs/semantic-model.md section 8): the raw
    /// `stable_key_id` (not the full [`codekb_schema::StableSymbolKey`] --
    /// normalization groups by this integer directly and only resolves the
    /// handful of *used* keys back to their full tuple afterward, via
    /// [`Store::stable_keys_by_id`]), the symbol's evidence authority, and
    /// whether it has a definition. This is deliberately narrower than the
    /// `symbols_with_authority` reader it replaced (which materialized a
    /// full [`SymbolFact`] per row): measured at 2.65s over 4.56 million
    /// rows on the Autoware index, against `SYMBOL_JOINS`'s two extra
    /// `strings` joins for `display_name`/`qualified_name` nothing here
    /// reads.
    ///
    /// `semantic_authority_id` is translated through the private
    /// `authority_lookup_map` (a tiny map loaded once per call, not a
    /// `CROSS JOIN` into `strings`
    /// repeated 4.56 million times -- the authority vocabulary is at most
    /// five distinct values). `def_file_id IS NOT NULL` stands in for "has a
    /// definition": unlike [`Store::all_symbols`]'s full span reconstruction
    /// (which raises [`StoreError::Corruption`] on a partially-`NULL` span
    /// group), this predicate does not itself detect that corruption -- an
    /// acceptable divergence since a partially-NULL span group is possible
    /// only via direct database corruption, never via this crate's own
    /// write path.
    ///
    /// **Memory warning**: despite the narrower per-row projection above,
    /// this still iterates `snapshot`'s REGISTRATIONS (one
    /// `snapshot_shard_entries` entry per build context that registered a
    /// shard), so it materializes one row per SYNTHESIZED session, not once
    /// per physical shard -- on a snapshot with a shard shared across many
    /// build contexts (plan/codekb.md item 43's header-BLOCK shards), that
    /// can be orders of magnitude larger than the snapshot's physical fact
    /// volume (the 4.56-million-row Autoware measurement above predates
    /// that sharing). Superseded for production use by
    /// `codekb-normalize`'s physical-shard-scoped grouping pass, which folds
    /// each physical row once via `GroupAggregate::observe_n(multiplicity)`
    /// (plan/codekb.md item 43 Stage 6b); kept only as a cross-crate
    /// equivalence oracle for tests, never called from production code
    /// (verified by grep at Stage 6f).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn normalization_symbols(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<NormalizationSymbol>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let authorities = authority_lookup_map(&guard)?;
        let mut out = Vec::new();
        for shard in &shards {
            for local in shard_normalization_symbols_conn(&guard, shard.shard_id, &authorities)? {
                out.push(offset_normalization_symbol(local, shard)?);
            }
        }
        Ok(out)
    }

    /// Resolves every distinct `stable_key_id` in `ids` to its full
    /// [`StableSymbolKey`], for the (small, ~110k on the Autoware index)
    /// set of keys actually *used* in one snapshot.
    ///
    /// Deliberately scoped to `ids` rather than reading the whole
    /// `stable_keys` table: that table is global and append-only (like
    /// `shards`, migration 7's doc comment), so a long-lived database
    /// accumulates keys from snapshots that have long since been garbage
    /// collected -- reading only the keys [`Store::normalization_symbols`]
    /// actually observed keeps this proportional to one snapshot's own
    /// symbol population, not the database's entire history.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn stable_keys_by_id(
        &self,
        ids: &BTreeSet<u32>,
    ) -> Result<HashMap<u32, StableSymbolKey>, StoreError> {
        let guard = self.lock()?;
        let mut out = HashMap::with_capacity(ids.len());
        let id_values: Vec<i64> = ids.iter().map(|id| i64::from(*id)).collect();
        for chunk in id_values.chunks(ID_LOOKUP_CHUNK_SIZE) {
            let placeholder_names: Vec<String> = (0..chunk.len())
                .map(|index| format!(":id{index}"))
                .collect();
            let placeholders = placeholder_names.join(",");
            let sql = format!(
                "SELECT id, schema_version, language, package, semantic_path, kind, fingerprint \
                 FROM stable_keys WHERE id IN ({placeholders})"
            );
            // `prepare_cached`, not `prepare`: every chunk but a shorter
            // final one shares `ID_LOOKUP_CHUNK_SIZE` elements and therefore
            // identical SQL text, so the statement cache turns every chunk
            // after the first into a cache hit instead of a fresh parse --
            // load-bearing for `stable_keys_by_id`'s own performance when
            // `ids` is large relative to `ID_LOOKUP_CHUNK_SIZE` (a
            // synthetic worst case with zero cross-shard key reuse, where
            // nearly every session symbol is its own distinct group,
            // regressed 37.6% on `codekb-bench`'s `normalize` metric before
            // this fix).
            let mut stmt = guard.prepare_cached(&sql)?;
            let bound: Vec<(&str, &dyn rusqlite::ToSql)> = placeholder_names
                .iter()
                .map(String::as_str)
                .zip(chunk.iter().map(id_as_to_sql))
                .collect();
            let rows = stmt.query_map(bound.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })?;
            for row in rows {
                let (id, schema_version, language, package, semantic_path, kind, fingerprint) =
                    row?;
                let key = StableSymbolKey {
                    schema_version: i64_to_u32(schema_version)?,
                    language: language_from_text(&language)?,
                    package_or_crate: package,
                    semantic_path,
                    kind: enum_from_text(&kind)?,
                    signature_fingerprint: u128::from_str_radix(&fingerprint, 16).map_err(
                        |_| {
                            StoreError::Corruption(format!(
                                "invalid stable fingerprint hex: {fingerprint:?}"
                            ))
                        },
                    )?,
                };
                out.insert(i64_to_u32(id)?, key);
            }
        }
        Ok(out)
    }

    /// Batch-fetches the full [`SymbolFact`] row for each of `ids`, grouping
    /// requested virtual ids by the shard that contains them so each shard
    /// is queried once (in chunks of the private `ID_LOOKUP_CHUNK_SIZE`)
    /// rather than once per id.
    ///
    /// Used by `codekb-normalize` to fetch the ~110k stable-key groups'
    /// canonical representatives' `display_name`/`qualified_name`/`kind`
    /// after picking each group's canonical symbol from the compact
    /// [`Store::normalization_symbols`] scan (measured at 0.13s on the
    /// Autoware index).
    ///
    /// Routes each id to a shard via `partition_point` over the private
    /// `snapshot_shard_entries`'s ascending-by-offset list (the last shard
    /// whose offset does not exceed the id), without also bounding by that
    /// shard's own row count: a normal, density-checked shard's real ids
    /// are always exactly `0..count`, so this never misroutes one, but a
    /// shard built through [`Store::ingest_batch_unchecked`] (test fixtures
    /// only) can legitimately hold a non-dense id sparser than its own
    /// count, which a count-based bound would incorrectly reject before the
    /// query even ran. Whether the guessed local id actually exists is left
    /// entirely to the query itself: an id outside every real row (whether
    /// because it names no shard at all, or a shard that does not actually
    /// hold it) is simply absent from the result, exactly like
    /// [`Store::norm_id_of`]'s "not found" handling for an unknown id --
    /// callers that require every requested id to resolve must check the
    /// returned `Vec`'s length themselves.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn symbols_by_id(
        &self,
        snapshot: SnapshotId,
        ids: &[SymbolId],
    ) -> Result<Vec<SymbolFact>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;

        let mut by_shard: Vec<Vec<i64>> = shards.iter().map(|_| Vec::new()).collect();
        for id in ids {
            let virtual_id = i64::from(id.0);
            // `shards` is ascending by `symbol_offset`
            // (`snapshot_shard_entries`'s own doc comment), so the shard
            // that could contain `virtual_id` is the last one whose offset
            // does not exceed it.
            let candidate = shards.partition_point(|entry| entry.symbol_offset <= virtual_id);
            let Some(index) = candidate.checked_sub(1) else {
                continue;
            };
            let Some(entry) = shards.get(index) else {
                continue;
            };
            let Some(local) = virtual_id.checked_sub(entry.symbol_offset) else {
                continue;
            };
            if let Some(bucket) = by_shard.get_mut(index) {
                bucket.push(local);
            }
        }

        let mut out = Vec::with_capacity(ids.len());
        for (index, local_ids) in by_shard.into_iter().enumerate() {
            if local_ids.is_empty() {
                continue;
            }
            let Some(entry) = shards.get(index).copied() else {
                continue;
            };
            for chunk in local_ids.chunks(ID_LOOKUP_CHUNK_SIZE) {
                let placeholder_names: Vec<String> =
                    (0..chunk.len()).map(|i| format!(":id{i}")).collect();
                let placeholders = placeholder_names.join(",");
                let sql = format!(
                    "SELECT {SYMBOL_COLUMNS} FROM {SYMBOL_JOINS} \
                     WHERE s.shard_id = :shard AND s.id IN ({placeholders}) ORDER BY s.id"
                );
                // `prepare_cached`: see `stable_keys_by_id`'s identical
                // reasoning -- same-size chunks against the same shard
                // share identical SQL text.
                let mut stmt = guard.prepare_cached(&sql)?;
                let mut bound: Vec<(&str, &dyn rusqlite::ToSql)> = vec![
                    (":shard", id_as_to_sql(&entry.shard_id)),
                    (":soff", id_as_to_sql(&entry.symbol_offset)),
                    (":foff", id_as_to_sql(&entry.fact_file_offset)),
                    (":eoff", id_as_to_sql(&entry.evidence_offset)),
                    (":bc", id_as_to_sql(&entry.build_context_id)),
                ];
                for (name, value) in placeholder_names.iter().zip(chunk.iter()) {
                    bound.push((name.as_str(), id_as_to_sql(value)));
                }
                let rows = stmt.query_map(bound.as_slice(), read_symbol_row)?;
                for row in rows {
                    out.push(symbol_from_row(row?)?);
                }
            }
        }
        Ok(out)
    }

    /// `snapshot`'s registrations grouped by physical shard (plan/codekb.md
    /// item 43 Stage 6a), so a caller can query a shard's own fact rows
    /// exactly once (via the `shard_*` physical readers below) and translate
    /// that one result into every registration's own virtual-id view,
    /// instead of re-querying once per registration -- the fix for the
    /// O(synthesized sessions) bulk-read cost a snapshot with widely-shared
    /// header BLOCK shards otherwise pays.
    ///
    /// Groups are ordered by their first registration's position in the
    /// private `snapshot_shard_entries`'s own registration-order list (a
    /// previously-unseen shard's group is appended the moment its first
    /// registration is encountered); each group's own `registrations` stays
    /// in that same relative order (see [`ShardRegistration`]'s doc comment
    /// for why any one family's offset order is every other family's order
    /// too).
    ///
    /// Purely additive (Stage 6a): every existing bulk reader (`all_symbols`
    /// and friends) still reads one registration at a time, byte-identical
    /// to before -- only a later stage migrates them to use this grouping.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a stored
    /// `snapshot_shards` row cannot be decoded.
    pub fn distinct_shard_groups(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<ShardGroup>, StoreError> {
        let guard = self.lock()?;
        let entries = snapshot_shard_entries(&guard, snapshot)?;
        let mut groups: Vec<ShardGroup> = Vec::new();
        let mut index_of_shard: HashMap<i64, usize> = HashMap::new();
        for entry in entries {
            let registration = ShardRegistration {
                build_context_id: sql_to_build_context_id(entry.build_context_id)?,
                symbol_offset: entry.symbol_offset,
                evidence_offset: entry.evidence_offset,
                call_site_offset: entry.call_site_offset,
                fact_file_offset: entry.fact_file_offset,
                fact_type_offset: entry.fact_type_offset,
            };
            match index_of_shard.entry(entry.shard_id) {
                Entry::Occupied(occupied) => {
                    let index = *occupied.get();
                    let group = groups.get_mut(index).ok_or_else(|| {
                        StoreError::Corruption(format!(
                            "distinct_shard_groups: index {index} out of range for shard \
                             {}",
                            entry.shard_id
                        ))
                    })?;
                    group.registrations.push(registration);
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(groups.len());
                    groups.push(ShardGroup {
                        shard_id: entry.shard_id,
                        registrations: vec![registration],
                    });
                }
            }
        }
        Ok(groups)
    }

    /// Every symbol physically stored in shard `shard_id`, with
    /// **shard-local** ids (as if this shard's own registration offsets were
    /// all `0`): `id` (symbol family), `definition`'s file (fact-file
    /// family), and `evidence` (evidence family) all still need a
    /// registration's own offset added by the caller before the result is a
    /// real virtual-id [`SymbolFact`] -- see [`ShardRegistration`]'s doc
    /// comment. `build_context` is stamped onto every returned row exactly
    /// as given: this physical, per-shard query has no way to know which of
    /// a BLOCK shard's several registering contexts a caller means
    /// (plan/codekb.md item 43), so the caller supplies it -- and may
    /// overwrite the field afterward, with no further query, when stamping
    /// several registrations from one physical read.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn shard_symbols(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        shard_symbols_conn(&guard, shard_id, build_context)
    }

    /// Every session symbol's [`SessionPlacement`] physically stored in
    /// shard `shard_id`, with shard-local ids -- the physical counterpart of
    /// [`Store::session_placements`]. See [`Store::shard_symbols`]'s doc
    /// comment for the `build_context`-stamping rule this and every other
    /// `shard_*` reader below shares.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn shard_placements(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<SessionPlacement>, StoreError> {
        let guard = self.lock()?;
        shard_placements_conn(&guard, shard_id, build_context)
    }

    /// Every session symbol's [`ValidationSymbol`] physically stored in
    /// shard `shard_id`, with shard-local ids -- the physical counterpart of
    /// [`Store::validation_symbols`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn shard_validation_symbols(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<ValidationSymbol>, StoreError> {
        let guard = self.lock()?;
        shard_validation_symbols_conn(&guard, shard_id, build_context)
    }

    /// Every evidence record's [`ValidationEvidence`] physically stored in
    /// shard `shard_id`, with shard-local ids -- the physical counterpart of
    /// [`Store::validation_evidence`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`]/[`StoreError::IdOverflow`] if a row cannot
    /// be decoded.
    pub fn shard_validation_evidence(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<ValidationEvidence>, StoreError> {
        let guard = self.lock()?;
        shard_validation_evidence_conn(&guard, shard_id, build_context)
    }

    /// Every relation physically stored in shard `shard_id`, with
    /// shard-local ids -- the physical counterpart of [`Store::all_relations`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn shard_relations(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        shard_relations_conn(&guard, shard_id, build_context)
    }

    /// Every call site physically stored in shard `shard_id`, with
    /// shard-local ids -- the physical counterpart of [`Store::all_call_sites`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallSiteFact`] (including an unrepresentable
    /// `Resolution`/completeness/failure combination).
    pub fn shard_call_sites(
        &self,
        shard_id: i64,
        build_context: BuildContextId,
    ) -> Result<Vec<CallSiteFact>, StoreError> {
        let guard = self.lock()?;
        shard_call_sites_conn(&guard, shard_id, build_context)
    }

    /// Every call target physically stored in shard `shard_id`, with
    /// shard-local ids -- the physical counterpart of
    /// [`Store::all_call_targets`]. Unlike every `shard_*` reader above,
    /// [`CallTargetFact`] carries no `build_context` field at all, so this
    /// one needs no context parameter to stamp.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`CallTargetFact`].
    pub fn shard_call_targets(&self, shard_id: i64) -> Result<Vec<CallTargetFact>, StoreError> {
        let guard = self.lock()?;
        shard_call_targets_conn(&guard, shard_id)
    }

    /// Every symbol's compact `NormalizationSymbol` projection physically
    /// stored in shard `shard_id`, with a shard-local `id` -- the physical
    /// counterpart of [`Store::normalization_symbols`]. `stable_key_id` is
    /// never offset (it already names a global, snapshot-independent
    /// `stable_keys` row). `authorities` is the same small
    /// `(evidence.semantic_authority_id -> SemanticAuthority)` map
    /// [`Store::normalization_symbols`] builds once per call via the private
    /// `authority_lookup_map` -- taken as a parameter here (rather than
    /// rebuilt per shard) so a caller reading many shards pays that lookup
    /// once.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn shard_normalization_symbols(
        &self,
        shard_id: i64,
        authorities: &HashMap<i64, SemanticAuthority>,
    ) -> Result<Vec<NormalizationSymbol>, StoreError> {
        let guard = self.lock()?;
        shard_normalization_symbols_conn(&guard, shard_id, authorities)
    }

    /// Every session symbol physically stored in shard `shard_id`, as
    /// `(local_symbol_id, stable_key_id)` pairs ordered by `local_symbol_id`
    /// -- the physical counterpart of `norm.rs`'s
    /// [`Store::all_norm_symbol_map`]. `stable_key_id` is never offset (see
    /// [`Store::shard_normalization_symbols`]'s doc comment); `local_symbol_id`
    /// still needs the caller's own registration's `symbol_offset` added to
    /// become a virtual [`SymbolId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn shard_symbol_stable_keys(&self, shard_id: i64) -> Result<Vec<(i64, i64)>, StoreError> {
        let guard = self.lock()?;
        shard_symbol_stable_keys_conn(&guard, shard_id)
    }

    /// The small `(evidence.semantic_authority_id -> SemanticAuthority)`
    /// lookup map [`Store::normalization_symbols`]/[`Store::shard_normalization_symbols`]
    /// translate every row through -- see the private `authority_lookup_map`'s
    /// doc comment for why this is five point lookups, not a join. Exposed as
    /// a thin public wrapper (plan/codekb.md item 43 Stage 6b) so
    /// `codekb-normalize` can build it once and pass it into a
    /// per-distinct-shard [`Store::shard_normalization_symbols`] loop instead
    /// of relying on the private connection-level helper it cannot reach
    /// from outside this crate.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure.
    pub fn authority_lookup_map(&self) -> Result<HashMap<i64, SemanticAuthority>, StoreError> {
        let guard = self.lock()?;
        authority_lookup_map(&guard)
    }

    /// Builds a [`SymbolNormResolver`] that answers "what norm id does this
    /// snapshot's virtual symbol id resolve to" in `O(log registrations)`
    /// time and `O(physical symbols + registrations)` memory (plan/codekb.md
    /// item 43 Stage 6b), for `groups` (typically
    /// [`Store::distinct_shard_groups`]'s full result for one snapshot) --
    /// replacing a dense `Vec<u32>` indexed by virtual symbol id, whose
    /// length is the snapshot's *synthesized session* count rather than its
    /// (far smaller, on a header-BLOCK-heavy snapshot) physical symbol
    /// count.
    ///
    /// Reads each of `groups`' distinct physical shards' `(local_symbol_id,
    /// stable_key_id)` pairs exactly once (via [`Store::shard_symbol_stable_keys`],
    /// regardless of how many build contexts registered that shard),
    /// translating each `stable_key_id` through `stable_key_to_norm`
    /// (typically Phase 5 normalization's own freshly assigned
    /// `stable_key_id -> norm_id` map) into that shard's own local,
    /// `0`-based `Vec<Option<u32>>` of norm ids -- `None` at a local id with
    /// no entry in `stable_key_to_norm` (normalization has not covered it)
    /// or at a gap in a non-dense local id space (only possible via
    /// [`Store::ingest_batch_unchecked`], test fixtures only).
    ///
    /// # The offset-tie hazard
    ///
    /// Registrations can TIE on `symbol_offset`: a registration whose own
    /// shard contributes zero symbols leaves the running symbol offset
    /// unchanged, so the NEXT registration (any shard) starts at that same
    /// value -- the same shape `next_registration_offsets` (`reuse.rs`)
    /// documents for registration WRITES. Within a run of registrations
    /// sharing one offset, at most ONE can have a nonzero symbol count (a
    /// nonzero count is what ends the run), and that row is the sole
    /// registration actually covering ids at that offset; every other tied
    /// row covers an empty range. `registrations` must put that one
    /// nonzero row LAST among a tied group, so [`SymbolNormResolver::resolve`]'s
    /// `partition_point` (which always picks the last candidate with
    /// `offset <= id`) lands on it -- sorting by `symbol_offset` alone is
    /// not enough, because `groups` is flattened group-major (every
    /// registration of one physical shard together, in the order that
    /// shard's group first appears -- see [`ShardGroup`]'s doc comment),
    /// not chronological registration order: a shard sharing an offset with
    /// a LATER-appearing group's zero-count registration can end up
    /// flattened before it even though it was registered after, and a plain
    /// stable sort on offset alone then leaves the zero-count row last.
    /// Including each row's own shard's symbol COUNT (`local_norms.len()`,
    /// already computed below) as a secondary, ascending sort key fixes
    /// this unconditionally: the zero-count rows (there can be several)
    /// always sort before the at-most-one nonzero-count row, regardless of
    /// flattening order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::IdOverflow`] if a stored local id does not fit a
    /// `usize`, or a shard's symbol count does not fit an `i64`.
    pub fn build_symbol_norm_resolver(
        &self,
        groups: &[ShardGroup],
        stable_key_to_norm: &HashMap<u32, u32>,
    ) -> Result<SymbolNormResolver, StoreError> {
        let mut shard_norm_ids: Vec<Vec<Option<u32>>> = Vec::with_capacity(groups.len());
        // Scored by `(symbol_offset, symbol_count)` ascending while
        // building, then the count is dropped -- see this method's doc
        // comment for why the count tie-break is needed.
        let mut scored: Vec<(i64, i64, usize)> = Vec::new();
        for (slot, group) in groups.iter().enumerate() {
            let pairs = self.shard_symbol_stable_keys(group.shard_id)?;
            let mut local_norms: Vec<Option<u32>> = Vec::new();
            for (local_id, stable_key_id) in pairs {
                let index = usize::try_from(local_id).map_err(|_| StoreError::IdOverflow)?;
                let stable_key_id = i64_to_u32(stable_key_id)?;
                let norm_id = stable_key_to_norm.get(&stable_key_id).copied();
                if local_norms.len() <= index {
                    let new_len = index.checked_add(1).ok_or(StoreError::IdOverflow)?;
                    local_norms.resize(new_len, None);
                }
                if let Some(entry) = local_norms.get_mut(index) {
                    *entry = norm_id;
                }
            }
            let count = i64::try_from(local_norms.len()).map_err(|_| StoreError::IdOverflow)?;
            shard_norm_ids.push(local_norms);
            for registration in &group.registrations {
                scored.push((registration.symbol_offset, count, slot));
            }
        }
        scored.sort_by_key(|&(offset, count, _)| (offset, count));
        let registrations = scored
            .into_iter()
            .map(|(offset, _, slot)| (offset, slot))
            .collect();
        Ok(SymbolNormResolver {
            registrations,
            shard_norm_ids,
        })
    }
}

/// One row of [`Store::normalization_symbols`]'s compact per-symbol
/// projection -- see that method's doc comment for why it carries only
/// these four fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NormalizationSymbol {
    /// This session symbol's virtual id within the queried snapshot.
    pub id: SymbolId,
    /// The `stable_keys.id` this symbol interned its stable key under.
    pub stable_key_id: u32,
    /// [`SemanticAuthority`] recorded on this symbol's evidence.
    pub authority: SemanticAuthority,
    /// Whether this symbol has a definition span.
    pub has_definition: bool,
}

/// Chunk size for a dynamically-built `WHERE id IN (...)` batch lookup
/// ([`Store::stable_keys_by_id`], [`Store::symbols_by_id`]): large enough to
/// amortize statement preparation over many rows, comfortably under
/// SQLite's compiled-in bind-parameter limit (a `bundled` build's default is
/// tens of thousands, but a chunk this size keeps the generated `IN (...)`
/// clause short regardless of how SQLite was configured).
const ID_LOOKUP_CHUNK_SIZE: usize = 500;

/// Coerces an `&i64` bind value to `&dyn ToSql` via a function-return-type
/// coercion site, so [`Store::stable_keys_by_id`]/[`Store::symbols_by_id`]'s
/// dynamically-built bind-parameter lists never need a bare `as` cast (this
/// crate's `as_conversions` lint denies `as` even for a lossless
/// unsized-pointer coercion like this one, which carries none of the
/// truncation/sign-loss risk that lint exists to catch).
fn id_as_to_sql(value: &i64) -> &dyn rusqlite::ToSql {
    value
}

/// Builds the small `(evidence.semantic_authority_id -> SemanticAuthority)`
/// map [`Store::normalization_symbols`] translates every row through,
/// instead of joining `strings` once per symbol row: the vocabulary is at
/// most [`SemanticAuthority`]'s five variants, so this is five point lookups
/// through [`lookup_string_id`], not a join repeated 4.56 million times.
/// An authority whose encoded text was never interned in this database
/// (nothing has ever recorded evidence with that authority) is simply
/// absent from the returned map, not an error.
///
/// `pub(crate)` so `tests.rs` can build the same map [`Store::normalization_symbols`]
/// uses when it exercises [`Store::shard_normalization_symbols`] directly.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
pub(crate) fn authority_lookup_map(
    conn: &Connection,
) -> Result<HashMap<i64, SemanticAuthority>, StoreError> {
    const AUTHORITIES: [SemanticAuthority; 5] = [
        SemanticAuthority::CompilerResolved,
        SemanticAuthority::SemanticIndexer,
        SemanticAuthority::Derived,
        SemanticAuthority::Observed,
        SemanticAuthority::SyntaxFallback,
    ];
    let mut map = HashMap::with_capacity(AUTHORITIES.len());
    for authority in AUTHORITIES {
        let text = enum_to_text(&authority)?;
        if let Some(id) = lookup_string_id(conn, &text)? {
            map.insert(id, authority);
        }
    }
    Ok(map)
}

/// The `symbols` bulk-reader `FROM`/`JOIN` clause, shared by every reader
/// that selects a full [`SymbolFact`] row: [`Store::all_symbols`],
/// [`Store::symbol_by_qualified_name`], [`Store::symbols_by_id`],
/// and `reuse.rs`'s [`crate::Store::shard_batch`] (this module's shared read
/// oracle for all of them).
///
/// `symbols` (aliased `s`) resolves its interned columns through three more
/// tables: `stable_keys` (aliased `sk`, migration 10 -- plan/codekb.md item
/// 7) for the six `stable_*` fields, and `strings` twice over (aliased `dn`/
/// `qn`) for `display_name`/`qualified_name`. Every one of those three joins
/// is a single `INTEGER PRIMARY KEY` point lookup into a small table (~110k
/// and ~200k rows respectively, versus `symbols`' own multi-million-row
/// scale), so it adds no sort or scan of its own -- but it is written as
/// `CROSS JOIN`, not `JOIN`/a comma-separated `FROM` list, specifically to
/// stop SQLite's optimizer from being *allowed* to reorder them: a plain
/// join lets the planner pick any of the four tables as the outer loop it
/// likes, and picking one of the small lookup tables instead of `symbols`
/// would defeat the whole point of a `shard_id`-scoped, `ORDER BY s.id`
/// query (see [`SYMBOL_COLUMNS`]'s own doc comment for why that ordering
/// matters). `CROSS JOIN` pins the `FROM`-clause order as written, so
/// `symbols` stays the driving table and `ORDER BY s.id` stays free (no
/// `TEMP B-TREE`) -- confirmed with `EXPLAIN QUERY PLAN` and pinned by
/// `symbol_reads_use_no_temp_btree_sort` in `tests.rs`, so a future SQLite
/// upgrade that changed this could not do so silently.
pub(crate) const SYMBOL_JOINS: &str = "symbols s \
     CROSS JOIN stable_keys sk ON sk.id = s.stable_key_id \
     CROSS JOIN strings dn ON dn.id = s.display_name_id \
     CROSS JOIN strings qn ON qn.id = s.qualified_name_id";

/// The `symbols` bulk-reader column list, used with [`SYMBOL_JOINS`]'s
/// `FROM` clause by every reader named there (translating every family a
/// symbol row references to its virtual id).
///
/// Every offset is bound as a *named parameter* (`:soff`/`:foff`/`:eoff`/
/// `:bc`), not joined in from `snapshot_shards`: each of these readers loops
/// over `snapshot`'s (small) shard list in Rust and runs one single-table,
/// `shard_id`-scoped query per shard (see [`snapshot_shard_entries`]),
/// specifically so `ORDER BY s.id` is satisfied by `symbols`' own `(shard_id,
/// id)` primary-key index. A `JOIN snapshot_shards ... ORDER BY ss.<offset>,
/// s.id` expressed as a single cross-shard query -- tried first -- forces
/// SQLite into a `TEMP B-TREE` sort of the *entire* result even though each
/// shard's own rows are already stored in `id` order (confirmed via `EXPLAIN
/// QUERY PLAN`): the planner cannot prove the join preserves that order, so
/// it re-sorts everything. Binding a shard's offsets as plain query
/// parameters keeps the arithmetic (needed only in the `SELECT` list, never
/// in `ORDER BY`) without ever joining, so no such proof is needed.
///
/// Exactly 19 columns, in the order [`SymbolRow`]/[`read_symbol_row`]/
/// [`symbol_from_row`] expect -- [`Store::symbols_by_id`] appends its own
/// dynamically-sized `WHERE s.id IN (...)` clause after `FROM`/`WHERE`
/// rather than after this column list, so it does not disturb the count.
const SYMBOL_COLUMNS: &str = "s.id + :soff, \
     sk.schema_version, sk.language, sk.package, sk.semantic_path, sk.kind, sk.fingerprint, \
     s.language, s.kind, dn.text, qn.text, \
     s.def_file_id + :foff, s.def_start_line, s.def_start_col, s.def_end_line, \
     s.def_end_col, :bc, s.visibility, s.evidence_id + :eoff";

/// The `call_sites` bulk-reader column list, used by [`Store::all_call_sites`]
/// (see [`SYMBOL_COLUMNS`]'s doc comment for why every offset is a named
/// parameter rather than a `snapshot_shards` join column).
const CALL_SITE_COLUMNS: &str = "cs.id + :csoff, cs.caller_id + :soff, \
     cs.span_file_id + :foff, cs.span_start_line, cs.span_start_col, \
     cs.span_end_line, cs.span_end_col, cs.dispatch, cs.declared_target_id + :soff, \
     cs.receiver_type_id + :toff, cs.resolution_state, cs.completeness, \
     cs.failure, :bc, cs.evidence_id + :eoff";

/// The `evidence` bulk-reader `FROM`/`JOIN` clause, shared by
/// [`Store::all_evidence`] and `reuse.rs`'s `shard_batch` oracle -- see
/// [`SYMBOL_JOINS`]'s doc comment for why `origin`/`extractor_version`/
/// `semantic_authority` each resolve through a `CROSS JOIN` into `strings`
/// rather than a plain join.
pub(crate) const EVIDENCE_JOINS: &str = "evidence e \
     CROSS JOIN strings og ON og.id = e.origin_id \
     CROSS JOIN strings ev ON ev.id = e.extractor_version_id \
     CROSS JOIN strings sa ON sa.id = e.semantic_authority_id";

/// The `evidence` bulk-reader column list, used with [`EVIDENCE_JOINS`]'s
/// `FROM` clause by [`Store::all_evidence`] (see [`SYMBOL_COLUMNS`]'s doc
/// comment for why every offset is a named parameter rather than a
/// `snapshot_shards` join column). Exactly 15 columns, in the order
/// [`EvidenceRow`]/[`read_evidence_row`]/[`evidence_from_row`] expect.
const EVIDENCE_COLUMNS: &str = "e.id + :eoff, \
     e.source_file_id + :foff, e.source_start_line, e.source_start_col, \
     e.source_end_line, e.source_end_col, \
     e.expansion_file_id + :foff, e.expansion_start_line, e.expansion_start_col, \
     e.expansion_end_line, e.expansion_end_col, \
     og.text, ev.text, :bc, sa.text";

/// Looks up `text`'s `strings.id`, or `None` if it was never interned.
///
/// A plain point lookup through `strings`' own `UNIQUE` index -- used by
/// [`Store::symbol_by_qualified_name`] to resolve its `name` argument before
/// filtering `symbols` by the interned `qualified_name_id` column, rather
/// than joining on text equality.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure.
fn lookup_string_id(conn: &Connection, text: &str) -> Result<Option<i64>, StoreError> {
    conn.query_row(
        "SELECT id FROM strings WHERE text = ?1",
        params![text],
        |row| row.get(0),
    )
    .optional()
    .map_err(StoreError::from)
}

/// One `snapshot_shards` row, as needed by every bulk reader that walks
/// `snapshot`'s whole shard list (see [`snapshot_shard_entries`]).
///
/// `Clone`/`Copy`: every field is a plain `i64`, and [`Store::symbols_by_id`]
/// needs to hold one of these alongside a per-shard id-count pair while it
/// groups a batch of requested ids by shard.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShardEntry {
    pub(crate) shard_id: i64,
    build_context_id: i64,
    pub(crate) symbol_offset: i64,
    evidence_offset: i64,
    call_site_offset: i64,
    fact_file_offset: i64,
    fact_type_offset: i64,
}

/// `snapshot`'s shard list, ordered by `symbol_offset` -- equivalently,
/// registration order, since every shard's five family offsets advance
/// together, in lockstep, each time [`crate::reuse::register_shard`] runs
/// (so ordering by any one of them yields the same shard order as any
/// other).
///
/// Every bulk reader in this module (`all_symbols`, `all_relations`, ...)
/// calls this once, then runs one small, single-table, `shard_id`-scoped
/// query per shard instead of one `JOIN snapshot_shards` query across the
/// whole snapshot -- see [`SYMBOL_COLUMNS`]'s doc comment for why: an
/// `ORDER BY` that has to prove a join preserves row order is exactly the
/// case SQLite cannot avoid a full `TEMP B-TREE` sort for, even when every
/// individual shard's own rows are already stored in the right order.
/// `snapshot`'s own shard count is small (bounded by its build-context
/// count), so the extra round trips this trades the sort for are cheap.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`]/[`StoreError::IdOverflow`] on database or
/// decode failure.
pub(crate) fn snapshot_shard_entries(
    conn: &Connection,
    snapshot: SnapshotId,
) -> Result<Vec<ShardEntry>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let mut stmt = conn.prepare_cached(
        "SELECT e.shard_id, sr.build_context_id, \
                sr.symbol_offset    + e.symbol_prefix, \
                sr.evidence_offset  + e.evidence_prefix, \
                sr.call_site_offset + e.call_site_prefix, \
                sr.fact_file_offset + e.fact_file_prefix, \
                sr.fact_type_offset + e.fact_type_prefix
         FROM snapshot_registrations sr \
         JOIN registration_list_entries e ON e.list_id = sr.list_id \
         WHERE sr.snapshot_id = ?1 ORDER BY sr.symbol_offset, sr.seq, e.position",
    )?;
    let rows = stmt.query_map(params![snapshot_sql], read_shard_entry)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Which fact family's virtual-id space [`locate_in_family`] resolves in:
/// the `snapshot_registrations` base-offset column, the matching
/// `registration_list_entries` prefix column, the `registration_lists`
/// total column, and the `shards` count column -- four names that always
/// move together (plan/codekb.md item 52).
///
/// Every value is a compile-time constant assembled here, never
/// caller-supplied text: these interpolate into SQL, so they must never
/// become dynamic.
struct FamilyColumns {
    base: &'static str,
    prefix: &'static str,
    total: &'static str,
    count: &'static str,
    /// Which of the five values a base/prefix row yields belongs to this
    /// family -- so [`locate_in_family`] picks the right one without
    /// re-parsing its own column names.
    slot: FamilySlot,
}

/// The two families [`locate_in_family`] resolves ids in.
#[derive(Clone, Copy)]
enum FamilySlot {
    Symbol,
    CallSite,
}

impl FamilySlot {
    /// This family's value out of the five `(symbol, evidence, call_site,
    /// fact_file, fact_type)` values read as one row.
    fn pick(self, values: &FamilyValues) -> i64 {
        match self {
            Self::Symbol => values.symbol,
            Self::CallSite => values.call_site,
        }
    }
}

/// One `(symbol, evidence, call_site, fact_file, fact_type)` tuple of
/// per-family values: a segment's base offsets, or an entry's prefixes.
struct FamilyValues {
    symbol: i64,
    evidence: i64,
    call_site: i64,
    fact_file: i64,
    fact_type: i64,
}

const SYMBOL_FAMILY: FamilyColumns = FamilyColumns {
    base: "symbol_offset",
    prefix: "symbol_prefix",
    total: "symbol_total",
    count: "symbol_count",
    slot: FamilySlot::Symbol,
};

const CALL_SITE_FAMILY: FamilyColumns = FamilyColumns {
    base: "call_site_offset",
    prefix: "call_site_prefix",
    total: "call_site_total",
    count: "call_site_count",
    slot: FamilySlot::CallSite,
};

/// Finds the shard-local locus of the virtual id `virtual_id` in `family`'s
/// id space within `snapshot`: the registration whose
/// `[offset, offset + count)` range contains it, as a full [`ShardEntry`]
/// (every narrow reader needs more than the shard id to translate its own
/// query's other columns) plus the shard-local id.
///
/// Since migration 14 (plan/codekb.md item 52) this is a two-step probe over
/// the compressed registration model rather than one range scan over
/// per-shard rows:
///
/// 1. The covering SEGMENT: `base <= virtual_id < base + list total`, over
///    the snapshot's `snapshot_registrations` rows (~10^3, indexed by
///    `(snapshot_id, symbol_offset)` for the symbol family) -- strictly
///    fewer rows than the pre-52 scan over every per-shard registration.
/// 2. The covering ENTRY inside that segment's interned list: among entries
///    whose prefix is at or below the segment-local id, the LAST by
///    `(prefix, position)`. That is exactly the resolver tie-break rule
///    `SymbolNormResolver`/`PlacementIndex` apply to derived rows and
///    `specs/spin/registration_offsets.pml` machine-checks: entries can tie
///    on a prefix only when all but the last of the tied run have zero
///    count (a nonzero count advances the next prefix, ending the run), so
///    the last tied entry is the only one that can cover anything.
///
/// Returns `Ok(None)` if no registration's range contains `virtual_id` (an
/// unknown or out-of-range id): every narrow reader that calls this treats
/// that the same way it would treat "no rows found" for a plain filter,
/// rather than as an error.
fn locate_in_family(
    conn: &Connection,
    snapshot: SnapshotId,
    virtual_id: i64,
    family: &FamilyColumns,
) -> Result<Option<(ShardEntry, i64)>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let FamilyColumns {
        base,
        prefix,
        total,
        count,
        slot,
    } = *family;

    // Column indices are literal per call site (this crate bans bare
    // integer arithmetic, and index arithmetic here would buy nothing).
    let read_family_row =
        |row: &rusqlite::Row<'_>, at: [usize; 5]| -> rusqlite::Result<FamilyValues> {
            let [c_symbol, c_evidence, c_call_site, c_fact_file, c_fact_type] = at;
            Ok(FamilyValues {
                symbol: row.get(c_symbol)?,
                evidence: row.get(c_evidence)?,
                call_site: row.get(c_call_site)?,
                fact_file: row.get(c_fact_file)?,
                fact_type: row.get(c_fact_type)?,
            })
        };

    let segment: Option<(i64, i64, FamilyValues)> = conn
        .query_row(
            &format!(
                "SELECT sr.list_id, sr.build_context_id, sr.symbol_offset, \
                        sr.evidence_offset, sr.call_site_offset, sr.fact_file_offset, \
                        sr.fact_type_offset \
                 FROM snapshot_registrations sr \
                 JOIN registration_lists rl ON rl.id = sr.list_id \
                 WHERE sr.snapshot_id = ?1 \
                   AND ?2 >= sr.{base} AND ?2 < sr.{base} + rl.{total}"
            ),
            params![snapshot_sql, virtual_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    read_family_row(row, [2, 3, 4, 5, 6])?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((list_id, build_context_id, bases)) = segment else {
        return Ok(None);
    };
    let segment_local = virtual_id
        .checked_sub(slot.pick(&bases))
        .ok_or(StoreError::IdOverflow)?;

    let entry: Option<(i64, FamilyValues, i64)> = conn
        .query_row(
            &format!(
                "SELECT e.shard_id, e.symbol_prefix, e.evidence_prefix, \
                        e.call_site_prefix, e.fact_file_prefix, e.fact_type_prefix, sh.{count} \
                 FROM registration_list_entries e JOIN shards sh ON sh.id = e.shard_id \
                 WHERE e.list_id = ?1 AND e.{prefix} <= ?2 \
                 ORDER BY e.{prefix} DESC, e.position DESC LIMIT 1"
            ),
            params![list_id, segment_local],
            |row| {
                Ok((
                    row.get(0)?,
                    read_family_row(row, [1, 2, 3, 4, 5])?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((shard_id, prefixes, shard_count)) = entry else {
        return Ok(None);
    };
    let local = segment_local
        .checked_sub(slot.pick(&prefixes))
        .ok_or(StoreError::IdOverflow)?;
    if local >= shard_count {
        // The segment covers this id but its last at-or-below entry does
        // not: only reachable for a zero-count tail, i.e. an id inside the
        // segment's span that no shard actually owns -- treated exactly like
        // "no shard's range contains it", as before migration 14.
        return Ok(None);
    }

    Ok(Some((
        derived_entry(shard_id, build_context_id, &bases, &prefixes)?,
        local,
    )))
}

/// One DERIVED registration row: the segment's base offsets plus the
/// entry's prefixes, per family ([`locate_in_family`], plan item 52).
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`] if any family's sum does not fit.
fn derived_entry(
    shard_id: i64,
    build_context_id: i64,
    bases: &FamilyValues,
    prefixes: &FamilyValues,
) -> Result<ShardEntry, StoreError> {
    Ok(ShardEntry {
        shard_id,
        build_context_id,
        symbol_offset: bases
            .symbol
            .checked_add(prefixes.symbol)
            .ok_or(StoreError::IdOverflow)?,
        evidence_offset: bases
            .evidence
            .checked_add(prefixes.evidence)
            .ok_or(StoreError::IdOverflow)?,
        call_site_offset: bases
            .call_site
            .checked_add(prefixes.call_site)
            .ok_or(StoreError::IdOverflow)?,
        fact_file_offset: bases
            .fact_file
            .checked_add(prefixes.fact_file)
            .ok_or(StoreError::IdOverflow)?,
        fact_type_offset: bases
            .fact_type
            .checked_add(prefixes.fact_type)
            .ok_or(StoreError::IdOverflow)?,
    })
}

/// Finds the shard-local locus of virtual symbol id `symbol` within
/// `snapshot` -- see [`locate_in_family`].
pub(crate) fn locate_symbol(
    conn: &Connection,
    snapshot: SnapshotId,
    symbol: SymbolId,
) -> Result<Option<(ShardEntry, i64)>, StoreError> {
    locate_in_family(conn, snapshot, i64::from(symbol.0), &SYMBOL_FAMILY)
}

/// Like [`locate_symbol`], for a virtual call-site id.
fn locate_call_site(
    conn: &Connection,
    snapshot: SnapshotId,
    call_site: CallSiteId,
) -> Result<Option<(ShardEntry, i64)>, StoreError> {
    locate_in_family(conn, snapshot, i64::from(call_site.0), &CALL_SITE_FAMILY)
}

// ---------------------------------------------------------------------
// Physical per-shard readers (plan/codekb.md item 43 Stage 6a)
// ---------------------------------------------------------------------

/// One snapshot's registration of a physical shard under one build context:
/// the caller-facing counterpart of a `snapshot_shards` row (the private
/// `ShardEntry` carries the same six values but is `pub(crate)`-only, as raw
/// SQL columns). [`Store::distinct_shard_groups`] groups these by physical
/// `shard_id`.
///
/// # Offset invariant
///
/// Within one snapshot, the private `register_shard` advances every one of
/// a shard's five family offsets together, once per registration, in strict
/// registration order (that function's own doc comment). That means a
/// snapshot's registrations, sorted by any *one* family's offset, come out
/// in the same order as sorted by any *other* family's offset -- so a
/// virtual id in family F can be mapped back to the registration that
/// produced it by binary-searching *family F's own* offsets over this same
/// ordered registration list (`partition_point`, exactly as
/// [`Store::symbols_by_id`] already does for the symbol family alone), with
/// no need to carry or cross-check every other family's offset to do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardRegistration {
    /// Build context this registration placed the shard's facts under.
    pub build_context_id: BuildContextId,
    /// This registration's symbol-family virtual-id offset.
    pub symbol_offset: i64,
    /// This registration's evidence-family virtual-id offset.
    pub evidence_offset: i64,
    /// This registration's call-site-family virtual-id offset.
    pub call_site_offset: i64,
    /// This registration's fact-file-family virtual-id offset.
    pub fact_file_offset: i64,
    /// This registration's fact-type-family virtual-id offset.
    pub fact_type_offset: i64,
}

/// One physical shard's registrations within one snapshot, as grouped by
/// [`Store::distinct_shard_groups`]: `registrations.len() > 1` exactly when
/// this shard is a BLOCK shard shared by more than one build context in this
/// snapshot (plan/codekb.md item 43).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardGroup {
    /// The physical `shards.id` every registration in this group shares.
    pub shard_id: i64,
    /// This shard's registrations, ordered ascending by
    /// [`ShardRegistration::symbol_offset`] (equivalently, registration
    /// order -- see [`ShardRegistration`]'s doc comment).
    pub registrations: Vec<ShardRegistration>,
}

/// Resolves a snapshot's virtual symbol ids to norm ids in `O(log
/// registrations)` time using `O(physical symbols + registrations)` memory
/// (plan/codekb.md item 43 Stage 6b), replacing a dense `Vec<u32>` indexed by
/// virtual symbol id -- on a snapshot with widely-shared header BLOCK shards,
/// the virtual (synthesized-session) id space can be orders of magnitude
/// larger than the physical symbol population that dense vector actually
/// needed to describe.
///
/// Built once per normalization run via [`Store::build_symbol_norm_resolver`],
/// then probed once per session symbol or relation endpoint whose norm id is
/// needed, in place of a `symbol_to_norm[symbol.0 as usize]` dense lookup.
#[derive(Debug, Clone, Default)]
///
/// The tie-break here is machine-checked in `specs/spin/registration_offsets.pml`
/// (see specs/spin/README.md); update and re-run that model when changing it.
pub struct SymbolNormResolver {
    /// Every registration's `(symbol_offset, shard_slot)`, sorted ascending
    /// by `symbol_offset` across every shard group -- binary searched
    /// exactly like [`Store::symbols_by_id`]'s own `partition_point` use
    /// (see [`ShardRegistration`]'s doc comment for why any one family's
    /// offset order works for every family). Ties on `symbol_offset` are
    /// broken, during [`Store::build_symbol_norm_resolver`], by each row's
    /// own shard's symbol count ascending, so the at-most-one row that
    /// actually covers a tied offset sorts last -- see that method's doc
    /// comment. `shard_slot` indexes `shard_norm_ids`.
    registrations: Vec<(i64, usize)>,
    /// One entry per distinct physical shard (`shard_slot`-indexed): that
    /// shard's local symbol ids' norm ids, dense from local id `0`. `None`
    /// at a slot means either the local id has no entry in the
    /// `stable_key_id -> norm_id` map [`Store::build_symbol_norm_resolver`]
    /// was given, or (only reachable via [`Store::ingest_batch_unchecked`],
    /// test fixtures only) a gap in a non-dense local id space.
    shard_norm_ids: Vec<Vec<Option<u32>>>,
}

impl SymbolNormResolver {
    /// The norm id `symbol`'s virtual id resolves to, or `None` if `symbol`
    /// names no registration this resolver was built from, or its physical
    /// row's `stable_key_id` had no entry in the map this resolver was built
    /// from.
    #[must_use]
    pub fn resolve(&self, symbol: SymbolId) -> Option<u32> {
        let virtual_id = i64::from(symbol.0);
        // `registrations` is ascending by `symbol_offset`, so the
        // registration that could contain `virtual_id` is the last one
        // whose offset does not exceed it -- identical reasoning to
        // `Store::symbols_by_id`'s own `partition_point` use.
        let candidate = self
            .registrations
            .partition_point(|&(offset, _)| offset <= virtual_id);
        let index = candidate.checked_sub(1)?;
        let &(offset, slot) = self.registrations.get(index)?;
        let local = virtual_id.checked_sub(offset)?;
        let local_index = usize::try_from(local).ok()?;
        self.shard_norm_ids
            .get(slot)?
            .get(local_index)
            .copied()
            .flatten()
    }
}

/// Adds a snapshot registration's family offset to a raw shard-local id via
/// `checked_add`, the shared arithmetic every `offset_*` adapter below
/// funnels through -- an overflow here is [`StoreError::IdOverflow`],
/// exactly like every other id-width failure in this module. `pub(crate)`
/// so `norm.rs`'s [`Store::all_norm_symbol_map`] can apply the same
/// arithmetic to [`shard_symbol_stable_keys_conn`]'s raw local ids.
pub(crate) fn offset_i64(value: i64, offset: i64) -> Result<i64, StoreError> {
    value.checked_add(offset).ok_or(StoreError::IdOverflow)
}

/// Adds `file_offset` to `span.file`, leaving the line/column fields
/// untouched (spans never carry a family id besides their file).
fn offset_span(span: SourceSpan, file_offset: i64) -> Result<SourceSpan, StoreError> {
    Ok(SourceSpan {
        file: sql_to_file_id(offset_i64(file_id_to_sql(span.file), file_offset)?)?,
        ..span
    })
}

/// [`offset_span`] lifted over `Option`, for the definition/expansion spans
/// that may be absent.
fn offset_span_opt(
    span: Option<SourceSpan>,
    file_offset: i64,
) -> Result<Option<SourceSpan>, StoreError> {
    span.map(|value| offset_span(value, file_offset))
        .transpose()
}

/// Physical, shard-local (offset-`0`) read of `symbols`, shared by
/// [`Store::shard_symbols`] and, per registration inside its own loop, by
/// [`Store::all_symbols`] -- see [`ShardRegistration`]'s doc comment for why
/// splitting the query from the offset arithmetic like this is what lets a
/// later stage query a shared physical shard once and reuse this same
/// result for every registration that shares it.
fn shard_symbols_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<SymbolFact>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {SYMBOL_COLUMNS} FROM {SYMBOL_JOINS} WHERE s.shard_id = :shard ORDER BY s.id"
    ))?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":soff": 0i64,
            ":foff": 0i64,
            ":eoff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_symbol_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(symbol_from_row(row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_symbols_conn`] row from shard-local ids to `shard`'s
/// own virtual-id space: `id` (symbol family), `definition`'s file
/// (fact-file family), and `evidence` (evidence family). `build_context` is
/// left as-is (already correct, since [`Store::all_symbols`] passes this
/// shard's own build context into [`shard_symbols_conn`] before calling
/// this).
fn offset_symbol_fact(local: SymbolFact, shard: &ShardEntry) -> Result<SymbolFact, StoreError> {
    let id = sql_to_symbol_id(offset_i64(symbol_id_to_sql(local.id), shard.symbol_offset)?)?;
    let definition = offset_span_opt(local.definition, shard.fact_file_offset)?;
    let evidence = sql_to_evidence_id(offset_i64(
        evidence_id_to_sql(local.evidence)?,
        shard.evidence_offset,
    )?)?;
    Ok(SymbolFact {
        id,
        definition,
        evidence,
        ..local
    })
}

/// Physical, shard-local read of the no-join [`SessionPlacement`]
/// projection -- see [`shard_symbols_conn`]'s doc comment.
fn shard_placements_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<SessionPlacement>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.id + :soff, :bc, s.visibility, \
                s.def_file_id + :foff, s.def_start_line, s.def_start_col, \
                s.def_end_line, s.def_end_col \
         FROM symbols s WHERE s.shard_id = :shard ORDER BY s.id",
    )?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":soff": 0i64,
            ":foff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_session_placement_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(session_placement_from_row(&row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_placements_conn`] row to `shard`'s virtual-id space.
fn offset_session_placement(
    local: SessionPlacement,
    shard: &ShardEntry,
) -> Result<SessionPlacement, StoreError> {
    Ok(SessionPlacement {
        id: sql_to_symbol_id(offset_i64(symbol_id_to_sql(local.id), shard.symbol_offset)?)?,
        definition: offset_span_opt(local.definition, shard.fact_file_offset)?,
        ..local
    })
}

/// Physical, shard-local read of the no-join [`ValidationSymbol`]
/// projection -- see [`shard_symbols_conn`]'s doc comment.
fn shard_validation_symbols_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<ValidationSymbol>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.id + :soff, :bc, \
                s.def_file_id + :foff, s.def_start_line, s.def_start_col, \
                s.def_end_line, s.def_end_col, s.evidence_id + :eoff, s.language \
         FROM symbols s WHERE s.shard_id = :shard ORDER BY s.id",
    )?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":soff": 0i64,
            ":foff": 0i64,
            ":eoff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_validation_symbol_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(validation_symbol_from_row(&row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_validation_symbols_conn`] row to `shard`'s
/// virtual-id space.
fn offset_validation_symbol(
    local: ValidationSymbol,
    shard: &ShardEntry,
) -> Result<ValidationSymbol, StoreError> {
    Ok(ValidationSymbol {
        id: sql_to_symbol_id(offset_i64(symbol_id_to_sql(local.id), shard.symbol_offset)?)?,
        definition: offset_span_opt(local.definition, shard.fact_file_offset)?,
        evidence: sql_to_evidence_id(offset_i64(
            evidence_id_to_sql(local.evidence)?,
            shard.evidence_offset,
        )?)?,
        ..local
    })
}

/// Physical, shard-local read of the no-join [`ValidationEvidence`]
/// projection -- see [`shard_symbols_conn`]'s doc comment.
fn shard_validation_evidence_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<ValidationEvidence>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT e.id + :eoff, \
                e.source_file_id + :foff, e.source_start_line, e.source_start_col, \
                e.source_end_line, e.source_end_col, \
                e.expansion_file_id + :foff, e.expansion_start_line, e.expansion_start_col, \
                e.expansion_end_line, e.expansion_end_col, :bc \
         FROM evidence e WHERE e.shard_id = :shard ORDER BY e.id",
    )?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":eoff": 0i64,
            ":foff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_validation_evidence_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(validation_evidence_from_row(&row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_validation_evidence_conn`] row to `shard`'s
/// virtual-id space. Takes `local` by reference (every field it reads is
/// `Copy`, so ownership buys nothing -- `clippy::needless_pass_by_value`).
fn offset_validation_evidence(
    local: &ValidationEvidence,
    shard: &ShardEntry,
) -> Result<ValidationEvidence, StoreError> {
    Ok(ValidationEvidence {
        id: sql_to_evidence_id(offset_i64(
            evidence_id_to_sql(local.id)?,
            shard.evidence_offset,
        )?)?,
        source_span: offset_span_opt(local.source_span, shard.fact_file_offset)?,
        expansion_span: offset_span_opt(local.expansion_span, shard.fact_file_offset)?,
        build_context: local.build_context,
    })
}

/// Physical, shard-local read of `relations` -- see [`shard_symbols_conn`]'s
/// doc comment.
fn shard_relations_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<RelationFact>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.subject_id + :soff, r.kind, r.object_id + :soff, :bc, r.evidence_id + :eoff \
         FROM relations r WHERE r.shard_id = :shard \
         ORDER BY r.subject_id, r.kind, r.object_id",
    )?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":soff": 0i64,
            ":eoff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_relation_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(relation_from_row(row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_relations_conn`] row to `shard`'s virtual-id space.
fn offset_relation_fact(
    local: RelationFact,
    shard: &ShardEntry,
) -> Result<RelationFact, StoreError> {
    Ok(RelationFact {
        subject: sql_to_symbol_id(offset_i64(
            symbol_id_to_sql(local.subject),
            shard.symbol_offset,
        )?)?,
        object: sql_to_symbol_id(offset_i64(
            symbol_id_to_sql(local.object),
            shard.symbol_offset,
        )?)?,
        evidence: sql_to_evidence_id(offset_i64(
            evidence_id_to_sql(local.evidence)?,
            shard.evidence_offset,
        )?)?,
        ..local
    })
}

/// Physical, shard-local read of `call_sites` -- see [`shard_symbols_conn`]'s
/// doc comment.
fn shard_call_sites_conn(
    conn: &Connection,
    shard_id: i64,
    build_context: BuildContextId,
) -> Result<Vec<CallSiteFact>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {CALL_SITE_COLUMNS} FROM call_sites cs WHERE cs.shard_id = :shard ORDER BY cs.id"
    ))?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":csoff": 0i64,
            ":soff": 0i64,
            ":foff": 0i64,
            ":toff": 0i64,
            ":eoff": 0i64,
            ":bc": build_context_id_to_sql(build_context),
        },
        read_call_site_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(call_site_from_row(row?)?);
    }
    Ok(out)
}

/// Translates a [`shard_call_sites_conn`] row to `shard`'s virtual-id space:
/// `id` (call-site family), `caller`/`declared_target` (symbol family),
/// `span`'s file (fact-file family), `receiver_type` (fact-type family), and
/// `evidence` (evidence family). `resolution` carries no id of its own
/// (`Resolution`/`CandidateCompleteness`/`ResolutionFailure` are pure enums).
fn offset_call_site_fact(
    local: CallSiteFact,
    shard: &ShardEntry,
) -> Result<CallSiteFact, StoreError> {
    let declared_target = local
        .declared_target
        .map(|id| -> Result<SymbolId, StoreError> {
            sql_to_symbol_id(offset_i64(symbol_id_to_sql(id), shard.symbol_offset)?)
        })
        .transpose()?;
    let receiver_type = local
        .receiver_type
        .map(|id| -> Result<TypeId, StoreError> {
            sql_to_type_id(offset_i64(i64::from(id.0), shard.fact_type_offset)?)
        })
        .transpose()?;
    Ok(CallSiteFact {
        id: sql_to_call_site_id(offset_i64(
            call_site_id_to_sql(local.id),
            shard.call_site_offset,
        )?)?,
        caller: sql_to_symbol_id(offset_i64(
            symbol_id_to_sql(local.caller),
            shard.symbol_offset,
        )?)?,
        span: offset_span(local.span, shard.fact_file_offset)?,
        declared_target,
        receiver_type,
        evidence: sql_to_evidence_id(offset_i64(
            evidence_id_to_sql(local.evidence)?,
            shard.evidence_offset,
        )?)?,
        ..local
    })
}

/// Physical, shard-local read of `call_targets` -- see
/// [`shard_symbols_conn`]'s doc comment. Unlike every reader above,
/// [`CallTargetFact`] carries no `build_context` field, so this query binds
/// no `:bc` at all.
fn shard_call_targets_conn(
    conn: &Connection,
    shard_id: i64,
) -> Result<Vec<CallTargetFact>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT ct.call_site_id + :csoff, ct.target_id + :soff, \
                ct.modality, ct.evidence_id + :eoff \
         FROM call_targets ct WHERE ct.shard_id = :shard \
         ORDER BY ct.call_site_id, ct.target_id",
    )?;
    let rows = stmt.query_map(
        named_params! {
            ":shard": shard_id,
            ":csoff": 0i64,
            ":soff": 0i64,
            ":eoff": 0i64,
        },
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (call_site_id, target_id, modality, evidence_id) = row?;
        out.push(CallTargetFact {
            call_site: sql_to_call_site_id(call_site_id)?,
            target: sql_to_symbol_id(target_id)?,
            modality: enum_from_text(&modality)?,
            evidence: sql_to_evidence_id(evidence_id)?,
        });
    }
    Ok(out)
}

/// Translates a [`shard_call_targets_conn`] row to `shard`'s virtual-id
/// space.
fn offset_call_target_fact(
    local: CallTargetFact,
    shard: &ShardEntry,
) -> Result<CallTargetFact, StoreError> {
    Ok(CallTargetFact {
        call_site: sql_to_call_site_id(offset_i64(
            call_site_id_to_sql(local.call_site),
            shard.call_site_offset,
        )?)?,
        target: sql_to_symbol_id(offset_i64(
            symbol_id_to_sql(local.target),
            shard.symbol_offset,
        )?)?,
        evidence: sql_to_evidence_id(offset_i64(
            evidence_id_to_sql(local.evidence)?,
            shard.evidence_offset,
        )?)?,
        ..local
    })
}

/// Physical, shard-local read of [`Store::normalization_symbols`]'s compact
/// per-symbol projection -- see [`shard_symbols_conn`]'s doc comment.
/// `authorities` is the same small lookup map [`authority_lookup_map`]
/// builds, threaded in rather than rebuilt per shard.
fn shard_normalization_symbols_conn(
    conn: &Connection,
    shard_id: i64,
    authorities: &HashMap<i64, SemanticAuthority>,
) -> Result<Vec<NormalizationSymbol>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.id + :soff, s.stable_key_id, e.semantic_authority_id, \
                s.def_file_id IS NOT NULL \
         FROM symbols s \
         CROSS JOIN evidence e ON e.shard_id = s.shard_id AND e.id = s.evidence_id \
         WHERE s.shard_id = :shard ORDER BY s.id",
    )?;
    let rows = stmt.query_map(named_params! { ":shard": shard_id, ":soff": 0i64 }, |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, stable_key_id, authority_id, has_definition) = row?;
        let authority = authorities.get(&authority_id).copied().ok_or_else(|| {
            StoreError::Corruption(format!(
                "evidence semantic_authority_id {authority_id} has no interned text"
            ))
        })?;
        out.push(NormalizationSymbol {
            id: sql_to_symbol_id(id)?,
            stable_key_id: i64_to_u32(stable_key_id)?,
            authority,
            has_definition,
        });
    }
    Ok(out)
}

/// Translates a [`shard_normalization_symbols_conn`] row to `shard`'s
/// virtual-id space: only `id` (symbol family) needs it, since
/// `stable_key_id` already names a global, snapshot-independent
/// `stable_keys` row.
fn offset_normalization_symbol(
    local: NormalizationSymbol,
    shard: &ShardEntry,
) -> Result<NormalizationSymbol, StoreError> {
    Ok(NormalizationSymbol {
        id: sql_to_symbol_id(offset_i64(symbol_id_to_sql(local.id), shard.symbol_offset)?)?,
        ..local
    })
}

/// Physical, shard-local read of `(id, stable_key_id)` pairs -- the raw
/// per-symbol projection `norm.rs`'s [`Store::all_norm_symbol_map`] derives
/// its output from. `pub(crate)` so `norm.rs` can call it directly while
/// already holding this crate's connection lock (mirroring how it already
/// imports [`snapshot_shard_entries`] for the same reason).
pub(crate) fn shard_symbol_stable_keys_conn(
    conn: &Connection,
    shard_id: i64,
) -> Result<Vec<(i64, i64)>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, stable_key_id FROM symbols WHERE shard_id = :shard ORDER BY id",
    )?;
    let rows = stmt.query_map(named_params! { ":shard": shard_id }, |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Reads one `(shard_id, build_context_id, symbol_offset, evidence_offset,
/// call_site_offset, fact_file_offset, fact_type_offset)` row into a
/// [`ShardEntry`], in that column order -- shared by [`locate_symbol`] and
/// [`locate_call_site`].
fn read_shard_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<ShardEntry> {
    Ok(ShardEntry {
        shard_id: row.get(0)?,
        build_context_id: row.get(1)?,
        symbol_offset: row.get(2)?,
        evidence_offset: row.get(3)?,
        call_site_offset: row.get(4)?,
        fact_file_offset: row.get(5)?,
        fact_type_offset: row.get(6)?,
    })
}

impl Store {
    /// Number of `fact_files` rows `snapshot`'s registrations reference,
    /// counted per REGISTRATION (a shard shared by N contexts contributes
    /// its rows N times) -- the same multiplicity [`Store::fact_counts`]
    /// reports, computed by actually counting the rows instead of summing
    /// the stored per-shard counts.
    ///
    /// Exists so `codekb-validate` can cross-check the two against each
    /// other (a shard whose stored `fact_file_count` disagrees with its
    /// actual rows is a corruption it must catch) WITHOUT materializing
    /// every row: [`Store::fact_files`] builds one `FileFact` with an owned
    /// path per registered row -- 4,784,595 of them on the Linux kernel --
    /// and validation only ever took its `.len()` (plan/codekb.md item 53).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::Sqlite`] on database failure.
    pub fn fact_file_row_count(&self, snapshot: SnapshotId) -> Result<usize, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        count_shard_scoped(&guard, "fact_files", snapshot_id_to_sql(snapshot)?)
    }

    /// Every PHYSICAL `fact_files` row `snapshot` references, as
    /// `(relative_path, registration multiplicity)` -- each distinct
    /// shard's rows once, paired with how many of the snapshot's
    /// registrations include that shard.
    ///
    /// The registration-expanded form ([`Store::fact_files`]) materializes
    /// one owned `FileFact` per registered row; a caller that only needs
    /// per-path COUNTS (`codekb-normalize`'s file reconciliation) gets the
    /// same totals from this at physical-row cost -- 1,205,610 rows instead
    /// of 4,784,595 on the Linux kernel (plan/codekb.md item 53).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SnapshotNotFound`] if `snapshot` does not
    /// exist, or [`StoreError::Sqlite`] on database failure.
    pub fn all_shard_fact_files(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(String, usize)>, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        let snapshot_sql = snapshot_id_to_sql(snapshot)?;
        let mut stmt = guard.prepare(
            "SELECT f.relative_path, COUNT(*) \
             FROM fact_files f \
             JOIN registration_list_entries e ON e.shard_id = f.shard_id \
             JOIN snapshot_registrations sr ON sr.list_id = e.list_id \
             WHERE sr.snapshot_id = ?1 \
             GROUP BY f.shard_id, f.id, f.relative_path",
        )?;
        let rows = stmt.query_map(params![snapshot_sql], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (path, count) = row?;
            out.push((path, usize_from_i64(count)?));
        }
        Ok(out)
    }

    /// [`Store::fact_file_row_count`]'s `fact_types` twin.
    ///
    /// # Errors
    ///
    /// See [`Store::fact_file_row_count`].
    pub fn fact_type_row_count(&self, snapshot: SnapshotId) -> Result<usize, StoreError> {
        let guard = self.lock()?;
        snapshot_state_conn(&guard, snapshot)?;
        count_shard_scoped(&guard, "fact_types", snapshot_id_to_sql(snapshot)?)
    }
}

fn count_shard_scoped(
    conn: &Connection,
    table: &'static str,
    snapshot_sql: i64,
) -> Result<usize, StoreError> {
    // `table` is always one of this module's own hardcoded fact-table names
    // (never caller-supplied), so building the statement text with `format!`
    // carries no injection risk; `rusqlite` has no bind-parameter syntax for
    // table identifiers.
    let sql = format!(
        "SELECT COUNT(*) FROM {table} f \
         JOIN registration_list_entries e ON e.shard_id = f.shard_id \
         JOIN snapshot_registrations sr ON sr.list_id = e.list_id \
         WHERE sr.snapshot_id = ?1"
    );
    let count: i64 = conn.query_row(&sql, params![snapshot_sql], |row| row.get(0))?;
    usize_from_i64(count)
}

/// Runs `result` and maps a primary-key (or other uniqueness) constraint
/// violation to [`StoreError::DuplicateFact`] naming `table`; any other
/// `rusqlite` error is passed through unchanged.
pub(crate) fn map_duplicate(
    result: rusqlite::Result<usize>,
    table: &'static str,
    snapshot: SnapshotId,
) -> Result<(), StoreError> {
    match result {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(StoreError::DuplicateFact { table, snapshot })
        }
        Err(other) => Err(StoreError::Sqlite(other)),
    }
}

// ---------------------------------------------------------------------
// Splitting an ingested batch into shards
// ---------------------------------------------------------------------

/// One build context's slice of an ingested [`FactBatch`]: every symbol,
/// relation, call site, and evidence record that names it as `build_context`
/// (see [`group_by_build_context`]).
#[derive(Default)]
struct RawGroup<'a> {
    symbols: Vec<&'a SymbolFact>,
    relations: Vec<&'a RelationFact>,
    call_sites: Vec<&'a CallSiteFact>,
    evidence: Vec<&'a Evidence>,
}

/// Partitions `batch`'s symbols/relations/call-sites/evidence by the build
/// context each one names, in ascending [`BuildContextId`] order (a
/// [`BTreeMap`] iterates its keys in order): since every build context is
/// interned with a dense, ascending id ([`Store::intern_build_context`]),
/// this is simply "declaration order" for the common case where a batch
/// spans at most a couple of contexts, and it is what fixes the order every
/// resulting shard is registered in for one [`Store::ingest_batch`]/
/// [`Store::ingest_session`] call (see [`Store::ingest`]'s doc comment).
fn group_by_build_context(batch: &FactBatch) -> BTreeMap<BuildContextId, RawGroup<'_>> {
    let mut groups: BTreeMap<BuildContextId, RawGroup<'_>> = BTreeMap::new();
    for symbol in &batch.symbols {
        groups
            .entry(symbol.build_context)
            .or_default()
            .symbols
            .push(symbol);
    }
    for relation in &batch.relations {
        groups
            .entry(relation.build_context)
            .or_default()
            .relations
            .push(relation);
    }
    for call_site in &batch.call_sites {
        groups
            .entry(call_site.build_context)
            .or_default()
            .call_sites
            .push(call_site);
    }
    for evidence in &batch.evidence {
        groups
            .entry(evidence.build_context)
            .or_default()
            .evidence
            .push(evidence);
    }
    groups
}

/// One shard's worth of a [`FactBatch`], ready to validate and write: the
/// build context it belongs to, its own slice of every fact family (still
/// carrying shard-local ids exactly as given in the source batch), and the
/// `fact_files`/`fact_types` rows it owns together with the raw-id -> local-id
/// map used to translate every reference to them (see [`prepare_shards`]).
struct PreparedShard<'a> {
    build_context: BuildContextId,
    symbols: Vec<&'a SymbolFact>,
    relations: Vec<&'a RelationFact>,
    call_sites: Vec<&'a CallSiteFact>,
    evidence: Vec<&'a Evidence>,
    call_targets: Vec<&'a CallTargetFact>,
    files: Vec<(u32, &'a FileFact)>,
    file_map: HashMap<u32, u32>,
    types: Vec<(u32, &'a TypeFact)>,
    type_map: HashMap<u32, u32>,
}

/// Splits `batch` into one [`PreparedShard`] per build context it names (see
/// [`group_by_build_context`]), resolving each shard's own `fact_files`/
/// `fact_types` slice and attributing every call target to the shard whose
/// call sites it belongs to.
///
/// The common, single-build-context case (every real extractor session)
/// takes `batch.files`/`batch.types` verbatim, in full, exactly as
/// [`Store::ingest_batch`] always has -- no membership derivation needed
/// when there is only one shard for them to belong to. Only when `batch`
/// spans more than one build context (a hand-built, multi-context test
/// fixture; see the module docs) is each group's own file/type slice
/// derived from which files and declared types its own facts actually
/// reference, mirroring [`Store::shard_batch`]'s membership rule, and
/// renumbered locally -- one flat `batch.files`/`batch.types` list cannot
/// otherwise be split across build contexts that each restart their own
/// file/type counters at `0`.
///
/// # Errors
///
/// Returns [`StoreError::OutOfRangeReference`] if a symbol/call-site/
/// evidence span or a call site's declared receiver type references a file
/// or declared type not present in `batch.files`/`batch.types`, or if a call
/// target's call site does not belong to any group. Returns
/// [`StoreError::IdOverflow`] if a computed local id does not fit its
/// storage width.
fn prepare_shards<'a>(
    snapshot: SnapshotId,
    batch: &'a FactBatch,
) -> Result<Vec<PreparedShard<'a>>, StoreError> {
    let groups = group_by_build_context(batch);
    let single_group = groups.len() <= 1;

    let mut prepared: Vec<PreparedShard<'a>> = Vec::with_capacity(groups.len());
    for (build_context, group) in &groups {
        let (files, file_map) = if single_group {
            identity_files(&batch.files)
        } else {
            let ids = referenced_file_ids(group);
            resolve_files(&batch.files, &ids, snapshot, *build_context)?
        };
        let (types, type_map) = if single_group {
            identity_types(&batch.types)
        } else {
            let ids = referenced_type_ids(group);
            resolve_types(&batch.types, &ids, snapshot, *build_context)?
        };
        prepared.push(PreparedShard {
            build_context: *build_context,
            symbols: group.symbols.clone(),
            relations: group.relations.clone(),
            call_sites: group.call_sites.clone(),
            evidence: group.evidence.clone(),
            call_targets: Vec::new(),
            files,
            file_map,
            types,
            type_map,
        });
    }

    let call_site_sets: Vec<HashSet<u32>> = prepared
        .iter()
        .map(|shard| shard.call_sites.iter().map(|cs| cs.id.0).collect())
        .collect();
    for call_target in &batch.call_targets {
        let owner = call_site_sets
            .iter()
            .position(|set| set.contains(&call_target.call_site.0));
        let Some(index) = owner else {
            let fallback = prepared
                .first()
                .map_or(BuildContextId(0), |shard| shard.build_context);
            return Err(StoreError::OutOfRangeReference {
                snapshot,
                build_context: fallback,
                family: "call_targets",
                field: "call_site",
            });
        };
        let shard = prepared.get_mut(index).ok_or(StoreError::IdOverflow)?;
        shard.call_targets.push(call_target);
    }

    Ok(prepared)
}

/// A local-id -> raw-id renumbering map, shared by every file/type
/// membership resolution below.
type LocalIdMap = HashMap<u32, u32>;

/// A family's own `(local id, fact)` rows plus the [`LocalIdMap`] that
/// produced them, returned together by [`identity_files`]/[`resolve_files`]
/// (and the `_types` equivalents) since every caller needs both.
type ResolvedFamily<'a, T> = (Vec<(u32, &'a T)>, LocalIdMap);

fn identity_files(files: &[FileFact]) -> ResolvedFamily<'_, FileFact> {
    let owned: Vec<(u32, &FileFact)> = files.iter().map(|file| (file.id.0, file)).collect();
    let map = owned.iter().map(|(id, _)| (*id, *id)).collect();
    (owned, map)
}

fn identity_types(types: &[TypeFact]) -> ResolvedFamily<'_, TypeFact> {
    let owned: Vec<(u32, &TypeFact)> = types.iter().map(|ty| (ty.id.0, ty)).collect();
    let map = owned.iter().map(|(id, _)| (*id, *id)).collect();
    (owned, map)
}

fn referenced_file_ids(group: &RawGroup<'_>) -> BTreeSet<u32> {
    let mut ids = BTreeSet::new();
    for symbol in &group.symbols {
        if let Some(definition) = &symbol.definition {
            ids.insert(definition.file.0);
        }
    }
    for evidence in &group.evidence {
        if let Some(span) = &evidence.source_span {
            ids.insert(span.file.0);
        }
        if let Some(span) = &evidence.expansion_span {
            ids.insert(span.file.0);
        }
    }
    for call_site in &group.call_sites {
        ids.insert(call_site.span.file.0);
    }
    ids
}

fn referenced_type_ids(group: &RawGroup<'_>) -> BTreeSet<u32> {
    let mut ids = BTreeSet::new();
    for call_site in &group.call_sites {
        if let Some(receiver) = call_site.receiver_type {
            ids.insert(receiver.0);
        }
    }
    ids
}

fn resolve_files<'a>(
    files: &'a [FileFact],
    raw_ids: &BTreeSet<u32>,
    snapshot: SnapshotId,
    build_context: BuildContextId,
) -> Result<ResolvedFamily<'a, FileFact>, StoreError> {
    let mut resolved = Vec::with_capacity(raw_ids.len());
    let mut map = HashMap::with_capacity(raw_ids.len());
    for (local, raw) in raw_ids.iter().enumerate() {
        let fact =
            files
                .iter()
                .find(|file| file.id.0 == *raw)
                .ok_or(StoreError::OutOfRangeReference {
                    snapshot,
                    build_context,
                    family: "fact_files",
                    field: "referencing span file",
                })?;
        let local = u32::try_from(local).map_err(|_| StoreError::IdOverflow)?;
        resolved.push((local, fact));
        map.insert(*raw, local);
    }
    Ok((resolved, map))
}

fn resolve_types<'a>(
    types: &'a [TypeFact],
    raw_ids: &BTreeSet<u32>,
    snapshot: SnapshotId,
    build_context: BuildContextId,
) -> Result<ResolvedFamily<'a, TypeFact>, StoreError> {
    let mut resolved = Vec::with_capacity(raw_ids.len());
    let mut map = HashMap::with_capacity(raw_ids.len());
    for (local, raw) in raw_ids.iter().enumerate() {
        let fact =
            types
                .iter()
                .find(|ty| ty.id.0 == *raw)
                .ok_or(StoreError::OutOfRangeReference {
                    snapshot,
                    build_context,
                    family: "fact_types",
                    field: "call_site.receiver_type",
                })?;
        let local = u32::try_from(local).map_err(|_| StoreError::IdOverflow)?;
        resolved.push((local, fact));
        map.insert(*raw, local);
    }
    Ok((resolved, map))
}

fn out_of_range(
    snapshot: SnapshotId,
    build_context: BuildContextId,
    family: &'static str,
    field: &'static str,
) -> StoreError {
    StoreError::OutOfRangeReference {
        snapshot,
        build_context,
        family,
        field,
    }
}

/// Verifies `ids` are exactly `0..len` (dense, `0`-based), returning `len`
/// as a `u32` on success.
///
/// # Errors
///
/// Returns [`StoreError::NonDenseShard`] if not, or [`StoreError::IdOverflow`]
/// if `len` or the maximum id plus one does not fit a `u32`.
fn check_dense_u32(
    ids: impl Iterator<Item = u32>,
    len: usize,
    snapshot: SnapshotId,
    build_context: BuildContextId,
    family: &'static str,
) -> Result<u32, StoreError> {
    let count = u32::try_from(len).map_err(|_| StoreError::IdOverflow)?;
    let Some(max) = ids.max() else {
        return Ok(0);
    };
    let expected = max.checked_add(1).ok_or(StoreError::IdOverflow)?;
    if expected == count {
        Ok(count)
    } else {
        Err(StoreError::NonDenseShard {
            snapshot,
            build_context,
            family,
        })
    }
}

/// Like [`check_dense_u32`], for the one `u64`-id family (evidence).
fn check_dense_u64(
    ids: impl Iterator<Item = u64>,
    len: usize,
    snapshot: SnapshotId,
    build_context: BuildContextId,
    family: &'static str,
) -> Result<u32, StoreError> {
    let count = u32::try_from(len).map_err(|_| StoreError::IdOverflow)?;
    let Some(max) = ids.max() else {
        return Ok(0);
    };
    let expected = max.checked_add(1).ok_or(StoreError::IdOverflow)?;
    if expected == u64::from(count) {
        Ok(count)
    } else {
        Err(StoreError::NonDenseShard {
            snapshot,
            build_context,
            family,
        })
    }
}

/// Validates one [`PreparedShard`] before it is written: every family's ids
/// are dense (`0..count`), and every intra-shard cross-reference resolves
/// within this same shard.
///
/// # Errors
///
/// Returns [`StoreError::NonDenseShard`]/[`StoreError::OutOfRangeReference`]
/// as documented on [`Store::ingest_batch`].
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive pass validating every intra-shard cross-reference the task's \
              acceptance criteria list; splitting further would scatter the single source of \
              truth for what 'in range' means for this shard across several small functions"
)]
fn validate_shard(snapshot: SnapshotId, shard: &PreparedShard<'_>) -> Result<(), StoreError> {
    let build_context = shard.build_context;
    let symbol_count = check_dense_u32(
        shard.symbols.iter().map(|symbol| symbol.id.0),
        shard.symbols.len(),
        snapshot,
        build_context,
        "symbols",
    )?;
    let evidence_count = check_dense_u64(
        shard.evidence.iter().map(|evidence| evidence.id.0),
        shard.evidence.len(),
        snapshot,
        build_context,
        "evidence",
    )?;
    check_dense_u32(
        shard.call_sites.iter().map(|call_site| call_site.id.0),
        shard.call_sites.len(),
        snapshot,
        build_context,
        "call_sites",
    )?;
    check_dense_u32(
        shard.files.iter().map(|(id, _)| *id),
        shard.files.len(),
        snapshot,
        build_context,
        "fact_files",
    )?;
    check_dense_u32(
        shard.types.iter().map(|(id, _)| *id),
        shard.types.len(),
        snapshot,
        build_context,
        "fact_types",
    )?;

    for symbol in &shard.symbols {
        if let Some(definition) = &symbol.definition
            && !shard.file_map.contains_key(&definition.file.0)
        {
            return Err(out_of_range(snapshot, build_context, "symbols", "def_file"));
        }
        if symbol.evidence.0 >= u64::from(evidence_count) {
            return Err(out_of_range(snapshot, build_context, "symbols", "evidence"));
        }
    }
    for relation in &shard.relations {
        if relation.subject.0 >= symbol_count || relation.object.0 >= symbol_count {
            return Err(out_of_range(
                snapshot,
                build_context,
                "relations",
                "subject/object",
            ));
        }
        if relation.evidence.0 >= u64::from(evidence_count) {
            return Err(out_of_range(
                snapshot,
                build_context,
                "relations",
                "evidence",
            ));
        }
    }
    for call_site in &shard.call_sites {
        if call_site.caller.0 >= symbol_count {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_sites",
                "caller",
            ));
        }
        if let Some(target) = call_site.declared_target
            && target.0 >= symbol_count
        {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_sites",
                "declared_target",
            ));
        }
        if call_site.evidence.0 >= u64::from(evidence_count) {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_sites",
                "evidence",
            ));
        }
        if !shard.file_map.contains_key(&call_site.span.file.0) {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_sites",
                "span_file",
            ));
        }
        if let Some(receiver) = call_site.receiver_type
            && !shard.type_map.contains_key(&receiver.0)
        {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_sites",
                "receiver_type",
            ));
        }
    }
    for evidence in &shard.evidence {
        if let Some(span) = &evidence.source_span
            && !shard.file_map.contains_key(&span.file.0)
        {
            return Err(out_of_range(
                snapshot,
                build_context,
                "evidence",
                "source_file",
            ));
        }
        if let Some(span) = &evidence.expansion_span
            && !shard.file_map.contains_key(&span.file.0)
        {
            return Err(out_of_range(
                snapshot,
                build_context,
                "evidence",
                "expansion_file",
            ));
        }
    }
    for call_target in &shard.call_targets {
        if call_target.target.0 >= symbol_count {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_targets",
                "target",
            ));
        }
        if call_target.evidence.0 >= u64::from(evidence_count) {
            return Err(out_of_range(
                snapshot,
                build_context,
                "call_targets",
                "evidence",
            ));
        }
    }
    for (_, ty) in &shard.types {
        if let Some(symbol) = ty.symbol
            && symbol.0 >= symbol_count
        {
            return Err(out_of_range(
                snapshot,
                build_context,
                "fact_types",
                "symbol_id",
            ));
        }
    }

    Ok(())
}

/// Per-fact-family row counts stored in one `shards` row (mirrors the
/// `shards` table's own `symbol_count`/`evidence_count`/`call_site_count`/
/// `fact_file_count`/`fact_type_count` columns). Bundled into one struct so
/// [`insert_shard_row`] -- shared by [`write_shard`]'s freshly-ingested
/// counts and [`crate::reuse::register_empty_shard`]'s all-zero counts --
/// takes one argument for them instead of five positional ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShardCounts {
    pub(crate) symbols: i64,
    pub(crate) evidence: i64,
    pub(crate) call_sites: i64,
    pub(crate) fact_files: i64,
    pub(crate) fact_types: i64,
}

impl ShardCounts {
    /// Every count zero: an extraction that succeeded but produced no facts
    /// in any family (plan/codekb.md's "register empty shards" fix --
    /// [`crate::reuse::register_empty_shard`]'s only caller-visible shape).
    pub(crate) const ZERO: Self = Self {
        symbols: 0,
        evidence: 0,
        call_sites: 0,
        fact_files: 0,
        fact_types: 0,
    };
}

/// Inserts a bare `shards` row -- no fact rows of any family -- for
/// `language`/`identity_hash` with `counts`, and returns the new shard's
/// rowid. The single place the `shards` table's own `INSERT` is written;
/// both [`write_shard`] (whose `counts` come from a just-prepared batch) and
/// [`crate::reuse::register_empty_shard`] (whose `counts` is always
/// [`ShardCounts::ZERO`]) call this instead of duplicating the statement.
pub(crate) fn insert_shard_row(
    tx: &Connection,
    language: &str,
    identity_hash: &str,
    extractor_version: &str,
    protocol_version: Option<u32>,
    counts: &ShardCounts,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO shards (
            language, identity_hash, extractor_version, protocol_version,
            symbol_count, evidence_count, call_site_count, fact_file_count, fact_type_count
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            language,
            identity_hash,
            extractor_version,
            protocol_version,
            counts.symbols,
            counts.evidence,
            counts.call_sites,
            counts.fact_files,
            counts.fact_types,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Writes one already-validated [`PreparedShard`] as a new `shards` row plus
/// its own fact rows, and registers it into `snapshot`
/// ([`register_shard`]).
///
/// `shards.language`/`identity_hash` are derived from `shard.build_context`
/// itself: every normal shard's identity is its own build context's.
fn write_shard(
    tx: &Connection,
    snapshot: SnapshotId,
    shard: &PreparedShard<'_>,
    extractor_version: &str,
    protocol_version: Option<u32>,
    intern: &Mutex<InternCache>,
    pending: &mut InternDelta,
) -> Result<(), StoreError> {
    let (language, identity_hash) = build_context_identity(tx, snapshot, shard.build_context)?;
    write_shard_with_identity(
        tx,
        snapshot,
        shard,
        &language,
        &identity_hash,
        extractor_version,
        protocol_version,
        intern,
        pending,
    )
}

/// Shared by [`write_shard`] (whose `language`/`identity_hash` are derived
/// from `shard.build_context`) and [`Store::ingest_block_shard`] (whose
/// `identity_hash` is a content hash instead, per-header-dedup plan Stage 3,
/// plan/codekb.md item 43): writes one already-validated [`PreparedShard`]
/// as a new `shards` row -- under the given `language`/`identity_hash`,
/// whichever the caller decided them to be -- plus its own fact rows, and
/// registers it into `snapshot` ([`register_shard`]).
#[expect(
    clippy::too_many_arguments,
    reason = "every ingestion entry point (batch, session, block) already threads exactly \
              this argument set through one shard write; a bundling struct would only move the \
              same fields one level out for no clarity gain"
)]
fn write_shard_with_identity(
    tx: &Connection,
    snapshot: SnapshotId,
    shard: &PreparedShard<'_>,
    language: &str,
    identity_hash: &str,
    extractor_version: &str,
    protocol_version: Option<u32>,
    intern: &Mutex<InternCache>,
    pending: &mut InternDelta,
) -> Result<(), StoreError> {
    let symbol_count = i64_from_len(shard.symbols.len())?;
    let evidence_count = i64_from_len(shard.evidence.len())?;
    let call_site_count = i64_from_len(shard.call_sites.len())?;
    let fact_file_count = i64_from_len(shard.files.len())?;
    let fact_type_count = i64_from_len(shard.types.len())?;

    let shard_id = insert_shard_row(
        tx,
        language,
        identity_hash,
        extractor_version,
        protocol_version,
        &ShardCounts {
            symbols: symbol_count,
            evidence: evidence_count,
            call_sites: call_site_count,
            fact_files: fact_file_count,
            fact_types: fact_type_count,
        },
    )?;

    for (local_id, file) in &shard.files {
        insert_fact_file(tx, shard_id, snapshot, *local_id, file)?;
    }
    for (local_id, ty) in &shard.types {
        insert_fact_type(tx, shard_id, snapshot, *local_id, ty)?;
    }

    // Batch-intern every distinct stable key/string this shard references
    // before writing a single `evidence`/`symbols` row, so the row loops
    // below are pure hash-map reads with no database round trip of their own
    // (see `intern_shard_values`'s doc comment).
    intern_shard_values(tx, intern, pending, shard)?;

    for evidence in &shard.evidence {
        insert_evidence(tx, shard_id, snapshot, evidence, &shard.file_map, pending)?;
    }
    for symbol in &shard.symbols {
        insert_symbol(tx, shard_id, snapshot, symbol, &shard.file_map, pending)?;
    }
    for relation in &shard.relations {
        insert_relation(tx, shard_id, snapshot, relation)?;
    }
    for call_site in &shard.call_sites {
        insert_call_site(
            tx,
            shard_id,
            snapshot,
            call_site,
            &shard.file_map,
            &shard.type_map,
        )?;
    }
    for call_target in &shard.call_targets {
        insert_call_target(tx, shard_id, snapshot, call_target)?;
    }

    register_shard(tx, snapshot, shard_id, shard.build_context)
}

/// Prefix marking a `shards.identity_hash` value as a per-header-dedup plan
/// BLOCK shard's own content hash (plan/codekb.md item 43 Stage 3) rather
/// than a build context's identity hash -- every other shard's
/// `identity_hash` (see [`write_shard`]) is a `codekb_build_cxx`/
/// `codekb_build_rust` context identity, which never begins with this
/// prefix (those are themselves `sha256`-derived hex strings of a
/// different, JSON-payload input, but the prefix is what makes the two
/// forms unambiguous regardless).
pub(crate) const BLOCK_IDENTITY_PREFIX: &str = "block:";

/// Marks `content_hash` as a BLOCK shard's `identity_hash` (see
/// [`BLOCK_IDENTITY_PREFIX`]'s doc comment). Consulted by
/// [`Store::ingest_block_shard`] (writes it), [`Store::register_existing_block`]
/// (looks it up), and [`Store::known_block_hashes`] (bulk-loads every one,
/// stripping the prefix back off).
pub(crate) fn block_identity_hash(content_hash: &str) -> String {
    format!("{BLOCK_IDENTITY_PREFIX}{content_hash}")
}

impl Store {
    /// Ingests `batch` as a brand-new, content-addressed BLOCK shard
    /// (per-header-dedup plan Stage 3, plan/codekb.md item 43): unlike
    /// [`Store::ingest_session`], the resulting `shards` row's
    /// `identity_hash` is this crate's private `block_identity_hash(content_hash)`
    /// marker rather than `build_context`'s own identity hash, so a later
    /// build context that
    /// references the exact same header content can find and share this
    /// same row via [`Store::register_existing_block`] instead of writing a
    /// second copy.
    ///
    /// `batch` must name exactly one build context across every fact it
    /// carries: a BLOCK group's batch is always scoped to the one
    /// translation unit extracting it for the first time
    /// (`codekb-cli`'s `ingest_cxx_extraction`). An empty batch (a block
    /// anchor with no facts in any family) still registers a bare shard row
    /// under `build_context`, so its hash is recognized on a later
    /// encounter -- mirroring [`Store::register_empty_shard`]'s reasoning.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FrozenSnapshot`] if `snapshot` is not in a
    /// mutable state, [`StoreError::MultiContextBlock`] if `batch` names
    /// more than one build context, [`StoreError::NonDenseShard`]/
    /// [`StoreError::OutOfRangeReference`]/[`StoreError::DuplicateFact`]/
    /// [`StoreError::IdOverflow`] exactly as [`Store::ingest_batch`]
    /// documents.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors ingest_session's own (snapshot, batch, extractor_version, \
                  protocol_version) plus the two identifiers a BLOCK shard additionally needs \
                  (build_context to register under, content_hash/language to mark its identity \
                  with); a bundling struct would only move the same fields one level out for no \
                  clarity gain"
    )]
    pub fn ingest_block_shard(
        &self,
        snapshot: SnapshotId,
        build_context: BuildContextId,
        batch: &FactBatch,
        content_hash: &str,
        extractor_version: &str,
        protocol_version: Option<u32>,
        language: Language,
    ) -> Result<IngestStats, StoreError> {
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        ensure_mutable(&tx, snapshot)?;

        let shards = prepare_shards(snapshot, batch)?;
        if shards.len() > 1 {
            return Err(StoreError::MultiContextBlock {
                snapshot,
                build_context,
            });
        }
        let marker = block_identity_hash(content_hash);
        let mut pending = InternDelta::default();
        if let Some(shard) = shards.first() {
            // `prepare_shards` derives `shard.build_context` from the
            // batch's own facts; it must be exactly the context the caller
            // intended this block for -- a mismatch means the batch was
            // misattributed before it ever reached this method, which is the
            // same malformed-extractor-output class
            // `StoreError::MultiContextBlock` is for.
            if shard.build_context != build_context {
                return Err(StoreError::MultiContextBlock {
                    snapshot,
                    build_context,
                });
            }
            validate_shard(snapshot, shard)?;
            write_shard_with_identity(
                &tx,
                snapshot,
                shard,
                language_to_text(language),
                &marker,
                extractor_version,
                protocol_version,
                &self.intern,
                &mut pending,
            )?;
        } else {
            let shard_id = insert_shard_row(
                &tx,
                language_to_text(language),
                &marker,
                extractor_version,
                protocol_version,
                &ShardCounts::ZERO,
            )?;
            register_shard(&tx, snapshot, shard_id, build_context)?;
        }
        tx.commit()?;

        {
            let mut cache = lock_intern_cache(&self.intern);
            cache.stable_keys.extend(pending.stable_keys);
            cache.strings.extend(pending.strings);
        }

        Ok(IngestStats {
            files: batch.files.len(),
            types: batch.types.len(),
            symbols: batch.symbols.len(),
            relations: batch.relations.len(),
            call_sites: batch.call_sites.len(),
            call_targets: batch.call_targets.len(),
            evidence: batch.evidence.len(),
        })
    }
}

fn i64_from_len(len: usize) -> Result<i64, StoreError> {
    i64::try_from(len).map_err(|_| StoreError::IdOverflow)
}

fn usize_from_i64(value: i64) -> Result<usize, StoreError> {
    usize::try_from(value).map_err(|_| StoreError::IdOverflow)
}

/// Looks up `build_context`'s `(language, identity_hash)` from `snapshot`'s
/// already-interned `build_contexts` table ([`Store::intern_build_context`]
/// runs before any batch naming that context is ever ingested).
fn build_context_identity(
    tx: &Connection,
    snapshot: SnapshotId,
    build_context: BuildContextId,
) -> Result<(String, String), StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let bc_sql = build_context_id_to_sql(build_context);
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT language, identity_hash FROM build_contexts WHERE snapshot_id = ?1 AND id = ?2",
            params![snapshot_sql, bc_sql],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.ok_or(StoreError::BuildContextNotFound {
        snapshot,
        build_context,
    })
}

fn insert_fact_file(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    local_id: u32,
    file: &FileFact,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO fact_files (shard_id, id, relative_path) VALUES (?1, ?2, ?3)",
    )?;
    map_duplicate(
        stmt.execute(params![shard_id, local_id, file.relative_path]),
        "fact_files",
        snapshot,
    )
}

fn insert_fact_type(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    local_id: u32,
    ty: &TypeFact,
) -> Result<(), StoreError> {
    // `symbol_id` is stored verbatim (symbols are never renumbered within a
    // shard); its in-range validation already ran in `validate_shard`.
    let symbol_sql = ty.symbol.map(|symbol| i64::from(symbol.0));
    let mut stmt = tx.prepare_cached(
        "INSERT INTO fact_types (shard_id, id, name, symbol_id) VALUES (?1, ?2, ?3, ?4)",
    )?;
    map_duplicate(
        stmt.execute(params![shard_id, local_id, ty.name, symbol_sql]),
        "fact_types",
        snapshot,
    )
}

fn insert_evidence(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    evidence: &Evidence,
    file_map: &HashMap<u32, u32>,
    pending: &InternDelta,
) -> Result<(), StoreError> {
    let id = evidence_id_to_sql(evidence.id)?;
    let source = span_to_sql_opt(evidence.source_span.as_ref(), file_map);
    let expansion = span_to_sql_opt(evidence.expansion_span.as_ref(), file_map);
    let origin_id = interned_string(pending, &enum_to_text(&evidence.origin)?)?;
    let extractor_version_id = interned_string(pending, &evidence.extractor_version)?;
    let semantic_authority_id =
        interned_string(pending, &enum_to_text(&evidence.semantic_authority)?)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO evidence (
            shard_id, id,
            source_file_id, source_start_line, source_start_col, source_end_line, source_end_col,
            expansion_file_id, expansion_start_line, expansion_start_col, expansion_end_line, expansion_end_col,
            origin_id, extractor_version_id, semantic_authority_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )?;
    map_duplicate(
        stmt.execute(params![
            shard_id,
            id,
            source.0,
            source.1,
            source.2,
            source.3,
            source.4,
            expansion.0,
            expansion.1,
            expansion.2,
            expansion.3,
            expansion.4,
            origin_id,
            extractor_version_id,
            semantic_authority_id,
        ]),
        "evidence",
        snapshot,
    )
}

fn insert_symbol(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    symbol: &SymbolFact,
    file_map: &HashMap<u32, u32>,
    pending: &InternDelta,
) -> Result<(), StoreError> {
    let id = i64::from(symbol.id.0);
    let stable_key_id = interned_stable_key(pending, &stable_key_tuple(&symbol.stable_key)?)?;
    let language = language_to_text(symbol.language);
    let kind = enum_to_text(&symbol.kind)?;
    let display_name_id = interned_string(pending, &symbol.display_name)?;
    let qualified_name_id = interned_string(pending, &symbol.qualified_name)?;
    let definition = span_to_sql_opt(symbol.definition.as_ref(), file_map);
    let visibility = enum_to_text(&symbol.visibility)?;
    let evidence_sql = evidence_id_to_sql(symbol.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO symbols (
            shard_id, id, stable_key_id,
            language, kind, display_name_id, qualified_name_id,
            def_file_id, def_start_line, def_start_col, def_end_line, def_end_col,
            visibility, evidence_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?;
    map_duplicate(
        stmt.execute(params![
            shard_id,
            id,
            stable_key_id,
            language,
            kind,
            display_name_id,
            qualified_name_id,
            definition.0,
            definition.1,
            definition.2,
            definition.3,
            definition.4,
            visibility,
            evidence_sql,
        ]),
        "symbols",
        snapshot,
    )
}

fn insert_relation(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    relation: &RelationFact,
) -> Result<(), StoreError> {
    let subject = i64::from(relation.subject.0);
    let kind = enum_to_text(&relation.kind)?;
    let object = i64::from(relation.object.0);
    let evidence_sql = evidence_id_to_sql(relation.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO relations (shard_id, subject_id, kind, object_id, evidence_id) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    map_duplicate(
        stmt.execute(params![shard_id, subject, kind, object, evidence_sql]),
        "relations",
        snapshot,
    )
}

fn insert_call_site(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    call_site: &CallSiteFact,
    file_map: &HashMap<u32, u32>,
    type_map: &HashMap<u32, u32>,
) -> Result<(), StoreError> {
    let id = i64::from(call_site.id.0);
    let caller = i64::from(call_site.caller.0);
    let span = span_to_sql(&call_site.span, file_map);
    let dispatch = enum_to_text(&call_site.dispatch)?;
    let declared_target = call_site.declared_target.map(|target| i64::from(target.0));
    let receiver_type = call_site
        .receiver_type
        .map(|ty| local_id(type_map, ty.0))
        .transpose()?;
    let (resolution_state, completeness, failure) = resolution_to_sql(&call_site.resolution)?;
    let evidence_sql = evidence_id_to_sql(call_site.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO call_sites (
            shard_id, id, caller_id,
            span_file_id, span_start_line, span_start_col, span_end_line, span_end_col,
            dispatch, declared_target_id, receiver_type_id,
            resolution_state, completeness, failure,
            evidence_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )?;
    map_duplicate(
        stmt.execute(params![
            shard_id,
            id,
            caller,
            span.0,
            span.1,
            span.2,
            span.3,
            span.4,
            dispatch,
            declared_target,
            receiver_type,
            resolution_state,
            completeness,
            failure,
            evidence_sql,
        ]),
        "call_sites",
        snapshot,
    )
}

fn insert_call_target(
    tx: &Connection,
    shard_id: i64,
    snapshot: SnapshotId,
    call_target: &CallTargetFact,
) -> Result<(), StoreError> {
    let call_site = i64::from(call_target.call_site.0);
    let target = i64::from(call_target.target.0);
    let modality = enum_to_text(&call_target.modality)?;
    let evidence_sql = evidence_id_to_sql(call_target.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO call_targets (shard_id, call_site_id, target_id, modality, evidence_id) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    map_duplicate(
        stmt.execute(params![shard_id, call_site, target, modality, evidence_sql]),
        "call_targets",
        snapshot,
    )
}

/// Looks up `raw` in `map`, converting to `i64` for binding.
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`] if `raw` is not a key of `map` --
/// `validate_shard` already proved every reference this is called for is a
/// key, so this is only reachable if that invariant is violated, in which
/// case a typed internal-invariant error is still preferable to a panic.
fn local_id(map: &HashMap<u32, u32>, raw: u32) -> Result<i64, StoreError> {
    map.get(&raw)
        .map(|local| i64::from(*local))
        .ok_or(StoreError::IdOverflow)
}

/// Encodes `Resolution` as `(resolution_state, completeness, failure)`.
fn resolution_to_sql(
    resolution: &Resolution,
) -> Result<(&'static str, Option<String>, Option<String>), StoreError> {
    match resolution {
        Resolution::Exact => Ok(("exact", None, None)),
        Resolution::CandidateSet(completeness) => {
            Ok(("candidate_set", Some(enum_to_text(completeness)?), None))
        }
        Resolution::Unresolved(failure) => {
            let encoded = serde_json::to_string(failure).map_err(|source| {
                StoreError::Corruption(format!("failed to encode resolution failure: {source}"))
            })?;
            Ok(("unresolved", None, Some(encoded)))
        }
    }
}

/// Reconstructs `Resolution` from `(resolution_state, completeness, failure)`,
/// rejecting any combination that is not one of the three representable
/// shapes (for example `candidate_set` with a `NULL` completeness) as
/// [`StoreError::Corruption`].
fn resolution_from_sql(
    state: &str,
    completeness: Option<String>,
    failure: Option<String>,
) -> Result<Resolution, StoreError> {
    match state {
        "exact" => {
            if completeness.is_some() || failure.is_some() {
                return Err(StoreError::Corruption(
                    "exact resolution must not carry a completeness or failure".to_owned(),
                ));
            }
            Ok(Resolution::Exact)
        }
        "candidate_set" => {
            if failure.is_some() {
                return Err(StoreError::Corruption(
                    "candidate_set resolution must not carry a failure".to_owned(),
                ));
            }
            let completeness = completeness.ok_or_else(|| {
                StoreError::Corruption("candidate_set resolution missing completeness".to_owned())
            })?;
            Ok(Resolution::CandidateSet(enum_from_text(&completeness)?))
        }
        "unresolved" => {
            if completeness.is_some() {
                return Err(StoreError::Corruption(
                    "unresolved resolution must not carry a completeness".to_owned(),
                ));
            }
            let failure = failure.ok_or_else(|| {
                StoreError::Corruption("unresolved resolution missing failure".to_owned())
            })?;
            let failure: ResolutionFailure = serde_json::from_str(&failure).map_err(|source| {
                StoreError::Corruption(format!("invalid resolution failure encoding: {source}"))
            })?;
            Ok(Resolution::Unresolved(failure))
        }
        other => Err(StoreError::Corruption(format!(
            "unrecognized resolution_state {other:?}"
        ))),
    }
}

/// Raw columns of one `symbols` row (already translated to virtual ids by
/// the reader's own `SELECT`), read before the fallible conversion into a
/// [`SymbolFact`] in [`symbol_from_row`].
pub(crate) struct SymbolRow {
    id: i64,
    stable_schema_version: i64,
    stable_language: String,
    stable_package: String,
    stable_semantic_path: String,
    stable_kind: String,
    stable_fingerprint: String,
    language: String,
    kind: String,
    display_name: String,
    qualified_name: String,
    def_file_id: Option<i64>,
    def_start_line: Option<i64>,
    def_start_col: Option<i64>,
    def_end_line: Option<i64>,
    def_end_col: Option<i64>,
    build_context_id: i64,
    visibility: String,
    evidence_id: i64,
}

pub(crate) fn read_symbol_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolRow> {
    Ok(SymbolRow {
        id: row.get(0)?,
        stable_schema_version: row.get(1)?,
        stable_language: row.get(2)?,
        stable_package: row.get(3)?,
        stable_semantic_path: row.get(4)?,
        stable_kind: row.get(5)?,
        stable_fingerprint: row.get(6)?,
        language: row.get(7)?,
        kind: row.get(8)?,
        display_name: row.get(9)?,
        qualified_name: row.get(10)?,
        def_file_id: row.get(11)?,
        def_start_line: row.get(12)?,
        def_start_col: row.get(13)?,
        def_end_line: row.get(14)?,
        def_end_col: row.get(15)?,
        build_context_id: row.get(16)?,
        visibility: row.get(17)?,
        evidence_id: row.get(18)?,
    })
}

pub(crate) fn symbol_from_row(row: SymbolRow) -> Result<SymbolFact, StoreError> {
    let stable_key = StableSymbolKey {
        schema_version: i64_to_u32(row.stable_schema_version)?,
        language: language_from_text(&row.stable_language)?,
        package_or_crate: row.stable_package,
        semantic_path: row.stable_semantic_path,
        kind: enum_from_text(&row.stable_kind)?,
        signature_fingerprint: u128::from_str_radix(&row.stable_fingerprint, 16).map_err(|_| {
            StoreError::Corruption(format!(
                "invalid stable fingerprint hex: {:?}",
                row.stable_fingerprint
            ))
        })?,
    };
    let definition = sql_to_span_opt(
        row.def_file_id,
        row.def_start_line,
        row.def_start_col,
        row.def_end_line,
        row.def_end_col,
    )?;
    Ok(SymbolFact {
        id: sql_to_symbol_id(row.id)?,
        stable_key,
        language: language_from_text(&row.language)?,
        kind: enum_from_text(&row.kind)?,
        display_name: row.display_name,
        qualified_name: row.qualified_name,
        definition,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        visibility: enum_from_text(&row.visibility)?,
        evidence: sql_to_evidence_id(row.evidence_id)?,
    })
}

/// Raw columns of one [`SessionPlacement`] row (already translated to a
/// virtual id), read before the fallible conversion in
/// [`session_placement_from_row`].
struct SessionPlacementRow {
    id: i64,
    build_context_id: i64,
    visibility: String,
    def_file_id: Option<i64>,
    def_start_line: Option<i64>,
    def_start_col: Option<i64>,
    def_end_line: Option<i64>,
    def_end_col: Option<i64>,
}

fn read_session_placement_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionPlacementRow> {
    Ok(SessionPlacementRow {
        id: row.get(0)?,
        build_context_id: row.get(1)?,
        visibility: row.get(2)?,
        def_file_id: row.get(3)?,
        def_start_line: row.get(4)?,
        def_start_col: row.get(5)?,
        def_end_line: row.get(6)?,
        def_end_col: row.get(7)?,
    })
}

fn session_placement_from_row(row: &SessionPlacementRow) -> Result<SessionPlacement, StoreError> {
    let definition = sql_to_span_opt(
        row.def_file_id,
        row.def_start_line,
        row.def_start_col,
        row.def_end_line,
        row.def_end_col,
    )?;
    Ok(SessionPlacement {
        id: sql_to_symbol_id(row.id)?,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        visibility: enum_from_text(&row.visibility)?,
        definition,
    })
}

/// Raw columns of one [`ValidationSymbol`] row (already translated to a
/// virtual id), read before the fallible conversion in
/// [`validation_symbol_from_row`].
struct ValidationSymbolRow {
    id: i64,
    build_context_id: i64,
    def_file_id: Option<i64>,
    def_start_line: Option<i64>,
    def_start_col: Option<i64>,
    def_end_line: Option<i64>,
    def_end_col: Option<i64>,
    evidence_id: i64,
    language: String,
}

fn read_validation_symbol_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ValidationSymbolRow> {
    Ok(ValidationSymbolRow {
        id: row.get(0)?,
        build_context_id: row.get(1)?,
        def_file_id: row.get(2)?,
        def_start_line: row.get(3)?,
        def_start_col: row.get(4)?,
        def_end_line: row.get(5)?,
        def_end_col: row.get(6)?,
        evidence_id: row.get(7)?,
        language: row.get(8)?,
    })
}

fn validation_symbol_from_row(row: &ValidationSymbolRow) -> Result<ValidationSymbol, StoreError> {
    let definition = sql_to_span_opt(
        row.def_file_id,
        row.def_start_line,
        row.def_start_col,
        row.def_end_line,
        row.def_end_col,
    )?;
    Ok(ValidationSymbol {
        id: sql_to_symbol_id(row.id)?,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        definition,
        evidence: sql_to_evidence_id(row.evidence_id)?,
        language: language_from_text(&row.language)?,
    })
}

/// Raw columns of one `call_sites` row (already translated to virtual ids),
/// read before the fallible conversion into a [`CallSiteFact`] in
/// [`call_site_from_row`].
pub(crate) struct CallSiteRow {
    id: i64,
    caller_id: i64,
    span_file_id: i64,
    span_start_line: i64,
    span_start_col: i64,
    span_end_line: i64,
    span_end_col: i64,
    dispatch: String,
    declared_target_id: Option<i64>,
    receiver_type_id: Option<i64>,
    resolution_state: String,
    completeness: Option<String>,
    failure: Option<String>,
    build_context_id: i64,
    evidence_id: i64,
}

pub(crate) fn read_call_site_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CallSiteRow> {
    Ok(CallSiteRow {
        id: row.get(0)?,
        caller_id: row.get(1)?,
        span_file_id: row.get(2)?,
        span_start_line: row.get(3)?,
        span_start_col: row.get(4)?,
        span_end_line: row.get(5)?,
        span_end_col: row.get(6)?,
        dispatch: row.get(7)?,
        declared_target_id: row.get(8)?,
        receiver_type_id: row.get(9)?,
        resolution_state: row.get(10)?,
        completeness: row.get(11)?,
        failure: row.get(12)?,
        build_context_id: row.get(13)?,
        evidence_id: row.get(14)?,
    })
}

pub(crate) fn call_site_from_row(row: CallSiteRow) -> Result<CallSiteFact, StoreError> {
    let span = SourceSpan {
        file: sql_to_file_id(row.span_file_id)?,
        start_line: i64_to_u32(row.span_start_line)?,
        start_col: i64_to_u32(row.span_start_col)?,
        end_line: i64_to_u32(row.span_end_line)?,
        end_col: i64_to_u32(row.span_end_col)?,
    };
    let declared_target = row.declared_target_id.map(sql_to_symbol_id).transpose()?;
    let receiver_type = row.receiver_type_id.map(sql_to_type_id).transpose()?;
    let resolution = resolution_from_sql(&row.resolution_state, row.completeness, row.failure)?;
    Ok(CallSiteFact {
        id: sql_to_call_site_id(row.id)?,
        caller: sql_to_symbol_id(row.caller_id)?,
        span,
        dispatch: enum_from_text(&row.dispatch)?,
        declared_target,
        receiver_type,
        resolution,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        evidence: sql_to_evidence_id(row.evidence_id)?,
    })
}

/// Raw columns of one `relations` row (already translated to virtual ids),
/// read before the fallible conversion into a [`RelationFact`] in
/// [`relation_from_row`].
pub(crate) type RelationRow = (i64, String, i64, i64, i64);

pub(crate) fn read_relation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RelationRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

pub(crate) fn relation_from_row(row: RelationRow) -> Result<RelationFact, StoreError> {
    let (subject_id, kind, object_id, build_context_id, evidence_id) = row;
    Ok(RelationFact {
        subject: sql_to_symbol_id(subject_id)?,
        kind: enum_from_text(&kind)?,
        object: sql_to_symbol_id(object_id)?,
        build_context: sql_to_build_context_id(build_context_id)?,
        evidence: sql_to_evidence_id(evidence_id)?,
    })
}

/// Raw columns of one `evidence` row (already translated to virtual ids),
/// read before the fallible conversion into an [`Evidence`] record in
/// [`evidence_from_row`].
pub(crate) struct EvidenceRow {
    id: i64,
    source_file_id: Option<i64>,
    source_start_line: Option<i64>,
    source_start_col: Option<i64>,
    source_end_line: Option<i64>,
    source_end_col: Option<i64>,
    expansion_file_id: Option<i64>,
    expansion_start_line: Option<i64>,
    expansion_start_col: Option<i64>,
    expansion_end_line: Option<i64>,
    expansion_end_col: Option<i64>,
    origin: String,
    extractor_version: String,
    build_context_id: i64,
    semantic_authority: String,
}

pub(crate) fn read_evidence_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EvidenceRow> {
    Ok(EvidenceRow {
        id: row.get(0)?,
        source_file_id: row.get(1)?,
        source_start_line: row.get(2)?,
        source_start_col: row.get(3)?,
        source_end_line: row.get(4)?,
        source_end_col: row.get(5)?,
        expansion_file_id: row.get(6)?,
        expansion_start_line: row.get(7)?,
        expansion_start_col: row.get(8)?,
        expansion_end_line: row.get(9)?,
        expansion_end_col: row.get(10)?,
        origin: row.get(11)?,
        extractor_version: row.get(12)?,
        build_context_id: row.get(13)?,
        semantic_authority: row.get(14)?,
    })
}

pub(crate) fn evidence_from_row(row: EvidenceRow) -> Result<Evidence, StoreError> {
    let source_span = sql_to_span_opt(
        row.source_file_id,
        row.source_start_line,
        row.source_start_col,
        row.source_end_line,
        row.source_end_col,
    )?;
    let expansion_span = sql_to_span_opt(
        row.expansion_file_id,
        row.expansion_start_line,
        row.expansion_start_col,
        row.expansion_end_line,
        row.expansion_end_col,
    )?;
    Ok(Evidence {
        id: sql_to_evidence_id(row.id)?,
        source_span,
        expansion_span,
        origin: enum_from_text(&row.origin)?,
        extractor_version: row.extractor_version,
        build_context: sql_to_build_context_id(row.build_context_id)?,
        semantic_authority: enum_from_text(&row.semantic_authority)?,
    })
}

/// Raw columns of one [`ValidationEvidence`] row (already translated to a
/// virtual id), read before the fallible conversion in
/// [`validation_evidence_from_row`]. Unlike [`EvidenceRow`], carries no
/// `origin`/`extractor_version`/`semantic_authority` columns at all -- see
/// [`ValidationEvidence`]'s doc comment for why [`Store::validation_evidence`]
/// never joins into `strings` to fetch them.
struct ValidationEvidenceRow {
    id: i64,
    source_file_id: Option<i64>,
    source_start_line: Option<i64>,
    source_start_col: Option<i64>,
    source_end_line: Option<i64>,
    source_end_col: Option<i64>,
    expansion_file_id: Option<i64>,
    expansion_start_line: Option<i64>,
    expansion_start_col: Option<i64>,
    expansion_end_line: Option<i64>,
    expansion_end_col: Option<i64>,
    build_context_id: i64,
}

fn read_validation_evidence_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ValidationEvidenceRow> {
    Ok(ValidationEvidenceRow {
        id: row.get(0)?,
        source_file_id: row.get(1)?,
        source_start_line: row.get(2)?,
        source_start_col: row.get(3)?,
        source_end_line: row.get(4)?,
        source_end_col: row.get(5)?,
        expansion_file_id: row.get(6)?,
        expansion_start_line: row.get(7)?,
        expansion_start_col: row.get(8)?,
        expansion_end_line: row.get(9)?,
        expansion_end_col: row.get(10)?,
        build_context_id: row.get(11)?,
    })
}

fn validation_evidence_from_row(
    row: &ValidationEvidenceRow,
) -> Result<ValidationEvidence, StoreError> {
    let source_span = sql_to_span_opt(
        row.source_file_id,
        row.source_start_line,
        row.source_start_col,
        row.source_end_line,
        row.source_end_col,
    )?;
    let expansion_span = sql_to_span_opt(
        row.expansion_file_id,
        row.expansion_start_line,
        row.expansion_start_col,
        row.expansion_end_line,
        row.expansion_end_col,
    )?;
    Ok(ValidationEvidence {
        id: sql_to_evidence_id(row.id)?,
        source_span,
        expansion_span,
        build_context: sql_to_build_context_id(row.build_context_id)?,
    })
}

/// Columns of a nullable `SourceSpan` group: `(file, start_line, start_col,
/// end_line, end_col)`, all `Some` or all `None` together.
type NullableSpanCols = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Encodes a `SourceSpan` group as `(file, start_line, start_col, end_line,
/// end_col)` in `i64`, translating `span.file` through `file_map`, or
/// all-`None` when there is no span.
///
/// `file_map` is expected to already contain `span.file` (the caller
/// validated every span's file reference before writing anything); a
/// missing entry here would be an internal invariant violation, not
/// something caused by untrusted input, so it is treated the same way
/// [`local_id`] does.
fn span_to_sql_opt(span: Option<&SourceSpan>, file_map: &HashMap<u32, u32>) -> NullableSpanCols {
    match span {
        Some(span) => {
            let (file, start_line, start_col, end_line, end_col) = span_to_sql(span, file_map);
            (
                Some(file),
                Some(start_line),
                Some(start_col),
                Some(end_line),
                Some(end_col),
            )
        }
        None => (None, None, None, None, None),
    }
}

fn span_to_sql(span: &SourceSpan, file_map: &HashMap<u32, u32>) -> (i64, i64, i64, i64, i64) {
    let file = file_map.get(&span.file.0).copied().unwrap_or(span.file.0);
    (
        i64::from(file),
        i64::from(span.start_line),
        i64::from(span.start_col),
        i64::from(span.end_line),
        i64::from(span.end_col),
    )
}

/// Reconstructs an optional `SourceSpan` from a nullable column group.
///
/// The five columns must be either all `NULL` (no span) or all populated (a
/// span); any other combination is [`StoreError::Corruption`].
fn sql_to_span_opt(
    file: Option<i64>,
    start_line: Option<i64>,
    start_col: Option<i64>,
    end_line: Option<i64>,
    end_col: Option<i64>,
) -> Result<Option<SourceSpan>, StoreError> {
    match (file, start_line, start_col, end_line, end_col) {
        (None, None, None, None, None) => Ok(None),
        (Some(file), Some(start_line), Some(start_col), Some(end_line), Some(end_col)) => {
            Ok(Some(SourceSpan {
                file: sql_to_file_id(file)?,
                start_line: i64_to_u32(start_line)?,
                start_col: i64_to_u32(start_col)?,
                end_line: i64_to_u32(end_line)?,
                end_col: i64_to_u32(end_col)?,
            }))
        }
        _ => Err(StoreError::Corruption(
            "inconsistent nullable source span column group".to_owned(),
        )),
    }
}

/// Serializes a fact enum whose `serde` representation is always a bare
/// `snake_case` string (see the module docs) to the `TEXT` stored in a fact
/// table column.
pub(crate) fn enum_to_text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => Ok(text),
        Ok(other) => Err(StoreError::Corruption(format!(
            "expected enum to serialize as a JSON string, got {other:?}"
        ))),
        Err(source) => Err(StoreError::Corruption(format!(
            "failed to serialize enum value: {source}"
        ))),
    }
}

/// Inverse of [`enum_to_text`]: unrecognized text is
/// [`StoreError::Corruption`] rather than a panic, so a hand-edited or
/// otherwise corrupted database row is reported instead of crashing the
/// read.
pub(crate) fn enum_from_text<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .map_err(|_| StoreError::Corruption(format!("unrecognized enum value {text:?}")))
}

pub(crate) fn symbol_id_to_sql(id: SymbolId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn sql_to_symbol_id(value: i64) -> Result<SymbolId, StoreError> {
    i64_to_u32(value).map(SymbolId)
}

pub(crate) fn call_site_id_to_sql(id: CallSiteId) -> i64 {
    i64::from(id.0)
}

pub(crate) fn sql_to_call_site_id(value: i64) -> Result<CallSiteId, StoreError> {
    i64_to_u32(value).map(CallSiteId)
}

/// `pub(crate)` so `norm.rs`'s `norm_files` bookkeeping can reuse the same
/// infallible `FileId -> i64` conversion this module's own fact-file rows
/// use.
pub(crate) fn file_id_to_sql(id: codekb_schema::FileId) -> i64 {
    i64::from(id.0)
}

fn sql_to_type_id(value: i64) -> Result<TypeId, StoreError> {
    i64_to_u32(value).map(TypeId)
}

fn evidence_id_to_sql(id: EvidenceId) -> Result<i64, StoreError> {
    i64::try_from(id.0).map_err(|_| StoreError::IdOverflow)
}

fn sql_to_evidence_id(value: i64) -> Result<EvidenceId, StoreError> {
    u64::try_from(value)
        .map(EvidenceId)
        .map_err(|_| StoreError::IdOverflow)
}
