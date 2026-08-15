//! Errors produced by `codekb-graph`.

use codekb_schema::{CallSiteId, SymbolId};
use codekb_store::StoreError;
use thiserror::Error;

/// Errors produced while loading or querying a [`crate::CallGraph`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GraphError {
    /// The underlying store reported an error.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// A call site or call target referenced a session [`SymbolId`] that has
    /// no norm-id mapping in `snapshot` (`codekb-store`'s derived
    /// `Store::all_norm_symbol_map`, joined from `symbols.stable_key_id`
    /// against `norm_symbols` -- not a separate materialized table).
    ///
    /// Phase 5 normalization is expected to map every symbol reachable from
    /// a call site or call target before the snapshot is queryable
    /// (`codekb-validate` enforces this as part of the "snapshot is
    /// internally consistent" contract), so this indicates the snapshot was
    /// loaded before normalization ran to completion, or that validation
    /// was skipped.
    #[error(
        "call site {call_site:?} references symbol {symbol:?}, which has no \
         norm-id mapping in this snapshot; normalization must run to \
         completion (and cover every referenced symbol) before a call \
         graph can be loaded"
    )]
    UnmappedSymbol {
        /// The call site whose caller or target symbol lacks a mapping.
        call_site: CallSiteId,
        /// The unmapped session symbol.
        symbol: SymbolId,
    },
}
