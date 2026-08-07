//! [`QueryService::search_symbols`] (OBJECTIVE C.1).

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::SymbolRef;

impl QueryService<'_> {
    /// Searches for norm symbols whose qualified name or semantic path
    /// contains `pattern`.
    ///
    /// The match is a case-sensitive substring search over
    /// [`codekb_store::NormSymbol::qualified_name`] and
    /// [`codekb_schema::StableSymbolKey::semantic_path`]; matches are
    /// sorted by `(qualified_name, norm_id)` and capped at
    /// `limits.max_results`.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::MissingCanonicalSymbol`] if a matching norm
    /// symbol's canonical session symbol has no matching row (snapshot
    /// corruption; never a normal runtime condition).
    pub fn search_symbols(
        &self,
        pattern: &str,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<SymbolRef>>, QueryError> {
        let mut matches: Vec<_> = self
            .norm_symbols
            .iter()
            .filter(|norm| {
                norm.qualified_name.contains(pattern)
                    || norm.stable_key.semantic_path.contains(pattern)
            })
            .collect();
        matches.sort_by(|a, b| {
            a.qualified_name
                .cmp(&b.qualified_name)
                .then(a.id.cmp(&b.id))
        });

        let (capped, truncated) = Self::cap(matches, limits);
        let results = capped
            .into_iter()
            .map(|norm| self.symbol_ref(norm.id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.wrap(results, Vec::new(), truncated, Vec::new()))
    }
}
