//! Errors produced by [`crate::validate_snapshot`].

use thiserror::Error;

/// Errors produced while validating a snapshot's semantic facts
/// (`plan/codekb.md` Phase 6: "Semantic Validation and Quality Gates").
///
/// A validation *violation* (an invariant the stored facts fail to satisfy)
/// is not a [`ValidateError`]: it is reported as a
/// [`crate::Violation`] inside a successful [`crate::ValidationReport`].
/// This type covers only the failures that prevent validation from running
/// to completion at all.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ValidateError {
    /// Reading a snapshot's fact tables failed.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// A validation counter (or a count converted for a metric ratio) would
    /// not fit its storage width.
    #[error("a validation counter overflowed")]
    CountOverflow,
}
