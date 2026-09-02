//! Embedded SQLite migrations, tracked via `PRAGMA user_version`.
//!
//! Each entry in [`MIGRATIONS`] is the SQL executed by one migration step;
//! step `n` (1-based) takes the database from `user_version = n - 1` to
//! `user_version = n`. Adding a new migration means appending a new entry
//! here — existing entries must never be edited once released, since a
//! database already at that version must not see it run again.

use rusqlite::Connection;

use crate::error::StoreError;

/// Migration 1 (plan/codekb.md Phase 1): the snapshot lifecycle table, the
/// build-context/file/extractor-run tables scoped to a snapshot, and the
/// index that makes "find the active snapshot" cheap.
///
/// Fact tables are intentionally not part of this migration: they land with
/// the extractors that populate them (plan/codekb.md Phase 1 scope note).
///
/// `pub(crate)` (rather than private) solely so `tests.rs` can apply this SQL
/// directly against a raw connection to simulate a database left at schema
/// version 1 by an older binary, and exercise the 1 -> 2 upgrade path through
/// [`Store::open`](crate::Store::open).
pub(crate) const MIGRATION_1: &str = r"
CREATE TABLE snapshots (
    id INTEGER PRIMARY KEY,
    state TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    tool_version TEXT NOT NULL,
    created_at TEXT NOT NULL,
    activated_at TEXT
);

CREATE TABLE build_contexts (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    language TEXT NOT NULL,
    identity_hash TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, identity_hash)
);

CREATE TABLE files (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    path TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, path)
);

CREATE TABLE extractor_runs (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    build_context_id INTEGER,
    extractor_name TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    protocol_version INTEGER,
    status TEXT NOT NULL,
    diagnostics TEXT,
    PRIMARY KEY (snapshot_id, id)
);

CREATE INDEX idx_snapshots_state ON snapshots(state);
";

/// Migration 2 (plan/codekb.md Phase 2): the semantic fact tables — evidence,
/// symbols, relations, call sites, and call targets — scoped to a snapshot,
/// plus the indexes the read-side lookups in `facts.rs` rely on.
///
/// `relations` has no dense `id` column: a relation edge is uniquely
/// identified by its `(subject, kind, object, build_context)` tuple, so that
/// tuple is the primary key directly. Every other fact table carries the
/// dense ID the extractor/importer assigned (`codekb-store` does not
/// re-allocate fact IDs; see `facts.rs`).
///
/// `call_sites.resolution_state` is constrained to the three
/// `Resolution` variant tags so a malformed value is rejected by SQLite
/// itself at write time, not just by the read-side reconstruction in
/// `facts.rs`.
const MIGRATION_2: &str = r"
CREATE TABLE evidence (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    source_file_id INTEGER,
    source_start_line INTEGER,
    source_start_col INTEGER,
    source_end_line INTEGER,
    source_end_col INTEGER,
    expansion_file_id INTEGER,
    expansion_start_line INTEGER,
    expansion_start_col INTEGER,
    expansion_end_line INTEGER,
    expansion_end_col INTEGER,
    origin TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    build_context_id INTEGER NOT NULL,
    semantic_authority TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id)
);

CREATE TABLE symbols (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    stable_schema_version INTEGER NOT NULL,
    stable_language TEXT NOT NULL,
    stable_package TEXT NOT NULL,
    stable_semantic_path TEXT NOT NULL,
    stable_kind TEXT NOT NULL,
    stable_fingerprint TEXT NOT NULL,
    language TEXT NOT NULL,
    kind TEXT NOT NULL,
    display_name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    def_file_id INTEGER,
    def_start_line INTEGER,
    def_start_col INTEGER,
    def_end_line INTEGER,
    def_end_col INTEGER,
    build_context_id INTEGER NOT NULL,
    visibility TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, id)
);

CREATE TABLE relations (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    subject_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    object_id INTEGER NOT NULL,
    build_context_id INTEGER NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, subject_id, kind, object_id, build_context_id)
);

CREATE TABLE call_sites (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    caller_id INTEGER NOT NULL,
    span_file_id INTEGER NOT NULL,
    span_start_line INTEGER NOT NULL,
    span_start_col INTEGER NOT NULL,
    span_end_line INTEGER NOT NULL,
    span_end_col INTEGER NOT NULL,
    dispatch TEXT NOT NULL,
    declared_target_id INTEGER,
    receiver_type_id INTEGER,
    resolution_state TEXT NOT NULL CHECK (resolution_state IN ('exact', 'candidate_set', 'unresolved')),
    completeness TEXT,
    failure TEXT,
    build_context_id INTEGER NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, id)
);

CREATE TABLE call_targets (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    call_site_id INTEGER NOT NULL,
    target_id INTEGER NOT NULL,
    modality TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, call_site_id, target_id)
);

CREATE INDEX idx_symbols_qualified_name ON symbols(snapshot_id, qualified_name);
CREATE INDEX idx_symbols_stable_semantic_path ON symbols(snapshot_id, stable_semantic_path);
CREATE INDEX idx_relations_object_kind ON relations(snapshot_id, object_id, kind);
CREATE INDEX idx_relations_subject_kind ON relations(snapshot_id, subject_id, kind);
CREATE INDEX idx_call_sites_caller ON call_sites(snapshot_id, caller_id);
CREATE INDEX idx_call_targets_target ON call_targets(snapshot_id, target_id);
";

/// Migration 3: the extractor session-local file table accompanying fact
/// batches (`FactBatch::files`). IDs are extractor-assigned, distinct from
/// the snapshot `files` table populated by build discovery; Phase 5
/// normalization reconciles the two.
const MIGRATION_3: &str = r"
CREATE TABLE fact_files (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    relative_path TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id)
);
";

/// Migration 4: the extractor session-local type table accompanying fact
/// batches (`FactBatch::types`), mirroring `fact_files`.
const MIGRATION_4: &str = r"
CREATE TABLE fact_types (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    name TEXT NOT NULL,
    symbol_id INTEGER,
    PRIMARY KEY (snapshot_id, id)
);
";

/// Migration 5 (plan/codekb.md Phase 5): the normalization identity overlay
/// -- `norm_symbols` (one row per stable-key group, naming its canonical
/// representative), `norm_symbol_map` (session symbol id -> norm id), and
/// `norm_files` (extractor-local `fact_files` id -> reconciled snapshot
/// `files` id, or `NULL` when unmatched). Populated by `codekb-normalize`'s
/// `normalize_snapshot` via `Store::write_normalization`; read back through
/// `Store::norm_symbols`/`norm_id_of`/`session_symbols_of`/`norm_files`.
///
/// These tables are an identity overlay only: normalization never deletes
/// or rewrites a `symbols`/`relations`/`call_sites` row (see the
/// `codekb-normalize` crate docs), so this migration adds tables without
/// touching any from migration 2.
///
/// `norm_symbols`'s `UNIQUE (snapshot_id, stable_language, stable_package,
/// stable_semantic_path, stable_kind, stable_fingerprint)` constraint
/// mirrors `StableSymbolKey`'s field set exactly (`stable_schema_version` is
/// intentionally excluded from the constraint, matching the plan: a schema
/// migration bump is not expected to coexist with an unmigrated key in the
/// same snapshot).
const MIGRATION_5: &str = r"
CREATE TABLE norm_symbols (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    stable_schema_version INTEGER NOT NULL,
    stable_language TEXT NOT NULL,
    stable_package TEXT NOT NULL,
    stable_semantic_path TEXT NOT NULL,
    stable_kind TEXT NOT NULL,
    stable_fingerprint TEXT NOT NULL,
    display_name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    canonical_symbol_id INTEGER NOT NULL,
    authority TEXT NOT NULL,
    representative_count INTEGER NOT NULL,
    corroborated_by_lower_authority INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, stable_language, stable_package, stable_semantic_path, stable_kind, stable_fingerprint)
);
CREATE TABLE norm_symbol_map (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    symbol_id INTEGER NOT NULL,
    norm_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
);
CREATE INDEX idx_norm_symbols_path ON norm_symbols(snapshot_id, stable_semantic_path);
CREATE INDEX idx_norm_symbols_qualified ON norm_symbols(snapshot_id, qualified_name);
CREATE INDEX idx_norm_symbol_map_norm ON norm_symbol_map(snapshot_id, norm_id);
CREATE TABLE norm_files (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    fact_file_id INTEGER NOT NULL,
    file_id INTEGER,
    PRIMARY KEY (snapshot_id, fact_file_id)
);
";

/// Migration 6 (Part 3 of the merge-time candidate widening effort;
/// docs/semantic-model.md sections 3.2/5): the merge-time candidate-set
/// widening overlay -- `widened_call_targets` (norm-space `overrides`-chain
/// deltas `codekb-normalize` finds beyond a call site's own build-context
/// targets) and `effective_completeness` (the coarse partial-degradation
/// overlay applied snapshot-wide when at least one extractor run failed).
///
/// Both tables are a derived overlay only, exactly like migration 5's
/// `norm_*` tables (see `norm.rs`'s module docs): normalization never
/// deletes or rewrites a `call_sites`/`call_targets` row, so absence of a
/// row here means "inherit the base value" (no widening / no degradation).
/// `widened_call_targets.provenance` stores a [`codekb_schema::EdgeProvenance`]
/// (always `cross_context` today; see that enum's doc comment).
const MIGRATION_6: &str = r"
CREATE TABLE widened_call_targets (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    call_site_id INTEGER NOT NULL,
    target_norm_id INTEGER NOT NULL,
    provenance TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, call_site_id, target_norm_id)
);
CREATE INDEX idx_widened_call_targets_call_site ON widened_call_targets(snapshot_id, call_site_id);

CREATE TABLE effective_completeness (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    call_site_id INTEGER NOT NULL,
    completeness TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, call_site_id)
);
";

/// Migration 7 (`plan/codekb.md`'s O-3 shard-sharing redesign, commit 2:
/// "atomic switch"): snapshots stop *copying* a reused shard's facts and
/// instead *reference* an immutable, content-addressed `shards` row shared
/// by every snapshot that reused it. `snapshot_shards` links a snapshot to
/// each shard it references, carrying the per-fact-family id offset that
/// snapshot registered that shard under -- a snapshot-scoped dense id is now
/// `shard_local_id + snapshot_shards.<family>_offset`, synthesized by every
/// reader in `facts.rs` rather than stored anywhere.
///
/// This migration is deliberately destructive: `DELETE FROM snapshots`
/// cascades away every snapshot-scoped row (build contexts, files, extractor
/// runs, and -- before the fact tables are even dropped below -- every fact
/// row), because the fact tables themselves are being re-keyed from
/// `(snapshot_id, id)` to `(shard_id, id)` and a stale snapshot pointing at
/// rows that are about to be dropped could never be activated again anyway.
/// The index is fully rebuildable from source, so a one-time full re-extract
/// (the next `codekb update` after this migration runs) is the accepted
/// cost, exactly like every other schema migration in this file.
///
/// `shards`'s `language`, `identity_hash`, `extractor_version`, and
/// `protocol_version` columns identify the extractor session that produced
/// this shard (mirroring what `build_contexts`/`extractor_runs` already
/// record per snapshot, but now attached to the shard itself so it survives
/// being referenced by more than one snapshot); the five count columns are
/// the shard's own per-family row counts, load-bearing for two things: the
/// `facts` module's write-time density check (a shard's ids must be exactly
/// `0..count`), and `register_shard`'s offset assignment (`MAX(offset +
/// count)` over a snapshot's already-registered shards, see the `reuse`
/// module). `relations` and `call_targets` carry no such count: neither has
/// a dense id of its own (a relation is identified by its whole subject/
/// kind/object tuple, a call target by its call-site/target pair), so
/// nothing ever needs to translate a virtual id into one.
///
/// Every fact table below drops its `snapshot_id` column (facts no longer
/// belong to a snapshot at all -- only a shard does) and its per-row
/// `build_context_id` column (a shard belongs to exactly one build context
/// for its whole lifetime, recorded once in `snapshot_shards` instead of
/// once per row); every other column is preserved exactly, matching
/// migration 2/3/4's column lists. Every secondary index migration 2 defined
/// moves from a `snapshot_id`-scoped equivalent to a `shard_id`-scoped one.
///
/// `VACUUM` cannot run inside the transaction [`apply_migration`] wraps
/// every migration's SQL in (SQLite rejects `VACUUM` mid-transaction), so it
/// is run once, separately, by [`run_migrations`] immediately after this
/// migration's own transaction commits -- see that function.
const MIGRATION_7: &str = r"
DELETE FROM snapshots;

DROP TABLE evidence;
DROP TABLE symbols;
DROP TABLE relations;
DROP TABLE call_sites;
DROP TABLE call_targets;
DROP TABLE fact_files;
DROP TABLE fact_types;

CREATE TABLE shards (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    language TEXT NOT NULL,
    identity_hash TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    protocol_version INTEGER,
    symbol_count INTEGER NOT NULL,
    evidence_count INTEGER NOT NULL,
    call_site_count INTEGER NOT NULL,
    fact_file_count INTEGER NOT NULL,
    fact_type_count INTEGER NOT NULL
);

CREATE TABLE evidence (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    source_file_id INTEGER,
    source_start_line INTEGER,
    source_start_col INTEGER,
    source_end_line INTEGER,
    source_end_col INTEGER,
    expansion_file_id INTEGER,
    expansion_start_line INTEGER,
    expansion_start_col INTEGER,
    expansion_end_line INTEGER,
    expansion_end_col INTEGER,
    origin TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    semantic_authority TEXT NOT NULL,
    PRIMARY KEY (shard_id, id)
);

CREATE TABLE symbols (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    stable_schema_version INTEGER NOT NULL,
    stable_language TEXT NOT NULL,
    stable_package TEXT NOT NULL,
    stable_semantic_path TEXT NOT NULL,
    stable_kind TEXT NOT NULL,
    stable_fingerprint TEXT NOT NULL,
    language TEXT NOT NULL,
    kind TEXT NOT NULL,
    display_name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    def_file_id INTEGER,
    def_start_line INTEGER,
    def_start_col INTEGER,
    def_end_line INTEGER,
    def_end_col INTEGER,
    visibility TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, id)
);

CREATE TABLE relations (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    subject_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    object_id INTEGER NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, subject_id, kind, object_id)
);

CREATE TABLE call_sites (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    caller_id INTEGER NOT NULL,
    span_file_id INTEGER NOT NULL,
    span_start_line INTEGER NOT NULL,
    span_start_col INTEGER NOT NULL,
    span_end_line INTEGER NOT NULL,
    span_end_col INTEGER NOT NULL,
    dispatch TEXT NOT NULL,
    declared_target_id INTEGER,
    receiver_type_id INTEGER,
    resolution_state TEXT NOT NULL CHECK (resolution_state IN ('exact', 'candidate_set', 'unresolved')),
    completeness TEXT,
    failure TEXT,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, id)
);

CREATE TABLE call_targets (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    call_site_id INTEGER NOT NULL,
    target_id INTEGER NOT NULL,
    modality TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, call_site_id, target_id)
);

CREATE TABLE fact_files (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    relative_path TEXT NOT NULL,
    PRIMARY KEY (shard_id, id)
);

CREATE TABLE fact_types (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    name TEXT NOT NULL,
    symbol_id INTEGER,
    PRIMARY KEY (shard_id, id)
);

CREATE INDEX idx_symbols_qualified_name ON symbols(shard_id, qualified_name);
CREATE INDEX idx_symbols_stable_semantic_path ON symbols(shard_id, stable_semantic_path);
CREATE INDEX idx_relations_object_kind ON relations(shard_id, object_id, kind);
CREATE INDEX idx_relations_subject_kind ON relations(shard_id, subject_id, kind);
CREATE INDEX idx_call_sites_caller ON call_sites(shard_id, caller_id);
CREATE INDEX idx_call_targets_target ON call_targets(shard_id, target_id);

CREATE TABLE snapshot_shards (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    shard_id INTEGER NOT NULL REFERENCES shards(id),
    build_context_id INTEGER NOT NULL,
    symbol_offset INTEGER NOT NULL,
    evidence_offset INTEGER NOT NULL,
    call_site_offset INTEGER NOT NULL,
    fact_file_offset INTEGER NOT NULL,
    fact_type_offset INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, shard_id),
    UNIQUE (snapshot_id, build_context_id),
    FOREIGN KEY (snapshot_id, build_context_id) REFERENCES build_contexts(snapshot_id, id)
);
CREATE INDEX idx_snapshot_shards_shard ON snapshot_shards(shard_id);
";

/// Migration 8 (incremental-update performance, Part A of the persistent
/// stat-based hash cache): `file_stat_cache` lets `codekb update` skip
/// re-reading and re-hashing a file whose `stat(2)` identity (size, mtime in
/// nanoseconds, inode) has not changed since the last time it was hashed,
/// instead of only memoizing hashes for the lifetime of one `codekb update`
/// process (see `codekb-cli`'s `commands::update::incremental::FileHashCache`,
/// which already did the latter).
///
/// Deliberately snapshot-INDEPENDENT: unlike every other table in this file,
/// `file_stat_cache` carries no `snapshot_id` and is never touched by
/// `collect_garbage` or any other snapshot-lifecycle operation. It is a pure
/// best-effort cache keyed by `path` alone -- rows are only ever upserted
/// (`Store::upsert_stat_cache`), never deleted, so a path that is renamed,
/// removed from the repository, or never revisited again simply becomes a
/// harmless stale row that nothing ever reads back (a stat-cache lookup
/// during a later `codekb update` only succeeds when the CURRENT file at
/// that path independently happens to match the stored size/mtime/inode
/// triple, which a different, unrelated file at a reused path essentially
/// never will). No index beyond the `path` primary key is needed: every
/// access is a point lookup or upsert by `path`.
///
/// Freshness relies on the same stat-based change-detection contract
/// `cargo`/`ninja`/`make` already rely on: nanosecond-granularity mtimes on
/// Linux distinguish essentially every real edit, but a tool that
/// deliberately preserves a file's mtime while changing its content (or
/// forges an identical stat triple) defeats it -- exactly the failure mode
/// those build systems accept too. `CODEKB_NO_STAT_CACHE=1` is the escape
/// hatch for a workflow that cannot tolerate that risk: it bypasses both
/// reads and writes of this table.
const MIGRATION_8: &str = r"
CREATE TABLE file_stat_cache (
    path TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    inode INTEGER NOT NULL,
    hash TEXT NOT NULL
);
";

/// Migration 9 (`plan/codekb.md` item 29: coverage metadata hiding the
/// Rust test-target blind spot): `excluded_target_kinds` records, per
/// snapshot, how many local workspace-member Cargo targets
/// `codekb_build_rust::context::discover_contexts` excluded purely because
/// of their target kind (`test`/`bench`/`example`/`custom-build`;
/// `docs/semantic-model.md` section 2.3), so a query's coverage block can
/// name the excluded classes instead of leaving them structurally
/// invisible with no signal (`crate::Store::record_excluded_target_kinds`,
/// `crate::Store::excluded_target_kinds`).
///
/// Snapshot-scoped like `build_contexts`/`files` (`ON DELETE CASCADE` from
/// `snapshots`, reclaimed the same way by `Store::collect_garbage`) --
/// unlike `file_stat_cache` (migration 8), which is deliberately
/// snapshot-independent. A row with `count = 0` is never written (see
/// `Store::record_excluded_target_kinds`), so an empty table for a
/// snapshot means "nothing excluded" (or a language with no analogous
/// blind spot, e.g. a C++-only snapshot today), not "never checked".
const MIGRATION_9: &str = r"
CREATE TABLE excluded_target_kinds (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, kind)
);
";

/// Migration 10 (`plan/codekb.md` item 7, Stage 1+2: interning the
/// duplicated PAYLOAD in `symbols`/`evidence`): a stable key is shared by an
/// average of ~42 session symbols on a real repository (Autoware
/// `src/core`: 4,561,573 `symbols` rows, 109,746 distinct stable-key
/// 6-tuples), yet every row stored its own copy of that key's six fields,
/// plus its own copy of `display_name`/`qualified_name` text, plus
/// `evidence`'s `origin`/`extractor_version`/`semantic_authority` (each with
/// exactly one distinct value across the whole database). Two new global,
/// snapshot-independent tables intern that payload: `stable_keys` (one row
/// per distinct `StableSymbolKey` 6-tuple) and `strings` (a generic intern
/// table for every other repeated TEXT value named above). "Global" here
/// means the same thing it does for `shards` (migration 7): a shard, and the
/// `stable_keys`/`strings` rows it references, must outlive any single
/// snapshot, since a later snapshot can still reference the same shard.
///
/// Note: this is `PRAGMA user_version`/`MIGRATIONS`'s index, a
/// `codekb-store`-internal schema-shape counter -- a completely different
/// number from `codekb_schema::SCHEMA_VERSION` (the fact *wire-format*
/// version baked into every [`codekb_schema::StableSymbolKey`] as
/// `schema_version`) and from `snapshots.schema_version` (the wire version a
/// particular snapshot's facts were extracted under). This migration adds a
/// new *storage* shape for the exact same wire-format facts; it must not,
/// and does not, touch `codekb_schema::SCHEMA_VERSION`, which would
/// invalidate every stable key ever computed.
///
/// `symbols` becomes `(shard_id, id, stable_key_id, language, kind,
/// display_name_id, qualified_name_id, def_file_id, def_start_line,
/// def_start_col, def_end_line, def_end_col, visibility, evidence_id)`:
/// `language`/`kind`/`visibility` stay `TEXT` (short enum strings, ~45MB
/// apiece at 4.56M rows -- not worth a further join), but the six
/// `stable_*` columns collapse to one `stable_key_id`, and
/// `display_name`/`qualified_name` become `strings` references.
/// `language`/`kind`/`display_name`/`qualified_name` do NOT move onto
/// `stable_keys` alongside the key's own six fields, even though three of
/// them look key-shaped: measurement found 100 of 109,746 stable keys (the
/// same Autoware snapshot) whose session symbols carry more than one
/// distinct `qualified_name`, `display_name`, `kind`, or `language` (see
/// `norm.rs`'s `NormSymbol::kind` doc comment) -- folding them into the key
/// row would silently collapse those 100 groups' genuinely different
/// symbols into one. `evidence`'s `origin`/`extractor_version`/
/// `semantic_authority` become `strings` references the same way.
///
/// `relations.kind` is deliberately left as `TEXT`, NOT interned: it is part
/// of `relations`' own primary key and of every reader's `ORDER BY ...,
/// kind, ...` (`all_relations`, `relations_of`), and the determinism/golden
/// suites (`crates/codekb-cli/tests/determinism.rs`,
/// `assert_fact_tables_identical` in `update.rs`'s tests) compare that
/// output *unsorted* by the caller -- interning would silently change the
/// sort from alphabetical text to history-dependent intern-id order.
///
/// `symbols`, `evidence`, `relations`, and `fact_files` gain `WITHOUT
/// ROWID`: each already declares a non-`INTEGER` composite primary key, so
/// each was carrying a `sqlite_autoindex_*` that duplicated the primary key
/// verbatim as a second B-tree (115MB/91MB apiece for `evidence`/`relations`
/// alone, measured) for no benefit `WITHOUT ROWID` doesn't already provide.
/// `norm_symbol_map` (migration 5) gets the same treatment for the same
/// reason (its own `sqlite_autoindex_*` measured ~64MB) even though it is
/// untouched otherwise -- SQLite has no `ALTER TABLE ... WITHOUT ROWID`, so
/// this migration drops and recreates it too, safe here because `DELETE FROM
/// snapshots` below already cascades away every row it held.
/// `idx_norm_symbols_path`/`idx_norm_symbols_qualified` (migration 5, on the
/// separate `norm_symbols` table, which is NOT restructured here) are
/// dropped outright rather than kept: `Store::norm_symbols` only ever reads
/// `WHERE snapshot_id = ?1 ORDER BY id` (norm.rs), so neither index has ever
/// had a reader. `idx_symbols_stable_semantic_path` (249MB, migration 2) is
/// not recreated at all: `stable_semantic_path` no longer lives on `symbols`
/// (it moved into `stable_keys`, ~110k rows, cheap even unindexed at this
/// crate's current read patterns), and nothing queries by it directly.
/// `idx_symbols_qualified_name` IS kept, re-pointed at `qualified_name_id`:
/// [`crate::Store::symbol_by_qualified_name`] still filters by qualified
/// name (resolving the name to a `strings.id` first, then this index).
///
/// Exactly like migration 7 (whose own doc comment explains the reasoning in
/// full), this migration is deliberately destructive and requires no
/// data-rewriting migration of the 4.56M existing `symbols` rows: `DELETE
/// FROM snapshots` discards every snapshot (cascading away every
/// snapshot-scoped row), and every shard-scoped fact table -- not just
/// `symbols`/`evidence`, but `relations`/`call_sites`/`call_targets`/
/// `fact_files`/`fact_types`, plus `shards` itself -- is dropped and
/// recreated empty. `shards` must be dropped too, not just its children:
/// once `snapshot_shards` is gone (cascaded from `snapshots`), every
/// existing `shards` row is immediately unreferenced by any snapshot, and
/// leaving its row (and its now ID-shifted children in the untouched
/// tables) behind would let a future `INSERT` collide with, or silently
/// misattribute facts to, a shard nothing can ever legitimately reuse again.
/// The next `codekb update` after this migration runs re-extracts
/// everything from source, exactly the accepted one-time cost migration 7
/// already established.
///
/// This migration also switches the database to incremental auto-vacuum
/// mode ([`AUTO_VACUUM_INCREMENTAL_AT_MIGRATION`]): [`run_migrations`]'s
/// post-migration `VACUUM` (needed anyway, to actually reclaim the space
/// this migration frees) is the one moment every database -- new or
/// upgraded -- is guaranteed to pass through exactly once, and `PRAGMA
/// auto_vacuum` only takes effect on the very next `VACUUM`, so this is the
/// correct, and only necessary, place to set it.
const MIGRATION_10: &str = r"
DELETE FROM snapshots;

DROP TABLE evidence;
DROP TABLE symbols;
DROP TABLE relations;
DROP TABLE call_sites;
DROP TABLE call_targets;
DROP TABLE fact_files;
DROP TABLE fact_types;
DROP TABLE shards;

DROP INDEX idx_norm_symbols_path;
DROP INDEX idx_norm_symbols_qualified;
DROP TABLE norm_symbol_map;

CREATE TABLE shards (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    language TEXT NOT NULL,
    identity_hash TEXT NOT NULL,
    extractor_version TEXT NOT NULL,
    protocol_version INTEGER,
    symbol_count INTEGER NOT NULL,
    evidence_count INTEGER NOT NULL,
    call_site_count INTEGER NOT NULL,
    fact_file_count INTEGER NOT NULL,
    fact_type_count INTEGER NOT NULL
);

CREATE TABLE stable_keys (
    id INTEGER PRIMARY KEY,
    schema_version INTEGER NOT NULL,
    language TEXT NOT NULL,
    package TEXT NOT NULL,
    semantic_path TEXT NOT NULL,
    kind TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    UNIQUE (schema_version, language, package, semantic_path, kind, fingerprint)
);

CREATE TABLE strings (
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL UNIQUE
);

CREATE TABLE evidence (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    source_file_id INTEGER,
    source_start_line INTEGER,
    source_start_col INTEGER,
    source_end_line INTEGER,
    source_end_col INTEGER,
    expansion_file_id INTEGER,
    expansion_start_line INTEGER,
    expansion_start_col INTEGER,
    expansion_end_line INTEGER,
    expansion_end_col INTEGER,
    origin_id INTEGER NOT NULL REFERENCES strings(id),
    extractor_version_id INTEGER NOT NULL REFERENCES strings(id),
    semantic_authority_id INTEGER NOT NULL REFERENCES strings(id),
    PRIMARY KEY (shard_id, id)
) WITHOUT ROWID;

CREATE TABLE symbols (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    stable_key_id INTEGER NOT NULL REFERENCES stable_keys(id),
    language TEXT NOT NULL,
    kind TEXT NOT NULL,
    display_name_id INTEGER NOT NULL REFERENCES strings(id),
    qualified_name_id INTEGER NOT NULL REFERENCES strings(id),
    def_file_id INTEGER,
    def_start_line INTEGER,
    def_start_col INTEGER,
    def_end_line INTEGER,
    def_end_col INTEGER,
    visibility TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, id)
) WITHOUT ROWID;

CREATE TABLE relations (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    subject_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    object_id INTEGER NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, subject_id, kind, object_id)
) WITHOUT ROWID;

CREATE TABLE call_sites (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    caller_id INTEGER NOT NULL,
    span_file_id INTEGER NOT NULL,
    span_start_line INTEGER NOT NULL,
    span_start_col INTEGER NOT NULL,
    span_end_line INTEGER NOT NULL,
    span_end_col INTEGER NOT NULL,
    dispatch TEXT NOT NULL,
    declared_target_id INTEGER,
    receiver_type_id INTEGER,
    resolution_state TEXT NOT NULL CHECK (resolution_state IN ('exact', 'candidate_set', 'unresolved')),
    completeness TEXT,
    failure TEXT,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, id)
);

CREATE TABLE call_targets (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    call_site_id INTEGER NOT NULL,
    target_id INTEGER NOT NULL,
    modality TEXT NOT NULL,
    evidence_id INTEGER NOT NULL,
    PRIMARY KEY (shard_id, call_site_id, target_id)
);

CREATE TABLE fact_files (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    relative_path TEXT NOT NULL,
    PRIMARY KEY (shard_id, id)
) WITHOUT ROWID;

CREATE TABLE fact_types (
    shard_id INTEGER NOT NULL REFERENCES shards(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    name TEXT NOT NULL,
    symbol_id INTEGER,
    PRIMARY KEY (shard_id, id)
);

CREATE INDEX idx_symbols_qualified_name ON symbols(shard_id, qualified_name_id);
CREATE INDEX idx_relations_object_kind ON relations(shard_id, object_id, kind);
CREATE INDEX idx_relations_subject_kind ON relations(shard_id, subject_id, kind);
CREATE INDEX idx_call_sites_caller ON call_sites(shard_id, caller_id);
CREATE INDEX idx_call_targets_target ON call_targets(shard_id, target_id);

CREATE TABLE norm_symbol_map (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    symbol_id INTEGER NOT NULL,
    norm_id INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
) WITHOUT ROWID;
CREATE INDEX idx_norm_symbol_map_norm ON norm_symbol_map(snapshot_id, norm_id);
";

/// Migration 11 (`plan/codekb.md` item 7 follow-on: deriving symbol -> norm
/// mappings from `symbols.stable_key_id` instead of materializing them):
/// eliminates `norm_symbol_map` entirely (4,561,573 rows rewritten on every
/// `codekb update` on the Autoware index, for a table that duplicates
/// exactly what `symbols.stable_key_id` joined to `norm_symbols` already
/// says) and switches `norm_symbols` itself from six denormalized
/// `stable_*` TEXT columns to one `stable_key_id` reference into
/// `stable_keys` (migration 10), mirroring what migration 10 already did
/// for `symbols`/`evidence`.
///
/// `Store::all_norm_symbol_map`/`Store::norm_id_of`/`Store::session_symbols_of`
/// now derive their answer at read time from `symbols.stable_key_id` joined
/// against `norm_symbols.stable_key_id`, rather than reading a materialized
/// per-symbol row -- see `norm.rs`'s doc comments for the read-side design.
/// This migration only changes the *storage* shape those readers rely on;
/// it writes no new facts and does not touch `codekb_schema::SCHEMA_VERSION`
/// (see migration 10's doc comment for the three-way distinction between
/// that constant, `PRAGMA user_version`/this file's own `MIGRATIONS` index,
/// and `snapshots.schema_version`, which is unaffected here exactly as it
/// was there).
///
/// Two consequences of the new `UNIQUE (snapshot_id, stable_key_id)`
/// constraint, replacing migration 5's five-column `UNIQUE (snapshot_id,
/// stable_language, stable_package, stable_semantic_path, stable_kind,
/// stable_fingerprint)` (`stable_schema_version` was deliberately excluded
/// from that constraint, per migration 5's own doc comment):
///
/// * A `stable_key_id` is `stable_keys`' own `UNIQUE (schema_version,
///   language, package, semantic_path, kind, fingerprint)` row (migration
///   10) -- so two symbols agreeing on the old five-column tuple but
///   differing in `schema_version` now intern to two *different*
///   `stable_keys` rows, and therefore collide as two different
///   `norm_symbols` rows too. The new constraint therefore effectively
///   includes `schema_version`, where the old one deliberately did not.
///   This is consistent with, not a regression from,
///   `codekb-normalize`'s existing `group_sort_key` (`normalize.rs`), which
///   already appends `schema_version` as a final sort tiebreak on the
///   documented assumption that every symbol in one snapshot shares one
///   `codekb_schema::SCHEMA_VERSION` -- a schema migration bump is not
///   expected to coexist with an unmigrated key in the same snapshot, so
///   this tightening has no observable effect in practice.
/// * `norm_symbols` no longer needs its own `idx_norm_symbols_path`/
///   `idx_norm_symbols_qualified` replacements (migration 10 already
///   dropped those, finding no reader): the new `UNIQUE (snapshot_id,
///   stable_key_id)` index is exactly the one every derived reader
///   (`norm_id_of`, `session_symbols_of`, `all_norm_symbol_map`) needs to
///   go from a symbol's `stable_key_id` to its norm row.
///
/// Deliberately destructive, following migration 7/10's precedent exactly:
/// `DELETE FROM snapshots` discards every existing snapshot (cascading away
/// every snapshot-scoped row, `norm_symbols`/`norm_symbol_map` included), so
/// dropping and recreating `norm_symbols` with a different column set, and
/// dropping `norm_symbol_map` outright, needs no data-preserving rewrite of
/// any existing row. `norm_symbol_map`'s own index (`idx_norm_symbol_map_norm`)
/// is not separately dropped: dropping the table it belongs to already
/// removes it. The next `codekb update` after this migration runs
/// re-extracts and re-normalizes everything from source, exactly the
/// accepted one-time cost migrations 7 and 10 already established -- and
/// frees `norm_symbol_map`'s on-disk footprint (127.2MB, measured on the
/// Autoware index) for good, since nothing recreates it.
///
/// `DELETE FROM shards` matters for WHEN that space comes back, not
/// whether: with no snapshot left, every shard is unreferenced garbage
/// that the next update's `collect_garbage` would delete anyway -- but
/// that deletion happens AFTER the re-index has already grown the file,
/// so the freed pages land on the freelist instead of being returned by
/// this migration's own post-commit `VACUUM`. Measured on the Autoware
/// index: without this statement the post-migration re-index ended at
/// 1,959MB on disk with 874MB of freelist; deleting the orphaned shards
/// here lets the `VACUUM` run against an empty fact set, and the same
/// re-index lands at the live-page size (~1.1GB) directly.
const MIGRATION_11: &str = r"
DELETE FROM snapshots;

DELETE FROM shards;

DROP TABLE norm_symbol_map;

DROP TABLE norm_symbols;

CREATE TABLE norm_symbols (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    stable_key_id INTEGER NOT NULL REFERENCES stable_keys(id),
    display_name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    canonical_symbol_id INTEGER NOT NULL,
    authority TEXT NOT NULL,
    representative_count INTEGER NOT NULL,
    corroborated_by_lower_authority INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, id),
    UNIQUE (snapshot_id, stable_key_id)
);
";

/// Migration 12 (`plan/codekb.md`'s per-header-dedup design, Stage 1: a
/// build context can own more than one shard): `snapshot_shards` previously
/// enforced `PRIMARY KEY (snapshot_id, shard_id)` plus a separate `UNIQUE
/// (snapshot_id, build_context_id)`, so within one snapshot a shard could
/// belong to at most one build context, AND a build context could register
/// at most one shard. The dedup design's shared "header block" shards need
/// BOTH restrictions gone at once: one context's shard list spans more than
/// one shard (its own main shard plus zero or more block shards, ordered
/// ascending by anchor file path), and one block shard is referenced by
/// EVERY context whose translation unit/crate instance includes that header,
/// all within the SAME snapshot -- not just reused across snapshots, which
/// the old `PRIMARY KEY (snapshot_id, shard_id)` already supported (see
/// `reuse.rs`'s existing cross-snapshot sharing tests). Only widening the
/// `UNIQUE` clause, as originally scoped, would have left the old primary
/// key blocking exactly that same-snapshot, cross-context sharing case, so
/// this migration widens the PRIMARY KEY itself to `(snapshot_id,
/// build_context_id, shard_id)` and drops the now-redundant separate
/// `UNIQUE` clause (a second unique index over the same three columns the
/// primary key already covers would buy nothing). This stage is
/// deliberately degenerate: production still registers exactly one shard per
/// context (see `reuse.rs`'s module docs), so this migration and the
/// read-side changes alongside it are provably an identity change on every
/// existing shape of database -- the new primary key accepts every row the
/// old one did, plus rows no production code path emits yet.
///
/// SQLite has no `ALTER TABLE ... ALTER CONSTRAINT`/`DROP CONSTRAINT`: a
/// primary key can only be changed by rebuilding the table. Following
/// migrations 7/10/11's precedent, this migration is destructive rather than
/// data-preserving: `DELETE FROM snapshots` cascades away every
/// `snapshot_shards` row (`ON DELETE CASCADE` on `snapshot_id`) along with
/// every other snapshot-scoped table, `DELETE FROM shards` then removes the
/// now-orphaned `shards` rows (cascading away their `evidence`/`symbols`/
/// `relations`/`call_sites`/`call_targets`/`fact_files`/`fact_types` rows in
/// turn, exactly like migration 11's own `DELETE FROM shards` reasoning), and
/// `snapshot_shards` -- now empty -- is dropped and recreated with the wider
/// primary key. The next `codekb update` after this migration re-extracts
/// and re-normalizes everything from source, the same one-time cost
/// migrations 7/10/11 already established.
///
/// This migration also adds `idx_snapshot_shards_snapshot_symbol_offset` on
/// `(snapshot_id, symbol_offset)`: [`crate::facts::snapshot_shard_entries`]
/// reads a snapshot's whole shard list `ORDER BY symbol_offset`, and with
/// registration rows reaching ~10^6.5 across the database once header-block
/// sharing lands (Stage 2/3), the new primary key -- ordered `(snapshot_id,
/// build_context_id, shard_id)` -- can filter to one snapshot's own rows but
/// cannot avoid a sort to satisfy that particular `ORDER BY`. The other two
/// offset-range probes (`locate_symbol`'s `symbol_offset` range,
/// `locate_call_site`'s `call_site_offset` range, both in `facts.rs`) do not
/// get their own matching index: both already filter by `snapshot_id` first
/// (an equality match against this new index's or the primary key's leading
/// column), which bounds the rows they then range-scan to one snapshot's own
/// shard count -- bounded by that snapshot's build-context count, not by the
/// whole table's ~10^6.5 total -- so a dedicated index for either would only
/// ever save scanning a row count already small enough not to matter.
const MIGRATION_12: &str = r"
DELETE FROM snapshots;

DELETE FROM shards;

DROP TABLE snapshot_shards;

CREATE TABLE snapshot_shards (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    shard_id INTEGER NOT NULL REFERENCES shards(id),
    build_context_id INTEGER NOT NULL,
    symbol_offset INTEGER NOT NULL,
    evidence_offset INTEGER NOT NULL,
    call_site_offset INTEGER NOT NULL,
    fact_file_offset INTEGER NOT NULL,
    fact_type_offset INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, build_context_id, shard_id),
    FOREIGN KEY (snapshot_id, build_context_id) REFERENCES build_contexts(snapshot_id, id)
);
CREATE INDEX idx_snapshot_shards_shard ON snapshot_shards(shard_id);
CREATE INDEX idx_snapshot_shards_snapshot_symbol_offset ON snapshot_shards(snapshot_id, symbol_offset);
";

/// Migration 13 (`plan/codekb.md`'s per-header-dedup design, Stage 3:
/// content-hash interning of block shards): adds an index on
/// `shards(identity_hash)`.
///
/// Stage 3 gives `shards.identity_hash` a second meaning
/// (`crate::facts::block_identity_hash`'s own doc comment): for a BLOCK
/// shard it is `"block:" || sha256(...)` -- the shared header content's own
/// hash -- rather than the build context's identity hash every other shard
/// still stores there. Two new lookups read this column by exact value
/// (rather than by the `shard_id`/`snapshot_id` keys every existing query
/// already indexes): `Store::register_existing_block` resolves a content
/// hash to its shard id once per block registration (every translation unit
/// that includes an already-known header), and `Store::known_block_hashes`
/// loads every block hash once per `codekb update`. Neither had an index to
/// use before this migration -- `shards` carried no secondary index at all --
/// so both were a full table scan; harmless at Autoware's few-thousand-shard
/// scale, but `shards` is projected to reach the ~10^4-10^5 range once
/// per-header block sharing lands on header-heavy repositories (the Linux
/// kernel campaign, plan item 43's own motivation), at which point a point
/// lookup per registered block matters.
///
/// Purely additive (a new index, no table rebuild), unlike migrations 7/10/
/// 11/12: no `DELETE FROM snapshots`/`shards` is needed, and this migration
/// is not added to [`VACUUM_AFTER_MIGRATIONS`] since it frees no space.
const MIGRATION_13: &str = r"
CREATE INDEX idx_shards_identity_hash ON shards(identity_hash);
";

/// Migration 14 (plan/codekb.md item 52, registration compression):
/// replaces the per-registration `snapshot_shards` TABLE with interned
/// registration lists plus per-context segments, and a compatibility VIEW
/// of the old name/shape.
///
/// Why: at kernel scale one snapshot holds ~2M `snapshot_shards` rows
/// (3,018 contexts x ~520 header-block registrations), and re-writing them
/// on every update cost ~30s of b-tree + foreign-key maintenance (item 51's
/// measurement) -- the row VOLUME was the floor no insert batching could
/// move. The compressed model stores each unique ORDERED shard sequence
/// once (`registration_lists` + `registration_list_entries`, content-
/// addressed by the sha256 of the ordered shard ids -- sound because
/// `shards.id` is AUTOINCREMENT and shard rows are immutable, so equal id
/// sequences imply equal count sequences), and each snapshot references it
/// with one `snapshot_registrations` SEGMENT row carrying the five
/// base-offset columns. Per-shard offsets are derived as
/// `segment base + entry prefix`; the prefix sums are computed once at
/// intern time from the shards' immutable counts. A context's registrations
/// may span several segments (`seq` 0..N -- main group, then block runs,
/// each appended by the same store call/transaction that used to insert
/// per-shard rows); the reuse path writes ONE consolidated segment per
/// context at `seq = 0`.
///
/// Each segment ALSO stores its five END offsets (`base + list total`,
/// written in the same statement as the bases) with an index on
/// `(snapshot_id, end_symbol_offset)`. That is not denormalization for its
/// own sake: it is what keeps `next_registration_offsets` an index-backed
/// two-step read (`MAX(end_symbol_offset)`, then the tiny tie set) instead
/// of a full scan of the snapshot's segments per registration. A FULL index
/// registers one segment per newly-interned block shard, not just one per
/// context -- measured 165,311 segments mid-run on the Linux kernel -- so
/// the scan form is quadratic in exactly the way item 43 Stage 7 already
/// fixed once for the pre-52 schema.
///
/// The `snapshot_shards` VIEW reproduces the old table's exact row shape so
/// tests (and any cold reader) keep working textually; production hot paths
/// read the underlying tables directly (`crate::facts::snapshot_shard_entries`
/// and friends). Destructive, per migrations 7/10/11/12's precedent: the
/// next `codekb update` re-extracts everything once.
const MIGRATION_14: &str = r"
DELETE FROM snapshots;

DELETE FROM shards;

DROP TABLE snapshot_shards;

CREATE TABLE registration_lists (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_hash TEXT NOT NULL UNIQUE,
    entry_count INTEGER NOT NULL,
    symbol_total INTEGER NOT NULL,
    evidence_total INTEGER NOT NULL,
    call_site_total INTEGER NOT NULL,
    fact_file_total INTEGER NOT NULL,
    fact_type_total INTEGER NOT NULL
);

CREATE TABLE registration_list_entries (
    list_id INTEGER NOT NULL REFERENCES registration_lists(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    shard_id INTEGER NOT NULL REFERENCES shards(id),
    symbol_prefix INTEGER NOT NULL,
    evidence_prefix INTEGER NOT NULL,
    call_site_prefix INTEGER NOT NULL,
    fact_file_prefix INTEGER NOT NULL,
    fact_type_prefix INTEGER NOT NULL,
    PRIMARY KEY (list_id, position)
) WITHOUT ROWID;
CREATE INDEX idx_rle_shard ON registration_list_entries(shard_id);

CREATE TABLE snapshot_registrations (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    build_context_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    list_id INTEGER NOT NULL REFERENCES registration_lists(id),
    symbol_offset INTEGER NOT NULL,
    evidence_offset INTEGER NOT NULL,
    call_site_offset INTEGER NOT NULL,
    fact_file_offset INTEGER NOT NULL,
    fact_type_offset INTEGER NOT NULL,
    end_symbol_offset INTEGER NOT NULL,
    end_evidence_offset INTEGER NOT NULL,
    end_call_site_offset INTEGER NOT NULL,
    end_fact_file_offset INTEGER NOT NULL,
    end_fact_type_offset INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, build_context_id, seq),
    FOREIGN KEY (snapshot_id, build_context_id) REFERENCES build_contexts(snapshot_id, id)
);
CREATE INDEX idx_snapreg_list ON snapshot_registrations(list_id);
CREATE INDEX idx_snapreg_symbol_offset ON snapshot_registrations(snapshot_id, symbol_offset);
CREATE INDEX idx_snapreg_end_symbol_offset ON snapshot_registrations(snapshot_id, end_symbol_offset);

CREATE VIEW snapshot_shards AS
SELECT sr.snapshot_id                            AS snapshot_id,
       e.shard_id                                AS shard_id,
       sr.build_context_id                       AS build_context_id,
       sr.symbol_offset    + e.symbol_prefix     AS symbol_offset,
       sr.evidence_offset  + e.evidence_prefix   AS evidence_offset,
       sr.call_site_offset + e.call_site_prefix  AS call_site_offset,
       sr.fact_file_offset + e.fact_file_prefix  AS fact_file_offset,
       sr.fact_type_offset + e.fact_type_prefix  AS fact_type_offset
FROM snapshot_registrations sr
JOIN registration_list_entries e ON e.list_id = sr.list_id;
";

/// Migration 15 (plan/codekb.md item 53): drops `norm_files`.
///
/// The table recorded one `(fact_file_id -> file_id)` reconciliation row per
/// VIRTUAL fact-file id, i.e. one per REGISTRATION of every physical shard's
/// files -- 4,784,595 rows on the Linux kernel against 1,205,610 physical
/// `fact_files` rows, rewritten row by row on every update (measured: ~45s
/// of normalization's 50.6s "write norm tables" bucket). Nothing in
/// production ever read it: `Store::norm_files`' only callers were this
/// workspace's own tests, and the table appears nowhere in
/// `plan/codekb.md` or `docs/semantic-model.md`. The reconciliation itself
/// stays -- its matched/unmatched COUNTS are what `codekb update` reports --
/// only the per-row table is gone, exactly like migration 11 dropped
/// `norm_symbol_map` once every consumer turned out to be logical (item 37).
/// The mapping remains derivable at any time from `fact_files` and `files`
/// by the same path equality `reconcile_files` applies, so a future reader
/// can recompute it without this table.
///
/// Unlike migrations 7/10/11/12/14 this is NOT destructive: dropping one
/// unreferenced table cannot invalidate any surviving snapshot, so existing
/// indexes keep working without a re-extract. It does free a large amount of
/// space, hence the `VACUUM`.
const MIGRATION_15: &str = r"
DROP TABLE norm_files;
";

/// SQL executed by each migration step, in order.
const MIGRATIONS: &[&str] = &[
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
    MIGRATION_13,
    MIGRATION_14,
    MIGRATION_15,
];

/// Every migration's SQL for schema versions 1 through 9, in order --
/// test-only, so `tests.rs` can build a schema-9 database (pre-dating
/// migration 10's destructive symbols/evidence interning rewrite) and
/// exercise that specific upgrade step in isolation, mirroring
/// [`MIGRATION_1`]'s existing precedent of exposing migration SQL directly
/// for a test to replay against a raw connection.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_9: [&str; 9] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
];

/// Every migration's SQL for schema versions 1 through 10, in order --
/// test-only, mirroring [`MIGRATIONS_THROUGH_9`] one migration further so
/// `tests.rs` can build a schema-10 database (pre-dating migration 11's
/// destructive `norm_symbols`/`norm_symbol_map` rewrite) and exercise that
/// specific upgrade step in isolation.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_10: [&str; 10] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
];

/// Every migration's SQL for schema versions 1 through 11, in order --
/// test-only, mirroring [`MIGRATIONS_THROUGH_10`] one migration further so
/// `tests.rs` can build a schema-11 database (pre-dating migration 12's
/// destructive `snapshot_shards` primary-key widening) and exercise that
/// specific upgrade step in isolation.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_11: [&str; 11] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
];

/// Every migration's SQL for schema versions 1 through 12, in order --
/// test-only, mirroring [`MIGRATIONS_THROUGH_11`] one migration further so
/// `tests.rs` can build a schema-12 database (pre-dating migration 13's
/// additive `idx_shards_identity_hash` index) and exercise that specific
/// upgrade step in isolation.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_12: [&str; 12] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
];

/// Every migration's SQL for schema versions 1 through 13, in order --
/// test-only, mirroring [`MIGRATIONS_THROUGH_12`] one migration further so
/// `tests.rs` can build a schema-13 database (pre-dating migration 14's
/// destructive registration-compression rewrite) and exercise that specific
/// upgrade step in isolation.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_13: [&str; 13] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
    MIGRATION_13,
];

/// Every migration's SQL for schema versions 1 through 14, in order --
/// test-only, mirroring [`MIGRATIONS_THROUGH_13`] one migration further so
/// `tests.rs` can build a schema-14 database (pre-dating migration 15's
/// `norm_files` drop) and exercise that specific upgrade step in isolation.
#[cfg(test)]
pub(crate) const MIGRATIONS_THROUGH_14: [&str; 14] = [
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
    MIGRATION_13,
    MIGRATION_14,
];

/// 1-based migration indices (matching [`MIGRATIONS`]'s numbering) after
/// which [`run_migrations`] must run a standalone `VACUUM`: migrations 7,
/// 10, 11, 12, and 14 each drop and recreate a substantial fraction of the
/// database's fact tables, and migration 15 drops a multi-million-row table
/// outright, so the database file is left with a large amount of free space
/// `VACUUM` reclaims. `VACUUM` cannot run inside
/// [`apply_migration`]'s own transaction (SQLite rejects it there), so it
/// runs once, in autocommit mode, immediately after that migration's own
/// transaction commits.
const VACUUM_AFTER_MIGRATIONS: [u32; 6] = [7, 10, 11, 12, 14, 15];

/// The one migration after which [`run_migrations`] additionally switches
/// the database to incremental auto-vacuum mode before the mandatory
/// post-migration `VACUUM` above -- see [`MIGRATION_10`]'s doc comment for
/// why this is the correct, and only necessary, place to do it. `PRAGMA
/// auto_vacuum` is a no-op until the next `VACUUM` actually applies it, so
/// setting it anywhere that isn't immediately followed by one would silently
/// do nothing.
const AUTO_VACUUM_INCREMENTAL_AT_MIGRATION: u32 = 10;

/// Run every migration needed to bring `conn` up to the current schema
/// version.
///
/// Idempotent: when `conn`'s `PRAGMA user_version` already equals
/// [`MIGRATIONS`]'s length, no migration runs. Rejects, without modifying
/// anything, a database whose `user_version` is newer than this build
/// supports, so an older binary can never silently downgrade a database
/// written by a newer one.
///
/// # Errors
///
/// Returns [`StoreError::NewerSchema`] if `conn`'s schema version is newer
/// than this build supports, [`StoreError::Corruption`] if `PRAGMA
/// user_version` holds a value that cannot be a schema version, and
/// [`StoreError::Migration`] if a migration statement fails.
pub(crate) fn run_migrations(conn: &mut Connection) -> Result<(), StoreError> {
    let current = current_user_version(conn)?;
    let target = u32::try_from(MIGRATIONS.len()).map_err(|_| StoreError::IdOverflow)?;
    if current > target {
        return Err(StoreError::NewerSchema {
            found: current,
            supported: target,
        });
    }

    let start = usize::try_from(current).map_err(|_| StoreError::IdOverflow)?;
    for (offset, sql) in MIGRATIONS.iter().enumerate().skip(start) {
        let to = u32::try_from(offset)
            .map_err(|_| StoreError::IdOverflow)?
            .checked_add(1)
            .ok_or(StoreError::IdOverflow)?;
        let from = to.checked_sub(1).ok_or(StoreError::IdOverflow)?;
        apply_migration(conn, sql, from, to)?;
        if VACUUM_AFTER_MIGRATIONS.contains(&to) {
            vacuum_best_effort(conn, to);
        }
    }
    Ok(())
}

/// Reclaims space after a destructive migration (see [`MIGRATION_10`]'s doc
/// comment), on a strictly best-effort basis: unlike every other step in
/// [`run_migrations`], a failure here must never fail [`Store::open`].
/// `VACUUM` needs roughly as much free disk space as the database's current
/// size (SQLite rewrites the whole file into a fresh copy before replacing
/// the original), so it can legitimately fail with `SQLITE_FULL` on a
/// multi-gigabyte database in an environment with little free `/tmp` space
/// -- even though the migration's own schema change already committed
/// successfully. Propagating that as [`StoreError::Migration`] would leave
/// codekb unable to open an otherwise-healthy, already-migrated database, so
/// this only logs and moves on; the freed-but-unreclaimed pages stay on
/// SQLite's free list; a future incremental vacuum
/// ([`crate::Store::collect_garbage`]) or a manually run `VACUUM` can
/// reclaim them later once there is enough headroom.
///
/// [`Store::open`]: crate::Store::open
fn vacuum_best_effort(conn: &Connection, to: u32) {
    if to == AUTO_VACUUM_INCREMENTAL_AT_MIGRATION
        && let Err(source) = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
    {
        eprintln!(
            "codekb: warning: failed to enable incremental auto-vacuum after migration \
             {to} (tolerated, database remains usable): {source}"
        );
    }
    if let Err(source) = conn.execute_batch("VACUUM;") {
        eprintln!(
            "codekb: warning: VACUUM after migration {to} failed (tolerated, database \
             remains usable but disk space from the migration was not reclaimed): {source}"
        );
    }
}

fn current_user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::Corruption(format!("PRAGMA user_version is out of range: {raw}")))
}

fn apply_migration(conn: &mut Connection, sql: &str, from: u32, to: u32) -> Result<(), StoreError> {
    let tx = conn
        .transaction()
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.execute_batch(sql)
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.pragma_update(None, "user_version", to)
        .map_err(|source| StoreError::Migration { from, to, source })?;
    tx.commit()
        .map_err(|source| StoreError::Migration { from, to, source })
}
