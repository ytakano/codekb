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

    /// A fact family's loaded collection length does not match
    /// [`codekb_store::Store::fact_counts`]'s authoritative total for the
    /// same snapshot -- the guard every dense-id range check (rules 1-3, 7)
    /// relies on before trusting that family's virtual ids are exactly
    /// `0..total` (see `crate::validate`'s module docs). Signals a
    /// truncated or otherwise inconsistent read, not a normal validation
    /// violation: a real corruption is still reported as a
    /// [`crate::Violation`] by the rule itself, once this guard has proved
    /// the range it checks against is trustworthy.
    #[error(
        "fact family {family} has {loaded} loaded row(s) but the snapshot's authoritative count \
         is {authoritative}"
    )]
    FactFamilyCountMismatch {
        /// The fact family's name (`"symbols"`, `"evidence"`,
        /// `"call_sites"`, `"fact_files"`, or `"fact_types"`).
        family: &'static str,
        /// How many rows this validation run actually read back.
        loaded: usize,
        /// [`codekb_store::Store::fact_counts`]'s total for the same
        /// family.
        authoritative: usize,
    },

    /// An internal invariant `codekb-validate` itself is responsible for
    /// maintaining was violated -- never caused by a snapshot's own fact
    /// content, always a bug in this crate's own per-shard bookkeeping
    /// (plan/codekb.md item 43 Stage 6e; mirrors `codekb-query`'s own
    /// `QueryError::Internal`).
    #[error("codekb-validate internal error: {0}")]
    Internal(String),
}
