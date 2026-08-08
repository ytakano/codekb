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
//!
//! See [`codekb_bench`]'s crate docs for exactly what each tier measures and
//! what is explicitly out of scope.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use codekb_bench::{
    BaselineFile, BenchReport, MicroBenchReport, compare, locate_codekb_binary,
    render_micro_report, render_report, run_accuracy_bench, run_micro_bench, run_timing_bench,
    write_json_report,
};
use codekb_extract_cxx::{DriverConfig, locate_driver};

/// Default regression tolerance for `micro --check`, as a percent.
const DEFAULT_TOLERANCE_PCT: f64 = 30.0;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mode_args, run_micro_mode): (&[String], bool) = match args.first().map(String::as_str) {
        Some("micro") => (args.get(1..).unwrap_or_default(), true),
        Some("full") => (args.get(1..).unwrap_or_default(), false),
        _ => (args.as_slice(), false),
    };

    let result = if run_micro_mode {
        run_micro(mode_args)
    } else {
        run_full(mode_args)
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
