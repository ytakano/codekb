//! Store-backed tests for `codekb-query`, mirroring the ingest/normalize
//! test pattern from `codekb-logic/src/tests/store_backed.rs`: one rich
//! fixture snapshot ([`fixture::build_fixture`]) built by ingesting a
//! `FactBatch`, normalizing it, and exercising every [`crate::QueryService`]
//! method against it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::items_after_statements,
    reason = "test code"
)]

mod effects;
mod fixture;
mod impact;
mod queries;
mod resolve;
mod shared_shard;
mod snapshot_json;
