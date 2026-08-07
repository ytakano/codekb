//! [`QueryLimits`]: the conservative, documented default bounds every
//! `codekb-query` operation is subject to (plan/codekb.md Phase 15 "Default
//! query limits"; Phase 10 acceptance criterion "query defaults are
//! conservative and documented").
//!
//! Every public [`crate::QueryService`] method takes a `&QueryLimits`
//! explicitly rather than reading a global default internally, so a caller
//! (the CLI, the MCP server, or a test) can always see and override exactly
//! what bounded a given answer.

use std::time::Duration;

/// Bounds applied to one query.
///
/// # Which bound applies where
///
/// * `max_results` caps every returned list (symbol search hits,
///   references, callers/callees, implementations/overrides,
///   change-impact pairs). These are plain index lookups: bounded by
///   `max_results` alone, never by `timeout` (plan/codekb.md Phase 15's
///   service targets treat symbol search and definition/caller lookups as
///   sub-second regardless of repository size, since they read an
///   already-built index rather than searching).
/// * `max_paths` and `max_depth` additionally bound
///   [`crate::QueryService::find_paths`]'s search.
/// * `timeout` bounds only [`crate::QueryService::find_paths`] (the one
///   operation whose cost is not a simple function of its output size): it
///   becomes a wall-clock deadline (`Instant::now() + timeout`) passed to
///   [`codekb_graph::find_paths`]. Every other query in this crate is an
///   index lookup or a single Ascent evaluation over an already-bounded
///   input set, so `timeout` does not apply to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    /// Maximum number of items returned in any single result list.
    pub max_results: usize,
    /// Maximum number of paths [`crate::QueryService::find_paths`] returns.
    pub max_paths: usize,
    /// Maximum number of edges on any path
    /// [`crate::QueryService::find_paths`] returns.
    pub max_depth: u32,
    /// Wall-clock budget for [`crate::QueryService::find_paths`]'s search.
    pub timeout: Duration,
}

impl Default for QueryLimits {
    /// The plan's documented defaults (plan/codekb.md Phase 15):
    /// `result_count: 100`, `path_count: 10`, `path_depth: 12`,
    /// `query_timeout_ms: 5000`.
    fn default() -> Self {
        Self {
            max_results: 100,
            max_paths: 10,
            max_depth: 12,
            timeout: Duration::from_secs(5),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::QueryLimits;

    #[test]
    fn defaults_match_the_plan() {
        let limits = QueryLimits::default();
        assert_eq!(limits.max_results, 100);
        assert_eq!(limits.max_paths, 10);
        assert_eq!(limits.max_depth, 12);
        assert_eq!(limits.timeout.as_secs(), 5);
    }
}
