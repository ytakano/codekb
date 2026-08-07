//! `codekb-bench`: accuracy and performance evaluation binary.
//!
//! Usage: `cargo run -p codekb-bench --release [-- --out PATH]` (debug also
//! works, just slower). Requires the workspace to already be built
//! (`cargo build`, so the `codekb` binary exists) and
//! `codekb-clang-driver` to already be built (`tools/build-clang-driver.sh`,
//! or `$CODEKB_CLANG_DRIVER` pointed at one) -- this binary does not build
//! either for you.
//!
//! See [`codekb_bench`]'s crate docs for exactly what is measured and what
//! is explicitly out of scope.

use std::path::PathBuf;
use std::process::ExitCode;

use codekb_bench::{
    BenchReport, locate_codekb_binary, render_report, run_accuracy_bench, run_timing_bench,
    write_json_report,
};
use codekb_extract_cxx::{DriverConfig, locate_driver};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let out_path = parse_out_arg();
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

    Ok(())
}

/// Parses an optional `--out PATH` argument, defaulting to
/// `<repo_root>/target/bench-report.json` when absent.
fn parse_out_arg() -> Option<PathBuf> {
    let mut args = std::env::args();
    while let Some(arg) = args.next() {
        if arg == "--out" {
            return args.next().map(PathBuf::from);
        }
    }
    None
}
