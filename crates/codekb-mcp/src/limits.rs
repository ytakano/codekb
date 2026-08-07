//! Clamping caller-supplied `limit`/`max_depth`/`max_paths` values to the
//! query service's documented defaults as maximums (`plan/codekb.md` Phase
//! 10 acceptance criterion: "MCP tools are read-only" and Phase 15's
//! "Default query limits", read together as a bound on what an untrusted
//! MCP caller can ask this server to do).
//!
//! Every tool in [`crate::tools`] builds its [`codekb_query::QueryLimits`]
//! through [`clamp`] rather than accepting a caller's numbers directly, so
//! an MCP client can only ever ask for a *smaller* result set or search
//! than [`codekb_query::QueryLimits::default`] already allows, never a
//! larger one -- the wall-clock timeout
//! ([`codekb_query::QueryLimits::timeout`]) is not caller-adjustable at all
//! and always stays at its 5-second default.

use codekb_query::QueryLimits;

/// Builds a [`QueryLimits`] from optional caller-supplied overrides,
/// clamping each one down to (never up past) [`QueryLimits::default`]'s
/// value. `timeout` is never adjustable and always stays at the default.
#[must_use]
pub(crate) fn clamp(
    limit: Option<usize>,
    max_depth: Option<u32>,
    max_paths: Option<usize>,
) -> QueryLimits {
    let defaults = QueryLimits::default();
    let mut limits = defaults;
    if let Some(requested) = limit {
        limits.max_results = requested.min(defaults.max_results);
    }
    if let Some(requested) = max_depth {
        limits.max_depth = requested.min(defaults.max_depth);
    }
    if let Some(requested) = max_paths {
        limits.max_paths = requested.min(defaults.max_paths);
    }
    limits
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::clamp;
    use codekb_query::QueryLimits;

    #[test]
    fn absent_overrides_use_the_documented_defaults() {
        let limits = clamp(None, None, None);
        assert_eq!(limits, QueryLimits::default());
    }

    #[test]
    fn a_smaller_override_is_honored() {
        let limits = clamp(Some(5), Some(3), Some(2));
        assert_eq!(limits.max_results, 5);
        assert_eq!(limits.max_depth, 3);
        assert_eq!(limits.max_paths, 2);
    }

    #[test]
    fn a_larger_override_is_clamped_to_the_default_maximum() {
        let defaults = QueryLimits::default();
        let limits = clamp(
            Some(defaults.max_results.saturating_mul(10)),
            Some(defaults.max_depth.saturating_mul(10)),
            Some(defaults.max_paths.saturating_mul(10)),
        );
        assert_eq!(limits.max_results, defaults.max_results);
        assert_eq!(limits.max_depth, defaults.max_depth);
        assert_eq!(limits.max_paths, defaults.max_paths);
    }

    #[test]
    fn timeout_is_never_adjustable() {
        let limits = clamp(Some(1), Some(1), Some(1));
        assert_eq!(limits.timeout, QueryLimits::default().timeout);
    }
}
