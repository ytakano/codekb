//! Shard-level fact reconstruction for incremental updates (plan/codekb.md
//! Phase 11: "reuse unchanged shard facts").
//!
//! A "shard" is every fact ingested for one build context — the C++
//! translation unit or Rust crate instance that context represents
//! ([`codekb_schema::SemanticShardKey`]). [`Store::shard_batch`]
//! reconstructs one shard's [`FactBatch`] from an already-ingested snapshot,
//! so `codekb update` can copy it, retagged onto a fresh build context
//! ([`retag_context`]), into a new snapshot when nothing that shard depends
//! on has changed, instead of re-running the extractor.
//!
//! # Which facts belong to a shard
//!
//! [`codekb_schema::SymbolFact`], [`codekb_schema::RelationFact`],
//! [`codekb_schema::CallSiteFact`], and [`codekb_schema::Evidence`] all carry
//! `build_context` directly, so membership is a plain filter. Call targets
//! ([`codekb_schema::CallTargetFact`]) do not — plan section 7.4's `struct
//! CallTargetFact` only names its owning [`codekb_schema::CallSiteId`] — so a
//! call target belongs to a shard exactly when its call site does.
//! `files`/`types` are session-wide extractor tables
//! ([`Store::fact_files`]/[`Store::fact_types`]) shared by every shard in a
//! snapshot; a shard's slice of each is whatever a span or `receiver_type`
//! inside the shard's own facts actually references.

use std::collections::BTreeSet;

use codekb_schema::{BuildContextId, CallSiteId, FactBatch, FileId, SnapshotId, TypeFact, TypeId};

use crate::error::StoreError;
use crate::store::Store;

impl Store {
    /// Reconstructs the [`FactBatch`] shard belonging to `context` within
    /// `snapshot`: every symbol, relation, call site, and evidence record
    /// whose `build_context` is `context`; every call target of one of
    /// those call sites; and the slice of `snapshot`'s extractor file/type
    /// tables (`fact_files`/`fact_types`) that shard's facts reference.
    ///
    /// Ordering is deterministic: every fact family is filtered from its
    /// `Store::all_*`/`fact_*` reader, each of which already orders by ID
    /// (or, for call targets, `(call_site, target)`), and filtering
    /// preserves that order.
    ///
    /// A [`TypeFact`] included here keeps its `symbol` link only when that
    /// symbol is itself part of this shard (its `build_context` is
    /// `context`); a type whose interning symbol lives in a different
    /// context (or was never turned into a symbol at all) gets `symbol:
    /// None` here rather than a dangling reference into a shard that will
    /// not necessarily travel with it. This is the one field
    /// [`Store::shard_batch`] does not reproduce byte-for-byte from the
    /// original batch, and it is a deliberate, documented narrowing, not a
    /// bug: a type record only ever needs its `symbol` link to survive
    /// shard-reuse when the type and its owning symbol are reused together.
    ///
    /// # Errors
    ///
    /// Returns any [`StoreError`] the underlying `Store::all_*`/`fact_*`
    /// readers can return.
    pub fn shard_batch(
        &self,
        snapshot: SnapshotId,
        context: BuildContextId,
    ) -> Result<FactBatch, StoreError> {
        let symbols: Vec<_> = self
            .all_symbols(snapshot)?
            .into_iter()
            .filter(|symbol| symbol.build_context == context)
            .collect();
        let relations: Vec<_> = self
            .all_relations(snapshot)?
            .into_iter()
            .filter(|relation| relation.build_context == context)
            .collect();
        let call_sites: Vec<_> = self
            .all_call_sites(snapshot)?
            .into_iter()
            .filter(|call_site| call_site.build_context == context)
            .collect();
        let evidence: Vec<_> = self
            .all_evidence(snapshot)?
            .into_iter()
            .filter(|record| record.build_context == context)
            .collect();

        let call_site_ids: BTreeSet<CallSiteId> =
            call_sites.iter().map(|call_site| call_site.id).collect();
        let call_targets: Vec<_> = self
            .all_call_targets(snapshot)?
            .into_iter()
            .filter(|target| call_site_ids.contains(&target.call_site))
            .collect();

        let mut file_ids: BTreeSet<FileId> = BTreeSet::new();
        for symbol in &symbols {
            if let Some(definition) = &symbol.definition {
                file_ids.insert(definition.file);
            }
        }
        for call_site in &call_sites {
            file_ids.insert(call_site.span.file);
        }
        for record in &evidence {
            if let Some(span) = &record.source_span {
                file_ids.insert(span.file);
            }
            if let Some(span) = &record.expansion_span {
                file_ids.insert(span.file);
            }
        }
        let files: Vec<_> = self
            .fact_files(snapshot)?
            .into_iter()
            .filter(|file| file_ids.contains(&file.id))
            .collect();

        let mut type_ids: BTreeSet<TypeId> = BTreeSet::new();
        for call_site in &call_sites {
            if let Some(receiver) = call_site.receiver_type {
                type_ids.insert(receiver);
            }
        }
        let symbol_ids: BTreeSet<_> = symbols.iter().map(|symbol| symbol.id).collect();
        let types: Vec<TypeFact> = self
            .fact_types(snapshot)?
            .into_iter()
            .filter(|ty| type_ids.contains(&ty.id))
            .map(|ty| TypeFact {
                symbol: ty.symbol.filter(|symbol| symbol_ids.contains(symbol)),
                ..ty
            })
            .collect();

        Ok(FactBatch {
            files,
            types,
            symbols,
            relations,
            call_sites,
            call_targets,
            evidence,
        })
    }
}

/// Rewrites every fact's `build_context` field in `batch` to `new_context`.
///
/// Used when reusing a shard's facts across snapshots (plan/codekb.md
/// Phase 11): [`Store::shard_batch`] reconstructs the shard tagged with its
/// *old* build context id, but the new snapshot interns a fresh
/// [`BuildContextId`] for the same logical context (dense ids are assigned
/// per snapshot in intern order, so old and new are not expected to
/// coincide), so every fact carrying a `build_context` field must be
/// retagged before the batch can be ingested into the new snapshot. Files,
/// types, and call targets carry no `build_context` field of their own and
/// are left unchanged.
pub fn retag_context(batch: &mut FactBatch, new_context: BuildContextId) {
    for symbol in &mut batch.symbols {
        symbol.build_context = new_context;
    }
    for relation in &mut batch.relations {
        relation.build_context = new_context;
    }
    for call_site in &mut batch.call_sites {
        call_site.build_context = new_context;
    }
    for record in &mut batch.evidence {
        record.build_context = new_context;
    }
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
        CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
        EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, Language,
        RelationFact, RelationKind, Resolution, SemanticAuthority, SourceSpan, StableSymbolKey,
        SymbolFact, SymbolId, SymbolKind, TypeFact, TypeId, Visibility,
    };

    use super::retag_context;
    use crate::{FactOffsets, Store};

    fn span(file: u32, line: u32) -> SourceSpan {
        SourceSpan {
            file: codekb_schema::FileId(file),
            start_line: line,
            start_col: 1,
            end_line: line,
            end_col: 10,
        }
    }

    fn key(path: &str, fingerprint: u128) -> StableSymbolKey {
        StableSymbolKey {
            schema_version: 1,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: path.to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: fingerprint,
        }
    }

    /// One shard's worth of facts: a symbol defined in `main_file`, a call
    /// site inside it whose receiver type is interned, a relation, and the
    /// evidence they share. `tag` disambiguates two shards' otherwise
    /// identical content (semantic path, file name) so a test asserting
    /// exact partition can tell them apart without relying on IDs, which
    /// `FactOffsets::shift` deliberately makes non-obvious.
    fn one_shard_batch(build_context: codekb_schema::BuildContextId, tag: &str) -> FactBatch {
        let main_file = FileFact {
            id: codekb_schema::FileId(0),
            relative_path: format!("src/{tag}.cpp"),
        };
        let symbol = SymbolFact {
            id: SymbolId(0),
            stable_key: key(&format!("app::{tag}"), 0x1),
            language: Language::Cxx,
            kind: SymbolKind::Function,
            display_name: tag.to_owned(),
            qualified_name: format!("app::{tag}"),
            definition: Some(span(0, 1)),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(0),
        };
        let ty = TypeFact {
            id: TypeId(0),
            name: format!("app::{tag}::Receiver"),
            symbol: Some(SymbolId(0)),
        };
        let call_site = CallSiteFact {
            id: CallSiteId(0),
            caller: SymbolId(0),
            span: span(0, 2),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: Some(TypeId(0)),
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context,
            evidence: EvidenceId(1),
        };
        let call_target = CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(0),
            modality: EdgeModality::May,
            evidence: EvidenceId(1),
        };
        let relation = RelationFact {
            subject: SymbolId(0),
            kind: RelationKind::Contains,
            object: SymbolId(0),
            build_context,
            evidence: EvidenceId(0),
        };
        let evidence_a = Evidence {
            id: EvidenceId(0),
            source_span: Some(span(0, 1)),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        let evidence_b = Evidence {
            id: EvidenceId(1),
            source_span: Some(span(0, 2)),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        FactBatch {
            files: vec![main_file],
            types: vec![ty],
            symbols: vec![symbol],
            relations: vec![relation],
            call_sites: vec![call_site],
            call_targets: vec![call_target],
            evidence: vec![evidence_a, evidence_b],
        }
    }

    fn open(tag: &str) -> Store {
        let path = std::env::temp_dir().join(format!(
            "codekb-store-reuse-test-{tag}-{}.sqlite3",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let candidate = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if std::fs::remove_file(&candidate).is_err() {
                // first run: nothing to clean up
            }
        }
        Store::open(&path).expect("open store")
    }

    #[test]
    fn shard_batch_reconstructs_an_exact_partition_of_two_ingested_shards() {
        let store = open("partition");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context_a = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern a");
        let context_b = store
            .intern_build_context(snapshot, Language::Cxx, "hash-b", "{}")
            .expect("intern b");

        let mut offsets = FactOffsets::default();
        let mut batch_a = one_shard_batch(context_a, "a");
        offsets.shift(&mut batch_a).expect("shift a");
        store.ingest_batch(snapshot, &batch_a).expect("ingest a");

        let mut batch_b = one_shard_batch(context_b, "b");
        offsets.shift(&mut batch_b).expect("shift b");
        store.ingest_batch(snapshot, &batch_b).expect("ingest b");

        let shard_a = store.shard_batch(snapshot, context_a).expect("shard a");
        let shard_b = store.shard_batch(snapshot, context_b).expect("shard b");

        // Exact partition: every fact from the ingested batches appears in
        // exactly one shard's reconstruction.
        assert_eq!(shard_a.symbols, batch_a.symbols);
        assert_eq!(shard_a.relations, batch_a.relations);
        assert_eq!(shard_a.call_sites, batch_a.call_sites);
        assert_eq!(shard_a.call_targets, batch_a.call_targets);
        assert_eq!(shard_a.evidence, batch_a.evidence);
        assert_eq!(shard_a.files, batch_a.files);
        assert_eq!(shard_a.types, batch_a.types);

        assert_eq!(shard_b.symbols, batch_b.symbols);
        assert_eq!(shard_b.relations, batch_b.relations);
        assert_eq!(shard_b.call_sites, batch_b.call_sites);
        assert_eq!(shard_b.call_targets, batch_b.call_targets);
        assert_eq!(shard_b.evidence, batch_b.evidence);
        assert_eq!(shard_b.files, batch_b.files);
        assert_eq!(shard_b.types, batch_b.types);

        // Union covers everything the snapshot holds; intersection is empty.
        let all_symbols = store.all_symbols(snapshot).expect("all symbols");
        assert_eq!(
            all_symbols.len(),
            shard_a.symbols.len() + shard_b.symbols.len()
        );
        let ids_a: std::collections::HashSet<_> =
            shard_a.symbols.iter().map(|symbol| symbol.id).collect();
        let ids_b: std::collections::HashSet<_> =
            shard_b.symbols.iter().map(|symbol| symbol.id).collect();
        assert!(ids_a.is_disjoint(&ids_b));

        let all_call_targets = store.all_call_targets(snapshot).expect("all call targets");
        assert_eq!(
            all_call_targets.len(),
            shard_a.call_targets.len() + shard_b.call_targets.len()
        );
    }

    #[test]
    fn shard_batch_drops_a_type_symbol_link_that_points_outside_the_shard() {
        let store = open("dangling-type-symbol");
        let snapshot = store.create_snapshot(1, "t").expect("create snapshot");
        let context = store
            .intern_build_context(snapshot, Language::Cxx, "hash-a", "{}")
            .expect("intern");

        let mut batch = one_shard_batch(context, "solo");
        // Point the type's `symbol` at an id that this batch never defines
        // as a symbol -- simulating a type interned in one context whose
        // owning symbol lives elsewhere.
        batch.types[0].symbol = Some(SymbolId(999));
        store.ingest_batch(snapshot, &batch).expect("ingest");

        let shard = store.shard_batch(snapshot, context).expect("shard");
        assert_eq!(shard.types.len(), 1);
        assert_eq!(shard.types[0].symbol, None);
    }

    #[test]
    fn retag_context_rewrites_every_build_context_field_and_nothing_else() {
        let context = codekb_schema::BuildContextId(0);
        let new_context = codekb_schema::BuildContextId(7);
        let mut batch = one_shard_batch(context, "x");
        let files_before = batch.files.clone();
        let types_before = batch.types.clone();
        let call_targets_before = batch.call_targets.clone();

        retag_context(&mut batch, new_context);

        assert!(
            batch
                .symbols
                .iter()
                .all(|symbol| symbol.build_context == new_context)
        );
        assert!(
            batch
                .relations
                .iter()
                .all(|relation| relation.build_context == new_context)
        );
        assert!(
            batch
                .call_sites
                .iter()
                .all(|call_site| call_site.build_context == new_context)
        );
        assert!(
            batch
                .evidence
                .iter()
                .all(|record| record.build_context == new_context)
        );
        // Fields with no `build_context` of their own are untouched.
        assert_eq!(batch.files, files_before);
        assert_eq!(batch.types, types_before);
        assert_eq!(batch.call_targets, call_targets_before);
    }
}
