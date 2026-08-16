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

    /// A virtual id computed from a shard registration's family offset plus
    /// a physical (shard-local) id did not fit its storage width (plan/
    /// codekb.md item 43 Stage 6c: [`crate::load_call_graph`] derives every
    /// call site's/call target's virtual id itself, per distinct physical
    /// shard, rather than reading it back pre-offset from a bulk reader, so
    /// it must guard the same `checked_add`/`try_from` its `codekb-store`
    /// dependency already guards internally).
    #[error("a virtual id computed from a shard offset overflowed")]
    IdOverflow,

    /// An internal invariant was violated while scanning a snapshot's
    /// distinct physical shards.
    ///
    /// Covers a [`codekb_store::ShardGroup`] with no registrations --
    /// [`codekb_store::Store::distinct_shard_groups`]'s own contract
    /// guarantees every group it returns has at least one, so this should be
    /// unreachable in practice. Modeled as a typed error rather than a panic
    /// per the project's no-panic rule for non-test code.
    #[error("internal invariant violated while scanning distinct shards: {0}")]
    Inconsistent(String),
}
