//! [`ContextError`]: the error type [`crate::plan_bundle`] returns.

/// Errors produced while planning a context bundle.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ContextError {
    /// Opening the repository's snapshot database, or reading its snapshot,
    /// norm-symbol, or symbol tables, failed.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// A `codekb-query` operation failed (an unknown norm id, an unmapped
    /// symbol, or a lower-level store/graph/logic failure it wraps).
    #[error(transparent)]
    Query(#[from] codekb_query::QueryError),

    /// The repository has no active snapshot: [`crate::plan_bundle`] reads
    /// definition spans directly from the store (see the crate docs'
    /// "Definition spans" section), which requires one.
    #[error("no active snapshot; run codekb update")]
    NoActiveSnapshot,

    /// An internal consistency check failed: a numeric conversion or
    /// checked-arithmetic step this crate expected to succeed (given inputs
    /// already bounded by the snippet extractor's own line/byte caps) did
    /// not. Indicates a bug in this crate, never a normal runtime condition
    /// driven by query inputs.
    #[error("internal invariant violated while planning a context bundle: {0}")]
    Internal(String),
}
