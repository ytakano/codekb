//! [`QueryService::resolve_symbol`]: the name-or-id convenience shared by
//! every caller that accepts a symbol argument as either a numeric norm id
//! or a search pattern (`plan/codekb.md` Phase 10 CLI convenience, reused
//! as-is by the MCP server so both surfaces resolve symbol arguments
//! identically).
//!
//! Originally lived in `codekb-cli` as a pure function parameterized over an
//! injected search closure; moved here so `codekb-mcp` does not need to
//! depend on `codekb-cli` (or duplicate the resolution logic) to offer the
//! same convenience over its own string-typed tool parameters.

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::service::QueryService;

/// Errors from [`QueryService::resolve_symbol`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ResolveError {
    /// The fallback search itself failed.
    #[error(transparent)]
    Query(#[from] QueryError),

    /// `arg` did not parse as a norm id, and the fallback search matched no
    /// symbol.
    #[error("no symbol matches '{pattern}'")]
    NotFound {
        /// The search pattern that matched nothing.
        pattern: String,
    },

    /// `arg` did not parse as a norm id, and the fallback search matched
    /// more than one symbol.
    #[error("'{pattern}' matches multiple symbols: {matches:?}")]
    Ambiguous {
        /// The search pattern that matched more than one symbol.
        pattern: String,
        /// Every match, rendered as `"<qualified_name> (norm <id>)"`.
        matches: Vec<String>,
    },
}

impl QueryService<'_> {
    /// Resolves `arg` to a norm id: if `arg` parses as a `u32`, it is used
    /// directly (its existence in this snapshot is left for the caller's
    /// subsequent query to check, via [`QueryError::UnknownNormId`]).
    /// Otherwise `arg` is treated as a search pattern and resolved through
    /// [`QueryService::search_symbols`] (bounded by `limits`), succeeding
    /// only if it matches exactly one symbol.
    ///
    /// # Errors
    ///
    /// Returns [`ResolveError::Query`] if the fallback search itself fails,
    /// [`ResolveError::NotFound`] if it matches no symbol, and
    /// [`ResolveError::Ambiguous`] (listing every match) if it matches more
    /// than one.
    pub fn resolve_symbol(&self, arg: &str, limits: &QueryLimits) -> Result<u32, ResolveError> {
        if let Ok(norm_id) = arg.parse::<u32>() {
            return Ok(norm_id);
        }
        let response = self.search_symbols(arg, limits)?;
        // An exact qualified-name match wins over substring ambiguity:
        // "path::to::f" must resolve to that function even though the
        // substring search also matches "path::to::f::{closure#0}" or
        // "path::to::f_helper" (dogfooding finding 2026-08-09). Only a
        // UNIQUE exact match short-circuits; several symbols sharing one
        // qualified name (overloads) stay ambiguous.
        let exact: Vec<_> = response
            .results
            .iter()
            .filter(|symbol| symbol.qualified_name == arg)
            .collect();
        if let [symbol] = exact.as_slice() {
            return Ok(symbol.norm_id);
        }
        match response.results.as_slice() {
            [] => Err(ResolveError::NotFound {
                pattern: arg.to_owned(),
            }),
            [symbol] => Ok(symbol.norm_id),
            _ => Err(ResolveError::Ambiguous {
                pattern: arg.to_owned(),
                matches: response
                    .results
                    .iter()
                    .map(|symbol| format!("{} (norm {})", symbol.qualified_name, symbol.norm_id))
                    .collect(),
            }),
        }
    }
}
