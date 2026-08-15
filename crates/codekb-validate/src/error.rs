//! Errors produced by [`crate::validate_snapshot`].

use codekb_schema::SymbolId;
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

    /// Rule 9 (`norm_map_complete`)'s in-memory replacement for
    /// `Store::norm_id_of`'s per-symbol round trip indexes session symbols
    /// by their virtual id directly into a `Vec`, which requires those ids
    /// to be exactly `0, 1, 2, ..., len - 1` in order. This is expected to
    /// always hold (`codekb-store`'s shard offsets are running sums that
    /// keep every snapshot's virtual symbol id space dense), but is proved
    /// here rather than assumed, so a gap, duplicate, or out-of-range id
    /// fails loudly instead of silently misindexing.
    #[error("session symbol ids are not dense: expected id {index} but found {found:?}")]
    NonDenseSymbolIds {
        /// The position in the read-back symbol list where the
        /// gap/duplicate/out-of-range id was found.
        index: usize,
        /// The unexpected [`SymbolId`] found at that position.
        found: SymbolId,
    },
}
