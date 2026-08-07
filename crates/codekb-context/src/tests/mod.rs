//! Unit tests for `codekb-context`, exercising [`crate::plan_bundle`]
//! against a store- and filesystem-backed fixture (see [`fixture`]).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::items_after_statements,
    clippy::similar_names,
    reason = "test code"
)]

mod fixture;
mod planner;
