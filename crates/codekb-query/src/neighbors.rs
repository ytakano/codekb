//! [`QueryService::find_callers`] and [`QueryService::find_callees`]
//! (OBJECTIVE C.4).

use std::collections::BTreeSet;

use crate::calls::CallRef;
use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;

impl QueryService<'_> {
    /// Every direct caller of `norm_id`.
    ///
    /// When `include_candidates` is `false`, only `Must` (exact) edges are
    /// returned. Results are sorted by `(caller, call_site)` and capped at
    /// `limits.max_results`. [`Response::unresolved_frontier`] covers
    /// unresolved call sites attached to `norm_id` itself and to every
    /// returned caller, and [`Response::empty_candidates`] covers empty
    /// candidate-set call sites under the same attachment rule (OBJECTIVE
    /// D).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot, and [`QueryError::Graph`] if the call graph fails to
    /// load.
    pub fn find_callers(
        &self,
        norm_id: u32,
        include_candidates: bool,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<CallRef>>, QueryError> {
        self.ensure_norm_id(norm_id)?;
        let graph = self.graph()?;
        let edges = codekb_graph::callers_of(graph, norm_id, include_candidates);
        let (edges, truncated) = Self::cap(edges, limits);

        let mut nodes: BTreeSet<u32> = edges.iter().map(|edge| edge.caller).collect();
        nodes.insert(norm_id);
        let frontier = self.frontier_for_nodes(nodes.iter().copied())?;
        let empty_candidates = self.empty_candidates_for_nodes(nodes.into_iter())?;

        let results = edges
            .into_iter()
            .map(|edge| self.call_ref(edge))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.wrap_with_empty_candidates(
            results,
            frontier,
            empty_candidates,
            truncated,
            Vec::new(),
        ))
    }

    /// Every direct callee of `norm_id`.
    ///
    /// When `include_candidates` is `false`, only `Must` (exact) edges are
    /// returned. Results are sorted by `(target, call_site)` and capped at
    /// `limits.max_results`. [`Response::unresolved_frontier`] covers
    /// unresolved call sites attached to `norm_id` itself and to every
    /// returned callee, and [`Response::empty_candidates`] covers empty
    /// candidate-set call sites under the same attachment rule (OBJECTIVE
    /// D).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot, and [`QueryError::Graph`] if the call graph fails to
    /// load.
    pub fn find_callees(
        &self,
        norm_id: u32,
        include_candidates: bool,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<CallRef>>, QueryError> {
        self.ensure_norm_id(norm_id)?;
        let graph = self.graph()?;
        let edges = codekb_graph::callees_of(graph, norm_id, include_candidates);
        let (edges, truncated) = Self::cap(edges, limits);

        let mut nodes: BTreeSet<u32> = edges.iter().map(|edge| edge.target).collect();
        nodes.insert(norm_id);
        let frontier = self.frontier_for_nodes(nodes.iter().copied())?;
        let empty_candidates = self.empty_candidates_for_nodes(nodes.into_iter())?;

        let results = edges
            .into_iter()
            .map(|edge| self.call_ref(edge))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.wrap_with_empty_candidates(
            results,
            frontier,
            empty_candidates,
            truncated,
            Vec::new(),
        ))
    }
}
