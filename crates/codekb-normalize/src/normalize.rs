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

    // Part 3 of the merge-time candidate widening effort: the merge-time
    // candidate-set widening overlay, computed over the norm-id space this
    // run just wrote (`symbol_to_norm`, built from `symbol_map` above rather
    // than re-reading `store.all_norm_symbol_map`, since it is exactly the
    // same map and already in memory).
    let symbol_to_norm: HashMap<SymbolId, u32> = symbol_map.iter().copied().collect();
    let widening = widen_candidate_sets(store, snapshot, &symbol_to_norm)?;
    store.write_widened_call_targets(snapshot, &widening.widened_rows)?;
    store.write_effective_completeness(snapshot, &widening.effective_rows)?;

    Ok(NormalizeStats {
        session_symbols,
        norm_symbols,
        cross_context_groups,
        corroborated,
        files_matched: reconciliation.files_matched,
        files_unmatched: reconciliation.files_unmatched,
        widened_call_sites: widening.widened_call_sites,
        widened_targets: widening.widened_targets,
        degraded_call_sites: widening.degraded_call_sites,
        widening_corrupt_declared_targets: widening.corrupt_declared_targets,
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
    symbol_to_norm: &HashMap<SymbolId, u32>,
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
    let mut reverse_overrides: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut test_gated_symbols: HashSet<SymbolId> = HashSet::new();
    for relation in store.all_relations(snapshot)? {
        match relation.kind {
            RelationKind::Overrides => {
                let overriding_norm = symbol_to_norm.get(&relation.subject).copied();
                let base_norm = symbol_to_norm.get(&relation.object).copied();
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

    // The reverse of `symbol_to_norm`: every session symbol normalizing to
    // a given norm id, needed by `is_fully_test_gated` below to decide
    // whether *every* originating session marks a candidate test-gated (a
    // norm id unifying a real production impl in one crate with a
    // test-double impl in another must still survive widening).
    let mut norm_to_sessions: HashMap<u32, Vec<SymbolId>> = HashMap::new();
    for (&symbol, &norm) in symbol_to_norm {
        norm_to_sessions.entry(norm).or_default().push(symbol);
    }

    let call_targets = store.all_call_targets(snapshot)?;
    let mut base_targets_by_site: HashMap<CallSiteId, BTreeSet<u32>> = HashMap::new();
    for target in &call_targets {
        if let Some(norm) = symbol_to_norm.get(&target.target) {
            base_targets_by_site
                .entry(target.call_site)
                .or_default()
                .insert(*norm);
        }
    }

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
        let Some(declared_norm) = symbol_to_norm.get(&declared_target).copied() else {
            outcome.corrupt_declared_targets = outcome
                .corrupt_declared_targets
                .checked_add(1)
                .ok_or(NormalizeError::CountOverflow)?;
            continue;
        };

        let base_targets = base_targets_by_site
            .get(&call_site.id)
            .unwrap_or(&empty_targets);
        let mut candidates = transitive_overriders(&reverse_overrides, declared_norm);
        candidates
            .retain(|&norm| !is_fully_test_gated(norm, &norm_to_sessions, &test_gated_symbols));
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
