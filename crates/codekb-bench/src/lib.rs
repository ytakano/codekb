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
//!
//! # The micro tier
//!
//! The measurements above (the `full` tier, also the default when the
//! `codekb-bench` binary is run with no subcommand, for backward
//! compatibility) drive real subprocesses over the C++ fixture matrix, which
//! makes them slow and gives them limited resolution on any one library
//! call. The `micro` tier ([`micro`]) instead calls
//! `codekb-store`/`codekb-normalize`/`codekb-validate`/`codekb-graph`/
//! `codekb-logic`/`codekb-query` directly, in-process, against deterministic
//! synthetic corpora ([`synthetic`]) sized for repository-scale realism
//! within a tight wall-clock budget. [`baseline`] saves/loads a
//! machine-local record of each metric's median time and flags a regression
//! beyond a documented tolerance -- see the `codekb-bench` binary's
//! `--help` for `micro`'s `--save-baseline`/`--check`/`--tolerance`/`--out`
//! flags.
//!
//! # The eval tier
//!
//! [`eval`] (plan/codekb.md Remaining-work #1) is a different kind of
//! measurement from `full`/`micro`: differential testing rather than
//! timing. It samples real Rust function/method definitions from an
//! already-indexed repository's active snapshot and checks `codekb`'s
//! `find_callers` answer against rust-analyzer's own call-hierarchy answer
//! (`codekb-ra-worker --oracle`, one workspace load reused for the whole
//! sample), reporting precision/recall/candidate-coverage plus a full
//! per-target mismatch list for hand triage. It is on-demand like `full`
//! (needs a built worker and an indexed repository), never part of the
//! default test path.

mod accuracy;
mod baseline;
mod error;
mod eval;
mod locate;
mod merge;
mod micro;
mod report;
mod synthetic;
mod timing;

pub use accuracy::{AccuracyReport, FixtureOutcome, check_cxx_fixture, run_accuracy_bench};
pub use baseline::{BASELINE_SCHEMA, BaselineFile, Delta, compare};
pub use error::BenchError;
pub use eval::{
    DIFFERENTIAL_EXACT_PRECISION_THRESHOLD, DIFFERENTIAL_EXACT_RECALL_THRESHOLD, EvalMetrics,
    EvalReport, EvalRunReport, EvalTarget, GateResult, LABEL_CANDIDATE_COVERAGE_THRESHOLD,
    LABEL_EXACT_PRECISION_THRESHOLD, LABEL_EXACT_RECALL_THRESHOLD, LabelCaseResult, LabelMetrics,
    LabelReport, Mismatch, MismatchSide, differential_gates, label_gates, render_eval_report,
    render_gate_table, render_label_report, run_eval, run_labeled_eval,
};
pub use locate::{CODEKB_BIN_ENV_VAR, locate_codekb_binary};
pub use merge::build_merged_cxx_repo;
pub use micro::{MicroReport, run_micro_bench};
pub use report::{
    BenchReport, MicroBenchReport, PLAN_TARGETS, Verdict, plan_target, render_micro_report,
    render_report, verdict_for, write_json_report,
};
pub use synthetic::{SyntheticCorpus, build_synthetic_snapshot, synthetic_edges};
pub use timing::{TimedOperation, Timing, TimingReport, run_timing_bench};
