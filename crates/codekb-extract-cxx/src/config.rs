//! Locating and configuring the `codekb-clang-driver` binary.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The environment variable that, when set, names the `codekb-clang-driver`
/// binary to use, taking precedence over the default build-output
/// location.
pub const DRIVER_ENV_VAR: &str = "CODEKB_CLANG_DRIVER";

/// The default wall-clock budget [`crate::run_driver`] allows one driver
/// invocation before killing it.
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Configuration for one `codekb-clang-driver` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverConfig {
    /// Path to the `codekb-clang-driver` executable.
    pub binary: PathBuf,
    /// Wall-clock budget for one invocation before [`crate::run_driver`]
    /// kills it and returns [`crate::ExtractCxxError::Timeout`].
    pub timeout: Duration,
}

impl DriverConfig {
    /// Builds a config that runs `binary` with the default timeout
    /// (see [`DEFAULT_TIMEOUT_SECS`]).
    #[must_use]
    pub fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        }
    }
}

/// Locates the `codekb-clang-driver` binary.
///
/// Checks, in order:
///
/// 1. the [`DRIVER_ENV_VAR`] environment variable, trusted verbatim when
///    set — the caller opted into an explicit override, so its value is
///    returned even if nothing exists at that path yet;
/// 2. `<repo_root>/crates/codekb-clang-driver/build/codekb-clang-driver`,
///    returned only if a file actually exists there, so an unbuilt driver
///    is reported as "not found" rather than a path [`crate::run_driver`]
///    would merely fail to spawn.
///
/// Returns `None` if the environment variable is unset and either
/// `repo_root` is `None` or no file exists at the default build-output
/// location.
#[must_use]
pub fn locate_driver(repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var(DRIVER_ENV_VAR) {
        return Some(PathBuf::from(from_env));
    }
    let root = repo_root?;
    let candidate = root
        .join("crates")
        .join("codekb-clang-driver")
        .join("build")
        .join("codekb-clang-driver");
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

    use super::{DRIVER_ENV_VAR, DriverConfig, locate_driver};

    /// Serializes tests that touch `CODEKB_CLANG_DRIVER`: `std::env::var`
    /// is process-global state, so parallel tests mutating it would race.
    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn driver_config_new_uses_the_default_timeout() {
        let config = DriverConfig::new("driver".into());
        assert_eq!(config.timeout, std::time::Duration::from_secs(60));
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
            std::env::set_var(DRIVER_ENV_VAR, "/nonexistent/driver");
        }
        let found = locate_driver(None);
        // SAFETY: see above.
        unsafe {
            std::env::remove_var(DRIVER_ENV_VAR);
        }
        assert_eq!(found, Some(std::path::PathBuf::from("/nonexistent/driver")));
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::remove_var is unsafe in edition 2024; guarded by env_lock()"
    )]
    fn missing_env_and_no_repo_root_is_none() {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: see `env_var_wins_and_is_trusted_verbatim`.
        unsafe {
            std::env::remove_var(DRIVER_ENV_VAR);
        }
        assert_eq!(locate_driver(None), None);
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::remove_var is unsafe in edition 2024; guarded by env_lock()"
    )]
    fn missing_env_and_unbuilt_repo_is_none() {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: see `env_var_wins_and_is_trusted_verbatim`.
        unsafe {
            std::env::remove_var(DRIVER_ENV_VAR);
        }
        let dir = std::env::temp_dir().join(format!(
            "codekb-extract-cxx-locate-driver-test-{}",
            std::process::id()
        ));
        assert_eq!(locate_driver(Some(&dir)), None);
    }
}
