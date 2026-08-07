//! [`ImpactPair`]/[`ImpactResponse`]: rendered
//! [`codekb_logic::change_impact`] results (OBJECTIVE C.7).

use codekb_schema::EdgeModality;
use serde::Serialize;

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::SymbolRef;

/// One `(root, affected)` change-impact pair, rendered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImpactPair {
    /// The changed symbol this pair traces back to.
    pub root: SymbolRef,
    /// The symbol affected by `root`'s change.
    pub affected: SymbolRef,
    /// `Must` for a `definitely` pair, `May` for a `possibly` pair.
    pub modality: EdgeModality,
}

/// Rendered, capped [`codekb_logic::ImpactResult`].
///
/// Each list is capped independently at the query's
/// [`crate::QueryLimits::max_results`]; the envelope's
/// [`crate::Response::truncated`] is set if any of the four caps cut a
/// list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImpactResponse {
    /// Pairs reachable from `root` using only `Must` (exact)
    /// reverse-dependency edges, including the reflexive `(root, root)`
    /// pair for every changed root.
    pub definitely: Vec<ImpactPair>,
    /// Pairs reachable only via a walk that crosses at least one `May`
    /// (candidate-set, or override-mediated) edge.
    pub possibly: Vec<ImpactPair>,
    /// Pairs whose `affected` symbol is part of the snapshot's public API.
    pub affected_public_api: Vec<ImpactPair>,
    /// Pairs whose `affected` symbol is a declared test.
    pub affected_tests: Vec<ImpactPair>,
}

impl QueryService<'_> {
    /// Runs [`codekb_logic::change_impact`] seeded with `changed`, and
    /// renders the result.
    ///
    /// Each of the four result lists is capped independently at
    /// `limits.max_results`; [`Response::truncated`] is set if any of them
    /// is cut.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if any entry of `changed` does
    /// not exist in this snapshot, and [`QueryError::Logic`] if extracting
    /// the snapshot's Ascent logic inputs fails.
    pub fn change_impact(
        &self,
        changed: &[u32],
        limits: &QueryLimits,
    ) -> Result<Response<ImpactResponse>, QueryError> {
        for &norm_id in changed {
            self.ensure_norm_id(norm_id)?;
        }
        let inputs = self.logic_inputs()?;
        let result = codekb_logic::change_impact(inputs, changed);

        let (definitely_pairs, definitely_truncated) = Self::cap(result.definitely, limits);
        let (possibly_pairs, possibly_truncated) = Self::cap(result.possibly, limits);
        let (api_triples, api_truncated) = Self::cap(result.affected_public_api, limits);
        let (test_triples, tests_truncated) = Self::cap(result.affected_test, limits);

        let definitely = definitely_pairs
            .into_iter()
            .map(|(root, affected)| self.impact_pair(root, affected, EdgeModality::Must))
            .collect::<Result<Vec<_>, _>>()?;
        let possibly = possibly_pairs
            .into_iter()
            .map(|(root, affected)| self.impact_pair(root, affected, EdgeModality::May))
            .collect::<Result<Vec<_>, _>>()?;
        let affected_public_api = api_triples
            .into_iter()
            .map(|(root, affected, modality)| self.impact_pair(root, affected, modality))
            .collect::<Result<Vec<_>, _>>()?;
        let affected_tests = test_triples
            .into_iter()
            .map(|(root, affected, modality)| self.impact_pair(root, affected, modality))
            .collect::<Result<Vec<_>, _>>()?;

        let truncated =
            definitely_truncated || possibly_truncated || api_truncated || tests_truncated;
        Ok(self.wrap(
            ImpactResponse {
                definitely,
                possibly,
                affected_public_api,
                affected_tests,
            },
            Vec::new(),
            truncated,
            Vec::new(),
        ))
    }

    fn impact_pair(
        &self,
        root: u32,
        affected: u32,
        modality: EdgeModality,
    ) -> Result<ImpactPair, QueryError> {
        Ok(ImpactPair {
            root: self.symbol_ref(root)?,
            affected: self.symbol_ref(affected)?,
            modality,
        })
    }
}
