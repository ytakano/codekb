//! [`BundleRequest`]: [`crate::plan_bundle`]'s input.

use crate::purpose::ContextPurpose;

/// The token budget a [`BundleRequest`] uses when the caller does not
/// override it (plan/codekb.md Phase 12's example output: `"budget": 12000`).
pub const DEFAULT_BUDGET_TOKENS: usize = 12_000;

/// One request to [`crate::plan_bundle`]: the symbol to build context
/// around, why (see [`ContextPurpose`]), and how much of it (in estimated
/// tokens, see the crate docs' "Token estimation" section).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleRequest {
    /// Norm id of the target symbol.
    pub target: u32,
    /// Why the caller wants context around `target`.
    pub purpose: ContextPurpose,
    /// Maximum total `estimated_tokens` across every included snippet.
    pub budget_tokens: usize,
}

impl BundleRequest {
    /// Builds a request for `target`/`purpose` with the default budget
    /// ([`DEFAULT_BUDGET_TOKENS`]).
    #[must_use]
    pub fn new(target: u32, purpose: ContextPurpose) -> Self {
        Self {
            target,
            purpose,
            budget_tokens: DEFAULT_BUDGET_TOKENS,
        }
    }

    /// Returns `self` with `budget_tokens` overridden.
    #[must_use]
    pub fn with_budget_tokens(mut self, budget_tokens: usize) -> Self {
        self.budget_tokens = budget_tokens;
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{BundleRequest, DEFAULT_BUDGET_TOKENS};
    use crate::purpose::ContextPurpose;

    #[test]
    fn new_uses_the_default_budget() {
        let request = BundleRequest::new(7, ContextPurpose::Debug);
        assert_eq!(request.target, 7);
        assert_eq!(request.purpose, ContextPurpose::Debug);
        assert_eq!(request.budget_tokens, DEFAULT_BUDGET_TOKENS);
    }

    #[test]
    fn with_budget_tokens_overrides_the_default() {
        let request = BundleRequest::new(7, ContextPurpose::Debug).with_budget_tokens(500);
        assert_eq!(request.budget_tokens, 500);
    }
}
