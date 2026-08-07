//! Cross-check and integration tests for `codekb-logic` (plan/codekb.md
//! Phase 8 acceptance criterion: "Results match Rust reference
//! implementations on fixtures"), split by concern:
//!
//! * `lcg` -- a tiny deterministic pseudo-random number generator for
//!   building small random graphs, without a new dev-dependency.
//! * `reference` -- plain-Rust BFS/DFS reference implementations of every
//!   Ascent program, checked against the real implementation on random
//!   graphs (plus cycle/empty/monotonicity/determinism checks).
//! * `store_backed` -- one end-to-end test through a real `codekb-store`
//!   snapshot, normalized via `codekb-normalize`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::type_complexity,
    clippy::items_after_statements,
    reason = "test code"
)]

mod lcg;
mod reference;
mod store_backed;
