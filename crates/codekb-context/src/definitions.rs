//! [`DefinitionIndex`]: looks up a norm id's canonical definition span
//! directly from the store.
//!
//! [`codekb_query::SymbolRef::definition`] renders only a
//! [`codekb_query::SourceLocation`] (file + a single 1-based line): enough
//! to identify *where* a symbol is defined, but not enough to know how many
//! lines its definition spans, which [`crate::snippet::extract`] needs to
//! read more than one line. `codekb-query` does not expose that (its
//! internal placement/norm-to-canonical-symbol maps are crate-private, see
//! `codekb-query`'s `service.rs`), so this module reads
//! [`codekb_store::Store::norm_symbols`] directly, the same way
//! `codekb-query`'s own [`codekb_query::QueryService::open`] does, and
//! batch-fetches only the (far smaller than the snapshot's full session
//! symbol population) set of canonical symbols via
//! [`codekb_store::Store::symbols_by_id`] -- plan/codekb.md item 43 Stage
//! 6d, mirroring `codekb-logic`'s own `public_api` construction -- rather
//! than [`codekb_store::Store::session_placements`]'s full per-session scan.

use std::collections::HashMap;

use codekb_schema::{SnapshotId, SourceSpan, SymbolId};
use codekb_store::Store;

use crate::error::ContextError;

/// Maps a norm id to its canonical symbol's recorded definition end line.
pub(crate) struct DefinitionIndex {
    canonical_symbol: HashMap<u32, SymbolId>,
    definitions: HashMap<SymbolId, SourceSpan>,
}

impl DefinitionIndex {
    /// Loads the norm-id-to-canonical-symbol map for `snapshot`, plus every
    /// canonical symbol's own recorded definition.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::Store`] on any store failure.
    pub(crate) fn load(store: &Store, snapshot: SnapshotId) -> Result<Self, ContextError> {
        let norm_symbols = store.norm_symbols(snapshot)?;
        let canonical_symbol: HashMap<u32, SymbolId> = norm_symbols
            .iter()
            .map(|norm| (norm.id, norm.canonical_symbol_id))
            .collect();
        let canonical_ids: Vec<SymbolId> = norm_symbols
            .iter()
            .map(|norm| norm.canonical_symbol_id)
            .collect();
        let definitions = store
            .symbols_by_id(snapshot, &canonical_ids)?
            .into_iter()
            .filter_map(|symbol| symbol.definition.map(|span| (symbol.id, span)))
            .collect();
        Ok(Self {
            canonical_symbol,
            definitions,
        })
    }

    /// The recorded definition's end line for `norm_id`'s canonical symbol,
    /// or `None` if `norm_id` is unknown, its canonical symbol has no
    /// matching row, or that symbol has no recorded definition.
    ///
    /// A `None` here is not itself "unreadable": [`crate::snippet::extract`]
    /// falls back to treating the definition as a single line (its already-
    /// known start line) rather than failing the whole candidate, since a
    /// start line without span precision is still an honest, if minimal,
    /// snippet.
    pub(crate) fn end_line(&self, norm_id: u32) -> Option<u32> {
        let symbol_id = self.canonical_symbol.get(&norm_id)?;
        let span = self.definitions.get(symbol_id)?;
        Some(span.end_line)
    }
}
