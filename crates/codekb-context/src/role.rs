//! [`Role`]: why a candidate was gathered, its base score, and the purpose-
//! specific adjustments to that score (plan/codekb.md Phase 12 "Ranking
//! factors" and "Candidate sources").
//!
//! # Candidate roles and scoring
//!
//! Every candidate is scored as one fixed integer, looked up from a
//! literal table rather than computed as `base + adjustment` at runtime:
//! every (purpose, role) pair has exactly one documented score, so writing
//! it as a table needs no arithmetic (and so no checked-arithmetic ceremony)
//! at all. `Understand` and `Review` get no purpose adjustment at all, so
//! their score is always the base:
//!
//! | Role                 | Base score | Adjusted for                              |
//! |----------------------|-----------:|--------------------------------------------|
//! | `target_definition`  |       1000 | never adjusted; always ranked first        |
//! | `declared_interface` |        300 | never adjusted                             |
//! | `exact_caller`        |        200 | `Modify`/`Refactor`: 250 (blast radius)    |
//! | `exact_callee`        |        200 | `Debug`: 250 (what it depends on)          |
//! | `implementation`      |        150 | `Test`: 250 (cover every variant)          |
//! | `dispatch_candidate`  |        120 | never adjusted                             |
//! | `related_symbol`      |         80 | never adjusted                             |
//!
//! No adjustment ever lowers a score below its base, and the highest
//! possible non-target score (`declared_interface`, 300) never reaches
//! `target_definition`'s 1000: the target's own definition is always
//! ranked first without needing special-cased sort logic.

use crate::purpose::ContextPurpose;

/// Why a candidate symbol was gathered (plan/codekb.md Phase 12 "Candidate
/// sources").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Role {
    TargetDefinition,
    DeclaredInterface,
    ExactCaller,
    ExactCallee,
    Implementation,
    DispatchCandidate,
    RelatedSymbol,
}

impl Role {
    /// The `snake_case` tag rendered on [`crate::Snippet::role`] and
    /// [`crate::OmittedCandidate`]'s implicit role (folded into its reason
    /// text).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TargetDefinition => "target_definition",
            Self::DeclaredInterface => "declared_interface",
            Self::ExactCaller => "exact_caller",
            Self::ExactCallee => "exact_callee",
            Self::Implementation => "implementation",
            Self::DispatchCandidate => "dispatch_candidate",
            Self::RelatedSymbol => "related_symbol",
        }
    }

    /// Tie-break order when two roles are seen for the same norm id at an
    /// equal score (see [`crate::candidate::gather`]'s norm-id collapse):
    /// lower index wins. Ordered by structural closeness to the target --
    /// a declared interface (what the target overrides) is the strongest
    /// signal a query service exposes short of the definition itself, and
    /// a bare `references` relation (`related_symbol`) is the weakest.
    /// `TargetDefinition` never participates (the gatherer excludes the
    /// target's own norm id from every other role), but is listed last for
    /// completeness.
    fn tie_break_priority(self) -> u8 {
        match self {
            Self::DeclaredInterface => 0,
            Self::ExactCaller => 1,
            Self::ExactCallee => 2,
            Self::Implementation => 3,
            Self::DispatchCandidate => 4,
            Self::RelatedSymbol => 5,
            Self::TargetDefinition => 6,
        }
    }

    /// `true` when `purpose` gives `self` a boosted score.
    fn is_boosted_for(self, purpose: ContextPurpose) -> bool {
        matches!(
            (purpose, self),
            (
                ContextPurpose::Modify | ContextPurpose::Refactor,
                Self::ExactCaller
            ) | (ContextPurpose::Debug, Self::ExactCallee)
                | (ContextPurpose::Test, Self::Implementation)
        )
    }

    /// When two candidates tie on score for the same norm id, prefers the
    /// one whose role is structurally closer to the target
    /// ([`Role::tie_break_priority`]); ties within the same role keep the
    /// existing entry.
    pub(crate) fn prefer(self, other: Self) -> bool {
        self.tie_break_priority() < other.tie_break_priority()
    }
}

/// This role's final integer score under `purpose` (see this module's
/// "Candidate roles and scoring" table).
pub(crate) fn score(purpose: ContextPurpose, role: Role) -> i64 {
    match role {
        Role::TargetDefinition => 1000,
        Role::DeclaredInterface => 300,
        Role::ExactCaller | Role::ExactCallee => {
            if role.is_boosted_for(purpose) {
                250
            } else {
                200
            }
        }
        Role::Implementation => {
            if role.is_boosted_for(purpose) {
                250
            } else {
                150
            }
        }
        Role::DispatchCandidate => 120,
        Role::RelatedSymbol => 80,
    }
}

/// A human-readable inclusion reason for a snippet with this role under
/// `purpose`, naming the purpose-specific boost when it applied.
pub(crate) fn reason_text(role: Role, purpose: ContextPurpose) -> String {
    let base = match role {
        Role::TargetDefinition => "definition of the requested target symbol",
        Role::DeclaredInterface => "trait or base declaration the target overrides",
        Role::ExactCaller => "exact (must) caller of the target",
        Role::ExactCallee => "exact (must) callee of the target",
        Role::Implementation => "implementation or override of the target",
        Role::DispatchCandidate => "candidate (may) dispatch edge with the target",
        Role::RelatedSymbol => "symbol with a references relation to the target",
    };
    if role.is_boosted_for(purpose) {
        format!("{base}; ranked higher because purpose={purpose}")
    } else {
        base.to_owned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{Role, reason_text, score};
    use crate::purpose::ContextPurpose;

    #[test]
    fn target_definition_always_outranks_every_other_role_under_every_purpose() {
        for purpose in ContextPurpose::ALL {
            let target_score = score(purpose, Role::TargetDefinition);
            for role in [
                Role::DeclaredInterface,
                Role::ExactCaller,
                Role::ExactCallee,
                Role::Implementation,
                Role::DispatchCandidate,
                Role::RelatedSymbol,
            ] {
                assert!(target_score > score(purpose, role));
            }
        }
    }

    #[test]
    fn modify_and_refactor_boost_exact_caller_only() {
        assert_eq!(score(ContextPurpose::Modify, Role::ExactCaller), 250);
        assert_eq!(score(ContextPurpose::Refactor, Role::ExactCaller), 250);
        assert_eq!(score(ContextPurpose::Modify, Role::ExactCallee), 200);
        assert_eq!(score(ContextPurpose::Debug, Role::ExactCaller), 200);
    }

    #[test]
    fn debug_boosts_exact_callee_only() {
        assert_eq!(score(ContextPurpose::Debug, Role::ExactCallee), 250);
        assert_eq!(score(ContextPurpose::Understand, Role::ExactCallee), 200);
    }

    #[test]
    fn test_purpose_boosts_implementation_only() {
        assert_eq!(score(ContextPurpose::Test, Role::Implementation), 250);
        assert_eq!(score(ContextPurpose::Review, Role::Implementation), 150);
    }

    #[test]
    fn modify_ranks_exact_caller_above_exact_callee_while_debug_reverses_it() {
        assert!(
            score(ContextPurpose::Modify, Role::ExactCaller)
                > score(ContextPurpose::Modify, Role::ExactCallee)
        );
        assert!(
            score(ContextPurpose::Debug, Role::ExactCallee)
                > score(ContextPurpose::Debug, Role::ExactCaller)
        );
    }

    #[test]
    fn reason_text_names_the_purpose_only_when_boosted() {
        let boosted = reason_text(Role::ExactCaller, ContextPurpose::Modify);
        assert!(boosted.contains("purpose=modify"), "{boosted}");
        let unboosted = reason_text(Role::ExactCaller, ContextPurpose::Understand);
        assert!(!unboosted.contains("purpose="), "{unboosted}");
    }

    #[test]
    fn tie_break_prefers_the_structurally_closer_role() {
        assert!(Role::DeclaredInterface.prefer(Role::ExactCaller));
        assert!(!Role::ExactCaller.prefer(Role::DeclaredInterface));
        assert!(Role::ExactCaller.prefer(Role::ExactCallee));
    }
}
