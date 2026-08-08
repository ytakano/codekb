//! Command-line arguments for `codekb-ra-worker`.

use std::path::PathBuf;

use clap::Parser;

/// rust-analyzer HIR and semantic extraction worker (plan/codekb.md
/// Phase 4).
///
/// Loads one Cargo package/target as a rust-analyzer crate instance and
/// streams its semantic facts over stdout using the `codekb-schema`
/// extractor wire protocol.
#[derive(Debug, Parser)]
#[command(name = "codekb-ra-worker")]
pub struct Args {
    /// Root directory of the Cargo workspace (or standalone package) to
    /// load.
    #[arg(long)]
    pub workspace_root: PathBuf,

    /// The `BuildContextId` this invocation's facts are recorded under.
    /// Opaque to this worker: it is echoed back verbatim on every emitted
    /// fact and the protocol header.
    #[arg(long)]
    pub build_context: u32,

    /// Cargo package name (as it appears in that package's `Cargo.toml`)
    /// to extract.
    #[arg(long)]
    pub package: String,

    /// Which target of `--package` to extract: `lib`, `bin:NAME`, or
    /// `proc-macro`.
    #[arg(long, value_parser = parse_target)]
    pub target: TargetSelector,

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
/// # Errors
///
/// Returns a human-readable message (clap renders it as a usage error) if
/// `value` matches none of these forms.
fn parse_target(value: &str) -> Result<TargetSelector, String> {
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
