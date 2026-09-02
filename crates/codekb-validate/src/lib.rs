//! Semantic consistency and quality validation (plan/codekb.md Phase 6:
//! "Semantic Validation and Quality Gates").
//!
//! [`validate_snapshot`] is the entry point: it reads every fact table
//! `codekb-store` holds for a snapshot, checks the invariants
//! docs/semantic-model.md sections 3, 7, and 8 promise (resolution shape,
//! evidence obligations, build-context coverage, normalization
//! completeness), and reports every violation it finds -- it never stops at
//! the first one, so a caller sees the full picture in one pass. It also
//! computes the subset of plan Phase 6's "Initial quality metrics" that is
//! computable from stored facts alone, without a labeled reference corpus
//! (differential tests and labeled-sample precision/recall evaluation are
//! `codekb-bench`'s job, not this crate's).
//!
//! `codekb update`'s `Validating` pipeline stage runs [`validate_snapshot`]
//! and fails the whole update when it reports any violation: an incomplete
//! or internally-inconsistent snapshot must never become queryable as active
//! (plan/codekb.md Phase 1 acceptance criterion, restated as a Phase 6
//! release gate: "an incomplete snapshot is never queryable as active").

mod error;
mod validate;

#[cfg(test)]
mod tests;

pub use error::ValidateError;
pub use validate::{
    ContextCoverage, LanguageCounts, Metrics, NormCoverage, ResolutionCounts, ValidateTimings,
    ValidationReport, Violation, validate_snapshot,
};
