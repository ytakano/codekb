//! Command-line arguments for `codekb-ra-worker`.

use std::path::PathBuf;

use clap::Parser;

/// rust-analyzer HIR and semantic extraction worker (plan/codekb.md
/// Phase 4; Remaining-work #12's `--batch` mode).
///
/// Loads one Cargo package/target as a rust-analyzer crate instance and
/// streams its semantic facts over stdout using the `codekb-schema`
/// extractor wire protocol -- or, with `--batch`, loads a workspace once
/// and streams one such session per named crate instance, consecutively.
///
/// A standalone `--print-extractor-version` flag (plan/codekb.md's live
/// extractor-version staleness fix: prints [`crate::emit::EXTRACTOR_VERSION`]
/// and exits, mirroring `codekb-clang-driver --print-extractor-version`) is
/// deliberately NOT a field of this struct: `main`'s own raw `argv` scan
/// (before [`Args::parse`] ever runs) handles it instead, so a bare
/// `codekb-ra-worker --print-extractor-version` invocation needs none of
/// this struct's otherwise-required fields (`--workspace-root`,
/// `--build-context`/`--package`/`--target` unless `--batch`/`--oracle`).
#[derive(Debug, Parser)]
#[command(name = "codekb-ra-worker")]
pub struct Args {
    /// Root directory of the Cargo workspace (or standalone package) to
    /// load.
    #[arg(long)]
    pub workspace_root: PathBuf,

    /// The `BuildContextId` this invocation's facts are recorded under.
    /// Opaque to this worker: it is echoed back verbatim on every emitted
    /// fact and the protocol header. Required unless `--batch`/`--oracle` is
    /// given (where each entry carries its own, or -- for `--oracle` --
    /// there are no facts at all); mutually exclusive with both.
    #[arg(long, required_unless_present_any = ["batch", "oracle"])]
    pub build_context: Option<u32>,

    /// Cargo package name (as it appears in that package's `Cargo.toml`)
    /// to extract. Required unless `--batch`/`--oracle` is given; mutually
    /// exclusive with both.
    #[arg(long, required_unless_present_any = ["batch", "oracle"])]
    pub package: Option<String>,

    /// Which target of `--package` to extract: `lib`, `bin:NAME`, or
    /// `proc-macro`. Required unless `--batch`/`--oracle` is given; mutually
    /// exclusive with both.
    #[arg(long, value_parser = parse_target, required_unless_present_any = ["batch", "oracle"])]
    pub target: Option<TargetSelector>,

    /// Extract many crate instances from ONE rust-analyzer workspace load
    /// (plan/codekb.md Remaining-work #12: "one process per (workspace,
    /// spec) emitting consecutive protocol sessions from a single
    /// rust-analyzer load"): a JSON-Lines file, one entry per crate,
    /// `{"build_context": u32, "package": "name", "target":
    /// "lib"|"bin:NAME"|"proc-macro"}`. Each entry produces one complete
    /// protocol session (header/facts/done) on stdout, in file order.
    /// Mutually exclusive with `--package`/`--target`/`--build-context`.
    /// A per-entry failure (an unknown package/target, or an extraction
    /// error) is reported as that entry's own failed session
    /// (`Done.failed = true`, with a diagnostic naming the problem)
    /// rather than aborting the rest of the batch; only a failure to load
    /// the workspace itself (shared by every entry) fails the whole
    /// invocation.
    #[arg(long, conflicts_with_all = ["package", "target", "build_context"])]
    pub batch: Option<PathBuf>,

    /// Runs the differential-testing oracle mode (plan/codekb.md
    /// Remaining-work #1, `codekb-bench eval`'s reference side): loads the
    /// requested workspace exactly once -- the same
    /// `workspace::load_workspace` a `--batch` group uses -- and answers a
    /// stream of call-hierarchy requests read from this JSON-Lines file,
    /// writing one JSON-Lines response per request to stdout. See
    /// `oracle`'s module doc comment for the wire format. Mutually
    /// exclusive with `--package`/`--target`/`--build-context`/`--batch`.
    #[arg(long, conflicts_with_all = ["package", "target", "build_context", "batch"])]
    pub oracle: Option<PathBuf>,

    /// Run Cargo build scripts and enable proc-macro expansion for this
    /// invocation. Off by default because both execute arbitrary code from
    /// the repository (plan/codekb.md Phase 4 "Build-script and
    /// proc-macro execution policy"); when off, facts that depend on macro
    /// expansion or build-script output are simply not producible by this
    /// worker in this run (they degrade to `Unresolved` further down the
    /// pipeline, once resolution lands) rather than silently guessed at.
    #[arg(long)]
    pub run_build_scripts: bool,

    /// Cargo features to activate for this crate instance (`--features a
    /// --features b`, or `--features a,b`; both compose).
    #[arg(long, value_delimiter = ',')]
    pub features: Vec<String>,

    /// Do not activate this crate's `default` feature.
    #[arg(long)]
    pub no_default_features: bool,

    /// Cargo target triple to load this crate instance for. Omitted means
    /// "the host triple, resolved by rust-analyzer the same way it always
    /// has" -- passing the host triple here explicitly is NOT equivalent
    /// (see `workspace::load`'s doc comment), so leave this `None` unless
    /// the caller actually wants cross-target loading.
    #[arg(long)]
    pub target_triple: Option<String>,

    /// Cargo package selection to defeat whole-workspace feature
    /// unification for (`--select a --select b`, or `--select a,b`; both
    /// compose), mirroring `cargo build -p`'s selected-package semantics
    /// (plan/codekb.md Remaining-work #11). Empty (the default) leaves
    /// cargo's ordinary whole-workspace unification in effect, unchanged
    /// from a worker invocation with no `--select` at all. See
    /// `resolve::compute_overrides`'s module doc comment for the mechanism.
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,
}

/// Which Cargo target of `--package` to load, mirroring
/// `codekb-extract-rust::RustTarget`'s CLI encoding exactly. Kept as an
/// independent type (rather than a shared dependency between the two
/// crates) because each side already owns its own process boundary
/// (argument list here, typed config there); the only contract between
/// them is this string syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelector {
    /// The package's `lib` target.
    Lib,
    /// A `[[bin]]` target, named as it appears in `Cargo.toml`.
    Bin(String),
    /// The package's proc-macro `lib` target.
    ProcMacro,
}

/// Parses `--target`'s value: `lib`, `bin:NAME`, or `proc-macro`.
///
/// Also reused by `batch::parse_batch_file` to parse each JSON-Lines
/// entry's `target` field, which uses this exact same string syntax.
///
/// # Errors
///
/// Returns a human-readable message (clap renders it as a usage error) if
/// `value` matches none of these forms.
pub(crate) fn parse_target(value: &str) -> Result<TargetSelector, String> {
    match value {
        "lib" => Ok(TargetSelector::Lib),
        "proc-macro" => Ok(TargetSelector::ProcMacro),
        other => other.strip_prefix("bin:").map_or_else(
            || {
                Err(format!(
                    "invalid --target {value:?}: expected `lib`, `bin:NAME`, or `proc-macro`"
                ))
            },
            |name| Ok(TargetSelector::Bin(name.to_owned())),
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{TargetSelector, parse_target};

    #[test]
    fn parses_lib_and_proc_macro() {
        assert_eq!(parse_target("lib"), Ok(TargetSelector::Lib));
        assert_eq!(parse_target("proc-macro"), Ok(TargetSelector::ProcMacro));
    }

    #[test]
    fn parses_bin_with_name() {
        assert_eq!(
            parse_target("bin:codekb"),
            Ok(TargetSelector::Bin("codekb".to_owned()))
        );
    }

    #[test]
    fn rejects_unknown_forms() {
        assert!(parse_target("").is_err());
        assert!(parse_target("bin").is_err());
        assert!(parse_target("dylib").is_err());
    }
}
