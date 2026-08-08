//! Combines timing and accuracy results into one [`BenchReport`] (the `full`
//! tier), and [`MicroReport`]/an optional set of baseline [`Delta`]s into one
//! [`MicroBenchReport`] (the `micro` tier). Compares `full`-tier timings
//! against `plan/codekb.md` Phase 15's "Initial service targets"
//! (informational only -- see the crate docs), and renders both tiers as a
//! plain-text table and JSON.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

use crate::accuracy::AccuracyReport;
use crate::baseline::Delta;
use crate::error::BenchError;
use crate::micro::MicroReport;
use crate::timing::TimingReport;

/// `plan/codekb.md` Phase 15 "Initial service targets", restricted to the
/// operations this bench actually times. Comparison against these is
/// informational only (see `codekb-bench`'s crate docs, "What this does NOT
/// measure or enforce"): a `Warn` verdict never turns into a nonzero exit
/// code.
pub const PLAN_TARGETS: &[(&str, Duration)] = &[
    ("search-symbols", Duration::from_millis(200)),
    ("callers", Duration::from_millis(500)),
    ("paths", Duration::from_secs(2)),
    ("impact", Duration::from_secs(3)),
];

/// The full bench report: timing plus accuracy, as written to
/// `--out`/`target/bench-report.json` and rendered by [`render_report`].
///
/// `timing`/`timing_error` are mutually exclusive (`Some`/`None` and
/// `None`/`Some` respectively): the timing bench drives real `codekb`/
/// `codekb-clang-driver` subprocesses over every merged fixture, so a
/// pre-existing defect anywhere in that pipeline (for example, one
/// extractor emitting a duplicate relation for one specific fixture, which
/// this workspace's existing per-fixture tests never happen to exercise
/// through the actual ingestion path) can make it fail -- see
/// `codekb-bench`'s crate docs. `accuracy` never depends on the timing
/// bench having succeeded: it runs `codekb-clang-driver` directly, one
/// fixture at a time, and always reports its own pass/total count.
#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub timing: Option<TimingReport>,
    pub timing_error: Option<String>,
    pub accuracy: AccuracyReport,
}

/// Whether an operation's median timing met its plan target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    Pass,
    Warn,
    /// No plan target applies to this operation (e.g. `update`, which the
    /// plan does not list a target for).
    NotApplicable,
}

impl Verdict {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::NotApplicable => "n/a",
        }
    }
}

/// Looks up `operation`'s plan target, if [`PLAN_TARGETS`] has one.
#[must_use]
pub fn plan_target(operation: &str) -> Option<Duration> {
    PLAN_TARGETS
        .iter()
        .find(|(name, _)| *name == operation)
        .map(|(_, target)| *target)
}

/// The [`Verdict`] for `median` against `operation`'s plan target.
#[must_use]
pub fn verdict_for(operation: &str, median: Duration) -> Verdict {
    match plan_target(operation) {
        Some(target) if median <= target => Verdict::Pass,
        Some(_) => Verdict::Warn,
        None => Verdict::NotApplicable,
    }
}

/// Renders `report` as a plain-text table plus an accuracy summary.
#[must_use]
pub fn render_report(report: &BenchReport) -> String {
    let mut lines = Vec::new();
    lines.push("codekb-bench report".to_owned());
    lines.push("====================".to_owned());
    lines.push(String::new());
    if let Some(timing) = &report.timing {
        lines.push(format!(
            "Timing (fixtures merged into one repo: {})",
            timing.fixtures_merged
        ));
        lines.push(format!(
            "{:<16}{:<14}{:<14}{:<14}{}",
            "operation", "min", "median", "p95 target", "verdict"
        ));
        for op in &timing.operations {
            let target =
                plan_target(op.name).map_or_else(|| "n/a".to_owned(), |t| format!("{t:?}"));
            let verdict = verdict_for(op.name, op.timing.median).label();
            lines.push(format!(
                "{:<16}{:<14}{:<14}{:<14}{}",
                op.name,
                format!("{:?}", op.timing.min),
                format!("{:?}", op.timing.median),
                target,
                verdict
            ));
        }
    } else {
        lines.push("Timing: FAILED".to_owned());
        lines.push(format!(
            "  {}",
            report
                .timing_error
                .as_deref()
                .unwrap_or("(no error recorded)")
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "Accuracy: {}/{} fixtures passed",
        report.accuracy.passed(),
        report.accuracy.total()
    ));
    for fixture in &report.accuracy.fixtures {
        if !fixture.passed {
            lines.push(format!("  FAIL {}", fixture.name));
            for problem in &fixture.problems {
                lines.push(format!("    - {problem}"));
            }
        }
    }
    lines.push(String::new());
    lines.push(
        "Note: WARN rows are informational only (plan/codekb.md Phase 15 \"Initial service \
         targets\"); this binary never exits non-zero for a slow timing. Sandboxing beyond \
         the extractor CPU/memory/time rlimits (codekb-extract-cxx/codekb-extract-rust) -- \
         process namespaces, seccomp -- is Phase 15 future work, not measured here."
            .to_owned(),
    );
    lines.join("\n")
}

/// Writes `report` as pretty-printed JSON to `path`, creating its parent
/// directory if needed. Generic over both [`BenchReport`] (the `full` tier)
/// and [`MicroBenchReport`] (the `micro` tier) -- any always-serializable
/// report type this crate produces.
///
/// # Errors
///
/// Returns [`BenchError::Io`] if the parent directory or file cannot be
/// created/written, or [`BenchError::Json`] if `report` cannot be
/// serialized (not expected: every field is a plain, always-serializable
/// type).
pub fn write_json_report<T: Serialize>(report: &T, path: &Path) -> Result<(), BenchError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| BenchError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let text = serde_json::to_string_pretty(report).map_err(|source| BenchError::Json {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    std::fs::write(path, text).map_err(|source| BenchError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The `micro` tier's combined output: the raw [`MicroReport`] plus, when
/// `micro --check` compared it against a saved baseline, the resulting
/// [`Delta`]s (`None` for a plain `micro` or `micro --save-baseline` run
/// with no `--check`). This is exactly the shape `micro --out`'s JSON report
/// and [`render_micro_report`]'s text table both consume.
#[derive(Debug, Clone, Serialize)]
pub struct MicroBenchReport {
    pub metrics: MicroReport,
    pub deltas: Option<Vec<Delta>>,
}

/// Renders a [`MicroBenchReport`] as a plain-text table: metric, min,
/// median, and -- when `report.deltas` is `Some` (a `--check` run) -- the
/// percent change against the saved baseline and a regression verdict.
/// Also reports `store_ingest`'s derived facts-per-second figure.
#[must_use]
pub fn render_micro_report(report: &MicroBenchReport) -> String {
    let deltas_by_name: HashMap<&str, &Delta> = report
        .deltas
        .as_deref()
        .into_iter()
        .flatten()
        .map(|delta| (delta.name.as_str(), delta))
        .collect();

    let mut lines = Vec::new();
    lines.push("codekb-bench micro report".to_owned());
    lines.push("==========================".to_owned());
    lines.push(String::new());

    if report.deltas.is_some() {
        lines.push(format!(
            "{:<16}{:<14}{:<14}{:<12}{}",
            "metric", "min", "median", "vs base", "verdict"
        ));
    } else {
        lines.push(format!("{:<16}{:<14}{}", "metric", "min", "median"));
    }

    for op in &report.metrics.operations {
        let name = op.name;
        let min = format!("{:?}", op.timing.min);
        let median = format!("{:?}", op.timing.median);
        match deltas_by_name.get(op.name) {
            Some(delta) => {
                let pct = delta
                    .pct_change
                    .map_or_else(|| "n/a".to_owned(), |pct| format!("{pct:+.1}%"));
                let verdict = if delta.regressed { "REGRESSED" } else { "ok" };
                lines.push(format!("{name:<16}{min:<14}{median:<14}{pct:<12}{verdict}"));
            }
            None => lines.push(format!("{name:<16}{min:<14}{median}")),
        }
    }

    lines.push(String::new());
    match report.metrics.store_ingest_facts_per_sec {
        Some(rate) => lines.push(format!("store_ingest: {rate:.0} facts/sec")),
        None => lines.push("store_ingest: facts/sec unavailable (zero-duration median)".to_owned()),
    }

    if let Some(deltas) = &report.deltas {
        let regressed = deltas.iter().filter(|delta| delta.regressed).count();
        lines.push(String::new());
        lines.push(format!(
            "{regressed} of {} metrics regressed beyond tolerance.",
            deltas.len()
        ));
    }

    lines.join("\n")
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::*;
    use crate::accuracy::FixtureOutcome;
    use crate::timing::{TimedOperation, Timing};

    fn sample_report() -> BenchReport {
        BenchReport {
            timing: Some(TimingReport {
                fixtures_merged: 2,
                operations: vec![
                    TimedOperation {
                        name: "update",
                        timing: Timing {
                            min: Duration::from_millis(10),
                            median: Duration::from_millis(10),
                        },
                    },
                    TimedOperation {
                        name: "search-symbols",
                        timing: Timing {
                            min: Duration::from_millis(1),
                            median: Duration::from_millis(300),
                        },
                    },
                ],
            }),
            timing_error: None,
            accuracy: AccuracyReport {
                fixtures: vec![
                    FixtureOutcome {
                        name: "ok_fixture".to_owned(),
                        passed: true,
                        problems: Vec::new(),
                    },
                    FixtureOutcome {
                        name: "broken_fixture".to_owned(),
                        passed: false,
                        problems: vec!["missing symbol foo".to_owned()],
                    },
                ],
            },
        }
    }

    #[test]
    fn verdict_reflects_plan_targets() {
        assert_eq!(
            verdict_for("search-symbols", Duration::from_millis(100)),
            Verdict::Pass
        );
        assert_eq!(
            verdict_for("search-symbols", Duration::from_millis(300)),
            Verdict::Warn
        );
        assert_eq!(
            verdict_for("update", Duration::from_secs(1)),
            Verdict::NotApplicable
        );
    }

    #[test]
    fn render_report_includes_verdicts_and_failures() {
        let text = render_report(&sample_report());
        assert!(text.contains("update"));
        assert!(text.contains("n/a"));
        assert!(text.contains("WARN"));
        assert!(text.contains("Accuracy: 1/2 fixtures passed"));
        assert!(text.contains("FAIL broken_fixture"));
        assert!(text.contains("missing symbol foo"));
    }

    #[test]
    fn render_report_reports_a_failed_timing_bench_without_a_table() {
        let mut report = sample_report();
        report.timing = None;
        report.timing_error = Some("codekb update exited with status 1".to_owned());
        let text = render_report(&report);
        assert!(text.contains("Timing: FAILED"));
        assert!(text.contains("codekb update exited with status 1"));
        assert!(!text.contains("p95 target"));
    }

    #[test]
    fn write_json_report_round_trips() {
        let dir =
            std::env::temp_dir().join(format!("codekb-bench-report-test-{}", std::process::id()));
        if std::fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        let path = dir.join("bench-report.json");
        write_json_report(&sample_report(), &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["timing"]["fixtures_merged"], 2);
        assert_eq!(value["accuracy"]["fixtures"][1]["name"], "broken_fixture");
    }
}
