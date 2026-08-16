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

use std::collections::{BTreeSet, HashMap, HashSet};

use codekb_schema::{
    CallSiteId, CandidateCompleteness, EdgeProvenance, FileId, Language, RelationKind, Resolution,
    SemanticAuthority, SnapshotId, StableSymbolKey, SymbolFact, SymbolId, SymbolKind,
};
use codekb_store::{ExtractorRunStatus, NormSymbol, Store};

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
    /// Number of `candidate_set` call sites for which merge-time widening
    /// (Part 3 of the merge-time candidate widening effort) found at least
    /// one norm symbol beyond the call site's own base targets, reachable
    /// through the declared target's snapshot-wide `overrides` chain.
    pub widened_call_sites: usize,
    /// Total number of `widened_call_targets` rows written across every
    /// widened call site (`>= widened_call_sites`, since a widened call site
    /// may gain more than one target).
    pub widened_targets: usize,
    /// Number of `candidate_set` call sites whose effective completeness
    /// was written to `effective_completeness` because at least one
    /// extractor run in the snapshot failed and the call site's base
    /// completeness was not already `partial`.
    pub degraded_call_sites: usize,
    /// Number of `candidate_set` call sites skipped by the widening pass
    /// because their `declared_target` has no norm-id mapping (a corruption
    /// guard: this should not happen in a normalized snapshot, since every
    /// session symbol read by this same run is mapped).
    pub widening_corrupt_declared_targets: usize,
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
///
/// `Language::C` is ranked here for future-proofing only: a
/// [`StableSymbolKey::language`] never actually carries `C` today (it stays
/// the c-family `Cxx` constant for both C and C++ facts, per
/// `codekb_schema::enums::Language`'s doc comment), so this arm is presently
/// unreachable through `group_sort_key`. The rank chosen (adjacent to `Cxx`)
/// is, like the other two, arbitrary but total and stable.
fn language_rank(language: Language) -> u8 {
    match language {
        Language::Cxx => 0,
        Language::C => 1,
        Language::Rust => 2,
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

/// Inverse of [`authority_rank`]: recovers the [`SemanticAuthority`] a rank
/// came from. Every rank [`authority_rank`] can produce is one of these five
/// match arms, so a rank outside `0..=4` reaching here means
/// [`codekb_store::Store::normalization_symbols`]'s own vocabulary (or this
/// module's aggregation over it) violated that invariant -- reported as a
/// typed [`NormalizeError::Inconsistent`] rather than a panic, per this
/// crate's no-panic rule for non-test code.
fn rank_to_authority(rank: u8) -> Result<SemanticAuthority, NormalizeError> {
    match rank {
        0 => Ok(SemanticAuthority::CompilerResolved),
        1 => Ok(SemanticAuthority::SemanticIndexer),
        2 => Ok(SemanticAuthority::Derived),
        3 => Ok(SemanticAuthority::Observed),
        4 => Ok(SemanticAuthority::SyntaxFallback),
        other => Err(NormalizeError::Inconsistent(format!(
            "authority rank {other} does not correspond to any SemanticAuthority variant"
        ))),
    }
}

/// One stable-key group's running aggregate over
/// [`codekb_store::Store::normalization_symbols`]'s compact per-symbol scan
/// (step 1 of [`normalize_snapshot`]): the canonical-selection tiebreak
/// `(rank, no_def, virtual_id)` (docs/semantic-model.md section 8 --
/// highest authority first, then a definition over none, then the lowest
/// session symbol id), plus the group's authority-rank range and member
/// count needed to derive `corroborated_by_lower_authority` and
/// `representative_count` without ever buffering the group's members
/// themselves.
///
/// `corroborated_by_lower_authority == (max_rank > min_rank)` exactly, and
/// the canonical tiebreak's own rank always equals `min_rank` (a member
/// with a strictly lower rank would always win the tiebreak's first
/// coordinate) -- both proven equivalences this struct relies on to avoid
/// tracking the canonical's authority as a separate field ([`rank_to_authority`]
/// recovers it from `canonical_rank` when a [`NormSymbol`] row is built).
#[derive(Debug, Clone, Copy)]
struct GroupAggregate {
    min_rank: u8,
    max_rank: u8,
    canonical_rank: u8,
    canonical_no_def: bool,
    canonical_virtual_id: u32,
    count: u32,
}

impl GroupAggregate {
    fn starting_at(rank: u8, no_def: bool, virtual_id: u32) -> Self {
        Self {
            min_rank: rank,
            max_rank: rank,
            canonical_rank: rank,
            canonical_no_def: no_def,
            canonical_virtual_id: virtual_id,
            count: 0,
        }
    }

    /// Folds one more group member's `(rank, no_def, virtual_id)` into this
    /// aggregate: widens the `[min_rank, max_rank]` range, replaces the
    /// canonical tiebreak if this member ranks ahead of it, and increments
    /// the member count.
    fn observe(&mut self, rank: u8, no_def: bool, virtual_id: u32) -> Result<(), NormalizeError> {
        self.min_rank = self.min_rank.min(rank);
        self.max_rank = self.max_rank.max(rank);
        let candidate = (rank, no_def, virtual_id);
        let current = (
            self.canonical_rank,
            self.canonical_no_def,
            self.canonical_virtual_id,
        );
        if candidate < current {
            self.canonical_rank = rank;
            self.canonical_no_def = no_def;
            self.canonical_virtual_id = virtual_id;
        }
        self.count = self
            .count
            .checked_add(1)
            .ok_or(NormalizeError::CountOverflow)?;
        Ok(())
    }
}

/// Looks up `symbol`'s slot in the dense `symbol_to_norm` placeholder built
/// by [`normalize_snapshot`] (indexed by virtual symbol id), returning
/// `None` if `symbol`'s id does not fit a `usize` or falls outside the
/// dense array -- both mean "not a session symbol this run scanned",
/// exactly like the `HashMap` lookup this replaces treated a missing key.
fn dense_norm_of(symbol_to_norm: &[u32], symbol: SymbolId) -> Option<u32> {
    let index = usize::try_from(symbol.0).ok()?;
    symbol_to_norm.get(index).copied()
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
/// `snapshot`: groups them by stable key (via
/// [`codekb_store::Store::normalization_symbols`]'s compact per-symbol
/// scan, not a full [`SymbolFact`] read), picks each group's canonical
/// representative by authority precedence, assigns dense norm ids in a
/// deterministic order, reconciles the extractor-local file table against
/// the snapshot's discovery-time file table, and writes the result through
/// [`Store::write_normalization`].
///
/// Unlike before migration 11, there is no `symbol_map` to write alongside
/// the [`NormSymbol`] rows: every session symbol's norm id is derived, at
/// read time, from its own `stable_key_id` (`codekb-store`'s `norm.rs`
/// module docs). This function still builds a dense `symbol_to_norm: Vec<u32>`
/// in memory (indexed by virtual symbol id), but only as the private
/// `widen_candidate_sets`'s own working input -- it is never written back
/// to the store.
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] if reading session facts or writing
/// normalization output fails -- including
/// [`codekb_store::StoreError::NotNormalizing`] if `snapshot` is not
/// currently in the `Normalizing` lifecycle state --
/// [`NormalizeError::CountOverflow`] if a counter would not fit its storage
/// width, and [`NormalizeError::Inconsistent`] if the compact scan named a
/// `stable_key_id`/canonical symbol id that a follow-up batch read could not
/// resolve, or an authority rank outside the private `rank_to_authority`'s
/// domain -- internal invariant violations, not something caused by the
/// snapshot's own fact content.
pub fn normalize_snapshot(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<NormalizeStats, NormalizeError> {
    // Step 1: stream the compact scan, aggregating per `stable_key_id`
    // (`argmin (rank, no_def, virtual_id)`, `min_rank`, `max_rank`, `count`)
    // with no per-group member buffering, while simultaneously filling a
    // dense `Vec<u32>` symbol -> norm placeholder (holding each slot's
    // `stable_key_id` until `resolve_norm_rows` below rewrites it to the
    // assigned norm id) -- O(session symbols) time, O(groups) + O(one dense
    // vec) memory.
    let compact = store.normalization_symbols(snapshot)?;
    let session_symbols = compact.len();

    let mut aggregates: HashMap<u32, GroupAggregate> = HashMap::new();
    let mut symbol_to_norm: Vec<u32> = Vec::with_capacity(session_symbols);
    for symbol in &compact {
        let rank = authority_rank(symbol.authority);
        let no_def = !symbol.has_definition;
        aggregates
            .entry(symbol.stable_key_id)
            .or_insert_with(|| GroupAggregate::starting_at(rank, no_def, symbol.id.0))
            .observe(rank, no_def, symbol.id.0)?;
        symbol_to_norm.push(symbol.stable_key_id);
    }

    // Steps 2-3: resolve the used stable keys, sort into group order, assign
    // dense norm ids, batch-fetch each group's canonical symbol, and build
    // every `NormSymbol` row -- see `resolve_norm_rows`'s own doc comment.
    let resolved = resolve_norm_rows(store, snapshot, aggregates)?;

    // Rewrite the dense placeholder in place, replacing each slot's
    // temporary `stable_key_id` with its assigned norm id.
    for slot in &mut symbol_to_norm {
        let norm_id = resolved.id_to_norm.get(slot).copied().ok_or_else(|| {
            NormalizeError::Inconsistent(format!(
                "stable_key_id {slot} in the dense symbol->norm placeholder has no assigned \
                 norm id"
            ))
        })?;
        *slot = norm_id;
    }

    let reconciliation = reconcile_files(store, snapshot)?;
    let norm_symbols = resolved.norm_rows.len();

    store.write_normalization(snapshot, &resolved.norm_rows, &reconciliation.file_map)?;

    // Part 3 of the merge-time candidate widening effort: the merge-time
    // candidate-set widening overlay, computed over the norm-id space this
    // run just wrote, using the dense `symbol_to_norm` this function already
    // built above rather than re-reading `store.all_norm_symbol_map`.
    let widening = widen_candidate_sets(store, snapshot, &symbol_to_norm)?;
    store.write_widened_call_targets(snapshot, &widening.widened_rows)?;
    store.write_effective_completeness(snapshot, &widening.effective_rows)?;

    Ok(NormalizeStats {
        session_symbols,
        norm_symbols,
        cross_context_groups: resolved.cross_context_groups,
        corroborated: resolved.corroborated,
        files_matched: reconciliation.files_matched,
        files_unmatched: reconciliation.files_unmatched,
        widened_call_sites: widening.widened_call_sites,
        widened_targets: widening.widened_targets,
        degraded_call_sites: widening.degraded_call_sites,
        widening_corrupt_declared_targets: widening.corrupt_declared_targets,
    })
}

/// Output of [`resolve_norm_rows`]: every [`NormSymbol`] row it built (in
/// assigned-norm-id order), the `stable_key_id -> norm_id` map
/// [`normalize_snapshot`] uses to finish rewriting its dense placeholder,
/// and the two group-shape counters [`NormalizeStats`] reports.
struct ResolvedNormRows {
    norm_rows: Vec<NormSymbol>,
    id_to_norm: HashMap<u32, u32>,
    cross_context_groups: usize,
    corroborated: usize,
}

/// Steps 2-3 of [`normalize_snapshot`]: resolves `aggregates` (one entry per
/// stable key actually used in `snapshot`, keyed by `stable_key_id`) into
/// [`NormSymbol`] rows.
///
/// Step 2 reads back only the *used* stable keys (the `stable_keys` table is
/// global and append-only, so a long-lived database holds stale keys from
/// other, possibly garbage-collected, snapshots too), computes each one's
/// `group_sort_key`, and sorts -- identical order to before this rewrite,
/// hence byte-identical `norm_symbols` output. Step 3 batch-fetches the
/// resulting canonical symbols' full rows for `NormSymbol`'s
/// `display_name`/`qualified_name`/`kind`, then builds every row in that
/// same group-sort order.
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure,
/// [`NormalizeError::CountOverflow`] if a counter overflows, and
/// [`NormalizeError::Inconsistent`] if a used `stable_key_id` or canonical
/// symbol id has no matching row in the follow-up batch reads, or an
/// authority rank falls outside [`rank_to_authority`]'s domain.
fn resolve_norm_rows(
    store: &Store,
    snapshot: SnapshotId,
    aggregates: HashMap<u32, GroupAggregate>,
) -> Result<ResolvedNormRows, NormalizeError> {
    let used_ids: BTreeSet<u32> = aggregates.keys().copied().collect();
    let keys_by_id = store.stable_keys_by_id(&used_ids)?;

    let mut sortable: Vec<(u32, StableSymbolKey, GroupAggregate)> =
        Vec::with_capacity(aggregates.len());
    for (stable_key_id, aggregate) in aggregates {
        let key = keys_by_id.get(&stable_key_id).cloned().ok_or_else(|| {
            NormalizeError::Inconsistent(format!(
                "stable_key_id {stable_key_id} observed in normalization_symbols has no \
                 matching stable_keys row"
            ))
        })?;
        sortable.push((stable_key_id, key, aggregate));
    }
    sortable.sort_by(|a, b| group_sort_key(&a.1).cmp(&group_sort_key(&b.1)));

    let mut id_to_norm: HashMap<u32, u32> = HashMap::with_capacity(sortable.len());
    let mut canonical_ids: Vec<SymbolId> = Vec::with_capacity(sortable.len());
    for (index, (stable_key_id, _key, aggregate)) in sortable.iter().enumerate() {
        let norm_id = u32::try_from(index).map_err(|_| NormalizeError::CountOverflow)?;
        id_to_norm.insert(*stable_key_id, norm_id);
        canonical_ids.push(SymbolId(aggregate.canonical_virtual_id));
    }

    let canonical_symbols = store.symbols_by_id(snapshot, &canonical_ids)?;
    let canonical_by_id: HashMap<SymbolId, SymbolFact> = canonical_symbols
        .into_iter()
        .map(|symbol| (symbol.id, symbol))
        .collect();

    let mut norm_rows = Vec::with_capacity(sortable.len());
    let mut cross_context_groups = 0usize;
    let mut corroborated = 0usize;
    for (index, (_stable_key_id, key, aggregate)) in sortable.into_iter().enumerate() {
        let norm_id = u32::try_from(index).map_err(|_| NormalizeError::CountOverflow)?;
        if aggregate.count > 1 {
            cross_context_groups = cross_context_groups
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
        }
        // `corroborated_by_lower_authority == (max_rank > min_rank)` exactly
        // (proven equivalence -- see `GroupAggregate`'s doc comment).
        let corroborated_flag = aggregate.max_rank > aggregate.min_rank;
        if corroborated_flag {
            corroborated = corroborated
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
        }

        let canonical_symbol_id = SymbolId(aggregate.canonical_virtual_id);
        let canonical = canonical_by_id.get(&canonical_symbol_id).ok_or_else(|| {
            NormalizeError::Inconsistent(format!(
                "canonical symbol {} has no matching row from symbols_by_id",
                canonical_symbol_id.0
            ))
        })?;
        // The canonical member's own rank always equals the group's
        // `min_rank` (proven equivalence -- a strictly-lower-ranked member
        // would always win the tiebreak's first coordinate), so
        // `rank_to_authority` recovers exactly the authority `pick_canonical`
        // used to report before this rewrite.
        let authority = rank_to_authority(aggregate.canonical_rank)?;

        norm_rows.push(NormSymbol {
            id: norm_id,
            stable_key: key,
            display_name: canonical.display_name.clone(),
            qualified_name: canonical.qualified_name.clone(),
            kind: canonical.kind,
            canonical_symbol_id,
            authority,
            representative_count: aggregate.count,
            corroborated_by_lower_authority: corroborated_flag,
        });
    }

    Ok(ResolvedNormRows {
        norm_rows,
        id_to_norm,
        cross_context_groups,
        corroborated,
    })
}

/// Output of [`widen_candidate_sets`]: the rows it wants written to the two
/// Part 3 overlay tables, plus the counters folded into [`NormalizeStats`].
#[derive(Debug, Default)]
struct WideningOutcome {
    widened_rows: Vec<(CallSiteId, u32, EdgeProvenance)>,
    effective_rows: Vec<(CallSiteId, CandidateCompleteness)>,
    widened_call_sites: usize,
    widened_targets: usize,
    degraded_call_sites: usize,
    corrupt_declared_targets: usize,
}

/// Computes the merge-time candidate-set widening overlay (Part 3) over
/// every `candidate_set` call site in `snapshot`:
///
/// 1. **Widening**: for a call site with a `declared_target`, the norm ids
///    reachable from the declared target's norm id through the
///    snapshot-wide `overrides` chain (transitive, any depth), minus the
///    call site's own base targets' norm image, become its widened targets.
///    The declared target's own norm id is only ever a candidate if it was
///    already a base target (guards a hypothetical `overrides` cycle from
///    inventing a target the base extractor never named -- acyclic
///    `overrides` graphs, the only kind any extractor emits today, never
///    trigger this).
/// 2. **Degradation**: if `snapshot` has at least one `Failed`/`TimedOut`
///    extractor run, every `candidate_set` call site whose base
///    completeness is STRONGER than [`CandidateCompleteness::Partial`]
///    (that is, one of the three `Complete*`/`RepositoryLocal` claims)
///    degrades to `Partial` (coarse and snapshot-wide: a failed build
///    context could hide an override anywhere, so this does not attempt
///    finer per-file attribution -- future work). A base already at
///    `Partial` needs no row, and a base at `Unknown` -- WEAKER than
///    `Partial` -- must never be "degraded" up to it.
///
/// Both are derived overlays: this function never reads or writes a
/// `call_sites`/`call_targets` row itself beyond the read-only
/// [`Store::all_call_sites`]/[`Store::all_call_targets`]/[`Store::all_relations`]/
/// [`Store::extractor_runs`] calls needed to compute them.
fn widen_candidate_sets(
    store: &Store,
    snapshot: SnapshotId,
    symbol_to_norm: &[u32],
) -> Result<WideningOutcome, NormalizeError> {
    // The norm-space `overrides` graph, reversed (base -> its known
    // overriders): built directly from `all_relations`, independent of
    // `codekb-graph`/`codekb-logic` (which build their own copies from the
    // same `RelationKind::Overrides` facts for their own purposes) -- Phase
    // 5 normalization must not depend on later-phase crates. The same pass
    // also collects every session symbol `RelationKind::TestGated` marks
    // (plan/codekb.md item 28: a Rust `impl` that only exists in a build
    // with `cfg(test)` enabled, e.g. a `PanicRunner`-style test double) --
    // consulted below so widening never offers such a symbol as a
    // cross-context candidate to a call site outside test code.
    let overrides = build_overrides_and_sessions(store, snapshot, symbol_to_norm)?;
    let base_targets_by_site = build_base_targets_by_site(store, snapshot, symbol_to_norm)?;

    let has_failed_run = store.extractor_runs(snapshot)?.iter().any(|run| {
        matches!(
            run.status,
            ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut
        )
    });

    let mut outcome = WideningOutcome::default();
    let empty_targets: BTreeSet<u32> = BTreeSet::new();

    for call_site in store.all_call_sites(snapshot)? {
        let Resolution::CandidateSet(base_completeness) = call_site.resolution else {
            continue;
        };

        // Degrade only a completeness STRONGER than `Partial`. `Partial`
        // itself needs no row (nothing to demote), and `Unknown` is WEAKER
        // than `Partial` in the model's ordering (docs/semantic-model.md;
        // the validator's `effective_completeness_never_stronger` rule
        // ranks Unknown below Partial) -- writing `Partial` over an
        // `Unknown` base would PROMOTE the claim, which the first real
        // C++ repository (Autoware, plan item 24) immediately flagged as
        // 11 validation violations: its driver emits Unknown-completeness
        // candidate sets, and fixtures never combined one with a failed
        // extractor run.
        let degradable = matches!(
            base_completeness,
            CandidateCompleteness::CompleteWithinBuildContext
                | CandidateCompleteness::CompleteWithinRepository
                | CandidateCompleteness::RepositoryLocal
        );
        if has_failed_run && degradable {
            outcome
                .effective_rows
                .push((call_site.id, CandidateCompleteness::Partial));
            outcome.degraded_call_sites = outcome
                .degraded_call_sites
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
        }

        let Some(declared_target) = call_site.declared_target else {
            continue;
        };
        let Some(declared_norm) = dense_norm_of(symbol_to_norm, declared_target) else {
            outcome.corrupt_declared_targets = outcome
                .corrupt_declared_targets
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
            continue;
        };

        let base_targets = base_targets_by_site
            .get(&call_site.id)
            .unwrap_or(&empty_targets);
        let mut candidates = transitive_overriders(&overrides.reverse_overrides, declared_norm);
        candidates.retain(|&norm| {
            !is_fully_test_gated(
                norm,
                &overrides.norm_to_sessions,
                &overrides.test_gated_symbols,
            )
        });
        if !base_targets.contains(&declared_norm) {
            candidates.remove(&declared_norm);
        }

        let delta: Vec<u32> = candidates.difference(base_targets).copied().collect();
        if delta.is_empty() {
            continue;
        }
        outcome.widened_call_sites = outcome
            .widened_call_sites
            .checked_add(1)
            .ok_or(NormalizeError::CountOverflow)?;
        outcome.widened_targets = outcome
            .widened_targets
            .checked_add(delta.len())
            .ok_or(NormalizeError::CountOverflow)?;
        for target_norm in delta {
            outcome
                .widened_rows
                .push((call_site.id, target_norm, EdgeProvenance::CrossContext));
        }
    }

    Ok(outcome)
}

/// The norm-space `overrides` graph and test-gating data
/// [`widen_candidate_sets`] needs, computed together since both come from
/// the same `symbol_to_norm` pass or the same `all_relations` scan.
struct OverridesAndSessions {
    /// The norm-space `overrides` graph, reversed (base -> its known
    /// overriders): built directly from `all_relations`, independent of
    /// `codekb-graph`/`codekb-logic` (which build their own copies from the
    /// same `RelationKind::Overrides` facts for their own purposes) -- Phase
    /// 5 normalization must not depend on later-phase crates.
    reverse_overrides: HashMap<u32, Vec<u32>>,
    /// Every session symbol `RelationKind::TestGated` marks (plan/codekb.md
    /// item 28: a Rust `impl` that only exists in a build with
    /// `cfg(test)` enabled, e.g. a `PanicRunner`-style test double) --
    /// consulted so widening never offers such a symbol as a cross-context
    /// candidate to a call site outside test code.
    test_gated_symbols: HashSet<SymbolId>,
    /// The reverse of `symbol_to_norm`: every session symbol normalizing to
    /// a given norm id, needed by `is_fully_test_gated` to decide whether
    /// *every* originating session marks a candidate test-gated (a norm id
    /// unifying a real production impl in one crate with a test-double impl
    /// in another must still survive widening).
    norm_to_sessions: HashMap<u32, Vec<SymbolId>>,
}

/// Builds [`OverridesAndSessions`] -- see [`widen_candidate_sets`]'s doc
/// comment for the overall widening algorithm this feeds.
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure, and
/// [`NormalizeError::CountOverflow`] if a virtual symbol id does not fit a
/// `u32` (unreachable in practice: `symbol_to_norm`'s own length is bounded
/// by the same session-symbol count every virtual id is drawn from).
fn build_overrides_and_sessions(
    store: &Store,
    snapshot: SnapshotId,
    symbol_to_norm: &[u32],
) -> Result<OverridesAndSessions, NormalizeError> {
    let mut reverse_overrides: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut test_gated_symbols: HashSet<SymbolId> = HashSet::new();
    for relation in store.all_relations(snapshot)? {
        match relation.kind {
            RelationKind::Overrides => {
                let overriding_norm = dense_norm_of(symbol_to_norm, relation.subject);
                let base_norm = dense_norm_of(symbol_to_norm, relation.object);
                if let (Some(overriding_norm), Some(base_norm)) = (overriding_norm, base_norm) {
                    reverse_overrides
                        .entry(base_norm)
                        .or_default()
                        .push(overriding_norm);
                }
            }
            RelationKind::TestGated => {
                test_gated_symbols.insert(relation.object);
            }
            _ => {}
        }
    }

    let mut norm_to_sessions: HashMap<u32, Vec<SymbolId>> = HashMap::new();
    for (index, &norm) in symbol_to_norm.iter().enumerate() {
        let symbol_id = u32::try_from(index).map_err(|_| NormalizeError::CountOverflow)?;
        norm_to_sessions
            .entry(norm)
            .or_default()
            .push(SymbolId(symbol_id));
    }

    Ok(OverridesAndSessions {
        reverse_overrides,
        test_gated_symbols,
        norm_to_sessions,
    })
}

/// Every `candidate_set` call site's own base targets, translated to norm
/// ids -- see [`widen_candidate_sets`]'s doc comment for how this feeds the
/// widening delta (`candidates.difference(base_targets)`).
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure.
fn build_base_targets_by_site(
    store: &Store,
    snapshot: SnapshotId,
    symbol_to_norm: &[u32],
) -> Result<HashMap<CallSiteId, BTreeSet<u32>>, NormalizeError> {
    let call_targets = store.all_call_targets(snapshot)?;
    let mut base_targets_by_site: HashMap<CallSiteId, BTreeSet<u32>> = HashMap::new();
    for target in &call_targets {
        if let Some(norm) = dense_norm_of(symbol_to_norm, target.target) {
            base_targets_by_site
                .entry(target.call_site)
                .or_default()
                .insert(norm);
        }
    }
    Ok(base_targets_by_site)
}

/// Every norm id reachable from `start` by following `reverse` edges
/// (base -> overrider) any number of times, i.e. every known transitive
/// overrider of `start`. Never includes `start` itself unless the
/// `overrides` graph is cyclic (see [`widen_candidate_sets`]'s doc comment).
fn transitive_overriders(reverse: &HashMap<u32, Vec<u32>>, start: u32) -> BTreeSet<u32> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(node) = stack.pop() {
        let Some(children) = reverse.get(&node) else {
            continue;
        };
        for &child in children {
            if seen.insert(child) {
                stack.push(child);
            }
        }
    }
    seen
}

/// Whether every session symbol normalizing to `norm` carries a
/// `RelationKind::TestGated` relation -- i.e. `norm`'s only known origins
/// are `#[cfg(test)]`-gated Rust `impl`s, so it must never be offered as a
/// cross-context widening candidate to a call site reachable from
/// non-test code (plan/codekb.md item 28). A norm id unifying a real
/// production impl in one crate with a test-double impl in another
/// survives, since at least one of its originating session symbols is not
/// test-gated. `norm` having no recorded sessions at all (should not
/// happen for a norm id `transitive_overriders` returned, since every
/// norm id came from `symbol_to_norm`'s own value space) is conservatively
/// "not test-gated" -- erring toward not excluding a candidate is the safe
/// direction, matching the Rust extractor's identically-motivated
/// `cfg_requires_test` (`codekb-ra-worker/src/emit.rs`).
fn is_fully_test_gated(
    norm: u32,
    norm_to_sessions: &HashMap<u32, Vec<SymbolId>>,
    test_gated_symbols: &HashSet<SymbolId>,
) -> bool {
    norm_to_sessions.get(&norm).is_some_and(|sessions| {
        !sessions.is_empty()
            && sessions
                .iter()
                .all(|symbol| test_gated_symbols.contains(symbol))
    })
}
