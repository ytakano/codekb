//! Phase 5 normalization logic (plan/codekb.md Phase 5: "Semantic
//! Normalization and Unified Graph"): group a snapshot's session-local
//! symbols by [`StableSymbolKey`], pick each group's canonical
//! representative by authority precedence, assign dense norm ids
//! deterministically, and reconcile the extractor-local file table against
//! the snapshot's discovery-time file table.
//!
//! # This never touches per-context facts
//!
//! docs/semantic-model.md section 3.1: "Facts from different contexts are
//! merged only through explicit cross-context queries." The `norm_*` tables
//! [`normalize_snapshot`] writes are an *identity overlay*, not a
//! replacement: it never deletes or rewrites a `symbols`/`relations`/
//! `call_sites` row. Section 8's "authority-based fact precedence" is
//! applied only to (a) choose one session symbol as a stable-key group's
//! canonical representative and (b) record that lower-authority duplicates
//! existed (`corroborated_by_lower_authority`) -- physically dropping a
//! superseded lower-authority duplicate *relation* is deferred until the
//! query layer proves it needs that (YAGNI).

use std::collections::HashMap;

use codekb_schema::{
    FileId, Language, SemanticAuthority, SnapshotId, StableSymbolKey, SymbolFact, SymbolKind,
};
use codekb_store::{NormSymbol, Store};

use crate::error::NormalizeError;

/// Counts produced by one [`normalize_snapshot`] run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NormalizeStats {
    /// Number of session-local symbols read from the snapshot's fact
    /// tables, before grouping.
    pub session_symbols: usize,
    /// Number of normalized (stable-key) symbol identities written.
    pub norm_symbols: usize,
    /// Number of normalized identities backed by more than one session
    /// symbol -- the same stable key observed from more than one build
    /// context or extractor.
    pub cross_context_groups: usize,
    /// Number of normalized identities whose group contained a member with
    /// strictly lower [`SemanticAuthority`] than the chosen canonical
    /// representative.
    pub corroborated: usize,
    /// Number of extractor-local files matched to the snapshot's
    /// discovery-time file table by exact relative-path equality.
    pub files_matched: usize,
    /// Number of extractor-local files that could not be matched.
    pub files_unmatched: usize,
}

/// Precedence order for [`SemanticAuthority`] when picking a stable-key
/// group's canonical representative (docs/semantic-model.md section 8):
/// `CompilerResolved > SemanticIndexer > Derived > Observed >
/// SyntaxFallback`. Lower rank wins.
///
/// Section 8 states the precedence for *relations* as `CompilerResolved >
/// SemanticIndexer > SyntaxFallback`, noting `Derived`/`Observed` never
/// replace base facts; symbol identity needs a total order over all five
/// variants (a `Derived` or `Observed` symbol fact must still sort
/// somewhere), so this ranking extends that precedence to a total order,
/// placing `Derived`/`Observed` between `SemanticIndexer` and
/// `SyntaxFallback` -- consistent with the variant's declaration order in
/// `codekb_schema::SemanticAuthority`.
///
/// Encoded as a hand-written `match` (rather than derived `Ord` on the
/// schema type, which this crate does not own) so a new
/// [`SemanticAuthority`] variant fails to compile here until this ranking
/// decides where it sits, instead of silently defaulting to some
/// unspecified order.
fn authority_rank(authority: SemanticAuthority) -> u8 {
    match authority {
        SemanticAuthority::CompilerResolved => 0,
        SemanticAuthority::SemanticIndexer => 1,
        SemanticAuthority::Derived => 2,
        SemanticAuthority::Observed => 3,
        SemanticAuthority::SyntaxFallback => 4,
    }
}

/// Deterministic ranking for [`Language`], used only to order stable-key
/// groups before dense norm ids are assigned (step 3 of
/// [`normalize_snapshot`]). Arbitrary but total and stable across runs.
fn language_rank(language: Language) -> u8 {
    match language {
        Language::Cxx => 0,
        Language::Rust => 1,
    }
}

/// Deterministic ranking for [`SymbolKind`], used only to order stable-key
/// groups before dense norm ids are assigned. Arbitrary but total and
/// stable across runs.
fn symbol_kind_rank(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Namespace => 0,
        SymbolKind::Module => 1,
        SymbolKind::Struct => 2,
        SymbolKind::Class => 3,
        SymbolKind::Union => 4,
        SymbolKind::Enum => 5,
        SymbolKind::EnumVariant => 6,
        SymbolKind::TypeAlias => 7,
        SymbolKind::Trait => 8,
        SymbolKind::Concept => 9,
        SymbolKind::Function => 10,
        SymbolKind::Method => 11,
        SymbolKind::Constructor => 12,
        SymbolKind::Destructor => 13,
        SymbolKind::Operator => 14,
        SymbolKind::Field => 15,
        SymbolKind::Variable => 16,
        SymbolKind::Macro => 17,
        SymbolKind::TemplateParameter => 18,
        SymbolKind::GenericParameter => 19,
        SymbolKind::Impl => 20,
        SymbolKind::Crate => 21,
        SymbolKind::Package => 22,
        SymbolKind::File => 23,
    }
}

/// The tuple stable-key groups are sorted by before dense norm ids are
/// assigned (step 3 of [`normalize_snapshot`]): `(language,
/// package_or_crate, semantic_path, kind, signature_fingerprint,
/// schema_version)`. `schema_version` is appended only as a final tiebreak
/// for full determinism; every symbol in one snapshot is expected to share
/// the same `codekb_schema::SCHEMA_VERSION`.
fn group_sort_key(key: &StableSymbolKey) -> (u8, &str, &str, u8, u128, u32) {
    (
        language_rank(key.language),
        key.package_or_crate.as_str(),
        key.semantic_path.as_str(),
        symbol_kind_rank(key.kind),
        key.signature_fingerprint,
        key.schema_version,
    )
}

/// Picks the canonical representative of one stable-key group
/// deterministically: highest authority first ([`authority_rank`]), then a
/// symbol with a definition span over one without, then the lowest session
/// symbol id (docs/semantic-model.md section 8).
///
/// `members` is never empty in practice: [`normalize_snapshot`] only ever
/// builds a group by pushing at least one member into it. Still returns a
/// [`Result`] instead of indexing or unwrapping, per the project's no-panic
/// rule for non-test code: an empty group is modeled as an internal
/// invariant violation, not a crash.
fn pick_canonical(
    members: &[(SymbolFact, SemanticAuthority)],
) -> Result<&(SymbolFact, SemanticAuthority), NormalizeError> {
    members
        .iter()
        .min_by_key(|(symbol, authority)| {
            (
                authority_rank(*authority),
                symbol.definition.is_none(),
                symbol.id.0,
            )
        })
        .ok_or(NormalizeError::EmptyGroup)
}

/// The result of matching `snapshot`'s extractor-local `fact_files` table
/// against its discovery-time `files` table (step 5 of
/// [`normalize_snapshot`]).
struct FileReconciliation {
    file_map: Vec<(FileId, Option<FileId>)>,
    files_matched: usize,
    files_unmatched: usize,
}

/// Matches every extractor-local `fact_files` entry in `snapshot` against
/// its discovery-time `files` table by exact relative-path equality.
fn reconcile_files(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<FileReconciliation, NormalizeError> {
    let fact_files = store.fact_files(snapshot)?;
    let snapshot_files = store.files(snapshot)?;

    let mut by_path: HashMap<&str, FileId> = HashMap::with_capacity(snapshot_files.len());
    for (file_id, path) in &snapshot_files {
        by_path.insert(path.as_str(), *file_id);
    }

    let mut file_map = Vec::with_capacity(fact_files.len());
    let mut files_matched = 0usize;
    let mut files_unmatched = 0usize;
    for file in &fact_files {
        let resolved = by_path.get(file.relative_path.as_str()).copied();
        match resolved {
            Some(_) => {
                files_matched = files_matched
                    .checked_add(1)
                    .ok_or(NormalizeError::CountOverflow)?;
            }
            None => {
                files_unmatched = files_unmatched
                    .checked_add(1)
                    .ok_or(NormalizeError::CountOverflow)?;
            }
        }
        file_map.push((file.id, resolved));
    }

    Ok(FileReconciliation {
        file_map,
        files_matched,
        files_unmatched,
    })
}

/// Runs Phase 5 normalization over every session symbol currently stored in
/// `snapshot`: groups them by [`StableSymbolKey`], picks each group's
/// canonical representative by authority precedence, assigns dense norm
/// ids in a deterministic order, reconciles the extractor-local file table
/// against the snapshot's discovery-time file table, and writes the result
/// through [`Store::write_normalization`].
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] if reading session facts or writing
/// normalization output fails -- including
/// [`codekb_store::StoreError::NotNormalizing`] if `snapshot` is not
/// currently in the `Normalizing` lifecycle state -- and
/// [`NormalizeError::CountOverflow`] if a counter would not fit its storage
/// width.
pub fn normalize_snapshot(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<NormalizeStats, NormalizeError> {
    let symbols = store.symbols_with_authority(snapshot)?;
    let session_symbols = symbols.len();

    let mut groups: HashMap<StableSymbolKey, Vec<(SymbolFact, SemanticAuthority)>> = HashMap::new();
    for (symbol, authority) in symbols {
        let key = symbol.stable_key.clone();
        groups.entry(key).or_default().push((symbol, authority));
    }

    let mut keys: Vec<StableSymbolKey> = groups.keys().cloned().collect();
    keys.sort_by(|a, b| group_sort_key(a).cmp(&group_sort_key(b)));

    let mut norm_rows = Vec::with_capacity(keys.len());
    let mut symbol_map = Vec::with_capacity(session_symbols);
    let mut cross_context_groups = 0usize;
    let mut corroborated = 0usize;

    for key in keys {
        let members = groups.remove(&key).ok_or(NormalizeError::EmptyGroup)?;
        let norm_id = u32::try_from(norm_rows.len()).map_err(|_| NormalizeError::CountOverflow)?;
        let representative_count =
            u32::try_from(members.len()).map_err(|_| NormalizeError::CountOverflow)?;
        if members.len() > 1 {
            cross_context_groups = cross_context_groups
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
        }

        let (canonical_symbol, canonical_authority) = pick_canonical(&members)?;
        let canonical_rank = authority_rank(*canonical_authority);
        let corroborated_flag = members
            .iter()
            .any(|(_, authority)| authority_rank(*authority) > canonical_rank);
        if corroborated_flag {
            corroborated = corroborated
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
        }

        norm_rows.push(NormSymbol {
            id: norm_id,
            stable_key: key,
            display_name: canonical_symbol.display_name.clone(),
            qualified_name: canonical_symbol.qualified_name.clone(),
            kind: canonical_symbol.kind,
            canonical_symbol_id: canonical_symbol.id,
            authority: *canonical_authority,
            representative_count,
            corroborated_by_lower_authority: corroborated_flag,
        });

        for (symbol, _authority) in &members {
            symbol_map.push((symbol.id, norm_id));
        }
    }

    let reconciliation = reconcile_files(store, snapshot)?;
    let norm_symbols = norm_rows.len();

    store.write_normalization(snapshot, &norm_rows, &symbol_map, &reconciliation.file_map)?;

    Ok(NormalizeStats {
        session_symbols,
        norm_symbols,
        cross_context_groups,
        corroborated,
        files_matched: reconciliation.files_matched,
        files_unmatched: reconciliation.files_unmatched,
    })
}
