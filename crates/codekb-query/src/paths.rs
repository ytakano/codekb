//! [`QueryService::find_paths`] (OBJECTIVE C.6).

use std::time::Instant;

use codekb_schema::CandidateCompleteness;

use crate::calls::Path;
use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;

impl QueryService<'_> {
    /// Enumerates up to `limits.max_paths` simple paths of at most
    /// `limits.max_depth` edges from `from` to `to`.
    ///
    /// `include_candidates` and `min_completeness` filter which `May`
    /// edges the search may cross (see
    /// [`codekb_graph::EdgeFilters`]); `limits.timeout` becomes a
    /// wall-clock deadline for the search -- the only query in this crate
    /// `timeout` bounds (see [`QueryLimits`]'s docs). Each returned
    /// [`Path`]'s modality is [`codekb_schema::EdgeModality::combine`]
    /// folded over its edges. [`Response::unresolved_frontier`] covers
    /// unresolved call sites on every node the search visited, and
    /// [`Response::empty_candidates`] covers empty candidate-set call sites
    /// on the same visited set.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `from` or `to` does not
    /// exist in this snapshot, and [`QueryError::Graph`] if the call graph
    /// fails to load.
    pub fn find_paths(
        &self,
        from: u32,
        to: u32,
        include_candidates: bool,
        min_completeness: Option<CandidateCompleteness>,
        limits: &QueryLimits,
    ) -> Result<Response<Vec<Path>>, QueryError> {
        self.ensure_norm_id(from)?;
        self.ensure_norm_id(to)?;
        let graph = self.graph()?;

        // `checked_add` can only fail if `Instant::now()` is already within
        // `limits.timeout` of the platform clock's representable maximum;
        // when that happens there is no sound deadline to compute, so the
        // search proceeds unbounded by time (still bounded by
        // `max_depth`/`max_paths`) rather than refusing to answer.
        let deadline = Instant::now().checked_add(limits.timeout);

        let query = codekb_graph::PathQuery {
            from,
            to,
            build_contexts: None,
            include_candidates,
            require_candidate_completeness: min_completeness,
            max_depth: limits.max_depth,
            max_paths: limits.max_paths,
            deadline,
        };
        let result = codekb_graph::find_paths(graph, &query);

        let paths = result
            .paths
            .iter()
            .map(|path| self.render_path(path))
            .collect::<Result<Vec<_>, _>>()?;
        let frontier = self.frontier_from_graph_sites(&result.unresolved_frontier)?;
        let empty_candidates =
            self.empty_candidates_from_graph_sites(&result.empty_candidate_frontier)?;
        Ok(self.wrap_with_empty_candidates(
            paths,
            frontier,
            empty_candidates,
            result.truncated,
            Vec::new(),
        ))
    }
}
