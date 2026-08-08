//! Wall-clock timing bench: builds a merged C++ repo (see [`crate::merge`]),
//! runs `codekb init`/`codekb update` through the built `codekb` binary,
//! then times four representative `codekb query` subcommands.
//!
//! # Choosing symbols to query
//!
//! Several fixtures deliberately reuse common type names (`app::Widget`,
//! ...) across otherwise-unrelated translation units, so once every fixture
//! is merged into one repository, a *name*-based query can be ambiguous.
//! This module sidesteps that by resolving symbols through one
//! `search-symbols --json` call and one `callers --json` call, reading back
//! the numeric `norm_id`s those responses carry, and passing *those* ids to
//! every subsequent query -- the same numeric-id argument form
//! `codekb query`'s own CLI accepts alongside a name pattern (see
//! `codekb-cli/src/commands/query/mod.rs`'s module docs).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::error::BenchError;
use crate::merge::build_merged_cxx_repo;

/// Number of times each `codekb query` subcommand is repeated; [`Timing`]
/// reports the min and median of that sample.
const QUERY_SAMPLES: usize = 5;

/// Min/median wall-clock time over a small repeated sample of one
/// operation.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Timing {
    pub min: Duration,
    pub median: Duration,
}

/// One measured operation's name and [`Timing`].
#[derive(Debug, Clone, Serialize)]
pub struct TimedOperation {
    pub name: &'static str,
    pub timing: Timing,
}

/// Full timing-bench result.
#[derive(Debug, Clone, Serialize)]
pub struct TimingReport {
    /// How many fixtures were merged into the temp repository (see
    /// [`build_merged_cxx_repo`]).
    pub fixtures_merged: usize,
    /// One entry per measured operation, in the order they were run:
    /// `update`, then `search-symbols`, `callers`, `paths`, `impact`.
    pub operations: Vec<TimedOperation>,
}

/// The fixed context every step of the timing bench runs against: which
/// `codekb`/`codekb-clang-driver` binaries to use, and which repository
/// directory to run them in. Bundled to keep the per-step helper functions'
/// argument lists short.
struct BenchCtx<'a> {
    codekb_binary: &'a Path,
    clang_driver: &'a Path,
    work_dir: &'a Path,
}

/// Runs the full timing bench.
///
/// Merges every fixture under `fixtures_cxx_dir` into a temp repository
/// under `work_dir` (wiping `work_dir` first is the caller's
/// responsibility), configures it for C++-only indexing, runs `codekb
/// init` and a single, timed `codekb update` (with `$CODEKB_CLANG_DRIVER`
/// set to `clang_driver`), then times `search-symbols`/`callers`/`paths`/
/// `impact` [`QUERY_SAMPLES`] times each.
///
/// `update` is measured once, not resampled: a second `codekb update` on an
/// unchanged repository takes the incremental (Phase 11) path and would not
/// be a comparable "full extraction" sample.
///
/// # Errors
///
/// Returns [`BenchError::Io`]/[`BenchError::Json`] from
/// [`build_merged_cxx_repo`] or writing the repository's config,
/// [`BenchError::Spawn`]/[`BenchError::CommandFailed`] if `codekb_binary`
/// cannot be run or exits non-zero, and [`BenchError::ResponseShape`] if a
/// `--json` response does not have the expected shape.
pub fn run_timing_bench(
    codekb_binary: &Path,
    clang_driver: &Path,
    fixtures_cxx_dir: &Path,
    work_dir: &Path,
) -> Result<TimingReport, BenchError> {
    let ctx = BenchCtx {
        codekb_binary,
        clang_driver,
        work_dir,
    };

    let fixtures_merged = build_merged_cxx_repo(fixtures_cxx_dir, work_dir)?;
    run_codekb(&ctx, &["init", "--dir", &path_str(work_dir)])?;
    // `codekb init` refuses to run over an already-initialized repository,
    // so the C++-only config is written only after it creates
    // `.codekb/config.toml`, overwriting init's own default.
    write_config(work_dir)?;

    let mut operations = vec![run_and_time_update(&ctx)?];
    let (from_id, to_id) = discover_query_ids(&ctx)?;
    operations.extend(time_all_queries(&ctx, from_id, to_id)?);

    Ok(TimingReport {
        fixtures_merged,
        operations,
    })
}

/// Runs `codekb update` once, timed (see [`run_timing_bench`]'s doc comment
/// for why this is not resampled like the queries below).
fn run_and_time_update(ctx: &BenchCtx<'_>) -> Result<TimedOperation, BenchError> {
    let start = Instant::now();
    run_codekb(ctx, &["update", "--dir", &path_str(ctx.work_dir)])?;
    let elapsed = start.elapsed();
    Ok(TimedOperation {
        name: "update",
        timing: Timing {
            min: elapsed,
            median: elapsed,
        },
    })
}

/// Resolves the `(from, to)` pair of norm ids the four timed queries below
/// run against: `to` is the first `search-symbols "Widget::value"` result,
/// and `from` is that symbol's first recorded caller (falling back to `to`
/// itself -- a trivial from-to-self path -- if it has none; see this
/// module's doc comment for why name-based resolution isn't used directly).
fn discover_query_ids(ctx: &BenchCtx<'_>) -> Result<(u32, u32), BenchError> {
    let search_json = run_codekb_json(
        ctx,
        &[
            "query",
            "search-symbols",
            "Widget::value",
            "--json",
            "--dir",
            &path_str(ctx.work_dir),
        ],
    )?;
    let to_id = first_norm_id(&search_json, &["results", "0", "norm_id"]).ok_or_else(|| {
        BenchError::ResponseShape {
            command: "query search-symbols".to_owned(),
        }
    })?;

    let callers_json = run_codekb_json(
        ctx,
        &[
            "query",
            "callers",
            &to_id.to_string(),
            "--json",
            "--dir",
            &path_str(ctx.work_dir),
        ],
    )?;
    let from_id =
        first_norm_id(&callers_json, &["results", "0", "from", "norm_id"]).unwrap_or(to_id);

    Ok((from_id, to_id))
}

/// Times `search-symbols`/`callers`/`paths`/`impact`, in that order,
/// against the `(from_id, to_id)` pair [`discover_query_ids`] resolved.
fn time_all_queries(
    ctx: &BenchCtx<'_>,
    from_id: u32,
    to_id: u32,
) -> Result<Vec<TimedOperation>, BenchError> {
    let dir = path_str(ctx.work_dir);
    let from = from_id.to_string();
    let to = to_id.to_string();
    Ok(vec![
        time_query(
            ctx,
            "search-symbols",
            &["query", "search-symbols", "Widget", "--dir", &dir],
        )?,
        time_query(ctx, "callers", &["query", "callers", &to, "--dir", &dir])?,
        time_query(
            ctx,
            "paths",
            &[
                "query", "paths", "--from", &from, "--to", &to, "--dir", &dir,
            ],
        )?,
        time_query(
            ctx,
            "impact",
            &["query", "impact", "--changed", &to, "--dir", &dir],
        )?,
    ])
}

/// Writes a minimal `.codekb/config.toml` for the merged repository:
/// `compile_commands.json` at the repository root, Rust indexing disabled
/// (this bench is C++-only).
fn write_config(repo_dir: &Path) -> Result<(), BenchError> {
    let codekb_dir = repo_dir.join(".codekb");
    std::fs::create_dir_all(&codekb_dir).map_err(|source| BenchError::Io {
        path: codekb_dir.clone(),
        source,
    })?;
    let config_path = codekb_dir.join("config.toml");
    let text = "[config]\n\
                version = 1\n\
                \n\
                [cxx]\n\
                compile_commands = \"compile_commands.json\"\n\
                \n\
                [rust]\n\
                enabled = false\n";
    std::fs::write(&config_path, text).map_err(|source| BenchError::Io {
        path: config_path,
        source,
    })
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Runs `ctx.codekb_binary args...` with `$CODEKB_CLANG_DRIVER` set to
/// `ctx.clang_driver` and the current directory set to `ctx.work_dir`,
/// requiring a successful exit.
fn run_codekb(ctx: &BenchCtx<'_>, args: &[&str]) -> Result<Output, BenchError> {
    let command_label = || format!("{} {}", ctx.codekb_binary.display(), args.join(" "));
    let output = Command::new(ctx.codekb_binary)
        .args(args)
        .current_dir(ctx.work_dir)
        .env(codekb_extract_cxx::DRIVER_ENV_VAR, ctx.clang_driver)
        .output()
        .map_err(|source| BenchError::Spawn {
            command: command_label(),
            source,
        })?;
    if !output.status.success() {
        return Err(BenchError::CommandFailed {
            command: command_label(),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(output)
}

/// Like [`run_codekb`], but parses stdout as JSON (for a `--json` query).
fn run_codekb_json(ctx: &BenchCtx<'_>, args: &[&str]) -> Result<Value, BenchError> {
    let output = run_codekb(ctx, args)?;
    serde_json::from_slice(&output.stdout).map_err(|source| BenchError::Json {
        path: PathBuf::from(format!("<stdout of `{}`>", args.join(" "))),
        source: Box::new(source),
    })
}

/// Runs `ctx.codekb_binary args...` [`QUERY_SAMPLES`] times, returning the
/// min/median wall-clock time as a [`TimedOperation`] named `name`.
fn time_query(
    ctx: &BenchCtx<'_>,
    name: &'static str,
    args: &[&str],
) -> Result<TimedOperation, BenchError> {
    let mut durations = Vec::with_capacity(QUERY_SAMPLES);
    for _ in 0..QUERY_SAMPLES {
        let start = Instant::now();
        run_codekb(ctx, args)?;
        durations.push(start.elapsed());
    }
    Ok(TimedOperation {
        name,
        timing: min_and_median(durations)?,
    })
}

/// The minimum and median of `durations` (which is sorted in place).
///
/// `pub(crate)`: also used by [`crate::micro`]'s metric suite, which times
/// its own, differently-sized iteration samples the same way.
///
/// # Errors
///
/// Returns [`BenchError::Internal`] if `durations` is empty -- every caller
/// in this module passes a fixed, non-empty [`QUERY_SAMPLES`]-length
/// sample, so this documents a defensive check rather than a case expected
/// to occur.
pub(crate) fn min_and_median(mut durations: Vec<Duration>) -> Result<Timing, BenchError> {
    let min = durations
        .iter()
        .min()
        .copied()
        .ok_or_else(|| BenchError::Internal("no timing samples were collected".to_owned()))?;
    durations.sort_unstable();
    let mid = durations.len().checked_div(2).ok_or_else(|| {
        BenchError::Internal("division overflow computing a median index".to_owned())
    })?;
    let median = durations.get(mid).copied().ok_or_else(|| {
        BenchError::Internal("median index fell outside the sample vector".to_owned())
    })?;
    Ok(Timing { min, median })
}

/// Navigates `value` through `path` (object keys, or array indices spelled
/// as decimal strings), returning the final value's `norm_id` as a `u32`.
fn first_norm_id(value: &Value, path: &[&str]) -> Option<u32> {
    let mut current = value;
    for segment in path {
        current = match segment.parse::<usize>() {
            Ok(index) => current.get(index)?,
            Err(_) => current.get(*segment)?,
        };
    }
    current.as_u64().and_then(|id| u32::try_from(id).ok())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    #[test]
    fn min_and_median_of_five_samples() {
        let durations = vec![
            Duration::from_millis(5),
            Duration::from_millis(1),
            Duration::from_millis(3),
            Duration::from_millis(4),
            Duration::from_millis(2),
        ];
        let timing = min_and_median(durations).unwrap();
        assert_eq!(timing.min, Duration::from_millis(1));
        assert_eq!(timing.median, Duration::from_millis(3));
    }

    #[test]
    fn first_norm_id_navigates_nested_objects_and_arrays() {
        let value: Value = serde_json::json!({
            "results": [
                { "from": { "norm_id": 7 }, "to": { "norm_id": 9 } }
            ]
        });
        assert_eq!(
            first_norm_id(&value, &["results", "0", "from", "norm_id"]),
            Some(7)
        );
        assert_eq!(first_norm_id(&value, &["results", "0", "norm_id"]), None);
        assert_eq!(first_norm_id(&value, &["results", "9", "norm_id"]), None);
    }
}
