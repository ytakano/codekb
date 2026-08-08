//! [`BaselineFile`]: a machine-local record of the micro tier's per-metric
//! median wall-clock time, and [`compare`]: a pure comparison of a fresh
//! [`crate::micro`] run against a saved baseline.
//!
//! `target/bench-baseline.json` (the default path `--save-baseline`/
//! `--check` read and write) is machine-local and deliberately **never
//! committed**: absolute wall-clock numbers are only meaningful compared
//! against a previous run on the same machine, under the same load. Commit
//! nothing under `target/`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::BenchError;

/// The current on-disk schema version of [`BaselineFile`].
pub const BASELINE_SCHEMA: u32 = 1;

/// A saved micro-bench baseline: every metric's median wall-clock time, in
/// whole microseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFile {
    pub schema: u32,
    pub metrics: BTreeMap<String, u64>,
}

impl BaselineFile {
    /// Builds a baseline from a fresh set of median-microsecond metrics,
    /// stamped with the current [`BASELINE_SCHEMA`].
    #[must_use]
    pub fn new(metrics: BTreeMap<String, u64>) -> Self {
        Self {
            schema: BASELINE_SCHEMA,
            metrics,
        }
    }

    /// Loads a baseline from `path`.
    ///
    /// # Errors
    ///
    /// Returns [`BenchError::BaselineIo`] if `path` cannot be read, and
    /// [`BenchError::BaselineJson`] if its contents are not valid
    /// [`BaselineFile`] JSON.
    pub fn load(path: &Path) -> Result<Self, BenchError> {
        let text = std::fs::read_to_string(path).map_err(|source| BenchError::BaselineIo {
            path: path.to_path_buf(),
            source,
        })?;
        serde_json::from_str(&text).map_err(|source| BenchError::BaselineJson {
            path: path.to_path_buf(),
            source: Box::new(source),
        })
    }

    /// Writes this baseline to `path`, creating its parent directory if
    /// needed.
    ///
    /// # Errors
    ///
    /// Returns [`BenchError::BaselineIo`] if the parent directory or file
    /// cannot be created/written, and [`BenchError::BaselineJson`] if this
    /// baseline cannot be serialized (not expected: every field is a plain,
    /// always-serializable type).
    pub fn save(&self, path: &Path) -> Result<(), BenchError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| BenchError::BaselineIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let text =
            serde_json::to_string_pretty(self).map_err(|source| BenchError::BaselineJson {
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        std::fs::write(path, text).map_err(|source| BenchError::BaselineIo {
            path: path.to_path_buf(),
            source,
        })
    }
}

/// One metric's comparison against a saved baseline (see [`compare`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Delta {
    pub name: String,
    /// `None` when `name` has no entry in the baseline (a new metric).
    pub baseline_us: Option<u64>,
    /// `None` when `name` has no entry in the current run (a metric the
    /// baseline recorded but this run did not produce).
    pub current_us: Option<u64>,
    /// `(current - baseline) / baseline * 100`. `None` whenever a percent
    /// change isn't meaningful: either side is missing, or the baseline is
    /// `0` microseconds (no comparable signal to divide by).
    pub pct_change: Option<f64>,
    /// `true` iff `pct_change` exceeds `tolerance_pct`. Always `false` when
    /// `pct_change` is `None` -- [`compare`] never fails a check on a metric
    /// it cannot actually compare.
    pub regressed: bool,
}

/// Compares `current` metrics (name -> median microseconds) against
/// `baseline`, flagging [`Delta::regressed`] whenever a metric's percent
/// increase over its baseline strictly exceeds `tolerance_pct`.
///
/// A metric present only in `current` (new) or only in `baseline` (removed
/// or renamed) is still reported, with `regressed: false`: [`compare`] is
/// informational about the metric set itself and only ever fails a check on
/// a metric both runs actually measured. Results are sorted by `name` for
/// deterministic output.
#[must_use]
pub fn compare(
    current: &BTreeMap<String, u64>,
    baseline: &BaselineFile,
    tolerance_pct: f64,
) -> Vec<Delta> {
    let mut deltas = Vec::with_capacity(current.len().max(baseline.metrics.len()));

    for (name, &current_us) in current {
        let delta = match baseline.metrics.get(name) {
            Some(&baseline_us) if baseline_us > 0 => {
                let pct_change = percent_change(baseline_us, current_us);
                Delta {
                    name: name.clone(),
                    baseline_us: Some(baseline_us),
                    current_us: Some(current_us),
                    pct_change: Some(pct_change),
                    regressed: pct_change > tolerance_pct,
                }
            }
            Some(&baseline_us) => Delta {
                name: name.clone(),
                baseline_us: Some(baseline_us),
                current_us: Some(current_us),
                pct_change: None,
                regressed: false,
            },
            None => Delta {
                name: name.clone(),
                baseline_us: None,
                current_us: Some(current_us),
                pct_change: None,
                regressed: false,
            },
        };
        deltas.push(delta);
    }

    for (name, &baseline_us) in &baseline.metrics {
        if !current.contains_key(name) {
            deltas.push(Delta {
                name: name.clone(),
                baseline_us: Some(baseline_us),
                current_us: None,
                pct_change: None,
                regressed: false,
            });
        }
    }

    deltas.sort_by(|a, b| a.name.cmp(&b.name));
    deltas
}

/// `(current_us - baseline_us) / baseline_us * 100`, as `f64`.
///
/// Only called with `baseline_us > 0` (see [`compare`]), so this never
/// divides by zero.
fn percent_change(baseline_us: u64, current_us: u64) -> f64 {
    // Microsecond timing values in this crate are always far below f64's
    // 2^53 exact-integer range, so this conversion never loses precision in
    // practice; `as` is used because there is no lossless `From<u64> for
    // f64` (unlike `f64::from::<u32>`, which `codekb-validate`'s `ratio`
    // helper uses for the same reason at a smaller integer width).
    #[expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        reason = "microsecond timings are far below f64's 2^53 exact-integer range"
    )]
    let (baseline_f, current_f) = (baseline_us as f64, current_us as f64);
    (current_f - baseline_f) / baseline_f * 100.0
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::*;

    fn baseline(pairs: &[(&str, u64)]) -> BaselineFile {
        BaselineFile::new(
            pairs
                .iter()
                .map(|&(name, us)| (name.to_owned(), us))
                .collect(),
        )
    }

    fn current(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
        pairs
            .iter()
            .map(|&(name, us)| (name.to_owned(), us))
            .collect()
    }

    fn find<'a>(deltas: &'a [Delta], name: &str) -> &'a Delta {
        deltas
            .iter()
            .find(|delta| delta.name == name)
            .unwrap_or_else(|| panic!("no delta for {name}"))
    }

    #[test]
    fn identical_metric_has_zero_percent_change_and_is_not_regressed() {
        let base = baseline(&[("store_ingest", 1000)]);
        let cur = current(&[("store_ingest", 1000)]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "store_ingest");
        assert_eq!(delta.pct_change, Some(0.0));
        assert!(!delta.regressed);
    }

    #[test]
    fn improvement_is_a_negative_percent_change_and_never_regressed() {
        let base = baseline(&[("query_open", 1000)]);
        let cur = current(&[("query_open", 500)]);
        let deltas = compare(&cur, &base, 0.0);
        let delta = find(&deltas, "query_open");
        assert_eq!(delta.pct_change, Some(-50.0));
        assert!(!delta.regressed);
    }

    #[test]
    fn exactly_at_tolerance_is_not_regressed() {
        // +30% on a 1000us baseline is 1300us; tolerance 30% is the
        // documented default, so this must sit exactly on the boundary.
        let base = baseline(&[("graph_load", 1000)]);
        let cur = current(&[("graph_load", 1300)]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "graph_load");
        assert_eq!(delta.pct_change, Some(30.0));
        assert!(!delta.regressed, "exactly at tolerance must not regress");
    }

    #[test]
    fn just_above_tolerance_is_regressed() {
        let base = baseline(&[("graph_load", 1000)]);
        let cur = current(&[("graph_load", 1301)]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "graph_load");
        assert!(delta.regressed);
    }

    #[test]
    fn new_metric_has_no_baseline_and_is_never_regressed() {
        let base = baseline(&[]);
        let cur = current(&[("logic_effects", 42)]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "logic_effects");
        assert_eq!(delta.baseline_us, None);
        assert_eq!(delta.pct_change, None);
        assert!(!delta.regressed);
    }

    #[test]
    fn missing_metric_has_no_current_and_is_never_regressed() {
        let base = baseline(&[("retired_metric", 42)]);
        let cur = current(&[]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "retired_metric");
        assert_eq!(delta.current_us, None);
        assert_eq!(delta.pct_change, None);
        assert!(!delta.regressed);
    }

    #[test]
    fn zero_baseline_has_no_meaningful_percent_change() {
        let base = baseline(&[("degenerate", 0)]);
        let cur = current(&[("degenerate", 5)]);
        let deltas = compare(&cur, &base, 30.0);
        let delta = find(&deltas, "degenerate");
        assert_eq!(delta.pct_change, None);
        assert!(!delta.regressed);
    }

    #[test]
    fn compare_output_is_sorted_by_name() {
        let base = baseline(&[("b", 1), ("a", 1)]);
        let cur = current(&[("b", 1), ("a", 1)]);
        let deltas = compare(&cur, &base, 30.0);
        let names: Vec<&str> = deltas.iter().map(|delta| delta.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn baseline_round_trips_through_json() {
        let path = std::env::temp_dir().join(format!(
            "codekb-bench-baseline-test-{}.json",
            std::process::id()
        ));
        if std::fs::remove_file(&path).is_err() {
            // first run: nothing to clean up
        }
        let saved = baseline(&[("store_ingest", 1234)]);
        saved.save(&path).unwrap();
        let loaded = BaselineFile::load(&path).unwrap();
        assert_eq!(saved, loaded);
    }
}
