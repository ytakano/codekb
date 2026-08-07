//! Errors produced by [`crate::normalize_snapshot`].

use thiserror::Error;

/// Errors produced while normalizing a snapshot's session-local facts into
/// `codekb-store`'s Phase 5 `norm_*` tables.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NormalizeError {
    /// Reading session facts, or writing normalization output, failed.
    ///
    /// Includes [`codekb_store::StoreError::NotNormalizing`] when
    /// [`crate::normalize_snapshot`] is called on a snapshot that is not
    /// currently in the `Normalizing` lifecycle state.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// A normalization counter (a stable-key group's representative count,
    /// or one of [`crate::NormalizeStats`]'s fields) would not fit its
    /// storage width.
    #[error("a normalization counter overflowed")]
    CountOverflow,

    /// A stable-key group was empty when its canonical representative was
    /// picked.
    ///
    /// This is an internal invariant violation: [`crate::normalize_snapshot`]
    /// only ever creates a group by pushing at least one member into it, so
    /// this should be unreachable in practice. It is modeled as a typed
    /// error rather than a panic (or `unreachable!()`) per the project's
    /// no-panic rule for non-test code.
    #[error(
        "internal invariant violated: a stable-key group was empty when picking its canonical representative"
    )]
    EmptyGroup,
}
