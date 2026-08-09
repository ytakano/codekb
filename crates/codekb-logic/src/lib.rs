//! Ascent-derived semantic relations (plan/codekb.md "Phase 8: Ascent
//! Inference Engine").
//!
//! [`load_inputs`] extracts [`LogicInputs`] -- seeded, norm-id,
//! cross-context-deduplicated fact slices -- from a validated
//! `codekb-store` snapshot. Every Ascent program in this crate is a pure,
//! total function over [`LogicInputs`] (no store access, no global
//! recomputation across a whole snapshot's symbol space), per the plan's
//! scaling policy:
//!
//! * [`compute_hierarchy`] -- `transitive_inheritance` and
//!   `transitive_trait_implementation`, closed in full (type/trait
//!   hierarchies are small).
//! * [`transitive_contains`] -- module/target containment closure, also
//!   closed in full.
//! * [`reaches_from`] -- seeded forward call reachability; the
//!   all-pairs-shaped alternative (`transitive_dependency` over every
//!   symbol) is explicitly out of scope per the scaling policy.
//! * [`test_reaches_symbol`] -- [`reaches_from`] seeded at
//!   [`LogicInputs::tests`] instead of a caller-supplied root list ("what
//!   does the test suite exercise, transitively"); no CLI/MCP surface
//!   consumes it yet (Part 2 scope decision).
//! * [`change_impact`] -- the plan's change-impact example program,
//!   seeded from an explicit `changed` set.
//! * [`witness_chain`] -- plain-Rust predecessor-chain reconstruction for
//!   [`change_impact`]'s results, feeding Phase 9's explanation engine.
//!
//! Every relation and result here is a dense norm id (`u32`, the same
//! per-snapshot node space `codekb-graph` uses), never a session
//! [`codekb_schema::SymbolId`]: resolving a session symbol or stable key to
//! a norm id is [`codekb_store::Store::norm_id_of`]'s job, upstream of
//! this crate.

mod dependency;
mod effects;
mod error;
mod hierarchy;
mod impact;
mod inputs;
mod witness;

pub use dependency::{ReachResult, reaches_from, test_reaches_symbol, transitive_contains};
pub use effects::{
    EffectKind, EffectResult, effect_reachability, effect_witness, public_api_effect,
    unsafe_reachable,
};
pub use error::LogicError;
pub use hierarchy::{HierarchyResult, compute_hierarchy};
pub use impact::{ImpactResult, change_impact};
pub use inputs::{LogicInputs, load_inputs};
pub use witness::witness_chain;

#[cfg(test)]
mod tests;
