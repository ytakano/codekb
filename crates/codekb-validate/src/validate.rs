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
//!    interned either in the snapshot's extractor-local file table
//!    (`fact_files`) or its discovery-time file table (`files` --
//!    `codekb_scip::FileResolver` resolves spans straight to the latter
//!    rather than emitting an extractor-local file table of its own).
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
    EdgeProvenance, Evidence, EvidenceId, FileId, Language, RelationFact, Resolution, SnapshotId,
    SymbolFact, SymbolId, TypeId,
};
use codekb_store::{ExtractorRun, ExtractorRunStatus, NormSymbol, Store};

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
    let symbols = store.all_symbols(snapshot)?;
    let relations = store.all_relations(snapshot)?;
    let call_sites = store.all_call_sites(snapshot)?;
    let call_targets = store.all_call_targets(snapshot)?;
    let evidence = store.all_evidence(snapshot)?;
    let fact_files = store.fact_files(snapshot)?;
    let discovery_files = store.files(snapshot)?;
    let fact_types = store.fact_types(snapshot)?;
    let build_contexts = store.build_contexts(snapshot)?;
    let extractor_runs = store.extractor_runs(snapshot)?;
    let norm_symbols = store.norm_symbols(snapshot)?;
    let widened_call_targets = store.all_widened_call_targets(snapshot)?;
    let effective_completeness = store.all_effective_completeness(snapshot)?;

    let symbol_ids: HashSet<SymbolId> = symbols.iter().map(|symbol| symbol.id).collect();
    let evidence_ids: HashSet<EvidenceId> = evidence.iter().map(|record| record.id).collect();
    let call_site_ids: HashSet<CallSiteId> = call_sites.iter().map(|site| site.id).collect();
    // A span's file id is declared either in the extractor-local session
    // file table (`fact_files`, populated by the Clang driver/ra-worker
    // wire protocol) or in the snapshot's discovery-time file table
    // (`files`, populated by `Store::record_file`): the SCIP importer
    // deliberately resolves spans straight to snapshot-scoped `FileId`s
    // from the latter rather than emitting its own extractor-local file
    // table (`codekb_scip::FileResolver`'s doc comment), so both are
    // legitimate declaration sources depending on which
    // extractor/importer produced the fact.
    let mut known_file_ids: HashSet<FileId> = fact_files.iter().map(|file| file.id).collect();
    known_file_ids.extend(discovery_files.iter().map(|(id, _)| *id));
    let fact_type_ids: HashSet<TypeId> = fact_types.iter().map(|ty| ty.id).collect();
    let build_context_ids: HashSet<BuildContextId> =
        build_contexts.iter().map(|(id, _, _)| *id).collect();

    let mut violations = Vec::new();
    check_evidence_exists(
        &symbols,
        &relations,
        &call_sites,
        &call_targets,
        &evidence_ids,
        &mut violations,
    );
    check_relation_endpoints_exist(&relations, &symbol_ids, &mut violations);
    check_call_site_caller_exists(&call_sites, &symbol_ids, &fact_type_ids, &mut violations);
    check_call_target_refs_exist(&call_targets, &call_site_ids, &symbol_ids, &mut violations);
    check_resolution_target_shapes(&call_sites, &call_targets, &mut violations);
    check_span_files_declared(
        &symbols,
        &call_sites,
        &evidence,
        &known_file_ids,
        &mut violations,
    );
    check_fact_context_exists(
        &symbols,
        &relations,
        &call_sites,
        &evidence,
        &build_context_ids,
        &mut violations,
    );
    check_norm_map_complete(store, snapshot, &symbols, &norm_symbols, &mut violations)?;
    check_effective_completeness_never_stronger(
        &call_sites,
        &effective_completeness,
        &mut violations,
    );
    let norm_ids: HashSet<u32> = norm_symbols.iter().map(|row| row.id).collect();
    check_widened_targets_reference_valid_norm_symbols(
        &call_site_ids,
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

/// Rule 1: `evidence_exists`.
fn check_evidence_exists(
    symbols: &[SymbolFact],
    relations: &[RelationFact],
    call_sites: &[CallSiteFact],
    call_targets: &[CallTargetFact],
    evidence_ids: &HashSet<EvidenceId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "evidence_exists";
    for symbol in symbols {
        if !evidence_ids.contains(&symbol.evidence) {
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
        if !evidence_ids.contains(&relation.evidence) {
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
        if !evidence_ids.contains(&call_site.evidence) {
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
        if !evidence_ids.contains(&call_target.evidence) {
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
    symbol_ids: &HashSet<SymbolId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "relation_endpoints_exist";
    for relation in relations {
        if !symbol_ids.contains(&relation.subject) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "relation {:?} subject {} does not exist",
                    relation.kind, relation.subject.0
                ),
            ));
        }
        if !symbol_ids.contains(&relation.object) {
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
    symbol_ids: &HashSet<SymbolId>,
    fact_type_ids: &HashSet<TypeId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "call_site_caller_exists";
    for call_site in call_sites {
        if !symbol_ids.contains(&call_site.caller) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} caller {} does not exist",
                    call_site.id.0, call_site.caller.0
                ),
            ));
        }
        if let Some(declared_target) = call_site.declared_target
            && !symbol_ids.contains(&declared_target)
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
            && !fact_type_ids.contains(&receiver_type)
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
    call_site_ids: &HashSet<CallSiteId>,
    symbol_ids: &HashSet<SymbolId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "call_target_refs_exist";
    for call_target in call_targets {
        if !call_site_ids.contains(&call_target.call_site) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call target references missing call site {}",
                    call_target.call_site.0
                ),
            ));
        }
        if !symbol_ids.contains(&call_target.target) {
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
    symbols: &[SymbolFact],
    call_sites: &[CallSiteFact],
    evidence: &[Evidence],
    known_file_ids: &HashSet<FileId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "span_files_declared";
    for symbol in symbols {
        if let Some(span) = &symbol.definition
            && !known_file_ids.contains(&span.file)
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
        if !known_file_ids.contains(&call_site.span.file) {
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
            && !known_file_ids.contains(&span.file)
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
            && !known_file_ids.contains(&span.file)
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

/// Rule 8: `fact_context_exists`.
fn check_fact_context_exists(
    symbols: &[SymbolFact],
    relations: &[RelationFact],
    call_sites: &[CallSiteFact],
    evidence: &[Evidence],
    build_context_ids: &HashSet<BuildContextId>,
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "fact_context_exists";
    for symbol in symbols {
        if !build_context_ids.contains(&symbol.build_context) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "symbol {} references undeclared build context {}",
                    symbol.id.0, symbol.build_context.0
                ),
            ));
        }
    }
    for relation in relations {
        if !build_context_ids.contains(&relation.build_context) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "relation {:?}({} -> {}) references undeclared build context {}",
                    relation.kind, relation.subject.0, relation.object.0, relation.build_context.0
                ),
            ));
        }
    }
    for call_site in call_sites {
        if !build_context_ids.contains(&call_site.build_context) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "call site {} references undeclared build context {}",
                    call_site.id.0, call_site.build_context.0
                ),
            ));
        }
    }
    for record in evidence {
        if !build_context_ids.contains(&record.build_context) {
            violations.push(Violation::new(
                RULE,
                format!(
                    "evidence {} references undeclared build context {}",
                    record.id.0, record.build_context.0
                ),
            ));
        }
    }
}

/// Rule 9: `norm_map_complete`. Skipped entirely (reports nothing) when
/// `norm_symbols` is empty: normalization has not populated the norm tables
/// yet (either this snapshot has not reached the `Normalizing` stage, or a
/// test is deliberately exercising a different rule against a snapshot that
/// never ran normalization), so treating every symbol as "unmapped" here
/// would be a false positive rather than a real invariant violation.
fn check_norm_map_complete(
    store: &Store,
    snapshot: SnapshotId,
    symbols: &[SymbolFact],
    norm_symbols: &[NormSymbol],
    violations: &mut Vec<Violation>,
) -> Result<(), ValidateError> {
    const RULE: &str = "norm_map_complete";
    if norm_symbols.is_empty() {
        return Ok(());
    }
    let norm_ids: HashSet<u32> = norm_symbols.iter().map(|row| row.id).collect();
    let symbol_ids: HashSet<SymbolId> = symbols.iter().map(|symbol| symbol.id).collect();

    for symbol in symbols {
        match store.norm_id_of(snapshot, symbol.id)? {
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
        match store.norm_id_of(snapshot, row.canonical_symbol_id)? {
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
    call_site_ids: &HashSet<CallSiteId>,
    norm_ids: &HashSet<u32>,
    widened_call_targets: &[(CallSiteId, u32, EdgeProvenance)],
    violations: &mut Vec<Violation>,
) {
    const RULE: &str = "widened_targets_reference_valid_norm_symbols";
    for (call_site_id, target_norm_id, _provenance) in widened_call_targets {
        if !call_site_ids.contains(call_site_id) {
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
    symbols: &[SymbolFact],
    relations: &[RelationFact],
    call_sites: &[CallSiteFact],
    evidence: &[Evidence],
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
