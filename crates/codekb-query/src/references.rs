//! [`QueryService::find_references`] and
//! [`QueryService::find_implementations`] (OBJECTIVE C.3, C.5).

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::SymbolRef;

impl QueryService<'_> {
    /// Every symbol with a `references` **or** `constructs` relation to
    /// `norm_id`, i.e. every direct user of it: "uses" is `references` ∪
    /// `constructs` (docs/semantic-model.md 5.1), since a struct literal
    /// (Rust) or constructor call (C++) is a "use" of the constructed type
    /// just as much as naming it in a signature or expression is, and a
    /// caller asking "who uses this type" should not have to also query
    /// `constructs` separately to see its constructor call sites.
    ///
    /// Grouped and deduplicated by subject (a symbol referencing or
    /// constructing `norm_id` from several build contexts, or several times
    /// in one, appears once), sorted by norm id, and capped at
    /// `limits.max_results`.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot.
    pub fn find_references(
        &self,
        norm_id: u32,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<SymbolRef>>, QueryError> {
        self.ensure_norm_id(norm_id)?;
        self.render_norm_set(self.references_by_object.get(&norm_id), limits)
    }

    /// Every symbol with an `implements` relation to `norm_id`, i.e. every
    /// type or impl implementing it.
    ///
    /// Sorted by norm id and capped at `limits.max_results`.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot.
    pub fn find_implementations(
        &self,
        norm_id: u32,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<SymbolRef>>, QueryError> {
        self.ensure_norm_id(norm_id)?;
        self.render_norm_set(self.implements_by_object.get(&norm_id), limits)
    }

    /// Renders an optional `BTreeSet<u32>` of norm ids (already sorted and
    /// deduplicated by construction) into a capped [`Response`] of
    /// [`SymbolRef`]s.
    pub(crate) fn render_norm_set(
        &self,
        norm_ids: Option<&std::collections::BTreeSet<u32>>,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<SymbolRef>>, QueryError> {
        let ids: Vec<u32> = norm_ids.into_iter().flatten().copied().collect();
        let (capped, truncated) = Self::cap(ids, limits);
        let results = capped
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.wrap(results, Vec::new(), truncated, Vec::new()))
    }
}
