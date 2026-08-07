//! Ordering over [`CandidateCompleteness`] (docs/semantic-model.md section
//! 3.2), used by [`crate::PathQuery::require_candidate_completeness`] and
//! [`crate::EdgeFilters`] to decide whether a candidate edge is "complete
//! enough" for a query.
//!
//! [`CandidateCompleteness`] itself deliberately carries no `Ord` impl in
//! `codekb-schema` (it is a classification, not a naturally-ordered scale
//! outside this one use), so the ranking lives here as a local extension
//! trait instead.

use codekb_schema::CandidateCompleteness;

/// Ranks [`CandidateCompleteness`] from least to most complete:
///
/// `Unknown` (0) < `Partial` (1) < `RepositoryLocal` (2) <
/// `CompleteWithinRepository` (3) < `CompleteWithinBuildContext` (4).
///
/// A higher rank is a *stronger* completeness guarantee: `Unknown` means the
/// extractor could not classify the set at all, while
/// `CompleteWithinBuildContext` means every possible target in the selected
/// build context is present. [`CandidateCompletenessExt::meets`] uses this
/// ranking to answer "is this candidate set at least as complete as the
/// query requires?".
pub trait CandidateCompletenessExt: Copy {
    /// Numeric rank used to compare two [`CandidateCompleteness`] values;
    /// higher is more complete.
    fn rank(self) -> u8;

    /// Returns `true` if `self` is at least as complete as `required`
    /// (`self.rank() >= required.rank()`).
    fn meets(self, required: Self) -> bool;
}

impl CandidateCompletenessExt for CandidateCompleteness {
    fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Partial => 1,
            Self::RepositoryLocal => 2,
            Self::CompleteWithinRepository => 3,
            Self::CompleteWithinBuildContext => 4,
        }
    }

    fn meets(self, required: Self) -> bool {
        self.rank() >= required.rank()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::{CandidateCompleteness, CandidateCompletenessExt};

    #[test]
    fn ordering_matches_documented_scale() {
        let ascending = [
            CandidateCompleteness::Unknown,
            CandidateCompleteness::Partial,
            CandidateCompleteness::RepositoryLocal,
            CandidateCompleteness::CompleteWithinRepository,
            CandidateCompleteness::CompleteWithinBuildContext,
        ];
        for window in ascending.windows(2) {
            let (lower, higher) = (window[0], window[1]);
            assert!(lower.rank() < higher.rank());
            assert!(higher.meets(lower));
            assert!(!lower.meets(higher));
        }
    }

    #[test]
    fn meets_is_reflexive() {
        for value in [
            CandidateCompleteness::Unknown,
            CandidateCompleteness::Partial,
            CandidateCompleteness::RepositoryLocal,
            CandidateCompleteness::CompleteWithinRepository,
            CandidateCompleteness::CompleteWithinBuildContext,
        ] {
            assert!(value.meets(value));
        }
    }
}
