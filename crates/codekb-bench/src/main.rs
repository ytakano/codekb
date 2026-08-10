//! `codekb-bench`: accuracy and performance evaluation binary.
//!
//! Two modes, selected by the first positional argument:
//!
//! * `full` (also the default when no mode is given, for backward
//!   compatibility): `cargo run -p codekb-bench --release [-- --out PATH]`.
//!   Drives real `codekb`/`codekb-clang-driver` subprocesses over the C++
//!   fixture matrix. Requires the workspace to already be built (`cargo
//!   build`, so the `codekb` binary exists) and `codekb-clang-driver` to
//!   already be built (`tools/build-clang-driver.sh`, or
//!   `$CODEKB_CLANG_DRIVER` pointed at one) -- this binary does not build
//!   either for you.
//! * `micro`: `cargo run -p codekb-bench --release -- micro [FLAGS]`. Calls
//!   `codekb-store`/`codekb-normalize`/.../`codekb-query` directly against
//!   deterministic synthetic corpora (see [`codekb_bench::run_micro_bench`]).
//!   Flags:
//!     * `--save-baseline` -- saves this run's per-metric median times to
//!       `target/bench-baseline.json` (machine-local; never committed).
//!     * `--check` -- compares this run against that saved baseline and
//!       exits `1` if any metric regressed beyond `--tolerance`.
//!     * `--tolerance PERCENT` -- regression tolerance for `--check`
//!       (default `30`).
//!     * `--out PATH` -- JSON report path (default
//!       `target/bench-report-micro.json`).
//! * `eval`: `cargo run -p codekb-bench --release -- eval --repo PATH
//!   [FLAGS]`. Differential-testing harness (plan/codekb.md Remaining-work
//!   #1): compares `codekb`'s `find_callers` against rust-analyzer's own
//!   call-hierarchy answers over `--repo`'s already-indexed active snapshot
//!   (see [`codekb_bench::run_eval`]). Flags:
//!     * `--sample N` -- number of targets to sample (default `50`).
//!     * `--seed N` -- sample seed; same seed always yields the same
//!       sample (default `0`).
//!     * `--worker PATH` -- `codekb-ra-worker` binary to use (default: the
//!       same lookup `codekb-cli` uses, `$CODEKB_RA_WORKER` then a sibling
//!       binary).
//!     * `--labels PATH` -- runs the manually-labeled-sample check
//!       (plan/codekb.md Remaining-work #1's second half) against the TOML
//!       file at `PATH` instead of (or, if `--sample` is also given,
//!       alongside) the differential oracle-based run --
//!       [`codekb_bench::run_labeled_eval`]'s doc comment has the exact file
//!       format.
//!     * `--check` -- applies this module's precision/recall/coverage
//!       thresholds to whichever mode(s) ran and exits `1` if any is below
//!       its gate (informational only, exit `0`, when omitted).
//!     * `--out PATH` -- JSON report path (default
//!       `target/bench-report-eval.json`).
//!
//!   Never wired into any default test path: it needs a built worker and
//!   an indexed repository, exactly like `full` needs a built clang driver.
//!
//! See [`codekb_bench`]'s crate docs for exactly what each tier measures and
//! what is explicitly out of scope.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use codekb_bench::{
    BaselineFile, BenchReport, EvalRunReport, MicroBenchReport, compare, differential_gates,
    label_gates, locate_codekb_binary, render_eval_report, render_gate_table, render_label_report,
    render_micro_report, render_report, run_accuracy_bench, run_eval, run_labeled_eval,
    run_micro_bench, run_timing_bench, write_json_report,
};
use codekb_extract_cxx::{DriverConfig, locate_driver};

/// Default regression tolerance for `micro --check`, as a percent.
const DEFAULT_TOLERANCE_PCT: f64 = 30.0;

/// Default number of targets `eval` samples when `--sample` is not given.
const DEFAULT_EVAL_SAMPLE: usize = 50;

/// Which mode `main`'s first positional argument selected.
enum Mode {
    Full,
    Micro,
    Eval,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mode_args, mode): (&[String], Mode) = match args.first().map(String::as_str) {
        Some("micro") => (args.get(1..).unwrap_or_default(), Mode::Micro),
        Some("eval") => (args.get(1..).unwrap_or_default(), Mode::Eval),
        Some("full") => (args.get(1..).unwrap_or_default(), Mode::Full),
        _ => (args.as_slice(), Mode::Full),
    };

    let result = match mode {
        Mode::Micro => run_micro(mode_args),
        Mode::Eval => run_eval_cli(mode_args),
        Mode::Full => run_full(mode_args),
    };

    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_full(args: &[String]) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let out_path = parse_out_arg(args)?;
    let repo_root = codekb_fixtures::repo_root();
    let fixtures_cxx_dir = repo_root.join("fixtures").join("cxx");

    let codekb_binary = locate_codekb_binary(Some(&repo_root))
        .ok_or(codekb_bench::BenchError::CodekbBinaryNotFound)?;
    let clang_driver =
        locate_driver(Some(&repo_root)).ok_or(codekb_bench::BenchError::ClangDriverNotFound)?;

    let work_dir = std::env::temp_dir().join(format!("codekb-bench-work-{}", std::process::id()));
    if std::fs::remove_dir_all(&work_dir).is_err() {
        // first run: nothing to clean up
    }

    println!("Running timing bench (this spawns the real codekb binary)...");
    // A timing-bench failure (the real `codekb`/`codekb-clang-driver`
    // subprocess pipeline over every merged fixture) is reported, not
    // fatal: it must not prevent the accuracy bench -- which never depends
    // on it -- from still running and being reported. See
    // `BenchReport::timing`'s doc comment.
    let (timing, timing_error) =
        match run_timing_bench(&codekb_binary, &clang_driver, &fixtures_cxx_dir, &work_dir) {
            Ok(timing) => (Some(timing), None),
            Err(err) => {
                eprintln!("warning: timing bench failed: {err}");
                (None, Some(err.to_string()))
            }
        };

    println!("Running accuracy bench (this spawns codekb-clang-driver directly)...");
    let driver_config = DriverConfig::new(clang_driver);
    let accuracy = run_accuracy_bench(&repo_root, &driver_config)?;

    let report = BenchReport {
        timing,
        timing_error,
        accuracy,
    };
    println!();
    println!("{}", render_report(&report));

    let out_path = out_path.unwrap_or_else(|| repo_root.join("target").join("bench-report.json"));
    write_json_report(&report, &out_path)?;
    println!();
    println!("JSON report written to {}", out_path.display());

    Ok(ExitCode::SUCCESS)
}

/// Parses an optional `--out PATH` argument, defaulting to
/// `<repo_root>/target/bench-report.json` when absent.
fn parse_out_arg(args: &[String]) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--out" {
            let value = iter.next().ok_or("--out requires a PATH argument")?;
            return Ok(Some(PathBuf::from(value)));
        }
    }
    Ok(None)
}

/// Parsed `micro` subcommand flags (see this module's doc comment).
struct MicroArgs {
    save_baseline: bool,
    check: bool,
    tolerance_pct: f64,
    out: Option<PathBuf>,
}

fn parse_micro_args(args: &[String]) -> Result<MicroArgs, Box<dyn std::error::Error>> {
    let mut save_baseline = false;
    let mut check = false;
    let mut tolerance_pct = DEFAULT_TOLERANCE_PCT;
    let mut out = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--save-baseline" => save_baseline = true,
            "--check" => check = true,
            "--tolerance" => {
                let value = iter
                    .next()
                    .ok_or("--tolerance requires a PERCENT argument")?;
                tolerance_pct = value.parse()?;
            }
            "--out" => {
                let value = iter.next().ok_or("--out requires a PATH argument")?;
                out = Some(PathBuf::from(value));
            }
            other => return Err(format!("unrecognized `micro` argument: {other}").into()),
        }
    }

    Ok(MicroArgs {
        save_baseline,
        check,
        tolerance_pct,
        out,
    })
}

fn run_micro(args: &[String]) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let parsed = parse_micro_args(args)?;
    let repo_root = codekb_fixtures::repo_root();
    let baseline_path = repo_root.join("target").join("bench-baseline.json");
    let out_path = parsed
        .out
        .unwrap_or_else(|| repo_root.join("target").join("bench-report-micro.json"));

    println!("Running micro bench...");
    let start = Instant::now();
    let metrics = run_micro_bench()?;
    println!("micro bench finished in {:?}", start.elapsed());

    let current = metrics.median_micros()?;

    let deltas = if parsed.check {
        let baseline = BaselineFile::load(&baseline_path)?;
        Some(compare(&current, &baseline, parsed.tolerance_pct))
    } else {
        None
    };

    if parsed.save_baseline {
        BaselineFile::new(current).save(&baseline_path)?;
        println!("Baseline saved to {}", baseline_path.display());
    }

    let any_regressed = deltas
        .as_ref()
        .is_some_and(|deltas| deltas.iter().any(|delta| delta.regressed));

    let combined = MicroBenchReport { metrics, deltas };
    println!();
    println!("{}", render_micro_report(&combined));

    write_json_report(&combined, &out_path)?;
    println!();
    println!("JSON report written to {}", out_path.display());

    Ok(if any_regressed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Parsed `eval` subcommand flags (see this module's doc comment).
struct EvalArgs {
    repo: PathBuf,
    /// `None` when `--sample` was not given, distinct from "given as the
    /// default count" -- `run_eval_cli` uses this to decide whether the
    /// differential run happens at all when `--labels` is also given (see
    /// this module's doc comment: `--labels` alone replaces the
    /// differential run; `--labels` plus `--sample` runs both).
    sample: Option<usize>,
    seed: u64,
    worker: Option<PathBuf>,
    labels: Option<PathBuf>,
    check: bool,
    out: Option<PathBuf>,
}

fn parse_eval_args(args: &[String]) -> Result<EvalArgs, Box<dyn std::error::Error>> {
    let mut repo = None;
    let mut sample = None;
    let mut seed = 0u64;
    let mut worker = None;
    let mut labels = None;
    let mut check = false;
    let mut out = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--repo" => {
                let value = iter.next().ok_or("--repo requires a PATH argument")?;
                repo = Some(PathBuf::from(value));
            }
            "--sample" => {
                let value = iter.next().ok_or("--sample requires a COUNT argument")?;
                sample = Some(value.parse()?);
            }
            "--seed" => {
                let value = iter.next().ok_or("--seed requires a NUMBER argument")?;
                seed = value.parse()?;
            }
            "--worker" => {
                let value = iter.next().ok_or("--worker requires a PATH argument")?;
                worker = Some(PathBuf::from(value));
            }
            "--labels" => {
                let value = iter.next().ok_or("--labels requires a PATH argument")?;
                labels = Some(PathBuf::from(value));
            }
            "--check" => check = true,
            "--out" => {
                let value = iter.next().ok_or("--out requires a PATH argument")?;
                out = Some(PathBuf::from(value));
            }
            other => return Err(format!("unrecognized `eval` argument: {other}").into()),
        }
    }

    Ok(EvalArgs {
        repo: repo.ok_or("`eval` requires --repo PATH")?,
        sample,
        seed,
        worker,
        labels,
        check,
        out,
    })
}

fn run_eval_cli(args: &[String]) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let parsed = parse_eval_args(args)?;
    let repo_root = codekb_fixtures::repo_root();
    let out_path = parsed
        .out
        .unwrap_or_else(|| repo_root.join("target").join("bench-report-eval.json"));

    // `--labels` alone replaces the differential sampling run; `--labels`
    // together with an explicit `--sample` runs both (see `EvalArgs::sample`'s
    // doc comment for why this is `Option`, not the resolved default count).
    let run_differential = parsed.labels.is_none() || parsed.sample.is_some();

    let start = Instant::now();

    let differential = if run_differential {
        let sample = parsed.sample.unwrap_or(DEFAULT_EVAL_SAMPLE);
        println!(
            "Running differential eval (sample {}, seed {}) against {}...",
            sample,
            parsed.seed,
            parsed.repo.display()
        );
        Some(run_eval(
            &parsed.repo,
            sample,
            parsed.seed,
            parsed.worker.as_deref(),
        )?)
    } else {
        None
    };

    let labeled = if let Some(labels_path) = &parsed.labels {
        println!(
            "Running labeled eval against {} using {}...",
            parsed.repo.display(),
            labels_path.display()
        );
        Some(run_labeled_eval(&parsed.repo, labels_path)?)
    } else {
        None
    };

    println!("eval finished in {:?}", start.elapsed());
    println!();

    if let Some(report) = differential.as_ref() {
        println!("{}", render_eval_report(report));
        println!();
    }
    if let Some(report) = labeled.as_ref() {
        println!("{}", render_label_report(report));
        println!();
    }

    let mut all_gates_passed = true;
    if parsed.check {
        if let Some(report) = differential.as_ref() {
            let gates = differential_gates(&report.metrics);
            all_gates_passed &= gates.iter().all(|gate| gate.passed);
            println!("{}", render_gate_table("differential", &gates));
            println!();
        }
        if let Some(report) = labeled.as_ref() {
            let gates = label_gates(&report.metrics);
            all_gates_passed &= gates.iter().all(|gate| gate.passed);
            println!("{}", render_gate_table("labeled", &gates));
            println!();
        }
    }

    let combined = EvalRunReport {
        differential,
        labeled,
    };
    write_json_report(&combined, &out_path)?;
    println!("JSON report written to {}", out_path.display());

    Ok(if parsed.check && !all_gates_passed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
