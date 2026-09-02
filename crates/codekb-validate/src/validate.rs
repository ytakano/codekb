//! Phase 6 semantic validation (plan/codekb.md Phase 6: "Semantic Validation
//! and Quality Gates"): invariant checks over one snapshot's fact tables,
//! plus the subset of the plan's "Initial quality metrics" that is
//! computable from stored facts alone (differential tests and labeled-sample
//! precision/recall against a reference corpus are `codekb-bench`'s job, not
//! this crate's).
//!
//! [`validate_snapshot`] never stops at the first violation: every rule
//! below always runs, and every violation it finds is appended to the
//! report, mirroring `codekb doctor`'s "run every check" policy
//! (`codekb-cli`'s `commands::doctor`). This crate never repairs or discards
//! a fact -- it only reports what it finds. `codekb update`'s `Validating`
//! pipeline stage fails the whole update when [`ValidationReport::violations`]
//! is non-empty, so an internally-inconsistent snapshot is never promoted to
//! `Ready`/`Active` (plan/codekb.md Phase 1: "An incomplete snapshot is
//! never queryable as active").
//!
//! # Rules
//!
//! Each rule has a stable, `snake_case` [`Violation::rule`] id:
//!
//! 1. `evidence_exists` -- every `symbol`/`relation`/`call_site`/
//!    `call_target` evidence reference names an existing evidence row
//!    (docs/semantic-model.md section 8: "every base fact stores ...
//!    evidence").
//! 2. `relation_endpoints_exist` -- every relation's subject and object are
//!    existing symbols.
//! 3. `call_site_caller_exists` / `call_target_refs_exist` -- every call
//!    site's caller, `declared_target` (when set), and `receiver_type` (when
//!    set, checked against the extractor's type table) exist; every call
//!    target's call site and target symbol exist (docs/semantic-model.md
//!    section 8: "every target-bearing edge has evidence" implies the edge's
//!    endpoints must themselves exist).
//! 4. `exact_has_one_must_target` -- `Resolution::Exact` implies exactly one
//!    [`codekb_schema::CallTargetFact`] with [`EdgeModality::Must`].
//! 5. `candidate_set_targets_are_may` -- every [`codekb_schema::CallTargetFact`]
//!    attached to a `Resolution::CandidateSet` call site is
//!    [`EdgeModality::May`]. Zero targets is legal (docs/semantic-model.md
//!    section 3.1/3.2): an empty candidate set records a dynamic-dispatch
//!    site whose visible candidate set is empty, which is distinct from
//!    `Resolution::Unresolved` (rule 6), whose payload carries an explicit
//!    failure reason instead.
//! 6. `unresolved_has_no_targets` -- `Resolution::Unresolved` implies zero
//!    targets (docs/semantic-model.md section 3.1: "an unresolved site
//!    produces no target edges").
//! 7. `span_files_declared` -- every source span (symbol definitions,
//!    call-site spans, evidence source/expansion spans) names a file
//!    interned in the snapshot's extractor-local file table (`fact_files`).
//!    Every importer/extractor -- including `codekb_scip::import` -- emits
//!    its own batch-local file table and every span it produces references
//!    one of those local ids, never a discovery-time `files` id.
//! 8. `fact_context_exists` -- every fact's build context is interned in the
//!    snapshot (docs/semantic-model.md section 3.1/8: "every base fact
//!    belongs to exactly one build context").
//! 9. `norm_map_complete` -- when Phase 5 normalization has run (skipped
//!    otherwise, so this rule cannot spuriously fire in a snapshot that has
//!    not reached the `Normalizing` stage yet): every symbol id appears in
//!    the norm map, every map entry names an existing norm row, and every
//!    norm row's canonical symbol exists and maps back to that same norm id.
//! 10. `effective_completeness_never_stronger` -- Part 3's merge-time
//!     candidate-set widening overlay (docs/semantic-model.md section 3.2):
//!     every `effective_completeness` row names an existing call site that
//!     is either (a) a `candidate_set` call site, whose effective
//!     completeness is never a *stronger* guarantee than that call site's
//!     base completeness (an overlay may only ever weaken, never
//!     strengthen, what the base extraction found), or (b) the documented
//!     Stage FP-2 carve-out: an `Unresolved(UnknownFunctionPointerTarget)`
//!     call site, whose effective completeness must be exactly
//!     `CandidateCompleteness::Unknown` -- the base resolution carries no
//!     completeness at all to weaken from, so `Unknown` ("no completeness
//!     statement can be made") is the only value that never invents
//!     certainty. Any other effective value, or any other `Unresolved`
//!     failure reason paired with an `effective_completeness` row at all,
//!     is a violation.
//! 11. `widened_targets_reference_valid_norm_symbols` -- every
//!     `widened_call_targets` row names an existing call site and an
//!     existing norm symbol.
//!
//! # Reading a snapshot's facts: per physical shard, not per synthesized session
//!
//! (plan/codekb.md item 43 Stage 6e.) A snapshot's virtual (session-level)
//! fact count can be orders of magnitude larger than its physical fact
//! count, when a header-BLOCK shard is registered under many build contexts
//! within one snapshot: every registration synthesizes its own full set of
//! virtual symbols/evidence/call sites/call targets from the SAME physical
//! rows. [`validate_snapshot`] therefore never materializes a
//! snapshot-wide, virtual-id `Vec` of any of these families: it reads each
//! DISTINCT physical shard's rows exactly once (via [`Store::distinct_shard_groups`]
//! and the `shard_*` physical readers Stage 6a added), then re-derives every
//! registration's own virtual ids from that one physical read plus the
//! registration's own offsets. Two passes over `groups` do this:
//!
//! * **Pass 1** (shard-major): reads each shard's physical rows once,
//!   builds a small in-memory cache ([`ShardPhysical`]), and accumulates
//!   [`Metrics`] by multiplying each shard's own per-physical-row counts by
//!   its registration count (registration-invariant quantities -- a
//!   physical row's language/resolution/span-presence does not change
//!   across registrations, so this is exact, not an approximation).
//! * **Pass 2** (registration-major): flattens `groups` into every
//!   registration, sorted ascending by `symbol_offset` -- exactly the order
//!   `Store`'s own bulk readers used to produce, before this stage, since
//!   every one of a shard's five family offsets advances in lock-step per
//!   registration (see [`codekb_store::ShardRegistration`]'s doc comment).
//!   Each rule below walks this same registration list once per family it
//!   reads (mirroring the family-by-family loop nesting the pre-Stage-6e
//!   rule functions had), translating a cached physical row's shard-local
//!   ids to that registration's own virtual ids via checked offset
//!   arithmetic ([`to_virtual`]/[`to_virtual_u64`]) -- so a violation in a
//!   shard shared by N registrations is still reported N times, once per
//!   registration, each with that registration's own virtual ids, exactly
//!   as it was before this stage.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, EdgeModality,
    EdgeProvenance, Language, RelationFact, Resolution, ResolutionFailure, SnapshotId,
};
// `SymbolId` is only named by the `#[cfg(test)]`-only
// `dense_symbol_to_norm_map`/`lookup_norm_id` signatures (see their doc
// comments) -- gated the same way so a non-test build does not warn on an
// otherwise-unused import.
#[cfg(test)]
use codekb_schema::SymbolId;
use codekb_store::{
    ExtractorRun, ExtractorRunStatus, NormSymbol, ShardGroup, ShardRegistration, Store,
    SymbolNormResolver, ValidationEvidence, ValidationSymbol,
};

use crate::error::ValidateError;

/// One invariant violation found by [`validate_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Stable, `snake_case` identifier of the rule that was violated (see
    /// the module docs for the full list).
    pub rule: &'static str,
    /// Human-readable detail identifying the offending fact.
    pub detail: String,
}

impl Violation {
    fn new(rule: &'static str, detail: impl Into<String>) -> Self {
        Self {
            rule,
            detail: detail.into(),
        }
    }
}

/// Call-site counts by [`Resolution`] state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResolutionCounts {
    /// Number of call sites with `Resolution::Exact`.
    pub exact: usize,
    /// Number of call sites with `Resolution::CandidateSet(_)`.
    pub candidate_set: usize,
    /// Number of call sites with `Resolution::Unresolved(_)`.
    pub unresolved: usize,
}

/// Build-context coverage, computed the same way `codekb status --semantic`
/// computes it: a context counts as indexed when at least one extractor run
/// against it succeeded, and as failed when it has runs and none succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextCoverage {
    /// Number of build contexts interned in the snapshot.
    pub discovered: usize,
    /// Number of distinct build contexts with at least one succeeded
    /// extractor run.
    pub indexed: usize,
    /// Number of distinct build contexts with extractor runs, none of which
    /// succeeded.
    pub failed: usize,
}

/// Phase 5 normalization coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NormCoverage {
    /// Number of session-local symbols currently stored in the snapshot.
    pub session_symbols: usize,
    /// Number of normalized (stable-key) symbol identities recorded.
    pub norm_symbols: usize,
    /// Number of normalized identities backed by more than one session
    /// symbol.
    pub cross_context_groups: usize,
}

/// Per-language symbol counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LanguageCounts {
    /// Number of `Language::Cxx` symbols.
    pub cxx: usize,
    /// Number of `Language::Rust` symbols.
    pub rust: usize,
    /// Number of `Language::C` symbols.
    pub c: usize,
}

/// The subset of plan Phase 6's "Initial quality metrics" computable from a
/// snapshot's stored facts alone.
///
/// Deliberately does not derive `PartialEq`: it carries `f64` ratios, and
/// `clippy::float_cmp` (part of this workspace's hardening lint set) rightly
/// treats exact floating-point equality as a foot-gun even when the
/// comparison is compiler-generated. Callers that need to compare metrics
/// (tests included) should compare the integer fields directly and the
/// ratios with a tolerance.
#[derive(Debug, Clone)]
pub struct Metrics {
    /// Total number of symbols stored.
    pub symbols: usize,
    /// Total number of relations stored.
    pub relations: usize,
    /// Call sites by resolution state.
    pub call_sites: ResolutionCounts,
    /// `unresolved / total call sites`, or `0.0` when there are no call
    /// sites.
    pub unresolved_rate: f64,
    /// `evidence rows with a source span / total evidence rows`, or `1.0`
    /// when there is no evidence (vacuously fully covered: nothing lacks a
    /// span).
    pub facts_with_source_span: f64,
    /// Build-context discovery/indexing/failure coverage.
    pub contexts: ContextCoverage,
    /// Phase 5 normalization coverage.
    pub norm: NormCoverage,
    /// Per-language symbol counts.
    pub symbols_by_language: LanguageCounts,
}

/// The result of one [`validate_snapshot`] run: every invariant violation
/// found, plus quality metrics computed regardless of whether any violation
/// was found.
///
/// Does not derive `PartialEq`: see [`Metrics`]'s doc comment.
#[derive(Debug, Clone)]
pub struct ValidationReport {
    /// Every invariant violation found, in the order rules 1-9 (module docs)
    /// were checked.
    pub violations: Vec<Violation>,
    /// Quality metrics for the snapshot.
    pub metrics: Metrics,
    /// Where this validation's own wall time went (plan/codekb.md item 53).
    pub timings: ValidateTimings,
}

/// Wall time of each stage of one [`validate_snapshot`] call, so `codekb
/// update`'s phase report can show WHERE validation's cost sits instead of
/// one opaque bucket (plan/codekb.md item 53; the same measurement-first
/// discipline item 48 established for ingest).
///
/// Every field is pure diagnostics: nothing here feeds a decision, and the
/// timers themselves are a handful of [`Instant::now`] pairs per rule plus
/// six per distinct shard, negligible against the work they bracket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ValidateTimings {
    /// The whole-snapshot metadata loads before Pass 1 (`fact_files`,
    /// `fact_types`, `build_contexts`, `extractor_runs`, `norm_symbols`,
    /// the widening overlays).
    pub bulk_reads: Duration,
    /// Pass 1's per-distinct-shard store reads, by family.
    pub read_symbols: Duration,
    pub read_evidence: Duration,
    pub read_relations: Duration,
    pub read_call_sites: Duration,
    pub read_call_targets: Duration,
    pub read_stable_keys: Duration,
    /// Pass 1's in-memory accumulation over the rows just read.
    pub pass1_scan: Duration,
    /// Building and sorting Pass 2's flattened registration list.
    pub registration_flatten: Duration,
    /// Pass 2, one field per rule (module docs' rule ids).
    pub rule_evidence_exists: Duration,
    pub rule_relation_endpoints_exist: Duration,
    pub rule_call_site_caller_exists: Duration,
    pub rule_call_target_refs_exist: Duration,
    pub rule_resolution_target_shapes: Duration,
    pub rule_span_files_declared: Duration,
    pub rule_fact_context_exists: Duration,
    pub rule_norm_map_complete: Duration,
    pub rule_effective_completeness: Duration,
    pub rule_widened_targets: Duration,
    /// Resolver construction (`build_symbol_norm_resolver`,
    /// the private `CallSiteResolver::build`), which the last three rules
    /// depend on.
    pub norm_resolver_build: Duration,
    pub call_site_resolver_build: Duration,
}

/// One physical shard's cached fact rows, with shard-LOCAL ids (as if this
/// shard's own registration offsets were all `0`) -- built exactly once per
/// distinct physical shard in [`validate_snapshot`]'s Pass 1, then read many
/// times (once per registration) in Pass 2, so a shard shared by N build
/// contexts within one snapshot is read from the store exactly once instead
/// of N times (plan/codekb.md item 43 Stage 6e).
struct ShardPhysical {
    symbols: Vec<ValidationSymbol>,
    evidence: Vec<ValidationEvidence>,
    relations: Vec<RelationFact>,
    call_sites: Vec<CallSiteFact>,
    call_targets: Vec<CallTargetFact>,
    /// `call_targets` grouped by (shard-local) [`CallSiteId`] -- built once
    /// here instead of once per registration, since a call site's own set of
    /// targets is a physical, registration-invariant fact.
    targets_by_site: HashMap<CallSiteId, Vec<CallTargetFact>>,
    /// `(local_symbol_id, stable_key_id)` pairs, only populated when
    /// normalization has run (empty otherwise, mirroring rule 9's own
    /// "skipped entirely" gate) -- rule 9's forward direction reads this
    /// instead of `Store::shard_symbol_stable_keys` once per registration.
    stable_keys: Vec<(i64, i64)>,
}

/// Validates every base-fact invariant docs/semantic-model.md promises for
/// `snapshot`, and computes the metrics subset in [`Metrics`].
///
/// Every rule in the module docs always runs, and every violation it finds
/// is reported: this function never stops at the first violation.
///
/// # Errors
///
/// Returns [`ValidateError::Store`] if reading any of `snapshot`'s fact
/// tables fails, and [`ValidateError::CountOverflow`] if a metric counter
/// does not fit its storage width.
#[expect(
    clippy::too_many_lines,
    reason = "one function tying together Pass 1 (physical reads + metrics accumulation) and \
              Pass 2 (registration-major rule checks); splitting the two passes apart would \
              scatter the single place that proves they agree on the same `groups`"
)]
pub fn validate_snapshot(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<ValidationReport, ValidateError> {
    // One `ShardGroup` per DISTINCT physical shard `snapshot` references,
    // each carrying every registration (build context) that shares it --
    // the whole conversion below hangs off this single call instead of the
    // old per-family bulk reads (`all_symbols`/`all_relations`/`all_call_sites`/
    // `all_call_targets`/`validation_symbols`/`validation_evidence`/
    // `all_norm_symbol_map`), each of which used to run once PER REGISTRATION.
    let mut timings = ValidateTimings::default();
    let bulk_started = Instant::now();
    let groups = store.distinct_shard_groups(snapshot)?;
    // `fact_files`/`fact_types` are COUNTED, never loaded: nothing in this
    // crate reads their content -- only their row count, to cross-check
    // `Store::fact_counts`' stored-count aggregate against the actual rows.
    // The old bulk loads' assumption that "their size is bounded by the
    // number of distinct files/types" was wrong at kernel scale: both
    // readers expand per REGISTRATION, so `Store::fact_files` was building
    // 4,784,595 `FileFact`s (each with an owned path) for one `.len()`
    // call, ~20s of validation's own time (plan/codekb.md item 53).
    let fact_file_rows = store.fact_file_row_count(snapshot)?;
    let fact_type_rows = store.fact_type_row_count(snapshot)?;
    let build_contexts = store.build_contexts(snapshot)?;
    let extractor_runs = store.extractor_runs(snapshot)?;
    let norm_symbols = store.norm_symbols(snapshot)?;
    let widened_call_targets = store.all_widened_call_targets(snapshot)?;
    let effective_completeness = store.all_effective_completeness(snapshot)?;

    // Every dense id family's total, from the AUTHORITATIVE source
    // (`Store::fact_counts`, an aggregate over `snapshot_shards`/`shards` --
    // never a scan of the fact rows this function itself loaded above) --
    // see this module's doc comment and `verify_family_total`'s for why a
    // range check against this total is sound.
    let fact_counts = store.fact_counts(snapshot)?;
    verify_family_total("fact_files", fact_file_rows, fact_counts.files)?;
    verify_family_total("fact_types", fact_type_rows, fact_counts.types)?;

    // Every rule below trusts these as `u64` (widening `usize` once, here,
    // rather than at every `id < total` comparison a rule makes).
    let symbol_total =
        u64::try_from(fact_counts.symbols).map_err(|_| ValidateError::CountOverflow)?;
    let evidence_total =
        u64::try_from(fact_counts.evidence).map_err(|_| ValidateError::CountOverflow)?;
    let call_site_total =
        u64::try_from(fact_counts.call_sites).map_err(|_| ValidateError::CountOverflow)?;
    // A span's file id is declared in the extractor-local session file
    // table (`fact_files`, populated by the Clang driver/ra-worker wire
    // protocol and, since plan/codekb.md item 22, `codekb_scip::import`'s
    // own batch-local file table) -- never in the snapshot's discovery-time
    // file table (`files`, populated by `Store::record_file`), which exists
    // to reconcile extractor-local ids against a stable path, not to be
    // referenced by a span directly.
    let known_file_total =
        u64::try_from(fact_counts.files).map_err(|_| ValidateError::CountOverflow)?;
    let fact_type_total =
        u64::try_from(fact_counts.types).map_err(|_| ValidateError::CountOverflow)?;
    // `build_contexts` is bounded by the number of build contexts (typically
    // thousands, not millions), so a materialized `HashSet` here is cheap;
    // range-checking it would not meaningfully change performance.
    let build_context_ids: HashSet<BuildContextId> =
        build_contexts.iter().map(|(id, _, _)| *id).collect();
    // Bounded by the number of distinct norm symbols, not the synthesized
    // session count -- used by rule 9 (only when normalization ran) and rule
    // 11 (always: an empty set correctly fails every `widened_call_targets`
    // row when normalization never ran).
    let norm_ids: HashSet<u32> = norm_symbols.iter().map(|row| row.id).collect();
    let normalizing = !norm_symbols.is_empty();
    let stable_key_to_norm = if normalizing {
        store.stable_key_norm_map(snapshot)?
    } else {
        HashMap::new()
    };

    // --- Pass 1 (shard-major): read each distinct physical shard's rows
    // exactly once, cache them, and accumulate every metric that depends on
    // a registration-invariant per-physical-row property (language,
    // resolution state, source-span presence) by multiplying that shard's
    // own count by its registration count.
    timings.bulk_reads = bulk_started.elapsed();
    let mut shard_cache: HashMap<i64, ShardPhysical> = HashMap::with_capacity(groups.len());
    let mut symbols_loaded = 0usize;
    let mut evidence_loaded = 0usize;
    let mut call_sites_loaded = 0usize;
    let mut relations_loaded = 0usize;
    let mut resolution_counts = ResolutionCounts::default();
    let mut with_span = 0usize;
    let mut symbols_by_language = LanguageCounts::default();

    for group in &groups {
        let first = first_registration(group)?;
        let multiplicity = group.registrations.len();

        let read_started = Instant::now();
        let symbols = store.shard_validation_symbols(group.shard_id, first.build_context_id)?;
        timings.read_symbols = timings.read_symbols.saturating_add(read_started.elapsed());
        let read_started = Instant::now();
        let evidence = store.shard_validation_evidence(group.shard_id, first.build_context_id)?;
        timings.read_evidence = timings.read_evidence.saturating_add(read_started.elapsed());
        let read_started = Instant::now();
        let relations = store.shard_relations(group.shard_id, first.build_context_id)?;
        timings.read_relations = timings
            .read_relations
            .saturating_add(read_started.elapsed());
        let read_started = Instant::now();
        let call_sites = store.shard_call_sites(group.shard_id, first.build_context_id)?;
        timings.read_call_sites = timings
            .read_call_sites
            .saturating_add(read_started.elapsed());
        let read_started = Instant::now();
        let call_targets = store.shard_call_targets(group.shard_id)?;
        timings.read_call_targets = timings
            .read_call_targets
            .saturating_add(read_started.elapsed());
        let read_started = Instant::now();
        let stable_keys = if normalizing {
            store.shard_symbol_stable_keys(group.shard_id)?
        } else {
            Vec::new()
        };
        timings.read_stable_keys = timings
            .read_stable_keys
            .saturating_add(read_started.elapsed());
        let scan_started = Instant::now();

        symbols_loaded = checked_add_mul(symbols_loaded, symbols.len(), multiplicity)?;
        evidence_loaded = checked_add_mul(evidence_loaded, evidence.len(), multiplicity)?;
        call_sites_loaded = checked_add_mul(call_sites_loaded, call_sites.len(), multiplicity)?;
        relations_loaded = checked_add_mul(relations_loaded, relations.len(), multiplicity)?;

        let mut shard_with_span = 0usize;
        for record in &evidence {
            if record.source_span.is_some() {
                shard_with_span = shard_with_span
                    .checked_add(1)
                    .ok_or(ValidateError::CountOverflow)?;
            }
        }
        with_span = checked_add_mul(with_span, shard_with_span, multiplicity)?;

        let mut shard_lang = LanguageCounts::default();
        for symbol in &symbols {
            let counter = match symbol.language {
                Language::Cxx => &mut shard_lang.cxx,
                Language::Rust => &mut shard_lang.rust,
                Language::C => &mut shard_lang.c,
            };
            *counter = counter.checked_add(1).ok_or(ValidateError::CountOverflow)?;
        }
        symbols_by_language.cxx =
            checked_add_mul(symbols_by_language.cxx, shard_lang.cxx, multiplicity)?;
        symbols_by_language.rust =
            checked_add_mul(symbols_by_language.rust, shard_lang.rust, multiplicity)?;
        symbols_by_language.c = checked_add_mul(symbols_by_language.c, shard_lang.c, multiplicity)?;

        let mut shard_resolution = ResolutionCounts::default();
        for site in &call_sites {
            let counter = match &site.resolution {
                Resolution::Exact => &mut shard_resolution.exact,
                Resolution::CandidateSet(_) => &mut shard_resolution.candidate_set,
                Resolution::Unresolved(_) => &mut shard_resolution.unresolved,
            };
            *counter = counter.checked_add(1).ok_or(ValidateError::CountOverflow)?;
        }
        resolution_counts.exact = checked_add_mul(
            resolution_counts.exact,
            shard_resolution.exact,
            multiplicity,
        )?;
        resolution_counts.candidate_set = checked_add_mul(
            resolution_counts.candidate_set,
            shard_resolution.candidate_set,
            multiplicity,
        )?;
        resolution_counts.unresolved = checked_add_mul(
            resolution_counts.unresolved,
            shard_resolution.unresolved,
            multiplicity,
        )?;

        let mut targets_by_site: HashMap<CallSiteId, Vec<CallTargetFact>> = HashMap::new();
        for target in &call_targets {
            targets_by_site
                .entry(target.call_site)
                .or_default()
                .push(*target);
        }

        shard_cache.insert(
            group.shard_id,
            ShardPhysical {
                symbols,
                evidence,
                relations,
                call_sites,
                call_targets,
                targets_by_site,
                stable_keys,
            },
        );
        timings.pass1_scan = timings.pass1_scan.saturating_add(scan_started.elapsed());
    }

    verify_family_total("symbols", symbols_loaded, fact_counts.symbols)?;
    verify_family_total("evidence", evidence_loaded, fact_counts.evidence)?;
    verify_family_total("call_sites", call_sites_loaded, fact_counts.call_sites)?;

    // --- Pass 2 (registration-major): every registration in `snapshot`,
    // sorted ascending by `symbol_offset` -- the same order
    // `snapshot_shard_entries` (and therefore every pre-Stage-6e bulk
    // reader) produced, since a shard's five family offsets advance in
    // lock-step per registration (`ShardRegistration`'s own doc comment).
    let flatten_started = Instant::now();
    let mut registrations: Vec<(i64, ShardRegistration)> = Vec::new();
    for group in &groups {
        for registration in &group.registrations {
            registrations.push((group.shard_id, *registration));
        }
    }
    registrations.sort_by_key(|(_, registration)| registration.symbol_offset);
    timings.registration_flatten = flatten_started.elapsed();

    let mut violations = Vec::new();
    let rule_started = Instant::now();
    check_evidence_exists(
        &registrations,
        &shard_cache,
        evidence_total,
        &mut violations,
    )?;
    timings.rule_evidence_exists = timings
        .rule_evidence_exists
        .saturating_add(rule_started.elapsed());
    let rule_started = Instant::now();
    check_relation_endpoints_exist(&registrations, &shard_cache, symbol_total, &mut violations)?;
    timings.rule_relation_endpoints_exist = timings
        .rule_relation_endpoints_exist
        .saturating_add(rule_started.elapsed());
    let rule_started = Instant::now();
    check_call_site_caller_exists(
        &registrations,
        &shard_cache,
        symbol_total,
        fact_type_total,
        &mut violations,
    )?;
    timings.rule_call_site_caller_exists = timings
        .rule_call_site_caller_exists
        .saturating_add(rule_started.elapsed());
    let rule_started = Instant::now();
    check_call_target_refs_exist(
        &registrations,
        &shard_cache,
        call_site_total,
        symbol_total,
        &mut violations,
    )?;
    timings.rule_call_target_refs_exist = timings
        .rule_call_target_refs_exist
        .saturating_add(rule_started.elapsed());
    let rule_started = Instant::now();
    check_resolution_target_shapes(&registrations, &shard_cache, &mut violations)?;
    timings.rule_resolution_target_shapes = timings
        .rule_resolution_target_shapes
        .saturating_add(rule_started.elapsed());
    let rule_started = Instant::now();
    check_span_files_declared(
        &registrations,
        &shard_cache,
        known_file_total,
        &mut violations,
    )?;
    timings.rule_span_files_declared = timings
        .rule_span_files_declared
        .saturating_add(rule_started.elapsed());

    // Rule 8 (`fact_context_exists`): already a per-shard check -- see
    // `check_fact_context_exists`'s own doc comment for why a per-fact loop
    // can never find anything this cannot.
    let rule_started = Instant::now();
    let registered_shard_contexts = store.registered_shard_build_contexts(snapshot)?;
    check_fact_context_exists(
        &registered_shard_contexts,
        &build_context_ids,
        &mut violations,
    );
    timings.rule_fact_context_exists = rule_started.elapsed();

    if normalizing {
        let rule_started = Instant::now();
        check_norm_map_complete_forward(
            &registrations,
            &shard_cache,
            &stable_key_to_norm,
            &norm_ids,
            &mut violations,
        )?;
        timings.rule_norm_map_complete = rule_started.elapsed();
        let build_started = Instant::now();
        let resolver = store.build_symbol_norm_resolver(&groups, &stable_key_to_norm)?;
        timings.norm_resolver_build = build_started.elapsed();
        let rule_started = Instant::now();
        check_norm_map_complete_backward(&norm_symbols, &resolver, symbol_total, &mut violations);
        timings.rule_norm_map_complete = timings
            .rule_norm_map_complete
            .saturating_add(rule_started.elapsed());
    }

    let build_started = Instant::now();
    let call_site_resolver = CallSiteResolver::build(&groups, &shard_cache)?;
    timings.call_site_resolver_build = build_started.elapsed();
    let rule_started = Instant::now();
    check_effective_completeness_never_stronger(
        &call_site_resolver,
        &shard_cache,
        &effective_completeness,
        &mut violations,
    )?;
    timings.rule_effective_completeness = rule_started.elapsed();
    let rule_started = Instant::now();
    check_widened_targets_reference_valid_norm_symbols(
        call_site_total,
        &norm_ids,
        &widened_call_targets,
        &mut violations,
    );
    timings.rule_widened_targets = rule_started.elapsed();

    let metrics = compute_metrics(
        symbols_loaded,
        relations_loaded,
        resolution_counts,
        call_sites_loaded,
        evidence_loaded,
        with_span,
        symbols_by_language,
        &build_contexts,
        &extractor_runs,
        &norm_symbols,
    )?;

    Ok(ValidationReport {
        violations,
        metrics,
        timings,
    })
}

/// Verifies that `loaded` (the length of a fact family's already-read
/// collection) equals `authoritative` (that same family's total from
/// [`codekb_store::Store::fact_counts`], aggregated over
/// `snapshot_shards`/`shards` independently of how many rows this
/// validation run actually read back) -- the cheap cross-check that lets
/// every dense-id rule below replace a materialized `HashSet<Id>`
/// membership test with a plain `id < total` range check
/// ([`id_in_range`]).
///
/// `Store::ingest_batch`'s `validate_shard` enforces every fact family's
/// virtual ids as dense (`0..count`) at write time, so a range check and a
/// membership check against a *complete* read agree by construction. This
/// guard is what makes "complete" provable rather than assumed: without
/// it, a truncated read (a bug that silently dropped rows) would validate
/// a range against its own -- equally truncated -- length and never notice,
/// exactly the failure mode this crate exists to catch. `total` is derived
/// from the store's aggregate (`fact_counts`), not from `loaded` itself,
/// so the two can only agree when the read really is complete. Since plan/
/// codekb.md item 43 Stage 6e, `loaded` for the symbol/evidence/call-site
/// families is `Σ (physical row count × registration count)` accumulated
/// per distinct shard, not the length of one flat `Vec` -- but the
/// arithmetic identity this guard proves is unchanged either way.
///
/// # Errors
///
/// Returns [`ValidateError::FactFamilyCountMismatch`] if `loaded !=
/// authoritative`.
pub(crate) fn verify_family_total(
    family: &'static str,
    loaded: usize,
    authoritative: usize,
) -> Result<(), ValidateError> {
    if loaded == authoritative {
        Ok(())
    } else {
        Err(ValidateError::FactFamilyCountMismatch {
            family,
            loaded,
            authoritative,
        })
    }
}

/// Whether `id` falls within the dense `0..total` range a fact family
/// occupies in one snapshot by construction (see [`verify_family_total`]'s
/// doc comment) -- the range-check replacement for a `HashSet<Id>::contains`
/// membership test. Compares as `u64` so every `u32`-backed id family and
/// [`codekb_schema::EvidenceId`]'s `u64` share one implementation; callers
/// widen a `u32` id with `u64::from` and pass a `u64`-backed id (`EvidenceId`)
/// straight through.
pub(crate) fn id_in_range(id: u64, total: u64) -> bool {
    id < total
}

/// Adds `per_shard_count * multiplicity` to `total`, both steps checked --
/// the accumulation every Pass 1 metric/family-total counter above uses to
/// fold one physical shard's own count into a snapshot-wide total without
/// ever iterating that shard's rows once per registration.
fn checked_add_mul(
    total: usize,
    per_shard_count: usize,
    multiplicity: usize,
) -> Result<usize, ValidateError> {
    let product = per_shard_count
        .checked_mul(multiplicity)
        .ok_or(ValidateError::CountOverflow)?;
    total
        .checked_add(product)
        .ok_or(ValidateError::CountOverflow)
}

/// Translates a shard-local `i64` id to its virtual id by adding
/// `offset` -- the shared arithmetic every `to_virtual`/`to_virtual_u64`
/// call below funnels through (mirrors `codekb-store`'s own private
/// `offset_i64`/`codekb-query`'s own `to_virtual_symbol` and friends;
/// duplicated here for the same reason those crates duplicate it from each
/// other -- each phase crate keeps its own copy rather than share one across
/// the pipeline's layering boundary).
fn to_virtual_i64(local: i64, offset: i64) -> Result<u64, ValidateError> {
    let virtual_id = local
        .checked_add(offset)
        .ok_or(ValidateError::CountOverflow)?;
    u64::try_from(virtual_id).map_err(|_| ValidateError::CountOverflow)
}

/// [`to_virtual_i64`] for a `u32`-backed shard-local id (every family except
/// evidence).
fn to_virtual(local: u32, offset: i64) -> Result<u64, ValidateError> {
    to_virtual_i64(i64::from(local), offset)
}

/// [`to_virtual_i64`] for a `u64`-backed shard-local id (evidence only).
fn to_virtual_u64(local: u64, offset: i64) -> Result<u64, ValidateError> {
    let local = i64::try_from(local).map_err(|_| ValidateError::CountOverflow)?;
    to_virtual_i64(local, offset)
}

/// The first registration a [`ShardGroup`] holds, or
/// [`ValidateError::Internal`] if `group.registrations` is empty --
/// [`Store::distinct_shard_groups`]'s own contract guarantees every group it
/// returns has at least one registration (a group is only ever created
/// alongside its first registration), so an empty group here is an internal
/// invariant violation, not something this snapshot's own fact content could
/// cause (mirrors `codekb-query`/`codekb-graph`/`codekb-logic`'s own
/// `first_registration`).
fn first_registration(group: &ShardGroup) -> Result<&ShardRegistration, ValidateError> {
    group.registrations.first().ok_or_else(|| {
        ValidateError::Internal(format!(
            "shard group {} (physical shard id) has no registrations",
            group.shard_id
        ))
    })
}

/// Looks up `shard_id`'s cached [`ShardPhysical`], or
/// [`ValidateError::Internal`] if it is missing -- every `shard_id` a
/// caller passes here comes from the same `groups` Pass 1 populated
/// `shard_cache` from, so a miss is an internal bookkeeping bug, never
/// something a snapshot's own fact content could cause.
fn shard_for(
    shard_cache: &HashMap<i64, ShardPhysical>,
    shard_id: i64,
) -> Result<&ShardPhysical, ValidateError> {
    shard_cache.get(&shard_id).ok_or_else(|| {
        ValidateError::Internal(format!(
            "validate_snapshot: shard {shard_id} missing from its own physical cache"
        ))
    })
}

/// Rule 1: `evidence_exists`, converted to a per-registration pass (plan/
/// codekb.md item 43 Stage 6e): each of the four sub-loops below walks
/// `registrations` once (ascending offset order), reading that
/// registration's shard's CACHED physical rows (never re-read from the
/// store) and translating shard-local ids to this registration's own
/// virtual ids -- reproducing the exact family-major, then
/// registration-major, then local-id-ascending order the old flat
/// `Vec<ValidationSymbol>`/`Vec<RelationFact>`/`Vec<CallSiteFact>`/
/// `Vec<CallTargetFact>` reads produced.
fn check_evidence_exists(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    evidence_total: u64,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "evidence_exists";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for symbol in &shard.symbols {
            let v_evidence = to_virtual_u64(symbol.evidence.0, registration.evidence_offset)?;
            if !id_in_range(v_evidence, evidence_total) {
                let v_symbol = to_virtual(symbol.id.0, registration.symbol_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!("symbol {v_symbol} references missing evidence {v_evidence}"),
                ));
            }
        }
    }
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for relation in &shard.relations {
            let v_evidence = to_virtual_u64(relation.evidence.0, registration.evidence_offset)?;
            if !id_in_range(v_evidence, evidence_total) {
                let v_subject = to_virtual(relation.subject.0, registration.symbol_offset)?;
                let v_object = to_virtual(relation.object.0, registration.symbol_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "relation {:?}({v_subject} -> {v_object}) references missing evidence \
                         {v_evidence}",
                        relation.kind
                    ),
                ));
            }
        }
    }
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_site in &shard.call_sites {
            let v_evidence = to_virtual_u64(call_site.evidence.0, registration.evidence_offset)?;
            if !id_in_range(v_evidence, evidence_total) {
                let v_call_site = to_virtual(call_site.id.0, registration.call_site_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!("call site {v_call_site} references missing evidence {v_evidence}"),
                ));
            }
        }
    }
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_target in &shard.call_targets {
            let v_evidence = to_virtual_u64(call_target.evidence.0, registration.evidence_offset)?;
            if !id_in_range(v_evidence, evidence_total) {
                let v_call_site =
                    to_virtual(call_target.call_site.0, registration.call_site_offset)?;
                let v_target = to_virtual(call_target.target.0, registration.symbol_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call target (call site {v_call_site}, target {v_target}) references \
                         missing evidence {v_evidence}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Rule 2: `relation_endpoints_exist`, per-registration (see
/// [`check_evidence_exists`]'s doc comment for the conversion this mirrors).
fn check_relation_endpoints_exist(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    symbol_total: u64,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "relation_endpoints_exist";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for relation in &shard.relations {
            let v_subject = to_virtual(relation.subject.0, registration.symbol_offset)?;
            if !id_in_range(v_subject, symbol_total) {
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "relation {:?} subject {v_subject} does not exist",
                        relation.kind
                    ),
                ));
            }
            let v_object = to_virtual(relation.object.0, registration.symbol_offset)?;
            if !id_in_range(v_object, symbol_total) {
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "relation {:?} object {v_object} does not exist",
                        relation.kind
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Rule 3 (call-site half): `call_site_caller_exists`, per-registration.
fn check_call_site_caller_exists(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    symbol_total: u64,
    fact_type_total: u64,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "call_site_caller_exists";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_site in &shard.call_sites {
            let v_call_site = to_virtual(call_site.id.0, registration.call_site_offset)?;
            let v_caller = to_virtual(call_site.caller.0, registration.symbol_offset)?;
            if !id_in_range(v_caller, symbol_total) {
                violations.push(Violation::new(
                    RULE,
                    format!("call site {v_call_site} caller {v_caller} does not exist"),
                ));
            }
            if let Some(declared_target) = call_site.declared_target {
                let v_declared = to_virtual(declared_target.0, registration.symbol_offset)?;
                if !id_in_range(v_declared, symbol_total) {
                    violations.push(Violation::new(
                        RULE,
                        format!(
                            "call site {v_call_site} declared_target {v_declared} does not exist"
                        ),
                    ));
                }
            }
            if let Some(receiver_type) = call_site.receiver_type {
                let v_receiver = to_virtual(receiver_type.0, registration.fact_type_offset)?;
                if !id_in_range(v_receiver, fact_type_total) {
                    violations.push(Violation::new(
                        RULE,
                        format!(
                            "call site {v_call_site} receiver_type {v_receiver} does not exist \
                             in the extractor type table"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Rule 3 (call-target half): `call_target_refs_exist`, per-registration.
fn check_call_target_refs_exist(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    call_site_total: u64,
    symbol_total: u64,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "call_target_refs_exist";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_target in &shard.call_targets {
            let v_call_site = to_virtual(call_target.call_site.0, registration.call_site_offset)?;
            if !id_in_range(v_call_site, call_site_total) {
                violations.push(Violation::new(
                    RULE,
                    format!("call target references missing call site {v_call_site}"),
                ));
            }
            let v_target = to_virtual(call_target.target.0, registration.symbol_offset)?;
            if !id_in_range(v_target, symbol_total) {
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call target of call site {v_call_site} references missing target \
                         symbol {v_target}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Rules 4-6: the resolution/target-count/modality shape every call site's
/// resolution state fixes (docs/semantic-model.md section 3.1/3.4),
/// per-registration.
fn check_resolution_target_shapes(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    let empty: Vec<CallTargetFact> = Vec::new();
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_site in &shard.call_sites {
            let targets = shard
                .targets_by_site
                .get(&call_site.id)
                .map_or(empty.as_slice(), Vec::as_slice);
            let v_call_site = to_virtual(call_site.id.0, registration.call_site_offset)?;
            match &call_site.resolution {
                Resolution::Exact => {
                    check_exact_target_shape(v_call_site, targets, registration, violations)?;
                }
                Resolution::CandidateSet(_) => {
                    check_candidate_set_target_shape(
                        v_call_site,
                        targets,
                        registration,
                        violations,
                    )?;
                }
                Resolution::Unresolved(_) => {
                    check_unresolved_target_shape(v_call_site, targets, violations);
                }
            }
        }
    }
    Ok(())
}

/// Rule 4: `exact_has_one_must_target`.
fn check_exact_target_shape(
    v_call_site: u64,
    targets: &[CallTargetFact],
    registration: &ShardRegistration,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "exact_has_one_must_target";
    match targets {
        [target] => {
            if target.modality != EdgeModality::Must {
                let v_target = to_virtual(target.target.0, registration.symbol_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call site {v_call_site}'s exact target {v_target} has modality {:?}, \
                         expected must",
                        target.modality
                    ),
                ));
            }
        }
        other => violations.push(Violation::new(
            RULE,
            format!(
                "call site {v_call_site} is exact but has {} target(s), expected exactly one",
                other.len()
            ),
        )),
    }
    Ok(())
}

/// Rule 5: `candidate_set_targets_are_may`.
///
/// Every target attached to a candidate-set call site must carry
/// [`EdgeModality::May`] -- but the set itself may legitimately be
/// *empty*. docs/semantic-model.md section 3.1/3.2: `CandidateSet` is the
/// dynamic-dispatch shape (virtual calls, Rust trait objects); an empty
/// one records a dispatch site whose visible candidate set has no
/// members. For an open completeness class (`RepositoryLocal`/`Partial`/
/// `Unknown`) that is a legitimate outcome -- candidates may exist outside
/// the analyzed scope -- and even for a closed class it is representable
/// (provably dead dispatch). This must not be conflated with
/// `Resolution::Unresolved`, which carries an explicit `ResolutionFailure`
/// reason instead of an empty set (rule 6).
fn check_candidate_set_target_shape(
    v_call_site: u64,
    targets: &[CallTargetFact],
    registration: &ShardRegistration,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "candidate_set_targets_are_may";
    for target in targets {
        if target.modality != EdgeModality::May {
            let v_target = to_virtual(target.target.0, registration.symbol_offset)?;
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {v_call_site}'s candidate target {v_target} has modality {:?}, \
                     expected may",
                    target.modality
                ),
            ));
        }
    }
    Ok(())
}

/// Rule 6: `unresolved_has_no_targets`.
fn check_unresolved_target_shape(
    v_call_site: u64,
    targets: &[CallTargetFact],
    violations: &mut Vec<Violation>,
) {
    if !targets.is_empty() {
        violations.push(Violation::new(
            "unresolved_has_no_targets",
            format!(
                "call site {v_call_site} is unresolved but has {} target(s)",
                targets.len()
            ),
        ));
    }
}

/// Rule 7: `span_files_declared`, per-registration (three sub-loops:
/// symbol definitions, call-site spans, then evidence source/expansion
/// spans -- see [`check_evidence_exists`]'s doc comment for why this
/// nesting reproduces the old flat-`Vec` order).
fn check_span_files_declared(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    known_file_total: u64,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "span_files_declared";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for symbol in &shard.symbols {
            if let Some(span) = &symbol.definition {
                let v_file = to_virtual(span.file.0, registration.fact_file_offset)?;
                if !id_in_range(v_file, known_file_total) {
                    let v_symbol = to_virtual(symbol.id.0, registration.symbol_offset)?;
                    violations.push(Violation::new(
                        RULE,
                        format!("symbol {v_symbol} definition references undeclared file {v_file}"),
                    ));
                }
            }
        }
    }
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for call_site in &shard.call_sites {
            let v_file = to_virtual(call_site.span.file.0, registration.fact_file_offset)?;
            if !id_in_range(v_file, known_file_total) {
                let v_call_site = to_virtual(call_site.id.0, registration.call_site_offset)?;
                violations.push(Violation::new(
                    RULE,
                    format!("call site {v_call_site} span references undeclared file {v_file}"),
                ));
            }
        }
    }
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for record in &shard.evidence {
            if let Some(span) = &record.source_span {
                let v_file = to_virtual(span.file.0, registration.fact_file_offset)?;
                if !id_in_range(v_file, known_file_total) {
                    let v_evidence = to_virtual_u64(record.id.0, registration.evidence_offset)?;
                    violations.push(Violation::new(
                        RULE,
                        format!(
                            "evidence {v_evidence} source span references undeclared file \
                             {v_file}"
                        ),
                    ));
                }
            }
            if let Some(span) = &record.expansion_span {
                let v_file = to_virtual(span.file.0, registration.fact_file_offset)?;
                if !id_in_range(v_file, known_file_total) {
                    let v_evidence = to_virtual_u64(record.id.0, registration.evidence_offset)?;
                    violations.push(Violation::new(
                        RULE,
                        format!(
                            "evidence {v_evidence} expansion span references undeclared file \
                             {v_file}"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Rule 9 (`norm_map_complete`), forward direction: every session symbol
/// appears in the norm map, and every map entry names an existing norm row.
/// Per-registration, reading each shard's cached `stable_keys` (populated
/// only when normalization has run; the caller does not invoke this
/// function otherwise, mirroring rule 9's own "skipped entirely" gate).
fn check_norm_map_complete_forward(
    registrations: &[(i64, ShardRegistration)],
    shard_cache: &HashMap<i64, ShardPhysical>,
    stable_key_to_norm: &HashMap<u32, u32>,
    norm_ids: &HashSet<u32>,
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "norm_map_complete";
    for (shard_id, registration) in registrations {
        let shard = shard_for(shard_cache, *shard_id)?;
        for (local_symbol_id, stable_key_id) in &shard.stable_keys {
            let v_symbol = to_virtual_i64(*local_symbol_id, registration.symbol_offset)?;
            let stable_key_id =
                u32::try_from(*stable_key_id).map_err(|_| ValidateError::CountOverflow)?;
            match stable_key_to_norm.get(&stable_key_id) {
                None => violations.push(Violation::new(
                    RULE,
                    format!("symbol {v_symbol} is not mapped to any norm id"),
                )),
                Some(norm_id) if !norm_ids.contains(norm_id) => violations.push(Violation::new(
                    RULE,
                    format!("symbol {v_symbol} maps to norm id {norm_id}, which does not exist"),
                )),
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Rule 9 (`norm_map_complete`), backward direction: every norm row's
/// canonical symbol exists and maps back to that same norm id. Unlike the
/// forward direction, this walks `norm_symbols` directly (small, bounded by
/// the number of distinct stable keys, unaffected by shard sharing) and
/// resolves an arbitrary VIRTUAL canonical symbol id back to its norm id via
/// [`SymbolNormResolver`] (plan/codekb.md item 43 Stage 6b) instead of a
/// dense `Vec` indexed by virtual id.
fn check_norm_map_complete_backward(
    norm_symbols: &[NormSymbol],
    resolver: &SymbolNormResolver,
    symbol_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "norm_map_complete";
    for row in norm_symbols {
        if !id_in_range(u64::from(row.canonical_symbol_id.0), symbol_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "norm symbol {} canonical symbol {} does not exist",
                    row.id, row.canonical_symbol_id.0
                ),
            ));
            continue;
        }
        match resolver.resolve(row.canonical_symbol_id) {
            Some(mapped) if mapped == row.id => {}
            Some(mapped) => violations.push(Violation::new(
                RULE,
                format!(
                    "norm symbol {}'s canonical symbol {} maps back to norm id {mapped} instead",
                    row.id, row.canonical_symbol_id.0
                ),
            )),
            None => violations.push(Violation::new(
                RULE,
                format!(
                    "norm symbol {}'s canonical symbol {} is not mapped to any norm id",
                    row.id, row.canonical_symbol_id.0
                ),
            )),
        }
    }
}

/// Ranks [`CandidateCompleteness`] from least to most complete -- a local
/// copy of `codekb-graph`'s `CandidateCompletenessExt::rank` ordering
/// (docs/semantic-model.md section 3.2: `Unknown` (0) < `Partial` (1) <
/// `RepositoryLocal` (2) < `CompleteWithinRepository` (3) <
/// `CompleteWithinBuildContext` (4), higher is a stronger guarantee).
///
/// Reimplemented here rather than depending on `codekb-graph`:
/// `codekb-validate` (Phase 6) runs earlier in the pipeline than
/// `codekb-graph` (Phase 7), and validation must never depend on a
/// later-phase crate (plan/codekb.md's one-way pipeline). Keep this in sync
/// with `codekb_graph::CandidateCompletenessExt::rank` if the ordering ever
/// changes.
fn completeness_rank(completeness: CandidateCompleteness) -> u8 {
    match completeness {
        CandidateCompleteness::Unknown => 0,
        CandidateCompleteness::Partial => 1,
        CandidateCompleteness::RepositoryLocal => 2,
        CandidateCompleteness::CompleteWithinRepository => 3,
        CandidateCompleteness::CompleteWithinBuildContext => 4,
    }
}

/// This crate's own copy of the "resolve an arbitrary virtual id back to its
/// physical shard and local id" trick `codekb_store::SymbolNormResolver`
/// already provides for symbols (plan/codekb.md item 43 Stage 6b) -- built
/// directly from `groups`, no store round trip. Only rule 10
/// (`effective_completeness_never_stronger`) ever needs to resolve an
/// ARBITRARY virtual call-site id (from the sparse `effective_completeness`
/// overlay, bounded by the number of call sites Part 3's widening pass
/// actually degraded) back to a physical row; every other rule works
/// forward (shard-then-registration) and never needs this direction.
///
/// # The offset-tie hazard
///
/// Registrations can TIE on `call_site_offset`: a registration whose own
/// shard contributes zero call sites leaves the running call-site offset
/// unchanged, so the NEXT registration (any shard) starts at that same
/// value. `codekb_store::reuse`'s private `next_registration_offsets`
/// already documents the general shape this produces (for the same reason,
/// on registration WRITES rather than lookups like this one) -- within a
/// run of registrations sharing one offset, at most ONE can have a nonzero
/// count (a nonzero count is what ends the run, by definition), and that
/// one row is the sole registration actually covering ids at that offset;
/// every other tied row covers an empty range. [`build`](Self::build) must
/// therefore put that one nonzero
/// row LAST among a tied group, so [`locate`](Self::locate)'s
/// `partition_point` (which always picks the last candidate with
/// `offset <= id`) lands on it -- sorting by `call_site_offset` ALONE is not
/// enough, because `groups` is flattened group-major (every registration of
/// one physical shard together, in the order that shard's group first
/// appears -- see [`ShardGroup`]'s doc comment), not chronological
/// registration order: a shard sharing an offset with a LATER-appearing
/// group's zero-count registration can end up flattened before it even
/// though it was registered after, and a plain stable sort on offset alone
/// then leaves the zero-count row last. Including each row's own shard's
/// call-site COUNT as a secondary, ascending sort key fixes this
/// unconditionally: the zero-count rows (there can be several) always sort
/// before the at-most-one nonzero-count row, regardless of flattening
/// order.
///
/// The tie-break here is machine-checked in `specs/spin/registration_offsets.pml`
/// (see specs/spin/README.md); update and re-run that model when changing it.
struct CallSiteResolver {
    /// `(call_site_offset, shard_id)`, ascending by `call_site_offset`,
    /// ties broken during [`build`](Self::build) so the row that actually
    /// covers each offset sorts last -- see this type's own doc comment.
    registrations: Vec<(i64, i64)>,
}

impl CallSiteResolver {
    /// # Errors
    ///
    /// Returns [`ValidateError::Internal`] if a group names a shard missing
    /// from `shard_cache`, or if a shard's call-site count does not fit an
    /// `i64` -- both internal bookkeeping bugs, never something a
    /// snapshot's own fact content could cause (mirrors [`shard_for`]).
    fn build(
        groups: &[ShardGroup],
        shard_cache: &HashMap<i64, ShardPhysical>,
    ) -> Result<Self, ValidateError> {
        // Scored by `(call_site_offset, call_site_count)` ascending while
        // building, then the count is dropped -- see this type's doc
        // comment for why the count tie-break is needed.
        let mut scored: Vec<(i64, i64, i64)> = Vec::new();
        for group in groups {
            let shard = shard_for(shard_cache, group.shard_id)?;
            let count = i64::try_from(shard.call_sites.len()).map_err(|_| {
                ValidateError::Internal(format!(
                    "shard {}: call site count does not fit an i64",
                    group.shard_id
                ))
            })?;
            for registration in &group.registrations {
                scored.push((registration.call_site_offset, count, group.shard_id));
            }
        }
        scored.sort_by_key(|&(offset, count, _)| (offset, count));
        let registrations = scored
            .into_iter()
            .map(|(offset, _, shard_id)| (offset, shard_id))
            .collect();
        Ok(Self { registrations })
    }

    /// The physical `(shard_id, local call-site id)` `call_site`'s virtual
    /// id resolves to, or `None` if `call_site` names no registration this
    /// resolver was built from.
    fn locate(&self, call_site: CallSiteId) -> Option<(i64, CallSiteId)> {
        let virtual_id = i64::from(call_site.0);
        let candidate = self
            .registrations
            .partition_point(|&(offset, _)| offset <= virtual_id);
        let index = candidate.checked_sub(1)?;
        let &(offset, shard_id) = self.registrations.get(index)?;
        let local = virtual_id.checked_sub(offset)?;
        let local = u32::try_from(local).ok()?;
        Some((shard_id, CallSiteId(local)))
    }
}

/// Rule 10: `effective_completeness_never_stronger`. Part 3's merge-time
/// widening overlay may only ever *weaken* a candidate set's completeness
/// (docs/semantic-model.md section 3.2's coarse, snapshot-wide degradation
/// rule); an effective value ranked above the base completeness would mean
/// the overlay invented certainty the base extraction never found.
///
/// Stage FP-2 (plan/codekb.md item 43) adds one documented carve-out: a base
/// resolution of `Unresolved(UnknownFunctionPointerTarget)` has no
/// `CandidateCompleteness` of its own to compare against, but MAY carry an
/// `effective_completeness` row of exactly [`CandidateCompleteness::Unknown`]
/// (`codekb-normalize`'s function-pointer-binding widening writes this row
/// alongside its derived `May` candidates). Any other effective value for
/// such a site, or an `effective_completeness` row on a site whose
/// `Unresolved` failure reason is anything else, is still a violation --
/// this carve-out is exact, not a general "Unresolved is exempt" relaxation.
///
/// `effective_completeness` is sparse (bounded by the number of call sites
/// Part 3 actually degraded/widened), so this resolves each entry's virtual
/// call site id on demand via [`CallSiteResolver`] instead of materializing a
/// snapshot-wide `HashMap<CallSiteId, CallSiteFact>` the way the
/// pre-Stage-6e version did.
fn check_effective_completeness_never_stronger(
    resolver: &CallSiteResolver,
    shard_cache: &HashMap<i64, ShardPhysical>,
    effective_completeness: &[(CallSiteId, CandidateCompleteness)],
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "effective_completeness_never_stronger";
    for (call_site_id, effective) in effective_completeness {
        let Some((shard_id, local_id)) = resolver.locate(*call_site_id) else {
            violations.push(Violation::new(
                RULE,
                format!(
                    "effective completeness references missing call site {}",
                    call_site_id.0
                ),
            ));
            continue;
        };
        let shard = shard_for(shard_cache, shard_id)?;
        let Some(site) = shard.call_sites.iter().find(|cs| cs.id == local_id) else {
            violations.push(Violation::new(
                RULE,
                format!(
                    "effective completeness references missing call site {}",
                    call_site_id.0
                ),
            ));
            continue;
        };
        let base = match &site.resolution {
            Resolution::CandidateSet(base) => *base,
            Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget) => {
                if *effective == CandidateCompleteness::Unknown {
                    continue;
                }
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call site {}'s effective completeness {effective:?} is not the \
                         documented function-pointer-binding carve-out (must be Unknown) for \
                         its unknown_function_pointer_target base resolution",
                        call_site_id.0
                    ),
                ));
                continue;
            }
            Resolution::Exact | Resolution::Unresolved(_) => {
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call site {} has an effective completeness but is not a candidate_set \
                         resolution",
                        call_site_id.0
                    ),
                ));
                continue;
            }
        };
        if completeness_rank(*effective) > completeness_rank(base) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {}'s effective completeness {effective:?} is stronger than its \
                     base completeness {base:?}",
                    call_site_id.0
                ),
            ));
        }
    }
    Ok(())
}

/// Rule 11: `widened_targets_reference_valid_norm_symbols`. Unchanged by
/// plan/codekb.md item 43 Stage 6e: `widened_call_targets` is already
/// sparse (bounded by the number of cross-context widened targets Part 3
/// actually recorded, materialized once per registration at normalization
/// time -- see `codekb-store`'s `widen` module docs), and this rule only
/// ever needed a plain `id < total` range check against the already-cheap
/// `call_site_total`, never a per-fact scan.
fn check_widened_targets_reference_valid_norm_symbols(
    call_site_total: u64,
    norm_ids: &HashSet<u32>,
    widened_call_targets: &[(CallSiteId, u32, EdgeProvenance)],
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "widened_targets_reference_valid_norm_symbols";
    for (call_site_id, target_norm_id, _provenance) in widened_call_targets {
        if !id_in_range(u64::from(call_site_id.0), call_site_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "widened call target references missing call site {}",
                    call_site_id.0
                ),
            ));
        }
        if !norm_ids.contains(target_norm_id) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "widened call target of call site {} references missing norm symbol \
                     {target_norm_id}",
                    call_site_id.0
                ),
            ));
        }
    }
}

/// Rule 8: `fact_context_exists`, a per-SHARD check (plan/codekb.md's
/// incremental-update performance work, Part B).
///
/// # Why a per-fact loop can never find anything this cannot
///
/// Before migration 7, a fact's `build_context` was an independent stored
/// column per row, so a per-fact loop was the only way to catch a fact
/// whose own column pointed at an uninterned context. Since migration 7,
/// every fact in a shard belongs to that shard's single registered build
/// context, and every reader in `facts.rs` (`all_symbols`, `all_relations`,
/// `all_call_sites`, `validation_evidence`, ...) INJECTS that one value as a
/// constant bound parameter when it reconstructs a shard's rows -- it is
/// never read back from a per-row column (see e.g. `Store::shard_batch`'s
/// symbol query, which selects `?2` -- the caller-supplied build context --
/// in the exact column position a stored value would occupy). So every
/// `symbol`/`relation`/`call_site`/`evidence` row a shard contributes
/// reports EXACTLY the same `build_context` value: whatever
/// `snapshot_shards.build_context_id` says for that shard. A per-fact loop
/// therefore can only ever repeat the same verdict once per fact instead of
/// once per shard -- it can never observe a build context a per-shard check
/// would have missed. Checking every REGISTERED SHARD's own build context
/// once (`Store::registered_shard_build_contexts`) is a cost proportional to
/// the number of shards (thousands on Autoware) instead of the number of
/// facts (millions), with no loss of what corruption this rule can catch.
pub(crate) fn check_fact_context_exists(
    registered_shard_contexts: &[BuildContextId],
    build_context_ids: &HashSet<BuildContextId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "fact_context_exists";
    for context in registered_shard_contexts {
        if !build_context_ids.contains(context) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "a registered shard references undeclared build context {}",
                    context.0
                ),
            ));
        }
    }
}

/// Verifies `symbols`' own virtual ids are exactly `0, 1, 2, ...,
/// symbols.len() - 1`, in order -- the precondition
/// [`dense_symbol_to_norm_map`] relies on to index a plain `Vec` by symbol id
/// instead of a `HashMap`. `codekb-store`'s shard offsets are running sums
/// that are expected to always keep a snapshot's virtual symbol id space
/// dense (see `codekb-query::service::verify_dense_session_placements` for
/// the same precondition proved the same way on the analogous
/// session-placement table), but this proves it rather than assuming it: a
/// gap, duplicate, or out-of-range id would otherwise misindex silently
/// instead of failing loudly.
///
/// `#[cfg(test)]`-only: pinned by its own unit tests below, but
/// `validate_snapshot` itself no longer calls it. Plan/codekb.md item 43
/// Stage 6e replaced the dense-`Vec`-indexed lookup it used to guard
/// (`dense_symbol_to_norm_map`/`lookup_norm_id`, called from a full
/// `symbols: Vec<ValidationSymbol>`) with a per-shard, per-registration scan
/// (`check_norm_map_complete_forward`) and [`codekb_store::SymbolNormResolver`]
/// (`check_norm_map_complete_backward`), neither of which indexes a `Vec` by
/// virtual id and so neither of which needs this proof to be sound: a gap
/// in a shard's local ids (only reachable via
/// [`codekb_store::Store::ingest_batch_unchecked`]) simply resolves to
/// `None` in both replacements, which is the correct "unmapped" verdict
/// either way. Kept (rather than deleted) because it is still the
/// documented precondition of [`dense_symbol_to_norm_map`], and deleting the
/// proof alongside code that no longer needs it would leave that function's
/// own doc comment referring to a check that no longer exists anywhere in
/// this crate.
///
/// # Errors
///
/// Returns [`ValidateError::NonDenseSymbolIds`] if `symbols` are not dense,
/// or [`ValidateError::CountOverflow`] if `symbols.len()` does not fit a
/// `u32`.
#[cfg(test)]
pub(crate) fn verify_dense_symbol_ids(symbols: &[ValidationSymbol]) -> Result<(), ValidateError> {
    for (index, symbol) in symbols.iter().enumerate() {
        let expected = u32::try_from(index).map_err(|_| ValidateError::CountOverflow)?;
        if symbol.id.0 != expected {
            return Err(ValidateError::NonDenseSymbolIds {
                index,
                found: symbol.id,
            });
        }
    }
    Ok(())
}

/// Builds a dense `Vec<Option<u32>>`, indexed by session-symbol virtual id,
/// from `norm_symbol_map` pairs -- `#[cfg(test)]`-only (see
/// [`verify_dense_symbol_ids`]'s doc comment for why `validate_snapshot`
/// itself no longer calls this).
///
/// A pair whose symbol id falls outside `0..symbol_count` is silently
/// dropped, not rejected: no real caller ever looks up such an id.
#[cfg(test)]
pub(crate) fn dense_symbol_to_norm_map(
    symbol_count: usize,
    pairs: &[(SymbolId, u32)],
) -> Vec<Option<u32>> {
    let mut slots: Vec<Option<u32>> = vec![None; symbol_count];
    for (symbol, norm_id) in pairs {
        if let Ok(index) = usize::try_from(symbol.0)
            && let Some(slot) = slots.get_mut(index)
        {
            *slot = Some(*norm_id);
        }
    }
    slots
}

/// Looks up `symbol`'s norm id in a dense `symbol_to_norm` table built by
/// [`dense_symbol_to_norm_map`]. Returns `None` both when `symbol`'s id is
/// out of range and when its slot was never filled -- both mean the same
/// thing: "not mapped to any norm id". `#[cfg(test)]`-only, like
/// [`dense_symbol_to_norm_map`].
#[cfg(test)]
pub(crate) fn lookup_norm_id(symbol_to_norm: &[Option<u32>], symbol: SymbolId) -> Option<u32> {
    let index = usize::try_from(symbol.0).ok()?;
    symbol_to_norm.get(index).copied().flatten()
}

/// Converts a ratio `numerator / denominator` to `f64` without a lossy `as`
/// cast (both operands are widened through `u32`, which `f64` represents
/// exactly), returning `when_zero` if `denominator` is `0`.
fn ratio(numerator: usize, denominator: usize, when_zero: f64) -> Result<f64, ValidateError> {
    if denominator == 0 {
        return Ok(when_zero);
    }
    let numerator = u32::try_from(numerator).map_err(|_| ValidateError::CountOverflow)?;
    let denominator = u32::try_from(denominator).map_err(|_| ValidateError::CountOverflow)?;
    Ok(f64::from(numerator) / f64::from(denominator))
}

/// Assembles [`Metrics`] from Pass 1's accumulated, already-registration-
/// multiplied counters (plan/codekb.md item 43 Stage 6e), plus the small,
/// unchanged `build_contexts`/`extractor_runs`/`norm_symbols` vectors.
#[expect(
    clippy::too_many_arguments,
    reason = "one call site (validate_snapshot), passing every Pass 1 accumulator explicitly \
              keeps this a pure function of already-computed values rather than reaching back \
              into validate_snapshot's own locals"
)]
fn compute_metrics(
    symbols_loaded: usize,
    relations_loaded: usize,
    resolution_counts: ResolutionCounts,
    call_sites_loaded: usize,
    evidence_loaded: usize,
    with_span: usize,
    symbols_by_language: LanguageCounts,
    build_contexts: &[(BuildContextId, Language, String)],
    extractor_runs: &[ExtractorRun],
    norm_symbols: &[NormSymbol],
) -> Result<Metrics, ValidateError> {
    let unresolved_rate = ratio(resolution_counts.unresolved, call_sites_loaded, 0.0)?;
    let facts_with_source_span = ratio(with_span, evidence_loaded, 1.0)?;

    let mut indexed: HashSet<BuildContextId> = HashSet::new();
    let mut failed: HashSet<BuildContextId> = HashSet::new();
    for run in extractor_runs {
        if let Some(context) = run.build_context {
            match run.status {
                ExtractorRunStatus::Succeeded => {
                    indexed.insert(context);
                }
                ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut => {
                    failed.insert(context);
                }
            }
        }
    }
    let failed_only = failed.difference(&indexed).count();
    let contexts = ContextCoverage {
        discovered: build_contexts.len(),
        indexed: indexed.len(),
        failed: failed_only,
    };

    let mut cross_context_groups = 0usize;
    for row in norm_symbols {
        if row.representative_count > 1 {
            cross_context_groups = cross_context_groups
                .checked_add(1)
                .ok_or(ValidateError::CountOverflow)?;
        }
    }
    let norm = NormCoverage {
        session_symbols: symbols_loaded,
        norm_symbols: norm_symbols.len(),
        cross_context_groups,
    };

    Ok(Metrics {
        symbols: symbols_loaded,
        relations: relations_loaded,
        call_sites: resolution_counts,
        unresolved_rate,
        facts_with_source_span,
        contexts,
        norm,
        symbols_by_language,
    })
}
