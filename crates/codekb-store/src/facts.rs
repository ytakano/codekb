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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, Evidence, EvidenceId, FactBatch,
    FileFact, RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority,
    SnapshotId, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, TypeFact, TypeId,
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
        for shard in &shards {
            if validate {
                validate_shard(snapshot, shard)?;
            }
            write_shard(&tx, snapshot, shard, extractor_version, protocol_version)?;
        }
        tx.commit()?;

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
                    COALESCE(SUM(sh.fact_file_count), 0),
                    COALESCE(SUM(sh.fact_type_count), 0),
                    COALESCE(SUM(sh.symbol_count), 0),
                    COALESCE(SUM(sh.call_site_count), 0),
                    COALESCE(SUM(sh.evidence_count), 0)
                 FROM snapshot_shards ss JOIN shards sh ON sh.id = ss.shard_id
                 WHERE ss.snapshot_id = ?1",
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
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS} FROM symbols s \
             WHERE s.shard_id = :shard AND s.qualified_name = :name ORDER BY s.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":name": name,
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
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`SymbolFact`].
    pub fn all_symbols(&self, snapshot: SnapshotId) -> Result<Vec<SymbolFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS} FROM symbols s WHERE s.shard_id = :shard ORDER BY s.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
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

    /// Every relation stored in `snapshot`, ordered by
    /// `(symbol_offset, subject, kind, object)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed
    /// into a [`RelationFact`].
    pub fn all_relations(&self, snapshot: SnapshotId) -> Result<Vec<RelationFact>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(
            "SELECT r.subject_id + :soff, r.kind, r.object_id + :soff, :bc, r.evidence_id + :eoff \
             FROM relations r WHERE r.shard_id = :shard \
             ORDER BY r.subject_id, r.kind, r.object_id",
        )?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":soff": shard.symbol_offset,
                    ":eoff": shard.evidence_offset,
                    ":bc": shard.build_context_id,
                },
                read_relation_row,
            )?;
            for row in rows {
                out.push(relation_from_row(row?)?);
            }
        }
        Ok(out)
    }

    /// Every call site stored in `snapshot`, ordered by virtual id,
    /// regardless of caller.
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
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {CALL_SITE_COLUMNS} FROM call_sites cs \
             WHERE cs.shard_id = :shard ORDER BY cs.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":csoff": shard.call_site_offset,
                    ":soff": shard.symbol_offset,
                    ":foff": shard.fact_file_offset,
                    ":toff": shard.fact_type_offset,
                    ":eoff": shard.evidence_offset,
                    ":bc": shard.build_context_id,
                },
                read_call_site_row,
            )?;
            for row in rows {
                out.push(call_site_from_row(row?)?);
            }
        }
        Ok(out)
    }

    /// Every call target stored in `snapshot`, ordered by
    /// `(call_site_offset, call_site, target)`, regardless of which call
    /// site it belongs to.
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
        let mut stmt = guard.prepare_cached(
            "SELECT ct.call_site_id + :csoff, ct.target_id + :soff, \
                    ct.modality, ct.evidence_id + :eoff \
             FROM call_targets ct WHERE ct.shard_id = :shard \
             ORDER BY ct.call_site_id, ct.target_id",
        )?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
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
            for row in rows {
                let (call_site_id, target_id, modality, evidence_id) = row?;
                out.push(CallTargetFact {
                    call_site: sql_to_call_site_id(call_site_id)?,
                    target: sql_to_symbol_id(target_id)?,
                    modality: enum_from_text(&modality)?,
                    evidence: sql_to_evidence_id(evidence_id)?,
                });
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
            "SELECT {EVIDENCE_COLUMNS} FROM evidence e WHERE e.shard_id = :shard ORDER BY e.id"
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

    /// Every symbol stored in `snapshot`, paired with the
    /// [`SemanticAuthority`] recorded on its evidence, ordered by virtual
    /// symbol id.
    ///
    /// A [`SymbolFact`] carries only an [`EvidenceId`]; Phase 5
    /// normalization (`codekb-normalize`) needs each symbol's authority to
    /// pick a stable-key group's canonical representative
    /// (docs/semantic-model.md section 8), so this joins through to
    /// `evidence.semantic_authority` here instead of making every caller of
    /// [`Store::all_symbols`] do it. The join to `evidence` is by shard and
    /// shard-local id (`e.shard_id = s.shard_id AND e.id = s.evidence_id`)
    /// rather than by virtual id, since both tables live in the very same
    /// shard already -- there is no need to synthesize and re-compare
    /// virtual ids just to join two rows that are already co-located.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::Corruption`] if a stored row cannot be reconstructed.
    pub fn symbols_with_authority(
        &self,
        snapshot: SnapshotId,
    ) -> Result<Vec<(SymbolFact, SemanticAuthority)>, StoreError> {
        let guard = self.lock()?;
        let shards = snapshot_shard_entries(&guard, snapshot)?;
        let mut stmt = guard.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS}, e.semantic_authority
             FROM symbols s
             JOIN evidence e ON e.shard_id = s.shard_id AND e.id = s.evidence_id
             WHERE s.shard_id = :shard
             ORDER BY s.id"
        ))?;
        let mut out = Vec::new();
        for shard in &shards {
            let rows = stmt.query_map(
                named_params! {
                    ":shard": shard.shard_id,
                    ":soff": shard.symbol_offset,
                    ":foff": shard.fact_file_offset,
                    ":eoff": shard.evidence_offset,
                    ":bc": shard.build_context_id,
                },
                |row| Ok((read_symbol_row(row)?, row.get::<_, String>(19)?)),
            )?;
            for row in rows {
                let (symbol_row, authority) = row?;
                out.push((symbol_from_row(symbol_row)?, enum_from_text(&authority)?));
            }
        }
        Ok(out)
    }
}

/// The `symbols` bulk-reader column list, shared by every reader that
/// selects a full [`SymbolFact`] row (translating every family a symbol row
/// references to its virtual id): [`Store::all_symbols`],
/// [`Store::symbol_by_qualified_name`], and [`Store::symbols_with_authority`]
/// (which appends its own `e.semantic_authority` column after this list).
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
const SYMBOL_COLUMNS: &str = "s.id + :soff, \
     s.stable_schema_version, s.stable_language, s.stable_package, s.stable_semantic_path, \
     s.stable_kind, s.stable_fingerprint, s.language, s.kind, s.display_name, s.qualified_name, \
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

/// The `evidence` bulk-reader column list, used by [`Store::all_evidence`]
/// (see [`SYMBOL_COLUMNS`]'s doc comment for why every offset is a named
/// parameter rather than a `snapshot_shards` join column).
const EVIDENCE_COLUMNS: &str = "e.id + :eoff, \
     e.source_file_id + :foff, e.source_start_line, e.source_start_col, \
     e.source_end_line, e.source_end_col, \
     e.expansion_file_id + :foff, e.expansion_start_line, e.expansion_start_col, \
     e.expansion_end_line, e.expansion_end_col, \
     e.origin, e.extractor_version, :bc, e.semantic_authority";

/// One `snapshot_shards` row, as needed by every bulk reader that walks
/// `snapshot`'s whole shard list (see [`snapshot_shard_entries`]).
struct ShardEntry {
    shard_id: i64,
    build_context_id: i64,
    symbol_offset: i64,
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
fn snapshot_shard_entries(
    conn: &Connection,
    snapshot: SnapshotId,
) -> Result<Vec<ShardEntry>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let mut stmt = conn.prepare_cached(
        "SELECT shard_id, build_context_id, symbol_offset, evidence_offset, \
                call_site_offset, fact_file_offset, fact_type_offset
         FROM snapshot_shards WHERE snapshot_id = ?1 ORDER BY symbol_offset",
    )?;
    let rows = stmt.query_map(params![snapshot_sql], read_shard_entry)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Finds the shard-local locus of virtual symbol id `symbol` within
/// `snapshot`, by scanning `snapshot`'s (small -- bounded by its own
/// build-context count) `snapshot_shards` rows for the one whose
/// `[symbol_offset, symbol_offset + symbol_count)` range contains it.
/// Returns that shard's full [`ShardEntry`] (every narrow reader below needs
/// more than just its id to translate its own query's other columns) plus
/// `symbol`'s shard-local id.
///
/// Returns `Ok(None)` if no shard's range contains `symbol` (an unknown or
/// out-of-range id): every narrow reader that calls this treats that the
/// same way it would treat "no rows found" for a plain filter, rather than
/// as an error.
fn locate_symbol(
    conn: &Connection,
    snapshot: SnapshotId,
    symbol: SymbolId,
) -> Result<Option<(ShardEntry, i64)>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let virtual_id = i64::from(symbol.0);
    conn.query_row(
        "SELECT ss.shard_id, ss.build_context_id, ss.symbol_offset, ss.evidence_offset,
                ss.call_site_offset, ss.fact_file_offset, ss.fact_type_offset
         FROM snapshot_shards ss JOIN shards sh ON sh.id = ss.shard_id
         WHERE ss.snapshot_id = ?1
           AND ?2 >= ss.symbol_offset AND ?2 < ss.symbol_offset + sh.symbol_count",
        params![snapshot_sql, virtual_id],
        read_shard_entry,
    )
    .optional()
    .map_err(StoreError::from)?
    .map(|entry| {
        let local = virtual_id
            .checked_sub(entry.symbol_offset)
            .ok_or(StoreError::IdOverflow)?;
        Ok((entry, local))
    })
    .transpose()
}

/// Like [`locate_symbol`], for a virtual call-site id.
fn locate_call_site(
    conn: &Connection,
    snapshot: SnapshotId,
    call_site: CallSiteId,
) -> Result<Option<(ShardEntry, i64)>, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    let virtual_id = i64::from(call_site.0);
    conn.query_row(
        "SELECT ss.shard_id, ss.build_context_id, ss.symbol_offset, ss.evidence_offset,
                ss.call_site_offset, ss.fact_file_offset, ss.fact_type_offset
         FROM snapshot_shards ss JOIN shards sh ON sh.id = ss.shard_id
         WHERE ss.snapshot_id = ?1
           AND ?2 >= ss.call_site_offset AND ?2 < ss.call_site_offset + sh.call_site_count",
        params![snapshot_sql, virtual_id],
        read_shard_entry,
    )
    .optional()
    .map_err(StoreError::from)?
    .map(|entry| {
        let local = virtual_id
            .checked_sub(entry.call_site_offset)
            .ok_or(StoreError::IdOverflow)?;
        Ok((entry, local))
    })
    .transpose()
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
        "SELECT COUNT(*) FROM {table} f JOIN snapshot_shards ss ON f.shard_id = ss.shard_id \
         WHERE ss.snapshot_id = ?1"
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
fn write_shard(
    tx: &Connection,
    snapshot: SnapshotId,
    shard: &PreparedShard<'_>,
    extractor_version: &str,
    protocol_version: Option<u32>,
) -> Result<(), StoreError> {
    let (language, identity_hash) = build_context_identity(tx, snapshot, shard.build_context)?;
    let symbol_count = i64_from_len(shard.symbols.len())?;
    let evidence_count = i64_from_len(shard.evidence.len())?;
    let call_site_count = i64_from_len(shard.call_sites.len())?;
    let fact_file_count = i64_from_len(shard.files.len())?;
    let fact_type_count = i64_from_len(shard.types.len())?;

    let shard_id = insert_shard_row(
        tx,
        &language,
        &identity_hash,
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
    for evidence in &shard.evidence {
        insert_evidence(tx, shard_id, snapshot, evidence, &shard.file_map)?;
    }
    for symbol in &shard.symbols {
        insert_symbol(tx, shard_id, snapshot, symbol, &shard.file_map)?;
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
) -> Result<(), StoreError> {
    let id = evidence_id_to_sql(evidence.id)?;
    let source = span_to_sql_opt(evidence.source_span.as_ref(), file_map);
    let expansion = span_to_sql_opt(evidence.expansion_span.as_ref(), file_map);
    let origin = enum_to_text(&evidence.origin)?;
    let semantic_authority = enum_to_text(&evidence.semantic_authority)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO evidence (
            shard_id, id,
            source_file_id, source_start_line, source_start_col, source_end_line, source_end_col,
            expansion_file_id, expansion_start_line, expansion_start_col, expansion_end_line, expansion_end_col,
            origin, extractor_version, semantic_authority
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
            origin,
            evidence.extractor_version,
            semantic_authority,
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
) -> Result<(), StoreError> {
    let id = i64::from(symbol.id.0);
    let stable = &symbol.stable_key;
    let stable_schema_version = i64::from(stable.schema_version);
    let stable_language = language_to_text(stable.language);
    let stable_kind = enum_to_text(&stable.kind)?;
    let stable_fingerprint = format!("{:032x}", stable.signature_fingerprint);
    let language = language_to_text(symbol.language);
    let kind = enum_to_text(&symbol.kind)?;
    let definition = span_to_sql_opt(symbol.definition.as_ref(), file_map);
    let visibility = enum_to_text(&symbol.visibility)?;
    let evidence_sql = evidence_id_to_sql(symbol.evidence)?;

    let mut stmt = tx.prepare_cached(
        "INSERT INTO symbols (
            shard_id, id,
            stable_schema_version, stable_language, stable_package, stable_semantic_path,
            stable_kind, stable_fingerprint,
            language, kind, display_name, qualified_name,
            def_file_id, def_start_line, def_start_col, def_end_line, def_end_col,
            visibility, evidence_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
    )?;
    map_duplicate(
        stmt.execute(params![
            shard_id,
            id,
            stable_schema_version,
            stable_language,
            stable.package_or_crate,
            stable.semantic_path,
            stable_kind,
            stable_fingerprint,
            language,
            kind,
            symbol.display_name,
            symbol.qualified_name,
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
