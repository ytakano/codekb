//! Errors produced by `codekb-logic`.

use codekb_schema::SymbolId;
use thiserror::Error;

/// Errors produced while extracting [`crate::LogicInputs`] from a snapshot.
///
/// The Ascent programs themselves ([`crate::compute_hierarchy`],
/// [`crate::transitive_contains`], [`crate::reaches_from`],
/// [`crate::change_impact`]) are pure functions over already-extracted
/// [`crate::LogicInputs`] and cannot fail; every fallible step lives in
/// [`crate::load_inputs`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LogicError {
    /// The underlying store reported an error.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// Loading the snapshot's call graph (`codekb-graph`) failed.
    #[error(transparent)]
    Graph(#[from] codekb_graph::GraphError),

    /// A relation or symbol endpoint referenced a session [`SymbolId`] that
    /// has no norm-id mapping in the snapshot (`codekb-store`'s derived
    /// `Store::all_norm_symbol_map`, joined from `symbols.stable_key_id`
    /// against `norm_symbols` -- not a separate materialized table).
    ///
    /// `codekb-validate` enforces a complete norm map before a snapshot can
    /// activate, so this indicates the snapshot was queried before
    /// normalization ran to completion, or that validation was skipped.
    #[error(
        "symbol {symbol:?} has no norm-id mapping in this snapshot; \
         normalization must run to completion (and cover every referenced \
         symbol) before Ascent logic inputs can be extracted"
    )]
    UnmappedSymbol {
        /// The unmapped session symbol.
        symbol: SymbolId,
    },

    /// A `norm_symbols` row's `canonical_symbol_id` has no matching row in
    /// the snapshot's `symbols` table.
    ///
    /// Normalization always chooses `canonical_symbol_id` from an ingested
    /// symbol, so this indicates snapshot corruption or a partially-ingested
    /// snapshot rather than a normal runtime condition.
    #[error(
        "norm symbol {norm_id} references canonical symbol {symbol:?}, which \
         has no matching row in this snapshot's symbols table"
    )]
    MissingCanonicalSymbol {
        /// The norm id whose canonical symbol is missing.
        norm_id: u32,
        /// The missing canonical session symbol.
        symbol: SymbolId,
    },

    /// A virtual id computed from a shard registration's family offset plus
    /// a physical (shard-local) id did not fit its storage width (plan/
    /// codekb.md item 43 Stage 6c: [`crate::load_inputs`] derives a physical
    /// relation endpoint's representative virtual id itself, rather than
    /// reading it back pre-offset from a bulk reader, so it must guard the
    /// same `checked_add`/`try_from` its `codekb-store` dependency already
    /// guards internally).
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
