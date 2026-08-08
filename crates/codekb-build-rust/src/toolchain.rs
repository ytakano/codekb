//! Toolchain fingerprinting: probing `rustc -vV` for the toolchain fields
//! that participate in Rust build-context identity
//! (`docs/semantic-model.md` section 2.2).

use std::path::PathBuf;
use std::process::{Command, Output};

use serde::{Deserialize, Serialize};

use crate::error::RustDiscoveryError;

/// The `rustc -vV` invocation `probe_toolchain` runs, named for error
/// messages.
const RUSTC_VV: &str = "rustc -vV";

/// Runs external commands.
///
/// Injected into [`probe_toolchain`] (and [`crate::discover_contexts`]'s
/// `cargo tree` selection-closure probe) so tests can supply canned output
/// instead of depending on a real `rustc`/`cargo` being on `PATH`.
pub trait CommandRunner {
    /// Runs `program` with `args` and returns its captured output.
    ///
    /// # Errors
    ///
    /// Returns the I/O error produced while spawning or waiting for the
    /// process (for example, `program` not found).
    fn run(&self, program: &str, args: &[&str]) -> Result<Output, std::io::Error>;

    /// Runs `program` with `args`, merging `envs` into the child's
    /// environment, and returns its captured output.
    ///
    /// The default implementation ignores `envs` and delegates to
    /// [`CommandRunner::run`], so every existing implementor and caller that
    /// never needs a custom environment (in particular [`probe_toolchain`]'s
    /// plain `rustc -vV`) keeps working unchanged. [`SystemRunner`] overrides
    /// this to actually set the child's environment; [`discover_contexts`]'s
    /// `cargo tree` selection-closure probe uses it to set
    /// `CARGO_UNSTABLE_JSON_TARGET_SPEC` for a `.json` custom target spec
    /// (mirroring `codekb-ra-worker::workspace::load_workspace`'s identical
    /// need for that variable).
    ///
    /// # Errors
    ///
    /// Same as [`CommandRunner::run`].
    ///
    /// [`discover_contexts`]: crate::discover_contexts
    fn run_with_env(
        &self,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<Output, std::io::Error> {
        let _ = envs;
        self.run(program, args)
    }
}

/// A [`CommandRunner`] that spawns real processes via
/// [`std::process::Command`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<Output, std::io::Error> {
        Command::new(program).args(args).output()
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<Output, std::io::Error> {
        Command::new(program)
            .args(args)
            .envs(envs.iter().copied())
            .output()
    }
}

/// The toolchain-identity fields of `docs/semantic-model.md` section 2.2,
/// captured from `rustc -vV`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainInfo {
    /// The `rustc` version number parsed from the `rustc <version> (...)`
    /// line, e.g. `"1.75.0"`.
    pub rustc_version: String,
    /// The host target triple `rustc` reports on its `host:` line, e.g.
    /// `"x86_64-unknown-linux-gnu"`.
    pub host_triple: String,
    /// The full commit hash from the `commit-hash:` line, when reported.
    pub commit_hash: Option<String>,
    /// The `release:` line reported by `rustc -vV`, verbatim (e.g.
    /// `"1.75.0"` for a stable release, `"1.76.0-nightly"` for a nightly
    /// build), when reported.
    pub release_channel: Option<String>,
}

/// Probes the Rust toolchain by running `rustc -vV` through `runner`.
///
/// # Errors
///
/// Returns [`RustDiscoveryError::Io`] if `rustc` cannot be spawned,
/// [`RustDiscoveryError::CommandFailed`] if it exits with a non-zero status,
/// and [`RustDiscoveryError::MalformedOutput`] if its output is missing the
/// `rustc <version>` line or the `host:` line.
pub fn probe_toolchain(runner: &dyn CommandRunner) -> Result<ToolchainInfo, RustDiscoveryError> {
    let output = runner
        .run("rustc", &["-vV"])
        .map_err(|source| RustDiscoveryError::Io {
            path: PathBuf::from("rustc"),
            source,
        })?;

    if !output.status.success() {
        return Err(RustDiscoveryError::CommandFailed {
            program: RUSTC_VV.to_string(),
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_rustc_vv(&stdout)
}

/// Parses the textual output of `rustc -vV` into a [`ToolchainInfo`].
fn parse_rustc_vv(text: &str) -> Result<ToolchainInfo, RustDiscoveryError> {
    let mut rustc_version = None;
    let mut host_triple = None;
    let mut commit_hash = None;
    let mut release_channel = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("rustc ") {
            rustc_version = rest.split_whitespace().next().map(str::to_string);
        } else if let Some(rest) = line.strip_prefix("host:") {
            host_triple = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("commit-hash:") {
            commit_hash = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("release:") {
            release_channel = Some(rest.trim().to_string());
        }
    }

    let rustc_version = rustc_version.ok_or_else(|| RustDiscoveryError::MalformedOutput {
        program: RUSTC_VV.to_string(),
        reason: "missing `rustc <version>` line".to_string(),
    })?;
    let host_triple = host_triple.ok_or_else(|| RustDiscoveryError::MalformedOutput {
        program: RUSTC_VV.to_string(),
        reason: "missing `host:` line".to_string(),
    })?;

    Ok(ToolchainInfo {
        rustc_version,
        host_triple,
        commit_hash,
        release_channel,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::{CommandRunner, RustDiscoveryError, probe_toolchain};

    const CANNED_RUSTC_VV: &str = "\
rustc 1.75.0 (82e1608df 2023-12-21)
binary: rustc
commit-hash: 82e1608dfa6e0b5569232559e3d385fea5a93112
commit-date: 2023-12-21
host: x86_64-unknown-linux-gnu
release: 1.75.0
LLVM version: 17.0.6
";

    /// A [`CommandRunner`] that returns a canned result regardless of the
    /// program or arguments it is asked to run, so tests never depend on a
    /// real `rustc`.
    struct FakeRunner {
        success: bool,
        stdout: &'static str,
        stderr: &'static str,
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            _args: &[&str],
        ) -> Result<std::process::Output, std::io::Error> {
            let code = if self.success { 0 } else { 1_i32 << 8 };
            Ok(std::process::Output {
                status: ExitStatus::from_raw(code),
                stdout: self.stdout.as_bytes().to_vec(),
                stderr: self.stderr.as_bytes().to_vec(),
            })
        }
    }

    #[test]
    fn probe_toolchain_parses_all_fields() {
        let runner = FakeRunner {
            success: true,
            stdout: CANNED_RUSTC_VV,
            stderr: "",
        };

        let info = probe_toolchain(&runner).unwrap();
        assert_eq!(info.rustc_version, "1.75.0");
        assert_eq!(info.host_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(
            info.commit_hash.as_deref(),
            Some("82e1608dfa6e0b5569232559e3d385fea5a93112")
        );
        assert_eq!(info.release_channel.as_deref(), Some("1.75.0"));
    }

    #[test]
    fn probe_toolchain_reports_command_failure() {
        let runner = FakeRunner {
            success: false,
            stdout: "",
            stderr: "rustc: command not found",
        };

        let err = probe_toolchain(&runner).unwrap_err();
        match err {
            RustDiscoveryError::CommandFailed { stderr, .. } => {
                assert_eq!(stderr, "rustc: command not found");
            }
            other => panic!("expected CommandFailed, got {other:?}"),
        }
    }

    #[test]
    fn probe_toolchain_reports_malformed_output_missing_host() {
        let runner = FakeRunner {
            success: true,
            stdout: "rustc 1.75.0 (82e1608df 2023-12-21)\nrelease: 1.75.0\n",
            stderr: "",
        };

        let err = probe_toolchain(&runner).unwrap_err();
        assert!(matches!(err, RustDiscoveryError::MalformedOutput { .. }));
    }

    #[test]
    fn probe_toolchain_reports_malformed_output_missing_version() {
        let runner = FakeRunner {
            success: true,
            stdout: "host: x86_64-unknown-linux-gnu\nrelease: 1.75.0\n",
            stderr: "",
        };

        let err = probe_toolchain(&runner).unwrap_err();
        assert!(matches!(err, RustDiscoveryError::MalformedOutput { .. }));
    }
}
