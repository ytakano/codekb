//! Accuracy and performance evaluation harness for `codekb`
//! (`plan/codekb.md` Phase 15: "Scaling, Hardening, and Release").
//!
//! # What this measures
//!
//! * **Timing** ([`timing`]): wall-clock time for `codekb update` over a
//!   temp repository merging every `fixtures/cxx/*` fixture into one
//!   `compile_commands.json`, and for four representative `codekb query`
//!   subcommands (`search-symbols`, `callers`, `paths`, `impact`) -- each
//!   query run [`timing::Timing`]'s documented sample count, reporting min
//!   and median. Both `codekb` and `codekb-clang-driver` are driven as real
//!   subprocesses (`codekb-cli` has no library target to call directly), so
//!   this exercises the exact code path an interactive user or an MCP
//!   client would.
//! * **Accuracy** ([`accuracy`]): for every C++ fixture, runs
//!   `codekb-clang-driver` directly (via `codekb-extract-cxx`, bypassing
//!   the `codekb` binary and its store entirely) and checks the result
//!   against the fixture's `expected/facts.toml` via
//!   `codekb_fixtures::check`, reporting fixtures-passed/total. This is the
//!   same pass criterion `codekb-extract-cxx/tests/golden.rs` enforces as a
//!   test, exposed here as a benchable metric rather than a gate.
//! * **Comparison against plan targets** ([`report::PLAN_TARGETS`]):
//!   [`report::verdict_for`] compares each timed query's median against
//!   `plan/codekb.md` Phase 15's "Initial service targets" table
//!   (`search-symbols` -> symbol search, `callers` -> direct caller lookup,
//!   `paths` -> bounded path search, `impact` -> change-impact query).
//!
//! # What this does NOT measure or enforce
//!
//! * A slow timing renders as `WARN` in [`report::render_report`]'s table
//!   and JSON, never as a nonzero process exit: this binary is a benchmark
//!   harness, not a CI regression gate.
//! * The plan's Phase 15 security requirement "Sandboxed or isolated
//!   extractor processes" is implemented, elsewhere in this workspace, only
//!   up to CPU/memory/time `rlimit`s (`codekb-extract-cxx`'s and
//!   `codekb-extract-rust`'s `pre_exec` `setrlimit` hooks). Full process
//!   isolation -- Linux namespaces, seccomp-bpf, or an equivalent sandbox --
//!   is not implemented anywhere in this codebase yet and is not exercised
//!   or measured by this bench; it remains documented future work per the
//!   plan's optimization/hardening ordering.
//! * `codekb-mcp`'s "Standard MCP query" and `codekb-context`'s
//!   "Context-bundle generation" plan targets are not timed here: this
//!   harness only drives the `codekb` CLI binary.

mod accuracy;
mod error;
mod locate;
mod merge;
mod report;
mod timing;

pub use accuracy::{AccuracyReport, FixtureOutcome, check_cxx_fixture, run_accuracy_bench};
pub use error::BenchError;
pub use locate::{CODEKB_BIN_ENV_VAR, locate_codekb_binary};
pub use merge::build_merged_cxx_repo;
pub use report::{
    BenchReport, PLAN_TARGETS, Verdict, plan_target, render_report, verdict_for, write_json_report,
};
pub use timing::{TimedOperation, Timing, TimingReport, run_timing_bench};
