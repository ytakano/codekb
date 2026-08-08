//! Errors produced by `codekb-query`.

use codekb_graph::GraphError;
use codekb_logic::LogicError;
use codekb_schema::{CallSiteId, SymbolId};
use codekb_store::StoreError;
use thiserror::Error;

/// Errors produced while opening a [`crate::QueryService`] or answering a
/// query through it.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum QueryError {
    /// The underlying store reported an error.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// Loading or querying the snapshot's call graph (`codekb-graph`)
    /// failed.
    #[error(transparent)]
    Graph(#[from] GraphError),

    /// Extracting or running the snapshot's Ascent logic inputs
    /// (`codekb-logic`) failed.
    #[error(transparent)]
    Logic(#[from] LogicError),

    /// A query referenced a norm id that does not exist in this snapshot.
    #[error("no symbol with norm id {0} exists in this snapshot")]
    UnknownNormId(u32),

    /// A base fact referenced a session [`SymbolId`] that has no entry in
    /// this snapshot's norm map.
    ///
    /// `codekb-validate` enforces a complete norm map before a snapshot can
    /// activate, so this indicates the snapshot was queried before
    /// normalization ran to completion, or that validation was skipped.
    #[error(
        "symbol {symbol:?} has no norm-id mapping in this snapshot; \
         normalization must run to completion (and cover every referenced \
         symbol) before it can be queried"
    )]
    UnmappedSymbol {
        /// The unmapped session symbol.
        symbol: SymbolId,
    },

    /// A `norm_symbols` row's canonical symbol has no matching row in this
    /// snapshot's symbol table.
    #[error(
        "norm symbol {norm_id} references canonical symbol {symbol:?}, which \
         has no matching row in this snapshot"
    )]
    MissingCanonicalSymbol {
        /// The norm id whose canonical symbol is missing.
        norm_id: u32,
        /// The missing canonical session symbol.
        symbol: SymbolId,
    },

    /// [`crate::QueryService::explain_impact`] was asked to explain a pair
    /// that [`codekb_logic::change_impact`] does not derive for this root:
    /// the plan's Phase 9 "explicit explanation limitation" rather than a
    /// best-effort guess.
    #[error(
        "no derivation exists for (root={root}, affected={affected}) in this \
         snapshot's change-impact results"
    )]
    NotDerivable {
        /// The requested root norm id.
        root: u32,
        /// The requested affected norm id.
        affected: u32,
    },

    /// An internal consistency check failed: a fact this crate expected to
    /// exist (based on data already read from the same snapshot) is
    /// missing. This indicates a bug in `codekb-query` or a snapshot that
    /// was not fully validated, never a normal runtime condition driven by
    /// query inputs.
    #[error("internal invariant violated: {0}")]
    Internal(String),

    /// [`crate::QueryService::effects`]/[`crate::QueryService::explain_effect`]
    /// were given a name that is not one of
    /// [`codekb_logic::EffectKind::as_str`]'s eight documented names.
    #[error("unknown effect '{name}'; expected one of: {valid}")]
    UnknownEffect {
        /// The unrecognized effect name.
        name: String,
        /// Every valid effect name, comma-joined, for the error message.
        valid: String,
    },

    /// [`crate::QueryService::explain_effect`] was asked to explain a
    /// symbol that [`codekb_logic::effect_reachability`] does not derive
    /// any tier membership for: the plan's Phase 9 "explicit explanation
    /// limitation" applied to effects, rather than a best-effort guess.
    #[error(
        "no derivation exists for (effect={effect}, symbol={symbol}) in this snapshot's \
         effect-reachability results"
    )]
    EffectNotDerivable {
        /// The requested effect name.
        effect: String,
        /// The requested symbol norm id.
        symbol: u32,
    },
}

impl QueryError {
    /// Builds an [`QueryError::Internal`] reporting a missing call-site
    /// index entry.
    pub(crate) fn missing_call_site(id: CallSiteId) -> Self {
        Self::Internal(format!("call site {id:?} missing from the call-site index"))
    }
}
