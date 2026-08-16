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
//!     every `effective_completeness` row names an existing `candidate_set`
//!     call site, and its effective completeness is never a *stronger*
//!     guarantee than that call site's base completeness (an overlay may
//!     only ever weaken, never strengthen, what the base extraction found).
//! 11. `widened_targets_reference_valid_norm_symbols` -- every
//!     `widened_call_targets` row names an existing call site and an
//!     existing norm symbol.

use std::collections::{HashMap, HashSet};

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, EdgeModality,
    EdgeProvenance, Language, RelationFact, Resolution, SnapshotId, SymbolId,
};
use codekb_store::{
    ExtractorRun, ExtractorRunStatus, NormSymbol, Store, ValidationEvidence, ValidationSymbol,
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
pub fn validate_snapshot(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<ValidationReport, ValidateError> {
    // `validation_symbols`/`validation_evidence` are `codekb-validate`'s own
    // projections of `SymbolFact`/`Evidence` (see their doc comments in
    // `codekb-store`): every rule and metric below reads only the fields
    // they carry, so this is a straight memory/join win over
    // `all_symbols`/`all_evidence` with no behavior change.
    let symbols = store.validation_symbols(snapshot)?;
    let relations = store.all_relations(snapshot)?;
    let call_sites = store.all_call_sites(snapshot)?;
    let call_targets = store.all_call_targets(snapshot)?;
    let evidence = store.validation_evidence(snapshot)?;
    let fact_files = store.fact_files(snapshot)?;
    let fact_types = store.fact_types(snapshot)?;
    let build_contexts = store.build_contexts(snapshot)?;
    let extractor_runs = store.extractor_runs(snapshot)?;
    let norm_symbols = store.norm_symbols(snapshot)?;
    // Loaded once, whole-map, for `check_norm_map_complete` to resolve
    // in-memory instead of one `Store::norm_id_of` round trip per session
    // symbol plus one per norm symbol's canonical representative (rule 9's
    // doc comment has the detail).
    let norm_symbol_map = store.all_norm_symbol_map(snapshot)?;
    let widened_call_targets = store.all_widened_call_targets(snapshot)?;
    let effective_completeness = store.all_effective_completeness(snapshot)?;

    // Every dense id family's total, from the AUTHORITATIVE source
    // (`Store::fact_counts`, an aggregate over `snapshot_shards`/`shards` --
    // never a scan of the fact rows this function itself loaded above) --
    // see this module's doc comment and `verify_family_total`'s for why a
    // range check against this total is sound. `fact_counts` also names
    // `symbols`/`evidence`/`call_sites`/`files`(`fact_files`)/`types`
    // (`fact_types`) as one query, replacing what used to be five
    // materialized `HashSet<Id>`s (up to 6.78M entries for `evidence` alone
    // on the Autoware index) built and probed by every rule below.
    let fact_counts = store.fact_counts(snapshot)?;
    verify_family_total("symbols", symbols.len(), fact_counts.symbols)?;
    verify_family_total("evidence", evidence.len(), fact_counts.evidence)?;
    verify_family_total("call_sites", call_sites.len(), fact_counts.call_sites)?;
    verify_family_total("fact_files", fact_files.len(), fact_counts.files)?;
    verify_family_total("fact_types", fact_types.len(), fact_counts.types)?;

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

    let mut violations = Vec::new();
    check_evidence_exists(
        &symbols,
        &relations,
        &call_sites,
        &call_targets,
        evidence_total,
        &mut violations,
    );
    check_relation_endpoints_exist(&relations, symbol_total, &mut violations);
    check_call_site_caller_exists(&call_sites, symbol_total, fact_type_total, &mut violations);
    check_call_target_refs_exist(
        &call_targets,
        call_site_total,
        symbol_total,
        &mut violations,
    );
    check_resolution_target_shapes(&call_sites, &call_targets, &mut violations);
    check_span_files_declared(
        &symbols,
        &call_sites,
        &evidence,
        known_file_total,
        &mut violations,
    );
    // Rule 8 (`fact_context_exists`): collapsed to a per-shard check -- see
    // `check_fact_context_exists`'s own doc comment for why a per-fact loop
    // can never find anything this cannot.
    let registered_shard_contexts = store.registered_shard_build_contexts(snapshot)?;
    check_fact_context_exists(
        &registered_shard_contexts,
        &build_context_ids,
        &mut violations,
    );
    check_norm_map_complete(&symbols, &norm_symbols, &norm_symbol_map, &mut violations)?;
    check_effective_completeness_never_stronger(
        &call_sites,
        &effective_completeness,
        &mut violations,
    );
    let norm_ids: HashSet<u32> = norm_symbols.iter().map(|row| row.id).collect();
    check_widened_targets_reference_valid_norm_symbols(
        call_site_total,
        &norm_ids,
        &widened_call_targets,
        &mut violations,
    );

    let metrics = compute_metrics(
        &symbols,
        &relations,
        &call_sites,
        &evidence,
        &build_contexts,
        &extractor_runs,
        &norm_symbols,
    )?;

    Ok(ValidationReport {
        violations,
        metrics,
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
/// so the two can only agree when the read really is complete.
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

/// Rule 1: `evidence_exists`.
fn check_evidence_exists(
    symbols: &[ValidationSymbol],
    relations: &[RelationFact],
    call_sites: &[CallSiteFact],
    call_targets: &[CallTargetFact],
    evidence_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "evidence_exists";
    for symbol in symbols {
        if !id_in_range(symbol.evidence.0, evidence_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "symbol {} references missing evidence {}",
                    symbol.id.0, symbol.evidence.0
                ),
            ));
        }
    }
    for relation in relations {
        if !id_in_range(relation.evidence.0, evidence_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "relation {:?}({} -> {}) references missing evidence {}",
                    relation.kind, relation.subject.0, relation.object.0, relation.evidence.0
                ),
            ));
        }
    }
    for call_site in call_sites {
        if !id_in_range(call_site.evidence.0, evidence_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} references missing evidence {}",
                    call_site.id.0, call_site.evidence.0
                ),
            ));
        }
    }
    for call_target in call_targets {
        if !id_in_range(call_target.evidence.0, evidence_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call target (call site {}, target {}) references missing evidence {}",
                    call_target.call_site.0, call_target.target.0, call_target.evidence.0
                ),
            ));
        }
    }
}

/// Rule 2: `relation_endpoints_exist`.
fn check_relation_endpoints_exist(
    relations: &[RelationFact],
    symbol_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "relation_endpoints_exist";
    for relation in relations {
        if !id_in_range(u64::from(relation.subject.0), symbol_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "relation {:?} subject {} does not exist",
                    relation.kind, relation.subject.0
                ),
            ));
        }
        if !id_in_range(u64::from(relation.object.0), symbol_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "relation {:?} object {} does not exist",
                    relation.kind, relation.object.0
                ),
            ));
        }
    }
}

/// Rule 3 (call-site half): `call_site_caller_exists`.
fn check_call_site_caller_exists(
    call_sites: &[CallSiteFact],
    symbol_total: u64,
    fact_type_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "call_site_caller_exists";
    for call_site in call_sites {
        if !id_in_range(u64::from(call_site.caller.0), symbol_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} caller {} does not exist",
                    call_site.id.0, call_site.caller.0
                ),
            ));
        }
        if let Some(declared_target) = call_site.declared_target
            && !id_in_range(u64::from(declared_target.0), symbol_total)
        {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} declared_target {} does not exist",
                    call_site.id.0, declared_target.0
                ),
            ));
        }
        if let Some(receiver_type) = call_site.receiver_type
            && !id_in_range(u64::from(receiver_type.0), fact_type_total)
        {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} receiver_type {} does not exist in the extractor type table",
                    call_site.id.0, receiver_type.0
                ),
            ));
        }
    }
}

/// Rule 3 (call-target half): `call_target_refs_exist`.
fn check_call_target_refs_exist(
    call_targets: &[CallTargetFact],
    call_site_total: u64,
    symbol_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "call_target_refs_exist";
    for call_target in call_targets {
        if !id_in_range(u64::from(call_target.call_site.0), call_site_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call target references missing call site {}",
                    call_target.call_site.0
                ),
            ));
        }
        if !id_in_range(u64::from(call_target.target.0), symbol_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call target of call site {} references missing target symbol {}",
                    call_target.call_site.0, call_target.target.0
                ),
            ));
        }
    }
}

/// Rules 4-6: the resolution/target-count/modality shape every call site's
/// resolution state fixes (docs/semantic-model.md section 3.1/3.4).
fn check_resolution_target_shapes(
    call_sites: &[CallSiteFact],
    call_targets: &[CallTargetFact],
    violations: &mut Vec<Violation>,
) {
    let mut targets_by_site: HashMap<CallSiteId, Vec<&CallTargetFact>> = HashMap::new();
    for target in call_targets {
        targets_by_site
            .entry(target.call_site)
            .or_default()
            .push(target);
    }
    let empty: Vec<&CallTargetFact> = Vec::new();

    for call_site in call_sites {
        let targets = targets_by_site
            .get(&call_site.id)
            .map_or(empty.as_slice(), Vec::as_slice);
        match &call_site.resolution {
            Resolution::Exact => check_exact_target_shape(call_site, targets, violations),
            Resolution::CandidateSet(_) => {
                check_candidate_set_target_shape(call_site, targets, violations);
            }
            Resolution::Unresolved(_) => {
                check_unresolved_target_shape(call_site, targets, violations);
            }
        }
    }
}

/// Rule 4: `exact_has_one_must_target`.
fn check_exact_target_shape(
    call_site: &CallSiteFact,
    targets: &[&CallTargetFact],
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "exact_has_one_must_target";
    match targets {
        [target] => {
            if target.modality != EdgeModality::Must {
                violations.push(Violation::new(
                    RULE,
                    format!(
                        "call site {}'s exact target {} has modality {:?}, expected must",
                        call_site.id.0, target.target.0, target.modality
                    ),
                ));
            }
        }
        other => violations.push(Violation::new(
            RULE,
            format!(
                "call site {} is exact but has {} target(s), expected exactly one",
                call_site.id.0,
                other.len()
            ),
        )),
    }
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
    call_site: &CallSiteFact,
    targets: &[&CallTargetFact],
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "candidate_set_targets_are_may";
    for target in targets {
        if target.modality != EdgeModality::May {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {}'s candidate target {} has modality {:?}, expected may",
                    call_site.id.0, target.target.0, target.modality
                ),
            ));
        }
    }
}

/// Rule 6: `unresolved_has_no_targets`.
fn check_unresolved_target_shape(
    call_site: &CallSiteFact,
    targets: &[&CallTargetFact],
    violations: &mut Vec<Violation>,
) {
    if !targets.is_empty() {
        violations.push(Violation::new(
            "unresolved_has_no_targets",
            format!(
                "call site {} is unresolved but has {} target(s)",
                call_site.id.0,
                targets.len()
            ),
        ));
    }
}

/// Rule 7: `span_files_declared`.
fn check_span_files_declared(
    symbols: &[ValidationSymbol],
    call_sites: &[CallSiteFact],
    evidence: &[ValidationEvidence],
    known_file_total: u64,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "span_files_declared";
    for symbol in symbols {
        if let Some(span) = &symbol.definition
            && !id_in_range(u64::from(span.file.0), known_file_total)
        {
            violations.push(Violation::new(
                RULE,
                format!(
                    "symbol {} definition references undeclared file {}",
                    symbol.id.0, span.file.0
                ),
            ));
        }
    }
    for call_site in call_sites {
        if !id_in_range(u64::from(call_site.span.file.0), known_file_total) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} span references undeclared file {}",
                    call_site.id.0, call_site.span.file.0
                ),
            ));
        }
    }
    for record in evidence {
        if let Some(span) = &record.source_span
            && !id_in_range(u64::from(span.file.0), known_file_total)
        {
            violations.push(Violation::new(
                RULE,
                format!(
                    "evidence {} source span references undeclared file {}",
                    record.id.0, span.file.0
                ),
            ));
        }
        if let Some(span) = &record.expansion_span
            && !id_in_range(u64::from(span.file.0), known_file_total)
        {
            violations.push(Violation::new(
                RULE,
                format!(
                    "evidence {} expansion span references undeclared file {}",
                    record.id.0, span.file.0
                ),
            ));
        }
    }
}

/// Rule 8: `fact_context_exists`, collapsed to a per-SHARD check (plan/
/// codekb.md's incremental-update performance work, Part B).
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
/// # Errors
///
/// Returns [`ValidateError::NonDenseSymbolIds`] if `symbols` are not dense,
/// or [`ValidateError::CountOverflow`] if `symbols.len()` does not fit a
/// `u32`.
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
/// from `norm_symbol_map` pairs (`Store::all_norm_symbol_map`'s whole-map
/// read -- derived from `symbols.stable_key_id` joined against
/// `norm_symbols`, not a separate materialized table since `codekb-store`'s
/// migration 11) -- the in-memory replacement for the one-`Store::norm_id_of`-round-
/// trip-per-symbol loop `check_norm_map_complete` used to run (one call per
/// session symbol, plus one per norm symbol's canonical representative: 4.56
/// million round trips on the Autoware index). `symbol_count` must be
/// `symbols.len()` after [`verify_dense_symbol_ids`] has proved that list's
/// ids are dense, so it is sound to index by [`SymbolId`] directly.
///
/// A pair whose symbol id falls outside `0..symbol_count` is silently
/// dropped, not rejected: [`check_norm_map_complete`]'s two passes only ever
/// look up ids that are themselves elements of the (already verified dense)
/// `symbols` list or of `norm_symbols`' canonical-symbol column (checked
/// against `symbols` first), so such a pair could never be observed by
/// either pass -- exactly as with the old per-symbol `Store::norm_id_of`
/// calls, which never queried it either.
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
/// thing to [`check_norm_map_complete`]'s callers: "not mapped to any norm
/// id".
pub(crate) fn lookup_norm_id(symbol_to_norm: &[Option<u32>], symbol: SymbolId) -> Option<u32> {
    let index = usize::try_from(symbol.0).ok()?;
    symbol_to_norm.get(index).copied().flatten()
}

/// Rule 9: `norm_map_complete`. Skipped entirely (reports nothing) when
/// `norm_symbols` is empty: normalization has not populated the norm tables
/// yet (either this snapshot has not reached the `Normalizing` stage, or a
/// test is deliberately exercising a different rule against a snapshot that
/// never ran normalization), so treating every symbol as "unmapped" here
/// would be a false positive rather than a real invariant violation.
///
/// Resolves every symbol-to-norm-id lookup against `norm_symbol_map` (loaded
/// once, whole-map, via `Store::all_norm_symbol_map`) instead of issuing one
/// `Store::norm_id_of` round trip per symbol -- see
/// [`dense_symbol_to_norm_map`]'s doc comment for the round-trip count this
/// replaces.
fn check_norm_map_complete(
    symbols: &[ValidationSymbol],
    norm_symbols: &[NormSymbol],
    norm_symbol_map: &[(SymbolId, u32)],
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "norm_map_complete";
    if norm_symbols.is_empty() {
        return Ok(());
    }
    verify_dense_symbol_ids(symbols)?;
    let norm_ids: HashSet<u32> = norm_symbols.iter().map(|row| row.id).collect();
    let symbol_ids: HashSet<SymbolId> = symbols.iter().map(|symbol| symbol.id).collect();
    let symbol_to_norm = dense_symbol_to_norm_map(symbols.len(), norm_symbol_map);

    for symbol in symbols {
        match lookup_norm_id(&symbol_to_norm, symbol.id) {
            None => violations.push(Violation::new(
                RULE,
                format!("symbol {} is not mapped to any norm id", symbol.id.0),
            )),
            Some(norm_id) if !norm_ids.contains(&norm_id) => violations.push(Violation::new(
                RULE,
                format!(
                    "symbol {} maps to norm id {norm_id}, which does not exist",
                    symbol.id.0
                ),
            )),
            Some(_) => {}
        }
    }

    for row in norm_symbols {
        if !symbol_ids.contains(&row.canonical_symbol_id) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "norm symbol {} canonical symbol {} does not exist",
                    row.id, row.canonical_symbol_id.0
                ),
            ));
            continue;
        }
        match lookup_norm_id(&symbol_to_norm, row.canonical_symbol_id) {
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
    Ok(())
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

/// Rule 10: `effective_completeness_never_stronger`. Part 3's merge-time
/// widening overlay may only ever *weaken* a candidate set's completeness
/// (docs/semantic-model.md section 3.2's coarse, snapshot-wide degradation
/// rule); an effective value ranked above the base completeness would mean
/// the overlay invented certainty the base extraction never found.
fn check_effective_completeness_never_stronger(
    call_sites: &[CallSiteFact],
    effective_completeness: &[(CallSiteId, CandidateCompleteness)],
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "effective_completeness_never_stronger";
    let call_sites_by_id: HashMap<CallSiteId, &CallSiteFact> =
        call_sites.iter().map(|site| (site.id, site)).collect();

    for (call_site_id, effective) in effective_completeness {
        let Some(site) = call_sites_by_id.get(call_site_id) else {
            violations.push(Violation::new(
                RULE,
                format!(
                    "effective completeness references missing call site {}",
                    call_site_id.0
                ),
            ));
            continue;
        };
        let Resolution::CandidateSet(base) = &site.resolution else {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} has an effective completeness but is not a candidate_set resolution",
                    call_site_id.0
                ),
            ));
            continue;
        };
        if completeness_rank(*effective) > completeness_rank(*base) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {}'s effective completeness {effective:?} is stronger than its base completeness {base:?}",
                    call_site_id.0
                ),
            ));
        }
    }
}

/// Rule 11: `widened_targets_reference_valid_norm_symbols`.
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
                    "widened call target of call site {} references missing norm symbol {target_norm_id}",
                    call_site_id.0
                ),
            ));
        }
    }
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

/// Computes [`Metrics`] over an already-read snapshot.
fn compute_metrics(
    symbols: &[ValidationSymbol],
    relations: &[RelationFact],
    call_sites: &[CallSiteFact],
    evidence: &[ValidationEvidence],
    build_contexts: &[(BuildContextId, Language, String)],
    extractor_runs: &[ExtractorRun],
    norm_symbols: &[NormSymbol],
) -> Result<Metrics, ValidateError> {
    let mut resolution_counts = ResolutionCounts::default();
    for call_site in call_sites {
        let counter = match &call_site.resolution {
            Resolution::Exact => &mut resolution_counts.exact,
            Resolution::CandidateSet(_) => &mut resolution_counts.candidate_set,
            Resolution::Unresolved(_) => &mut resolution_counts.unresolved,
        };
        *counter = counter.checked_add(1).ok_or(ValidateError::CountOverflow)?;
    }
    let unresolved_rate = ratio(resolution_counts.unresolved, call_sites.len(), 0.0)?;

    let mut with_span = 0usize;
    for record in evidence {
        if record.source_span.is_some() {
            with_span = with_span
                .checked_add(1)
                .ok_or(ValidateError::CountOverflow)?;
        }
    }
    let facts_with_source_span = ratio(with_span, evidence.len(), 1.0)?;

    let mut symbols_by_language = LanguageCounts::default();
    for symbol in symbols {
        let counter = match symbol.language {
            Language::Cxx => &mut symbols_by_language.cxx,
            Language::Rust => &mut symbols_by_language.rust,
            Language::C => &mut symbols_by_language.c,
        };
        *counter = counter.checked_add(1).ok_or(ValidateError::CountOverflow)?;
    }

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
        session_symbols: symbols.len(),
        norm_symbols: norm_symbols.len(),
        cross_context_groups,
    };

    Ok(Metrics {
        symbols: symbols.len(),
        relations: relations.len(),
        call_sites: resolution_counts,
        unresolved_rate,
        facts_with_source_span,
        contexts,
        norm,
        symbols_by_language,
    })
}
