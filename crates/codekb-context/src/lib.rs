//! Token-bounded context planning (`plan/codekb.md` Phase 12: "Context
//! Bundle Planner").
//!
//! [`plan_bundle`] answers one question: "what is the smallest semantically
//! justified source context for this agent task?" It composes
//! `codekb-query`'s public [`codekb_query::QueryService`] the same way
//! `codekb-cli`'s `codekb query` subcommands and `codekb-mcp`'s tools do
//! (never a raw SQL query or a raw Ascent program), turning its typed
//! results into a ranked, token-bounded, reasoned bundle:
//!
//! * every included snippet states its [`Snippet::role`] and
//!   [`Snippet::reason`] -- why it was gathered, and, when applicable, why
//!   its [`ContextPurpose`] purpose ranked it higher than its base score
//!   (see the `role` module's scoring table);
//! * exact semantic relations (`exact_caller`/`exact_callee`,
//!   base score 200) always outrank speculative ones
//!   (`dispatch_candidate`, base score 120) under every purpose;
//! * unresolved call sites in the target's caller/callee neighborhood are
//!   always visible in [`ContextBundle::unresolved`], never silently
//!   dropped;
//! * duplicate source fragments (two candidates resolving to the same
//!   file/span) are removed -- see the `planner` module's "Duplicate
//!   removal" section;
//! * every candidate the budget could not afford, or whose definition
//!   could not be read, is named in [`ContextBundle::omitted`] with why.
//!
//! See the `role`, `candidate`, `snippet`, `definitions`, and `planner`
//! modules' docs for the scoring table, candidate-gathering rules, snippet
//! extraction/token-estimation heuristics, and the budget-filling
//! algorithm, respectively.

mod bundle;
mod candidate;
mod definitions;
mod error;
mod planner;
mod purpose;
mod request;
mod role;
mod snippet;

#[cfg(test)]
mod tests;

pub use bundle::{ContextBundle, OmittedCandidate, Snippet};
pub use error::ContextError;
pub use planner::plan_bundle;
pub use purpose::{ContextPurpose, ContextPurposeParseError};
pub use request::{BundleRequest, DEFAULT_BUDGET_TOKENS};
