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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use codekb_schema::{
    CallSiteId, CandidateCompleteness, EdgeProvenance, FileId, Language, RelationKind, Resolution,
    ResolutionFailure, SemanticAuthority, SnapshotId, StableSymbolKey, SymbolFact, SymbolId,
    SymbolKind,
};
use codekb_store::{
    ExtractorRunStatus, NormSymbol, ShardGroup, ShardRegistration, Store, SymbolNormResolver,
};

use crate::error::NormalizeError;

/// Wall time of each stage of one [`normalize_snapshot`] call, so `codekb
/// update`'s phase report can show WHERE normalization's cost sits instead
/// of one opaque bucket (plan/codekb.md item 53; the same
/// measurement-first discipline item 48 established for ingest).
///
/// Deliberately returned ALONGSIDE [`NormalizeStats`] rather than inside
/// it: `NormalizeStats`' own equality is the determinism contract this
/// crate's tests assert across two identically-built snapshots
/// (`normalization_is_deterministic_across_identically_built_snapshots`),
/// and wall times are the one thing in this crate that is legitimately
/// different between two identical runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NormalizeTimings {
    /// Step 1's per-distinct-shard `shard_normalization_symbols` reads.
    pub read_shard_symbols: Duration,
    /// Step 1's in-memory `stable_key_id` aggregation over those rows.
    pub aggregate: Duration,
    /// Steps 2-3 (`resolve_norm_rows`): stable-key batch read, group sort,
    /// dense norm-id assignment, canonical-symbol fetch, row build.
    pub resolve: Duration,
    /// `reconcile_files`.
    pub reconcile_files: Duration,
    /// `Store::write_normalization` (the `norm_symbols`/`norm_files` write).
    pub write_normalization: Duration,
    /// `Store::build_symbol_norm_resolver`.
    pub norm_resolver_build: Duration,
    /// `widen_candidate_sets` (Part 3's merge-time widening overlay).
    pub widen: Duration,
    /// Writing the two widening overlay tables.
    pub write_overlays: Duration,
}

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

/// One stable-key group's running aggregate over a per-DISTINCT-PHYSICAL-SHARD
/// scan (step 1 of [`normalize_snapshot`]; plan/codekb.md item 43 Stage 6b):
/// the canonical-selection tiebreak `(rank, no_def, virtual_id)`
/// (docs/semantic-model.md section 8 -- highest authority first, then a
/// definition over none, then the lowest session symbol id), plus the
/// group's authority-rank range and member count needed to derive
/// `corroborated_by_lower_authority` and `representative_count` without ever
/// buffering the group's members themselves.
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

    /// Folds one more PHYSICAL group member's `(rank, no_def, virtual_id)`
    /// into this aggregate, `n` times at once (`n` is that physical row's
    /// registration multiplicity -- how many build contexts share the
    /// physical shard it came from): widens the `[min_rank, max_rank]`
    /// range, replaces the canonical tiebreak if this member ranks ahead of
    /// it, and adds `n` to the member count.
    ///
    /// Sound because a physical row's `(rank, no_def)` is identical across
    /// every registration that shares its shard (both come from the row's
    /// own evidence/definition, never from which build context is viewing
    /// it), so the true argmin over all `n` of that row's virtual copies
    /// always equals the argmin computed from just one representative
    /// virtual id (the caller always passes the row's *lowest* virtual copy,
    /// via the shard group's first registration -- see [`to_virtual_symbol`]):
    /// any of the row's other, higher virtual copies would share the exact
    /// same `(rank, no_def)` and therefore lose the tiebreak's third
    /// coordinate to this one regardless. This is also why folding `n` in
    /// at once, rather than looping this call `n` times, produces the exact
    /// same `count` this aggregate would have accumulated by observing every
    /// one of the row's `n` virtual copies individually.
    fn observe_n(
        &mut self,
        rank: u8,
        no_def: bool,
        virtual_id: u32,
        n: u32,
    ) -> Result<(), NormalizeError> {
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
            .checked_add(n)
            .ok_or(NormalizeError::CountOverflow)?;
        Ok(())
    }
}

/// The first registration a [`ShardGroup`] holds, or
/// [`NormalizeError::Inconsistent`] if `group.registrations` is empty --
/// [`codekb_store::Store::distinct_shard_groups`]'s own contract guarantees
/// every group it returns has at least one registration (a group is only
/// ever created alongside its first registration), so an empty group here
/// is an internal invariant violation, not something this run's own input
/// data could cause.
fn first_registration(group: &ShardGroup) -> Result<&ShardRegistration, NormalizeError> {
    group.registrations.first().ok_or_else(|| {
        NormalizeError::Inconsistent(format!(
            "shard group {} (physical shard id) has no registrations",
            group.shard_id
        ))
    })
}

/// Translates a physical (shard-local) symbol id to a virtual symbol id by
/// adding `symbol_offset` -- always a shard GROUP's *first* registration's
/// own offset (plan/codekb.md item 43 Stage 6b), never any other
/// registration's, since every registration of one physical shard shares
/// the exact same underlying row and therefore the exact same norm id once
/// [`SymbolNormResolver::resolve`] resolves whichever virtual id this
/// produces: anchoring on the lowest offset is an arbitrary but consistent
/// choice, not a semantic one.
fn to_virtual_symbol(symbol_offset: i64, local: SymbolId) -> Result<SymbolId, NormalizeError> {
    let virtual_id = symbol_offset
        .checked_add(i64::from(local.0))
        .ok_or(NormalizeError::IdOverflow)?;
    let virtual_id = u32::try_from(virtual_id).map_err(|_| NormalizeError::IdOverflow)?;
    Ok(SymbolId(virtual_id))
}

/// Translates a physical (shard-local) call-site id to a virtual call-site
/// id by adding one registration's own `call_site_offset` -- unlike
/// [`to_virtual_symbol`], every one of a shard GROUP's registrations calls
/// this once, at output-emission time, since (unlike a norm id) a virtual
/// call site id is genuinely per-registration: [`Store::write_widened_call_targets`]/
/// [`Store::write_effective_completeness`] key their rows by the exact
/// virtual call site every registration's own view of `snapshot` names.
fn to_virtual_call_site(
    call_site_offset: i64,
    local: CallSiteId,
) -> Result<CallSiteId, NormalizeError> {
    let virtual_id = call_site_offset
        .checked_add(i64::from(local.0))
        .ok_or(NormalizeError::IdOverflow)?;
    let virtual_id = u32::try_from(virtual_id).map_err(|_| NormalizeError::IdOverflow)?;
    Ok(CallSiteId(virtual_id))
}

/// The result of matching `snapshot`'s extractor-local `fact_files` table
/// against its discovery-time `files` table (step 5 of
/// [`normalize_snapshot`]).
struct FileReconciliation {
    files_matched: usize,
    files_unmatched: usize,
}

/// Matches every extractor-local `fact_files` entry in `snapshot` against
/// its discovery-time `files` table by exact relative-path equality.
fn reconcile_files(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<FileReconciliation, NormalizeError> {
    // Physical rows, then multiplied by each shard's registration count --
    // never `Store::fact_files`, which expands to one owned `FileFact` per
    // REGISTRATION (4,784,595 of them on the Linux kernel against 1,205,610
    // physical rows) when all this needs is two counters (plan/codekb.md
    // item 53; the same physical-vs-registration correction DEFECT-B made
    // for fact counting).
    let fact_files = store.all_shard_fact_files(snapshot)?;
    let snapshot_files = store.files(snapshot)?;

    let mut by_path: HashMap<&str, FileId> = HashMap::with_capacity(snapshot_files.len());
    for (file_id, path) in &snapshot_files {
        by_path.insert(path.as_str(), *file_id);
    }

    // Counts only: the per-row `(fact_file_id -> file_id)` table this used
    // to materialize (`norm_files`) had no production reader and was dropped
    // by migration 15 (plan/codekb.md item 53) -- it cost 4.78M row inserts
    // per kernel update. The matched/unmatched counters ARE consumed (the
    // `codekb update` summary reports them), so the path matching itself
    // stays exactly as it was.
    let mut files_matched = 0usize;
    let mut files_unmatched = 0usize;
    for (relative_path, multiplicity) in &fact_files {
        let target = if by_path.contains_key(relative_path.as_str()) {
            &mut files_matched
        } else {
            &mut files_unmatched
        };
        *target = target
            .checked_add(*multiplicity)
            .ok_or(NormalizeError::CountOverflow)?;
    }

    Ok(FileReconciliation {
        files_matched,
        files_unmatched,
    })
}

/// Runs Phase 5 normalization over every session symbol currently stored in
/// `snapshot`: groups them by stable key (via a per-DISTINCT-PHYSICAL-SHARD
/// scan, not a bulk per-session read -- plan/codekb.md item 43 Stage 6b),
/// picks each group's canonical representative by authority precedence,
/// assigns dense norm ids in a deterministic order, reconciles the
/// extractor-local file table against the snapshot's discovery-time file
/// table, and writes the result through [`Store::write_normalization`].
///
/// Unlike before migration 11, there is no `symbol_map` to write alongside
/// the [`NormSymbol`] rows: every session symbol's norm id is derived, at
/// read time, from its own `stable_key_id` (`codekb-store`'s `norm.rs`
/// module docs). Unlike before Stage 6b, this function also never builds a
/// dense, virtual-symbol-id-indexed `Vec<u32>` in memory: on a snapshot with
/// widely-shared header BLOCK shards, that vector's length is the
/// snapshot's *synthesized session* count, which can be orders of magnitude
/// larger than its physical symbol population. In its place, a
/// [`SymbolNormResolver`] (`O(physical symbols + registrations)` memory)
/// answers the same "virtual symbol id -> norm id" question for the private
/// `widen_candidate_sets`'s own working input.
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] if reading session facts or writing
/// normalization output fails -- including
/// [`codekb_store::StoreError::NotNormalizing`] if `snapshot` is not
/// currently in the `Normalizing` lifecycle state --
/// [`NormalizeError::CountOverflow`] if a counter would not fit its storage
/// width, [`NormalizeError::IdOverflow`] if a virtual id computed from a
/// shard offset would not fit its storage width, and
/// [`NormalizeError::Inconsistent`] if the physical scan named a
/// `stable_key_id`/canonical symbol id that a follow-up batch read could not
/// resolve, a shard group had no registrations, or an authority rank
/// outside the private `rank_to_authority`'s domain -- internal invariant
/// violations, not something caused by the snapshot's own fact content.
pub fn normalize_snapshot(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<(NormalizeStats, NormalizeTimings), NormalizeError> {
    // Step 1: one `distinct_shard_groups` call, then exactly one physical
    // scan per DISTINCT shard (never once per registration): aggregate per
    // `stable_key_id` (`argmin (rank, no_def, virtual_id)`, `min_rank`,
    // `max_rank`, `count`) with no per-group member buffering, folding in
    // each physical row's registration multiplicity via
    // `GroupAggregate::observe_n` rather than by re-reading the same
    // physical row once per registration -- O(physical symbols) time and
    // memory (plus O(groups)), not O(synthesized sessions).
    let mut timings = NormalizeTimings::default();
    let groups = store.distinct_shard_groups(snapshot)?;
    let authorities = store.authority_lookup_map()?;

    let mut aggregates: HashMap<u32, GroupAggregate> = HashMap::new();
    let mut session_symbols: usize = 0;
    for group in &groups {
        let first = first_registration(group)?;
        let multiplicity =
            u32::try_from(group.registrations.len()).map_err(|_| NormalizeError::CountOverflow)?;
        let multiplicity_usize =
            usize::try_from(multiplicity).map_err(|_| NormalizeError::CountOverflow)?;

        let read_started = Instant::now();
        let physical_rows = store.shard_normalization_symbols(group.shard_id, &authorities)?;
        timings.read_shard_symbols = timings
            .read_shard_symbols
            .saturating_add(read_started.elapsed());
        let aggregate_started = Instant::now();
        let contribution = physical_rows
            .len()
            .checked_mul(multiplicity_usize)
            .ok_or(NormalizeError::CountOverflow)?;
        session_symbols = session_symbols
            .checked_add(contribution)
            .ok_or(NormalizeError::CountOverflow)?;

        for symbol in &physical_rows {
            let rank = authority_rank(symbol.authority);
            let no_def = !symbol.has_definition;
            let virtual_id = to_virtual_symbol(first.symbol_offset, symbol.id)?.0;
            aggregates
                .entry(symbol.stable_key_id)
                .or_insert_with(|| GroupAggregate::starting_at(rank, no_def, virtual_id))
                .observe_n(rank, no_def, virtual_id, multiplicity)?;
        }
        timings.aggregate = timings
            .aggregate
            .saturating_add(aggregate_started.elapsed());
    }

    // Steps 2-3: resolve the used stable keys, sort into group order, assign
    // dense norm ids, batch-fetch each group's canonical symbol, and build
    // every `NormSymbol` row -- see `resolve_norm_rows`'s own doc comment.
    let stage_started = Instant::now();
    let resolved = resolve_norm_rows(store, snapshot, aggregates)?;
    timings.resolve = stage_started.elapsed();

    let stage_started = Instant::now();
    let reconciliation = reconcile_files(store, snapshot)?;
    timings.reconcile_files = stage_started.elapsed();
    let norm_symbols = resolved.norm_rows.len();

    let stage_started = Instant::now();
    store.write_normalization(snapshot, &resolved.norm_rows)?;
    timings.write_normalization = stage_started.elapsed();

    // Builds the `SymbolNormResolver` this run's widening pass needs, over
    // the `stable_key_id -> norm_id` map `resolve_norm_rows` just assigned --
    // see `Store::build_symbol_norm_resolver`'s own doc comment.
    let stage_started = Instant::now();
    let norm_resolver = store.build_symbol_norm_resolver(&groups, &resolved.id_to_norm)?;
    timings.norm_resolver_build = stage_started.elapsed();

    // Part 3 of the merge-time candidate widening effort: the merge-time
    // candidate-set widening overlay, computed over the norm-id space this
    // run just wrote, via `norm_resolver` rather than a dense
    // virtual-id-indexed vector or `store.all_norm_symbol_map`.
    let stage_started = Instant::now();
    let widening = widen_candidate_sets(store, snapshot, &groups, &norm_resolver)?;
    timings.widen = stage_started.elapsed();
    let stage_started = Instant::now();
    store.write_widened_call_targets(snapshot, &widening.widened_rows)?;
    store.write_effective_completeness(snapshot, &widening.effective_rows)?;
    timings.write_overlays = stage_started.elapsed();

    Ok((
        NormalizeStats {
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
        },
        timings,
    ))
}

/// Output of [`resolve_norm_rows`]: every [`NormSymbol`] row it built (in
/// assigned-norm-id order), the `stable_key_id -> norm_id` map
/// [`normalize_snapshot`] feeds into [`Store::build_symbol_norm_resolver`],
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
                "stable_key_id {stable_key_id} observed while aggregating session symbols has \
                 no matching stable_keys row"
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
/// every `candidate_set` call site in `snapshot`, plus (Stage FP-2) the
/// function-pointer-binding overlay over every `Unresolved
/// (UnknownFunctionPointerTarget)` call site:
///
/// 1. **Widening**: for a `candidate_set` call site with a `declared_target`,
///    the norm ids reachable from the declared target's norm id through the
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
/// 3. **Function-pointer-binding widening** (Stage FP-2, plan/codekb.md item
///    43): for an `Unresolved(UnknownFunctionPointerTarget)` call site whose
///    `declared_target` names a function-pointer field (Stage FP-1) that at
///    least one `RelationKind::BindsFunctionPointer` relation anywhere in the
///    snapshot binds to a concrete function, every such bound function
///    becomes a `May` widened target with provenance
///    `EdgeProvenance::FunctionPointerBinding`, and the call site gets an
///    `effective_completeness` row of `CandidateCompleteness::Unknown` (open
///    world: an unindexed translation unit could always bind another
///    function). Unlike (1)/(2), this never touches a `candidate_set` call
///    site and the base resolution never changes -- the derived candidates
///    live only in the two overlay tables (docs/semantic-model.md section
///    3.1: an unresolved site still produces no BASE target edges). A field
///    with no recorded binding anywhere leaves the call site untouched: it
///    stays a pure `Unresolved` frontier site.
///
/// All three are derived overlays: this function never reads or writes a
/// `call_sites`/`call_targets` row itself beyond the read-only per-shard
/// [`Store::shard_call_sites`]/[`Store::shard_call_targets`]/[`Store::shard_relations`]/
/// [`Store::extractor_runs`] calls needed to compute them.
///
/// Scans each of `groups`' distinct physical shards exactly once (plan/
/// codekb.md item 43 Stage 6b), not once per registration: every widening
/// decision input (a call site's `resolution`/`declared_target`, a relation's
/// `subject`/`object`/`kind`, a call target's own `target`) lives on the
/// PHYSICAL row and is identical across every registration that shares its
/// shard, so the widening/degradation decision itself is computed once per
/// physical call site and then EXPANDED into one output row per
/// registration at emission time (`to_virtual_call_site`) -- and every
/// counter [`NormalizeStats`] reports is likewise multiplied by the shard's
/// registration count, so the reported totals stay identical to what a
/// once-per-registration scan would have produced.
fn widen_candidate_sets(
    store: &Store,
    snapshot: SnapshotId,
    groups: &[ShardGroup],
    resolver: &SymbolNormResolver,
) -> Result<WideningOutcome, NormalizeError> {
    // The norm-space `overrides` graph, reversed (base -> its known
    // overriders): built directly from `shard_relations`, independent of
    // `codekb-graph`/`codekb-logic` (which build their own copies from the
    // same `RelationKind::Overrides` facts for their own purposes) -- Phase
    // 5 normalization must not depend on later-phase crates. The same pass
    // also collects every session symbol `RelationKind::TestGated` marks
    // (plan/codekb.md item 28: a Rust `impl` that only exists in a build
    // with `cfg(test)` enabled, e.g. a `PanicRunner`-style test double) --
    // consulted below so widening never offers such a symbol as a
    // cross-context candidate to a call site outside test code.
    let overrides = build_overrides_and_sessions(store, groups, resolver)?;

    let has_failed_run = store.extractor_runs(snapshot)?.iter().any(|run| {
        matches!(
            run.status,
            ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut
        )
    });

    let mut outcome = WideningOutcome::default();
    for group in groups {
        widen_shard_group(
            store,
            group,
            resolver,
            &overrides,
            has_failed_run,
            &mut outcome,
        )?;
    }
    Ok(outcome)
}

/// Every `candidate_set` call site's own base targets, translated to norm
/// ids and keyed by shard `group`'s own LOCAL call site id (never a virtual
/// one -- this map is scoped to one shard, so a local id never collides
/// across shards).
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure, and
/// [`NormalizeError::IdOverflow`] if a virtual id computed from a shard
/// offset does not fit its storage width.
fn build_shard_base_targets(
    store: &Store,
    group: &ShardGroup,
    first: &ShardRegistration,
    resolver: &SymbolNormResolver,
) -> Result<HashMap<CallSiteId, BTreeSet<u32>>, NormalizeError> {
    let mut base_targets_by_site: HashMap<CallSiteId, BTreeSet<u32>> = HashMap::new();
    for target in store.shard_call_targets(group.shard_id)? {
        let virtual_target = to_virtual_symbol(first.symbol_offset, target.target)?;
        if let Some(norm) = resolver.resolve(virtual_target) {
            base_targets_by_site
                .entry(target.call_site)
                .or_default()
                .insert(norm);
        }
    }
    Ok(base_targets_by_site)
}

/// [`widen_candidate_sets`]'s per-shard-group body: computes the
/// widening/degradation decision once per PHYSICAL call site in `group`,
/// then expands each decision into one row per registration (folding
/// `outcome`'s counters by `group.registrations.len()` at the same time) --
/// see [`widen_candidate_sets`]'s own doc comment for why this is sound.
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure,
/// [`NormalizeError::CountOverflow`] if a counter overflows,
/// [`NormalizeError::IdOverflow`] if a virtual id computed from a shard
/// offset does not fit its storage width, and
/// [`NormalizeError::Inconsistent`] if `group` has no registrations.
fn widen_shard_group(
    store: &Store,
    group: &ShardGroup,
    resolver: &SymbolNormResolver,
    overrides: &OverridesAndSessions,
    has_failed_run: bool,
    outcome: &mut WideningOutcome,
) -> Result<(), NormalizeError> {
    let first = first_registration(group)?;
    let multiplicity =
        u32::try_from(group.registrations.len()).map_err(|_| NormalizeError::CountOverflow)?;
    let multiplicity_usize =
        usize::try_from(multiplicity).map_err(|_| NormalizeError::CountOverflow)?;
    let base_targets_by_site = build_shard_base_targets(store, group, first, resolver)?;
    let empty_targets: BTreeSet<u32> = BTreeSet::new();

    for call_site in store.shard_call_sites(group.shard_id, first.build_context_id)? {
        match call_site.resolution {
            Resolution::CandidateSet(base_completeness) => {
                let ctx = CandidateSetWideningContext {
                    first,
                    group,
                    resolver,
                    overrides,
                    has_failed_run,
                    multiplicity_usize,
                    base_targets_by_site: &base_targets_by_site,
                    empty_targets: &empty_targets,
                };
                widen_candidate_set_call_site(
                    call_site.id,
                    call_site.declared_target,
                    base_completeness,
                    &ctx,
                    outcome,
                )?;
            }
            Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget) => {
                let ctx = FunctionPointerWideningContext {
                    first,
                    group,
                    resolver,
                    fp_bindings: &overrides.fp_bindings,
                    multiplicity_usize,
                };
                widen_function_pointer_call_site(
                    call_site.id,
                    call_site.declared_target,
                    &ctx,
                    outcome,
                )?;
            }
            Resolution::Exact | Resolution::Unresolved(_) => {}
        }
    }
    Ok(())
}

/// Bundles [`widen_candidate_set_call_site`]'s per-shard-group context into
/// one reference, purely to keep that function's own argument count under
/// clippy's `too_many_arguments` threshold -- every field here is exactly
/// what [`widen_shard_group`] already has in scope.
struct CandidateSetWideningContext<'a> {
    first: &'a ShardRegistration,
    group: &'a ShardGroup,
    resolver: &'a SymbolNormResolver,
    overrides: &'a OverridesAndSessions,
    has_failed_run: bool,
    multiplicity_usize: usize,
    base_targets_by_site: &'a HashMap<CallSiteId, BTreeSet<u32>>,
    empty_targets: &'a BTreeSet<u32>,
}

/// [`widen_shard_group`]'s `candidate_set` branch: computes the
/// widening/degradation decision for one physical call site --
/// [`widen_candidate_sets`]'s doc comment, points 1 and 2.
///
/// # Errors
///
/// Returns [`NormalizeError::CountOverflow`] if a counter overflows, and
/// [`NormalizeError::IdOverflow`] if a virtual id computed from a shard
/// offset does not fit its storage width.
fn widen_candidate_set_call_site(
    call_site_id: CallSiteId,
    declared_target: Option<SymbolId>,
    base_completeness: CandidateCompleteness,
    ctx: &CandidateSetWideningContext<'_>,
    outcome: &mut WideningOutcome,
) -> Result<(), NormalizeError> {
    // Degrade only a completeness STRONGER than `Partial`. `Partial` itself
    // needs no row (nothing to demote), and `Unknown` is WEAKER than
    // `Partial` in the model's ordering (docs/semantic-model.md; the
    // validator's `effective_completeness_never_stronger` rule ranks Unknown
    // below Partial) -- writing `Partial` over an `Unknown` base would
    // PROMOTE the claim, which the first real C++ repository (Autoware, plan
    // item 24) immediately flagged as 11 validation violations: its driver
    // emits Unknown-completeness candidate sets, and fixtures never combined
    // one with a failed extractor run.
    let degradable = matches!(
        base_completeness,
        CandidateCompleteness::CompleteWithinBuildContext
            | CandidateCompleteness::CompleteWithinRepository
            | CandidateCompleteness::RepositoryLocal
    );
    if ctx.has_failed_run && degradable {
        for registration in &ctx.group.registrations {
            let virtual_call_site =
                to_virtual_call_site(registration.call_site_offset, call_site_id)?;
            outcome
                .effective_rows
                .push((virtual_call_site, CandidateCompleteness::Partial));
        }
        outcome.degraded_call_sites = outcome
            .degraded_call_sites
            .checked_add(ctx.multiplicity_usize)
            .ok_or(NormalizeError::CountOverflow)?;
    }

    let Some(declared_target) = declared_target else {
        return Ok(());
    };
    let declared_virtual = to_virtual_symbol(ctx.first.symbol_offset, declared_target)?;
    let Some(declared_norm) = ctx.resolver.resolve(declared_virtual) else {
        outcome.corrupt_declared_targets = outcome
            .corrupt_declared_targets
            .checked_add(ctx.multiplicity_usize)
            .ok_or(NormalizeError::CountOverflow)?;
        return Ok(());
    };

    let base_targets = ctx
        .base_targets_by_site
        .get(&call_site_id)
        .unwrap_or(ctx.empty_targets);
    let mut candidates = transitive_overriders(&ctx.overrides.reverse_overrides, declared_norm);
    candidates.retain(|&norm| {
        !is_fully_test_gated(
            norm,
            &ctx.overrides.norm_to_sessions,
            &ctx.overrides.test_gated_symbols,
        )
    });
    if !base_targets.contains(&declared_norm) {
        candidates.remove(&declared_norm);
    }

    let delta: Vec<u32> = candidates.difference(base_targets).copied().collect();
    if delta.is_empty() {
        return Ok(());
    }
    outcome.widened_call_sites = outcome
        .widened_call_sites
        .checked_add(ctx.multiplicity_usize)
        .ok_or(NormalizeError::CountOverflow)?;
    let delta_contribution = delta
        .len()
        .checked_mul(ctx.multiplicity_usize)
        .ok_or(NormalizeError::CountOverflow)?;
    outcome.widened_targets = outcome
        .widened_targets
        .checked_add(delta_contribution)
        .ok_or(NormalizeError::CountOverflow)?;
    for target_norm in &delta {
        for registration in &ctx.group.registrations {
            let virtual_call_site =
                to_virtual_call_site(registration.call_site_offset, call_site_id)?;
            outcome.widened_rows.push((
                virtual_call_site,
                *target_norm,
                EdgeProvenance::CrossContext,
            ));
        }
    }
    Ok(())
}

/// Bundles [`widen_function_pointer_call_site`]'s per-shard-group context
/// (everything invariant across the one physical call site it is called for)
/// into one reference, purely to keep that function's own argument count
/// under clippy's `too_many_arguments` threshold -- every field here is
/// exactly what [`widen_shard_group`] already has in scope.
struct FunctionPointerWideningContext<'a> {
    first: &'a ShardRegistration,
    group: &'a ShardGroup,
    resolver: &'a SymbolNormResolver,
    fp_bindings: &'a BTreeMap<u32, BTreeSet<u32>>,
    multiplicity_usize: usize,
}

/// [`widen_shard_group`]'s Stage FP-2 branch: one physical call site whose
/// resolution is `Unresolved(UnknownFunctionPointerTarget)`. If its
/// `declared_target` (the function-pointer field the call dereferences,
/// Stage FP-1) resolves to a norm id `ctx.fp_bindings` records at least one
/// bound function for, emits one widened row per (registration, bound
/// function) pair with provenance [`EdgeProvenance::FunctionPointerBinding`],
/// plus one `effective_completeness` row of
/// [`CandidateCompleteness::Unknown`] per registration -- see
/// [`widen_candidate_sets`]'s doc comment (point 3) for why the derived
/// completeness is always `Unknown` rather than something weakened from a
/// base value. A call site with no `declared_target`, a `declared_target`
/// with no norm mapping (counted as a `corrupt_declared_targets`, mirroring
/// [`widen_shard_group`]'s own CandidateSet-branch guard), or a field with no
/// recorded binding anywhere is left untouched: it stays (or remains
/// counted as) a pure `Unresolved` frontier site.
///
/// # Errors
///
/// Returns [`NormalizeError::CountOverflow`] if a counter overflows, and
/// [`NormalizeError::IdOverflow`] if a virtual id computed from a shard
/// offset does not fit its storage width.
fn widen_function_pointer_call_site(
    call_site_id: CallSiteId,
    declared_target: Option<SymbolId>,
    ctx: &FunctionPointerWideningContext<'_>,
    outcome: &mut WideningOutcome,
) -> Result<(), NormalizeError> {
    let Some(field_target) = declared_target else {
        return Ok(());
    };
    let field_virtual = to_virtual_symbol(ctx.first.symbol_offset, field_target)?;
    let Some(field_norm) = ctx.resolver.resolve(field_virtual) else {
        outcome.corrupt_declared_targets = outcome
            .corrupt_declared_targets
            .checked_add(ctx.multiplicity_usize)
            .ok_or(NormalizeError::CountOverflow)?;
        return Ok(());
    };
    let Some(bound_functions) = ctx.fp_bindings.get(&field_norm) else {
        return Ok(());
    };
    if bound_functions.is_empty() {
        return Ok(());
    }

    outcome.widened_call_sites = outcome
        .widened_call_sites
        .checked_add(ctx.multiplicity_usize)
        .ok_or(NormalizeError::CountOverflow)?;
    let delta_contribution = bound_functions
        .len()
        .checked_mul(ctx.multiplicity_usize)
        .ok_or(NormalizeError::CountOverflow)?;
    outcome.widened_targets = outcome
        .widened_targets
        .checked_add(delta_contribution)
        .ok_or(NormalizeError::CountOverflow)?;

    for registration in &ctx.group.registrations {
        let virtual_call_site = to_virtual_call_site(registration.call_site_offset, call_site_id)?;
        outcome
            .effective_rows
            .push((virtual_call_site, CandidateCompleteness::Unknown));
        for &function_norm in bound_functions {
            outcome.widened_rows.push((
                virtual_call_site,
                function_norm,
                EdgeProvenance::FunctionPointerBinding,
            ));
        }
    }
    Ok(())
}

/// The norm-space `overrides` graph and test-gating data
/// [`widen_candidate_sets`] needs, computed together since both come from
/// the same per-shard scan.
struct OverridesAndSessions {
    /// The norm-space `overrides` graph, reversed (base -> its known
    /// overriders): built directly from `shard_relations`, independent of
    /// `codekb-graph`/`codekb-logic` (which build their own copies from the
    /// same `RelationKind::Overrides` facts for their own purposes) -- Phase
    /// 5 normalization must not depend on later-phase crates.
    reverse_overrides: HashMap<u32, Vec<u32>>,
    /// One representative virtual symbol id per PHYSICAL symbol
    /// [`RelationKind::TestGated`] marks (plan/codekb.md item 28: a Rust
    /// `impl` that only exists in a build with `cfg(test)` enabled, e.g. a
    /// `PanicRunner`-style test double) -- consulted so widening never
    /// offers such a symbol as a cross-context candidate to a call site
    /// outside test code. "One representative" (rather than every
    /// registration's own virtual copy) is enough: a `TestGated` relation's
    /// marking is a property of the PHYSICAL row, identical across every
    /// registration that shares its shard, and [`is_fully_test_gated`]'s
    /// per-norm AND-of-membership check gives the same boolean result
    /// whether it is evaluated over one representative per physical member
    /// or over every one of that member's `n` virtual copies (multiplying
    /// every side of an AND by the same constant factor never changes its
    /// result) -- see `norm_to_sessions`'s own doc comment for the matching
    /// representative set this is checked against.
    test_gated_symbols: HashSet<SymbolId>,
    /// One representative virtual symbol id per PHYSICAL symbol normalizing
    /// to a given norm id (the shard group's first registration's own
    /// virtual copy, from [`to_virtual_symbol`]), needed by
    /// [`is_fully_test_gated`] to decide whether *every* originating
    /// PHYSICAL symbol marks a candidate test-gated (a norm id unifying a
    /// real production impl in one shard with a test-double impl in another
    /// must still survive widening). See `test_gated_symbols`'s own doc
    /// comment for why one representative per physical member -- rather
    /// than every registration's own virtual copy -- is equivalent.
    norm_to_sessions: HashMap<u32, Vec<SymbolId>>,
    /// Stage FP-2's binding map: every `RelationKind::BindsFunctionPointer`
    /// relation anywhere in the snapshot, keyed by the function-pointer
    /// field's norm id and valued by the norm ids of every concrete function
    /// bound to it (subject = field, object = function -- see that
    /// [`RelationKind`] variant's own doc comment). `BTreeSet` rather than
    /// `Vec`/`HashSet` so [`widen_function_pointer_call_site`]'s emission
    /// order is deterministic across parallel and serial extraction, exactly
    /// like `reverse_overrides`'s own downstream `BTreeSet` in
    /// [`transitive_overriders`].
    fp_bindings: BTreeMap<u32, BTreeSet<u32>>,
}

/// Builds [`OverridesAndSessions`] -- see [`widen_candidate_sets`]'s doc
/// comment for the overall widening algorithm this feeds. Scans each of
/// `groups`' distinct physical shards exactly once: one
/// [`Store::shard_relations`] call (for `reverse_overrides`/
/// `test_gated_symbols`/`fp_bindings` -- Stage FP-2 adds the third without a
/// second relations scan, since `RelationKind::BindsFunctionPointer` facts
/// come from the exact same physical rows already being read here) and one
/// [`Store::shard_symbol_stable_keys`] call (for `norm_to_sessions`, cheaper
/// than re-deriving it from a second [`Store::shard_normalization_symbols`]
/// scan since this only needs each physical symbol's presence, not its
/// authority/definition).
///
/// # Errors
///
/// Returns [`NormalizeError::Store`] on a store read failure,
/// [`NormalizeError::IdOverflow`] if a virtual id computed from a shard
/// offset does not fit its storage width, and
/// [`NormalizeError::Inconsistent`] if a shard group has no registrations.
fn build_overrides_and_sessions(
    store: &Store,
    groups: &[ShardGroup],
    resolver: &SymbolNormResolver,
) -> Result<OverridesAndSessions, NormalizeError> {
    let mut reverse_overrides: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut test_gated_symbols: HashSet<SymbolId> = HashSet::new();
    let mut norm_to_sessions: HashMap<u32, Vec<SymbolId>> = HashMap::new();
    let mut fp_bindings: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();

    for group in groups {
        let first = first_registration(group)?;
        let symbol_offset = first.symbol_offset;

        for relation in store.shard_relations(group.shard_id, first.build_context_id)? {
            match relation.kind {
                RelationKind::Overrides => {
                    let subject_virtual = to_virtual_symbol(symbol_offset, relation.subject)?;
                    let object_virtual = to_virtual_symbol(symbol_offset, relation.object)?;
                    let overriding_norm = resolver.resolve(subject_virtual);
                    let base_norm = resolver.resolve(object_virtual);
                    if let (Some(overriding_norm), Some(base_norm)) = (overriding_norm, base_norm) {
                        reverse_overrides
                            .entry(base_norm)
                            .or_default()
                            .push(overriding_norm);
                    }
                }
                RelationKind::TestGated => {
                    let object_virtual = to_virtual_symbol(symbol_offset, relation.object)?;
                    test_gated_symbols.insert(object_virtual);
                }
                RelationKind::BindsFunctionPointer => {
                    let field_virtual = to_virtual_symbol(symbol_offset, relation.subject)?;
                    let function_virtual = to_virtual_symbol(symbol_offset, relation.object)?;
                    let field_norm = resolver.resolve(field_virtual);
                    let function_norm = resolver.resolve(function_virtual);
                    if let (Some(field_norm), Some(function_norm)) = (field_norm, function_norm) {
                        fp_bindings
                            .entry(field_norm)
                            .or_default()
                            .insert(function_norm);
                    }
                }
                _ => {}
            }
        }

        for (local_id, _stable_key_id) in store.shard_symbol_stable_keys(group.shard_id)? {
            let local_id = u32::try_from(local_id).map_err(|_| NormalizeError::IdOverflow)?;
            let virtual_id = to_virtual_symbol(symbol_offset, SymbolId(local_id))?;
            if let Some(norm) = resolver.resolve(virtual_id) {
                norm_to_sessions.entry(norm).or_default().push(virtual_id);
            }
        }
    }

    Ok(OverridesAndSessions {
        reverse_overrides,
        test_gated_symbols,
        norm_to_sessions,
        fp_bindings,
    })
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
/// happen for a norm id `transitive_overriders` returned, since every norm
/// id in `reverse` came from resolving a real physical symbol through
/// [`SymbolNormResolver`]) is conservatively "not test-gated" -- erring
/// toward not excluding a candidate is the safe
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
