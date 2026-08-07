//! Locating and configuring the `codekb-ra-worker` binary.

use std::path::PathBuf;
use std::time::Duration;

/// The environment variable that, when set, names the `codekb-ra-worker`
/// binary to use, taking precedence over the default sibling-of-current-exe
/// location.
pub const WORKER_ENV_VAR: &str = "CODEKB_RA_WORKER";

/// The default wall-clock budget [`crate::run_worker`] allows one worker
/// invocation before killing it. rust-analyzer workspace loading (crate
/// graph construction, optional build-script execution) is considerably
/// slower than one Clang translation unit, hence the longer default than
/// `codekb-extract-cxx`'s.
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Configuration for one `codekb-ra-worker` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaWorkerConfig {
    /// Path to the `codekb-ra-worker` executable.
    pub binary: PathBuf,
    /// Wall-clock budget for one invocation before [`crate::run_worker`]
    /// kills it and returns [`crate::ExtractRustError::Timeout`].
    pub timeout: Duration,
    /// Whether to pass `--run-build-scripts` to the worker (plan/codekb.md
    /// Phase 4 "Build-script and proc-macro execution policy": running
    /// build scripts and proc macros is arbitrary code execution, so it is
    /// opt-in per repository rather than always-on).
    pub run_build_scripts: bool,
}

impl RaWorkerConfig {
    /// Builds a config that runs `binary` with the default timeout (see
    /// [`DEFAULT_TIMEOUT_SECS`]) and build scripts disabled.
    #[must_use]
    pub fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            run_build_scripts: false,
        }
    }
}

/// The Cargo target `codekb-ra-worker` should extract, mirroring its
/// `--target` CLI syntax exactly (`lib`, `bin:NAME`, or `proc-macro`) so
/// [`crate::run_worker`] can render it directly into the worker's argument
/// list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RustTarget {
    /// The package's `lib` target.
    Lib,
    /// A `[[bin]]` target, named as it appears in `Cargo.toml`.
    Bin(String),
    /// The package's proc-macro `lib` target.
    ProcMacro,
}

impl RustTarget {
    /// Renders this target as the exact string `codekb-ra-worker --target`
    /// expects.
    #[must_use]
    pub fn to_cli_arg(&self) -> String {
        match self {
            Self::Lib => "lib".to_owned(),
            Self::Bin(name) => format!("bin:{name}"),
            Self::ProcMacro => "proc-macro".to_owned(),
        }
    }
}

/// Locates the `codekb-ra-worker` binary.
///
/// Checks, in order:
///
/// 1. the [`WORKER_ENV_VAR`] environment variable, trusted verbatim when
///    set -- the caller opted into an explicit override, so its value is
///    returned even if nothing exists at that path yet;
/// 2. a file named `codekb-ra-worker` next to the currently running
///    executable, returned only if it actually exists there. Because
///    `codekb-ra-worker` is an ordinary workspace member binary (unlike
///    `codekb-clang-driver`, which is built out-of-band via `CMake`), `cargo
///    build` always places it in the same `target/{debug,release}/`
///    directory as every other workspace binary -- so whichever binary
///    embeds this lookup (ultimately `codekb-cli`) finds it right next to
///    itself in both a development build and a packaged install, without
///    needing to know which profile produced either binary.
///
/// Returns `None` if the environment variable is unset and either the
/// current executable's path cannot be determined or no file exists at the
/// default sibling location.
///
/// Integration tests should not rely on this function: `cargo test` does
/// not run the test binary from `target/{debug,release}/` in a way that
/// makes a `codekb-ra-worker` sibling discoverable, and in any case Cargo
/// only sets a `CARGO_BIN_EXE_<name>` environment variable for binaries
/// within the *same* package as the test. `codekb-ra-worker`'s own
/// `tests/integration.rs` uses `env!("CARGO_BIN_EXE_codekb-ra-worker")` and
/// passes the resulting path directly to [`crate::run_worker`] instead.
#[must_use]
pub fn locate_worker() -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var(WORKER_ENV_VAR) {
        return Some(PathBuf::from(from_env));
    }
    let current_exe = std::env::current_exe().ok()?;
    let dir = current_exe.parent()?;
    let candidate = dir.join("codekb-ra-worker");
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::{RaWorkerConfig, RustTarget, WORKER_ENV_VAR, locate_worker};

    /// Serializes tests that touch `CODEKB_RA_WORKER`: `std::env::var` is
    /// process-global state, so parallel tests mutating it would race.
    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn worker_config_new_uses_the_default_timeout_and_disables_build_scripts() {
        let config = RaWorkerConfig::new("worker".into());
        assert_eq!(config.timeout, std::time::Duration::from_secs(300));
        assert!(!config.run_build_scripts);
    }

    #[test]
    fn rust_target_renders_the_worker_cli_syntax() {
        assert_eq!(RustTarget::Lib.to_cli_arg(), "lib");
        assert_eq!(RustTarget::ProcMacro.to_cli_arg(), "proc-macro");
        assert_eq!(
            RustTarget::Bin("codekb".to_owned()).to_cli_arg(),
            "bin:codekb"
        );
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::set_var/remove_var are unsafe in edition 2024; \
                  guarded by env_lock() against concurrent mutation from other tests"
    )]
    fn env_var_wins_and_is_trusted_verbatim() {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: not FFI; guarded by `env_lock` against concurrent
        // mutation from other tests in this process.
        unsafe {
            std::env::set_var(WORKER_ENV_VAR, "/nonexistent/worker");
        }
        let found = locate_worker();
        // SAFETY: see above.
        unsafe {
            std::env::remove_var(WORKER_ENV_VAR);
        }
        assert_eq!(found, Some(std::path::PathBuf::from("/nonexistent/worker")));
    }
}
