//! [`ContextPurpose`]: the agent-facing task classification
//! [`crate::plan_bundle`]'s ranking depends on (plan/codekb.md Phase 12
//! "Purposes").

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Why a caller is asking for context, used to weight the ranking of
/// candidate snippets (plan/codekb.md Phase 12: "Return the smallest
/// semantically justified source context for an agent task" -- the task is
/// this purpose).
///
/// Serializes and deserializes as its `snake_case` name (`"understand"`,
/// `"modify"`, ...), and additionally implements [`FromStr`] with the same
/// vocabulary so `clap` can parse it directly as a derived argument's value
/// type without going through `serde_json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPurpose {
    /// Exploring or learning how the target works, with no specific change
    /// in mind.
    Understand,
    /// About to change the target's implementation.
    Modify,
    /// Investigating a defect involving the target.
    Debug,
    /// Auditing a change touching the target (e.g. reviewing a pull
    /// request).
    Review,
    /// Writing or extending tests for the target.
    Test,
    /// Restructuring the target without changing its externally observable
    /// behavior.
    Refactor,
}

impl ContextPurpose {
    /// Every purpose, in a fixed order -- used by tests and by
    /// [`FromStr`]'s error message.
    pub const ALL: [Self; 6] = [
        Self::Understand,
        Self::Modify,
        Self::Debug,
        Self::Review,
        Self::Test,
        Self::Refactor,
    ];

    /// Renders this purpose as its `snake_case` wire tag (the same
    /// vocabulary [`FromStr`] accepts and serde serializes to).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Understand => "understand",
            Self::Modify => "modify",
            Self::Debug => "debug",
            Self::Review => "review",
            Self::Test => "test",
            Self::Refactor => "refactor",
        }
    }
}

impl fmt::Display for ContextPurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// [`ContextPurpose::from_str`] was given a value outside its six
/// documented `snake_case` names.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid context purpose '{0}'; expected one of: understand, modify, debug, review, test, \
     refactor"
)]
pub struct ContextPurposeParseError(String);

impl FromStr for ContextPurpose {
    type Err = ContextPurposeParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "understand" => Ok(Self::Understand),
            "modify" => Ok(Self::Modify),
            "debug" => Ok(Self::Debug),
            "review" => Ok(Self::Review),
            "test" => Ok(Self::Test),
            "refactor" => Ok(Self::Refactor),
            other => Err(ContextPurposeParseError(other.to_owned())),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{ContextPurpose, ContextPurposeParseError};

    #[test]
    fn from_str_accepts_every_documented_name() {
        for purpose in ContextPurpose::ALL {
            assert_eq!(purpose.as_str().parse::<ContextPurpose>().unwrap(), purpose);
        }
    }

    #[test]
    fn from_str_rejects_unknown_names() {
        let err = "bogus".parse::<ContextPurpose>().unwrap_err();
        assert_eq!(err, ContextPurposeParseError("bogus".to_owned()));
    }

    #[test]
    fn serde_round_trips_as_snake_case() {
        let json = serde_json::to_string(&ContextPurpose::Modify).unwrap();
        assert_eq!(json, "\"modify\"");
        let back: ContextPurpose = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ContextPurpose::Modify);
    }

    #[test]
    fn display_matches_as_str() {
        assert_eq!(ContextPurpose::Refactor.to_string(), "refactor");
    }
}
