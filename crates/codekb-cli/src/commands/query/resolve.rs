//! `codekb query`'s `--min-completeness` parsing.
//!
//! The name-or-id resolution convenience for symbol arguments (a symbol
//! argument that does not parse as a numeric norm id is instead resolved
//! through a search, succeeding only when it names exactly one symbol) now
//! lives in `codekb_query::QueryService::resolve_symbol`, shared with the
//! MCP server (`plan/codekb.md` Phase 10 acceptance criterion: "CLI and MCP
//! use the same query service"); see [`super::resolve_arg`] for this crate's
//! thin wrapper that maps its `codekb_query::ResolveError` to [`CliError`].

use codekb_schema::CandidateCompleteness;

use crate::error::CliError;

/// Parses `text` as a `snake_case` [`CandidateCompleteness`] name (for
/// `codekb query paths --min-completeness`).
///
/// # Errors
///
/// Returns [`CliError::InvalidCandidateCompleteness`] if `text` does not
/// match one of the five documented names.
pub(super) fn parse_candidate_completeness(text: &str) -> Result<CandidateCompleteness, CliError> {
    match text {
        "complete_within_build_context" => Ok(CandidateCompleteness::CompleteWithinBuildContext),
        "complete_within_repository" => Ok(CandidateCompleteness::CompleteWithinRepository),
        "repository_local" => Ok(CandidateCompleteness::RepositoryLocal),
        "partial" => Ok(CandidateCompleteness::Partial),
        "unknown" => Ok(CandidateCompleteness::Unknown),
        other => Err(CliError::InvalidCandidateCompleteness(other.to_owned())),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use codekb_schema::CandidateCompleteness;

    use super::parse_candidate_completeness;
    use crate::error::CliError;

    #[test]
    fn valid_completeness_names_parse() {
        assert_eq!(
            parse_candidate_completeness("repository_local").unwrap(),
            CandidateCompleteness::RepositoryLocal
        );
        assert_eq!(
            parse_candidate_completeness("unknown").unwrap(),
            CandidateCompleteness::Unknown
        );
    }

    #[test]
    fn invalid_completeness_name_is_an_error() {
        match parse_candidate_completeness("bogus") {
            Err(CliError::InvalidCandidateCompleteness(text)) => assert_eq!(text, "bogus"),
            other => panic!("expected InvalidCandidateCompleteness, got {other:?}"),
        }
    }
}
