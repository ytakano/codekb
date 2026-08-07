//! [`Overrides`] and [`QueryService::find_overrides`] (OBJECTIVE C.5).

use serde::Serialize;

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::SymbolRef;

/// `overrides` relations in both directions for one queried symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Overrides {
    /// Symbols that override the queried symbol.
    pub overriders: Vec<SymbolRef>,
    /// Symbols the queried symbol overrides.
    pub overridden: Vec<SymbolRef>,
}

impl QueryService<'_> {
    /// `overrides` relations in both directions for `norm_id`: symbols that
    /// override it, and symbols it overrides.
    ///
    /// Each direction is sorted by norm id, deduplicated, and capped at
    /// `limits.max_results` independently; [`Response::truncated`] is set
    /// if either direction is cut.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot.
    pub fn find_overrides(
        &self,
        norm_id: u32,
        limits: &QueryLimits,
    ) -> Result<Response<Overrides>, QueryError> {
        self.ensure_norm_id(norm_id)?;

        let overrider_ids: Vec<u32> = self
            .overriders_by_object
            .get(&norm_id)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        let (overrider_ids, truncated_overriders) = Self::cap(overrider_ids, limits);
        let overriders = overrider_ids
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;

        let overridden_ids: Vec<u32> = self
            .overridden_by_subject
            .get(&norm_id)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        let (overridden_ids, truncated_overridden) = Self::cap(overridden_ids, limits);
        let overridden = overridden_ids
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;

        let truncated = truncated_overriders || truncated_overridden;
        Ok(self.wrap(
            Overrides {
                overriders,
                overridden,
            },
            Vec::new(),
            truncated,
            Vec::new(),
        ))
    }
}
