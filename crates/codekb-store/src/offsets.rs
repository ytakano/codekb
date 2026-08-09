//! Per-snapshot fact-family id offsetting.
//!
//! [`Store::ingest_batch`] stores every fact id exactly as an extractor
//! assigned it (see that method's doc comment). Every extractor session --
//! one `codekb-clang-driver` invocation per C++ translation unit, one
//! `codekb-ra-worker` invocation per Rust crate instance -- allocates its
//! own [`codekb_schema::SymbolId`]/[`codekb_schema::CallSiteId`]/
//! [`codekb_schema::EvidenceId`]/[`codekb_schema::FileId`]/
//! [`codekb_schema::TypeId`] counters starting at zero. Ingesting two such
//! sessions' batches into the *same* snapshot therefore collides on the
//! `(snapshot_id, id)` primary key the fact tables use the moment two
//! sessions both use, say, `SymbolId(0)` -- which is the common case, not an
//! edge case: a Rust package with both a `lib` and a `bin` target produces
//! two crate-instance build contexts in one `codekb update`, and a C++
//! project with more than one `compile_commands.json` entry produces one
//! build context (and driver invocation) per translation unit.
//!
//! [`FactOffsets`] fixes this by keeping a running, per-family "next free
//! id" counter for the whole snapshot: [`FactOffsets::shift`] rewrites one
//! batch's ids (and every cross-reference to them -- relation subjects and
//! objects, call sites' callers/declared targets/receiver types, call
//! targets, evidence links, span file ids, ...) by the offsets accumulated
//! so far, then advances those offsets past everything the batch now uses,
//! so the next call is safe against it. Callers ingesting more than one
//! batch into one snapshot (`codekb-cli`'s update orchestration) thread one
//! [`FactOffsets`] through every [`Store::ingest_batch`] call for that
//! snapshot; a caller that ingests exactly one batch per snapshot needs
//! none of this (all-zero offsets are a no-op).
//!
//! [`offset_batch`] is exposed on its own, independent of
//! [`FactOffsets::shift`]'s bookkeeping, so the pure id-rewrite is directly
//! unit-testable without needing a live [`Store`].
//!
//! # Offsets advance past the highest id, never by row count
//!
//! [`FactOffsets::shift`] advances each family's offset to one past the
//! LARGEST id the just-shifted batch uses. Advancing by row count is only
//! equivalent for dense, 0-based batches (what a fresh extractor session
//! emits); the incremental-update reuse path re-ingests shard batches
//! reconstructed from a previous snapshot, whose ids are sparse and far
//! from 0-based, and count-based advancement let a later batch's shifted
//! range overlap an earlier one's (found by dogfooding on 2026-08-09 as a
//! duplicate-fact ingestion failure during incremental self-update).
//! Max-based advancement is monotone and correct for both shapes; sparse
//! batches merely leave unused ids in the merged space.

use codekb_schema::{
    CallSiteFact, CallSiteId, CallTargetFact, Evidence, EvidenceId, FactBatch, FileId,
    RelationFact, SnapshotId, SourceSpan, SymbolFact, SymbolId, TypeId,
};
use rusqlite::{Connection, params};

use crate::error::StoreError;
use crate::store::snapshot_id_to_sql;

/// Running per-fact-family id offsets for one snapshot; see the module
/// docs. All-zero (the [`Default`]) is a no-op, correct for the first batch
/// ingested into a snapshot.
///
/// **Deprecated for new callers as of the `Store::ingest_session`/
/// `Store::reuse_session` seam** (`plan/codekb.md`'s O-3 shard-sharing
/// redesign, commit 1: "move fact-id offset management from callers into
/// `codekb-store`"): every *production* caller that used to thread a
/// `FactOffsets` through a sequence of `ingest_batch`/`copy_shard` calls
/// itself now calls [`crate::Store::ingest_session`]/
/// [`crate::Store::reuse_session`] instead, which derive the equivalent
/// offsets internally (via [`derive_offsets`]) from the snapshot's own
/// stored state -- see those methods' doc comments for the equivalence
/// argument. This type stays `pub` rather than `pub(crate)` only because one
/// pre-existing test fixture outside this crate
/// (`codekb-cli`'s `commands::update::incremental::tests`) still constructs
/// a multi-shard snapshot with it directly; new code should prefer
/// `ingest_session`/`reuse_session` and never construct a `FactOffsets`
/// itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FactOffsets {
    /// Offset added to every [`FileId`].
    pub files: u32,
    /// Offset added to every [`TypeId`].
    pub types: u32,
    /// Offset added to every [`SymbolId`].
    pub symbols: u32,
    /// Offset added to every [`CallSiteId`].
    pub call_sites: u32,
    /// Offset added to every [`EvidenceId`].
    pub evidence: u64,
}

impl FactOffsets {
    /// Rewrites every id and cross-reference in `batch` in place by the
    /// current value of `self` (via [`offset_batch`]), then advances every
    /// field of `self` past everything `batch` now uses, so a later call
    /// with the same `self` cannot collide with this batch.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdOverflow`] if rewriting an id, or advancing
    /// an offset, would not fit its storage width.
    pub fn shift(&mut self, batch: &mut FactBatch) -> Result<(), StoreError> {
        offset_batch(batch, self)?;
        // Advance each family's offset PAST the highest id the shifted batch
        // actually uses — never by the batch's row count. A freshly extracted
        // session is dense and 0-based, where count and max+1 coincide, but a
        // REUSED shard batch (commands::update::incremental) carries sparse,
        // non-0-based ids from the previous snapshot; advancing by count
        // there left later batches overlapping this one's id range and
        // failing ingestion with duplicate-fact conflicts (dogfooding
        // regression, 2026-08-09: incremental self-update of this repository
        // collided on fact_types).
        if let Some(max) = batch.files.iter().map(|file| file.id.0).max() {
            self.files = add_u32(max, 1)?;
        }
        if let Some(max) = batch.types.iter().map(|ty| ty.id.0).max() {
            self.types = add_u32(max, 1)?;
        }
        if let Some(max) = batch.symbols.iter().map(|symbol| symbol.id.0).max() {
            self.symbols = add_u32(max, 1)?;
        }
        if let Some(max) = batch.call_sites.iter().map(|site| site.id.0).max() {
            self.call_sites = add_u32(max, 1)?;
        }
        if let Some(max) = batch.evidence.iter().map(|evidence| evidence.id.0).max() {
            self.evidence = add_u64(max, 1)?;
        }
        Ok(())
    }
}

/// Rewrites every id and cross-reference in `batch` in place, adding
/// `offsets`'s per-family value to it. Pure with respect to `offsets`: it
/// never mutates it (see [`FactOffsets::shift`] for the paired
/// bookkeeping that does).
///
/// # Errors
///
/// Returns [`StoreError::IdOverflow`] if any rewritten id would not fit its
/// storage width.
pub(crate) fn offset_batch(batch: &mut FactBatch, offsets: &FactOffsets) -> Result<(), StoreError> {
    for file in &mut batch.files {
        file.id = shift_file_id(file.id, offsets)?;
    }
    for ty in &mut batch.types {
        ty.id = shift_type_id(ty.id, offsets)?;
        if let Some(symbol) = &mut ty.symbol {
            *symbol = shift_symbol_id(*symbol, offsets)?;
        }
    }
    for evidence in &mut batch.evidence {
        shift_evidence_in_place(evidence, offsets)?;
    }
    for symbol in &mut batch.symbols {
        shift_symbol_in_place(symbol, offsets)?;
    }
    for relation in &mut batch.relations {
        shift_relation_in_place(relation, offsets)?;
    }
    for call_site in &mut batch.call_sites {
        shift_call_site_in_place(call_site, offsets)?;
    }
    for call_target in &mut batch.call_targets {
        shift_call_target_in_place(call_target, offsets)?;
    }
    Ok(())
}

/// Derives the [`FactOffsets`] `snapshot` would have accumulated by now
/// under today's threaded-offsets scheme, by reading `snapshot`'s own
/// stored state instead of requiring a caller to have replayed every
/// previous [`FactOffsets::shift`]/[`crate::Store::copy_shard`] call itself.
///
/// # Why `MAX(id) + 1` (`0` when the table is empty) is exactly the
/// threaded value
///
/// [`FactOffsets::default()`] -- all zero -- is exactly `MAX(id) + 1` over
/// an empty snapshot (there is no id, so the "next free id" is `0`). Every
/// write that has ever advanced a threaded `FactOffsets` since then keeps
/// the invariant: [`FactOffsets::shift`] (run before every extractor-batch
/// [`crate::Store::ingest_batch`] call) advances each family's field to one
/// past the *maximum* id the just-shifted batch uses -- literally
/// `MAX(id) + 1` for the ids that batch just added, on top of whatever the
/// family's offset already was. [`crate::Store::copy_shard`]'s count-based
/// advance is the same thing in different arithmetic: that method's own doc
/// comment proves its dense `[off, off + count)` output range makes
/// "advance by count" and "advance past the max id written" identical.
/// Since both of `FactOffsets`'s only two producers preserve "offset ==
/// `MAX(id) + 1` over everything written to this snapshot's family so far",
/// the invariant holds by induction at every point in a `codekb update`
/// run, and `derive_offsets` computing it directly from `snapshot`'s
/// current rows recovers exactly the value a threaded `FactOffsets` would
/// hold at that same point -- without the caller ever constructing one.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on database failure, or
/// [`StoreError::IdOverflow`] if a table's maximum id (plus one) does not
/// fit its storage width -- not expected in practice, since every id
/// already fit when it was written, but propagated rather than assumed.
pub(crate) fn derive_offsets(
    conn: &Connection,
    snapshot: SnapshotId,
) -> Result<FactOffsets, StoreError> {
    let snapshot_sql = snapshot_id_to_sql(snapshot)?;
    Ok(FactOffsets {
        files: next_id_u32(conn, "fact_files", snapshot_sql)?,
        types: next_id_u32(conn, "fact_types", snapshot_sql)?,
        symbols: next_id_u32(conn, "symbols", snapshot_sql)?,
        call_sites: next_id_u32(conn, "call_sites", snapshot_sql)?,
        evidence: next_id_u64(conn, "evidence", snapshot_sql)?,
    })
}

/// One [`derive_offsets`] step: `MAX(id) + 1` over `table`'s rows in
/// `snapshot` (`0` if there are none), as a `u32`. `table` is always one of
/// `derive_offsets`'s own hardcoded fact-table names, never caller-supplied,
/// so building the statement text with `format!` carries no injection risk
/// (mirrors `facts.rs`'s `count_rows`).
fn next_id_u32(
    conn: &Connection,
    table: &'static str,
    snapshot_sql: i64,
) -> Result<u32, StoreError> {
    let sql = format!("SELECT COALESCE(MAX(id), -1) FROM {table} WHERE snapshot_id = ?1");
    let max: i64 = conn.query_row(&sql, params![snapshot_sql], |row| row.get(0))?;
    let next = max.checked_add(1).ok_or(StoreError::IdOverflow)?;
    u32::try_from(next).map_err(|_| StoreError::IdOverflow)
}

/// Like [`next_id_u32`], for the one `u64`-offset family (evidence).
fn next_id_u64(
    conn: &Connection,
    table: &'static str,
    snapshot_sql: i64,
) -> Result<u64, StoreError> {
    let sql = format!("SELECT COALESCE(MAX(id), -1) FROM {table} WHERE snapshot_id = ?1");
    let max: i64 = conn.query_row(&sql, params![snapshot_sql], |row| row.get(0))?;
    let next = max.checked_add(1).ok_or(StoreError::IdOverflow)?;
    u64::try_from(next).map_err(|_| StoreError::IdOverflow)
}

fn shift_file_id(id: FileId, offsets: &FactOffsets) -> Result<FileId, StoreError> {
    add_u32(id.0, offsets.files).map(FileId)
}

fn shift_type_id(id: TypeId, offsets: &FactOffsets) -> Result<TypeId, StoreError> {
    add_u32(id.0, offsets.types).map(TypeId)
}

fn shift_symbol_id(id: SymbolId, offsets: &FactOffsets) -> Result<SymbolId, StoreError> {
    add_u32(id.0, offsets.symbols).map(SymbolId)
}

fn shift_call_site_id(id: CallSiteId, offsets: &FactOffsets) -> Result<CallSiteId, StoreError> {
    add_u32(id.0, offsets.call_sites).map(CallSiteId)
}

fn shift_evidence_id(id: EvidenceId, offsets: &FactOffsets) -> Result<EvidenceId, StoreError> {
    add_u64(id.0, offsets.evidence).map(EvidenceId)
}

fn shift_span_in_place(
    span: &mut Option<SourceSpan>,
    offsets: &FactOffsets,
) -> Result<(), StoreError> {
    if let Some(span) = span {
        span.file = shift_file_id(span.file, offsets)?;
    }
    Ok(())
}

fn shift_evidence_in_place(
    evidence: &mut Evidence,
    offsets: &FactOffsets,
) -> Result<(), StoreError> {
    evidence.id = shift_evidence_id(evidence.id, offsets)?;
    shift_span_in_place(&mut evidence.source_span, offsets)?;
    shift_span_in_place(&mut evidence.expansion_span, offsets)?;
    // `evidence.build_context` is a `Store`-assigned dense id, already
    // unique per snapshot regardless of which extractor session produced
    // this evidence record; it is never rewritten here.
    Ok(())
}

fn shift_symbol_in_place(symbol: &mut SymbolFact, offsets: &FactOffsets) -> Result<(), StoreError> {
    symbol.id = shift_symbol_id(symbol.id, offsets)?;
    shift_span_in_place(&mut symbol.definition, offsets)?;
    symbol.evidence = shift_evidence_id(symbol.evidence, offsets)?;
    Ok(())
}

fn shift_relation_in_place(
    relation: &mut RelationFact,
    offsets: &FactOffsets,
) -> Result<(), StoreError> {
    relation.subject = shift_symbol_id(relation.subject, offsets)?;
    relation.object = shift_symbol_id(relation.object, offsets)?;
    relation.evidence = shift_evidence_id(relation.evidence, offsets)?;
    Ok(())
}

fn shift_call_site_in_place(
    call_site: &mut CallSiteFact,
    offsets: &FactOffsets,
) -> Result<(), StoreError> {
    call_site.id = shift_call_site_id(call_site.id, offsets)?;
    call_site.caller = shift_symbol_id(call_site.caller, offsets)?;
    call_site.span.file = shift_file_id(call_site.span.file, offsets)?;
    if let Some(target) = call_site.declared_target {
        call_site.declared_target = Some(shift_symbol_id(target, offsets)?);
    }
    if let Some(receiver) = call_site.receiver_type {
        call_site.receiver_type = Some(shift_type_id(receiver, offsets)?);
    }
    call_site.evidence = shift_evidence_id(call_site.evidence, offsets)?;
    Ok(())
}

fn shift_call_target_in_place(
    call_target: &mut CallTargetFact,
    offsets: &FactOffsets,
) -> Result<(), StoreError> {
    call_target.call_site = shift_call_site_id(call_target.call_site, offsets)?;
    call_target.target = shift_symbol_id(call_target.target, offsets)?;
    call_target.evidence = shift_evidence_id(call_target.evidence, offsets)?;
    Ok(())
}

fn add_u32(base: u32, offset: u32) -> Result<u32, StoreError> {
    base.checked_add(offset).ok_or(StoreError::IdOverflow)
}

fn add_u64(base: u64, offset: u64) -> Result<u64, StoreError> {
    base.checked_add(offset).ok_or(StoreError::IdOverflow)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use codekb_schema::{
        BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness,
        DispatchKind, EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId,
        Language, RelationFact, RelationKind, Resolution, SemanticAuthority, SourceSpan,
        StableSymbolKey, SymbolFact, SymbolId, SymbolKind, TypeFact, TypeId, Visibility,
    };

    use super::{FactOffsets, offset_batch};
    use crate::error::StoreError;

    fn sample_span(file: u32) -> SourceSpan {
        SourceSpan {
            file: FileId(file),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 2,
        }
    }

    fn sample_batch() -> FactBatch {
        let build_context = BuildContextId(0);
        FactBatch {
            files: vec![FileFact {
                id: FileId(0),
                relative_path: "src/lib.rs".to_owned(),
            }],
            types: vec![TypeFact {
                id: TypeId(0),
                name: "app::Base".to_owned(),
                symbol: Some(SymbolId(0)),
            }],
            symbols: vec![SymbolFact {
                id: SymbolId(0),
                stable_key: StableSymbolKey {
                    schema_version: 1,
                    language: Language::Rust,
                    package_or_crate: "app".to_owned(),
                    semantic_path: "app::f".to_owned(),
                    kind: SymbolKind::Function,
                    signature_fingerprint: 0,
                },
                language: Language::Rust,
                kind: SymbolKind::Function,
                display_name: "f".to_owned(),
                qualified_name: "app::f".to_owned(),
                definition: Some(sample_span(0)),
                build_context,
                visibility: Visibility::Public,
                evidence: EvidenceId(0),
            }],
            relations: vec![RelationFact {
                subject: SymbolId(0),
                kind: RelationKind::Contains,
                object: SymbolId(0),
                build_context,
                evidence: EvidenceId(0),
            }],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: sample_span(0),
                dispatch: DispatchKind::RustInherentMethod,
                declared_target: Some(SymbolId(0)),
                receiver_type: Some(TypeId(0)),
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context,
                evidence: EvidenceId(0),
            }],
            call_targets: vec![CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(0),
                modality: EdgeModality::May,
                evidence: EvidenceId(0),
            }],
            evidence: vec![Evidence {
                id: EvidenceId(0),
                source_span: Some(sample_span(0)),
                expansion_span: Some(sample_span(0)),
                origin: FactOrigin::RustAnalyzer,
                extractor_version: "1.0.0".to_owned(),
                build_context,
                semantic_authority: SemanticAuthority::CompilerResolved,
            }],
        }
    }

    #[test]
    fn zero_offsets_are_a_no_op() {
        let mut batch = sample_batch();
        let original = batch.clone();
        offset_batch(&mut batch, &FactOffsets::default()).unwrap();
        assert_eq!(batch, original);
    }

    #[test]
    fn offset_batch_shifts_every_id_and_cross_reference() {
        let mut batch = sample_batch();
        let offsets = FactOffsets {
            files: 10,
            types: 20,
            symbols: 30,
            call_sites: 40,
            evidence: 50,
        };
        offset_batch(&mut batch, &offsets).unwrap();

        assert_eq!(batch.files[0].id, FileId(10));
        assert_eq!(batch.types[0].id, TypeId(20));
        assert_eq!(batch.types[0].symbol, Some(SymbolId(30)));

        let symbol = &batch.symbols[0];
        assert_eq!(symbol.id, SymbolId(30));
        assert_eq!(symbol.definition.unwrap().file, FileId(10));
        assert_eq!(symbol.evidence, EvidenceId(50));

        let relation = &batch.relations[0];
        assert_eq!(relation.subject, SymbolId(30));
        assert_eq!(relation.object, SymbolId(30));
        assert_eq!(relation.evidence, EvidenceId(50));

        let call_site = &batch.call_sites[0];
        assert_eq!(call_site.id, CallSiteId(40));
        assert_eq!(call_site.caller, SymbolId(30));
        assert_eq!(call_site.span.file, FileId(10));
        assert_eq!(call_site.declared_target, Some(SymbolId(30)));
        assert_eq!(call_site.receiver_type, Some(TypeId(20)));
        assert_eq!(call_site.evidence, EvidenceId(50));

        let call_target = &batch.call_targets[0];
        assert_eq!(call_target.call_site, CallSiteId(40));
        assert_eq!(call_target.target, SymbolId(30));
        assert_eq!(call_target.evidence, EvidenceId(50));

        let evidence = &batch.evidence[0];
        assert_eq!(evidence.id, EvidenceId(50));
        assert_eq!(evidence.source_span.unwrap().file, FileId(10));
        assert_eq!(evidence.expansion_span.unwrap().file, FileId(10));
        // Build context ids are store-assigned, never rewritten.
        assert_eq!(evidence.build_context, BuildContextId(0));
    }

    #[test]
    fn sparse_non_zero_based_batches_do_not_collide() {
        // Regression (dogfooding 2026-08-09): reused shard batches carry
        // previous-snapshot ids. With count-based offset advancement, batch
        // A {10, 11} advanced the offset to 2, and batch B {9} shifted to
        // 11 — colliding with A. Max-based advancement keeps them disjoint.
        let mut offsets = FactOffsets::default();

        let mut batch_a = FactBatch {
            files: vec![
                FileFact {
                    id: FileId(10),
                    relative_path: "a0".to_owned(),
                },
                FileFact {
                    id: FileId(11),
                    relative_path: "a1".to_owned(),
                },
            ],
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        };
        offsets.shift(&mut batch_a).expect("shift batch a");

        let mut batch_b = FactBatch {
            files: vec![FileFact {
                id: FileId(9),
                relative_path: "b0".to_owned(),
            }],
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        };
        offsets.shift(&mut batch_b).expect("shift batch b");

        let mut seen: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for file in batch_a.files.iter().chain(batch_b.files.iter()) {
            assert!(
                seen.insert(file.id.0),
                "file id {} assigned twice across batches",
                file.id.0
            );
        }
    }

    #[test]
    fn shift_advances_offsets_past_the_batch_just_shifted() {
        let mut offsets = FactOffsets::default();
        let mut first = sample_batch();
        offsets.shift(&mut first).unwrap();
        assert_eq!(first.symbols[0].id, SymbolId(0));

        let mut second = sample_batch();
        offsets.shift(&mut second).unwrap();
        // The second batch's (originally colliding) ids must now be
        // disjoint from the first's.
        assert_ne!(second.symbols[0].id, first.symbols[0].id);
        assert_eq!(second.symbols[0].id, SymbolId(1));
        assert_eq!(second.files[0].id, FileId(1));
        assert_eq!(second.types[0].id, TypeId(1));
        assert_eq!(second.call_sites[0].id, CallSiteId(1));
        assert_eq!(second.evidence[0].id, EvidenceId(1));
    }

    #[test]
    fn id_overflow_is_reported_not_wrapped() {
        let mut batch = sample_batch();
        batch.symbols[0].id = SymbolId(u32::MAX);
        let offsets = FactOffsets {
            symbols: 1,
            ..FactOffsets::default()
        };
        let err = offset_batch(&mut batch, &offsets).unwrap_err();
        assert!(matches!(err, StoreError::IdOverflow));
    }
}
