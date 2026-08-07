//! Name-or-id resolution for `codekb query`'s symbol arguments
//! (`plan/codekb.md` Phase 10 CLI convenience: a symbol argument that does
//! not parse as a numeric norm id is instead resolved through a search,
//! succeeding only when it names exactly one symbol).

use codekb_schema::CandidateCompleteness;

use crate::error::CliError;

/// Resolves `arg` to a norm id.
///
/// If `arg` parses as a `u32`, it is used directly -- its existence in the
/// queried snapshot is checked later, by the query itself
/// ([`codekb_query::QueryError::UnknownNormId`]). Otherwise `arg` is
/// treated as a search pattern: `search` is called with it, and this
/// succeeds only if `search` returns exactly one `(norm_id,
/// qualified_name)` match.
///
/// # Errors
///
/// Returns whatever error `search` itself returns,
/// [`CliError::SymbolNotFound`] if `search` returns no matches, and
/// [`CliError::AmbiguousSymbol`] (listing every match) if it returns more
/// than one.
pub(super) fn resolve_symbol_arg(
    arg: &str,
    search: impl FnOnce(&str) -> Result<Vec<(u32, String)>, CliError>,
) -> Result<u32, CliError> {
    if let Ok(norm_id) = arg.parse::<u32>() {
        return Ok(norm_id);
    }
    let matches = search(arg)?;
    match matches.as_slice() {
        [] => Err(CliError::SymbolNotFound {
            pattern: arg.to_owned(),
        }),
        [(norm_id, _)] => Ok(*norm_id),
        _ => Err(CliError::AmbiguousSymbol {
            pattern: arg.to_owned(),
            matches: matches
                .into_iter()
                .map(|(norm_id, qualified_name)| format!("{qualified_name} (norm {norm_id})"))
                .collect(),
        }),
    }
}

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

    use super::{parse_candidate_completeness, resolve_symbol_arg};
    use crate::error::CliError;

    #[test]
    fn numeric_argument_passes_through_without_searching() {
        let result = resolve_symbol_arg("42", |_| panic!("search must not be called"));
        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn unique_match_resolves() {
        let result = resolve_symbol_arg("run", |pattern| {
            assert_eq!(pattern, "run");
            Ok(vec![(7, "app::Base::run".to_owned())])
        });
        assert_eq!(result.unwrap(), 7);
    }

    #[test]
    fn no_match_is_an_error() {
        let result = resolve_symbol_arg("nonexistent", |_| Ok(Vec::new()));
        match result {
            Err(CliError::SymbolNotFound { pattern }) => assert_eq!(pattern, "nonexistent"),
            other => panic!("expected SymbolNotFound, got {other:?}"),
        }
    }

    #[test]
    fn ambiguous_match_lists_every_candidate() {
        let result = resolve_symbol_arg("run", |_| {
            Ok(vec![
                (1, "app::Base::run".to_owned()),
                (2, "app::DerivedA::run".to_owned()),
            ])
        });
        match result {
            Err(CliError::AmbiguousSymbol { pattern, matches }) => {
                assert_eq!(pattern, "run");
                assert_eq!(matches.len(), 2);
                assert!(matches.iter().any(|entry| entry.contains("app::Base::run")));
                assert!(
                    matches
                        .iter()
                        .any(|entry| entry.contains("app::DerivedA::run"))
                );
            }
            other => panic!("expected AmbiguousSymbol, got {other:?}"),
        }
    }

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
