//! Route- and diff-level tests for this crate (`plan/codekb.md` Phase 14).
//!
//! Everything here exercises [`crate::routes::handle`]/[`crate::diff::handle`]
//! directly against a [`codekb_store::Store`] built the same way
//! `codekb-query`'s own tests build one -- no HTTP server, no `tiny_http`
//! involved. The one test that spins up a real server lives in
//! `tests/smoke.rs` (an integration test, since it needs this crate's
//! public API rather than these `pub(crate)` internals).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::too_many_lines,
    reason = "test code"
)]

mod diff;
mod fixture;
mod routes;
