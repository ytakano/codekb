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

    /// A virtual id computed from a shard registration's family offset plus
    /// a physical (shard-local) id did not fit its storage width (plan/
    /// codekb.md item 43 Stage 6b: [`crate::normalize_snapshot`] derives a
    /// physical row's virtual id itself, rather than reading it back
    /// pre-offset from a bulk reader, so it must guard the same
    /// `checked_add`/`try_from` this crate's `codekb-store` dependency
    /// already guards internally).
    #[error("a virtual id computed from a shard offset overflowed")]
    IdOverflow,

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

    /// An internal invariant was violated while resolving the compact
    /// per-symbol scan ([`codekb_store::Store::normalization_symbols`])
    /// against `stable_keys`/canonical symbol rows fetched afterward.
    ///
    /// Covers: a `stable_key_id` the scan observed has no matching row in
    /// [`codekb_store::Store::stable_keys_by_id`]'s result, a group's
    /// canonical virtual id has no matching row in
    /// [`codekb_store::Store::symbols_by_id`]'s result, or an authority rank
    /// recovered from the scan does not correspond to any
    /// [`codekb_schema::SemanticAuthority`] variant. Every one of these can
    /// only happen if `codekb-store`'s own read-side invariants (every
    /// `stable_key_id` a session symbol carries names an interned
    /// `stable_keys` row; every rank `authority_rank` (private to
    /// `normalize.rs`) can produce names a real variant) were violated, so
    /// this is reported as a typed
    /// error rather than a panic, per the project's no-panic rule for
    /// non-test code.
    #[error("internal invariant violated while resolving normalization scan results: {0}")]
    Inconsistent(String),
}
