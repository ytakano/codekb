//! Locating the `codekb` binary this bench drives over `std::process`.
//!
//! `codekb-cli` (the package that builds the `codekb` binary) has no
//! library target, so it cannot be a Cargo dependency of this crate the way
//! `codekb-extract-cxx`/`codekb-fixtures` are; the only way to use it is to
//! spawn the already-built executable, mirroring
//! `codekb_extract_rust::locate_worker`'s lookup pattern.

use std::path::{Path, PathBuf};

/// Environment variable that, when set, names the `codekb` binary to use,
/// taking precedence over the sibling-of-current-exe/repo-root fallbacks.
pub const CODEKB_BIN_ENV_VAR: &str = "CODEKB_BENCH_CODEKB_BIN";

/// Locates the `codekb` binary.
///
/// Checks, in order:
///
/// 1. the [`CODEKB_BIN_ENV_VAR`] environment variable, trusted verbatim
///    when set;
/// 2. a file named `codekb` next to the currently running executable --
///    `cargo build`/`cargo run -p codekb-bench` places every workspace
///    binary in the same `target/{debug,release}/` directory, so this finds
///    it when `codekb-bench` itself was built the same way;
/// 3. `<repo_root>/target/{debug,release}/codekb`, each checked only if it
///    exists -- a fallback for a caller that knows the repository root but
///    is not itself running from a `target/{debug,release}/` directory.
///
/// Returns `None` if the environment variable is unset and none of the
/// above locations has a file.
#[must_use]
pub fn locate_codekb_binary(repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var(CODEKB_BIN_ENV_VAR) {
        return Some(PathBuf::from(from_env));
    }
    if let Some(candidate) = sibling_of_current_exe() {
        return Some(candidate);
    }
    let root = repo_root?;
    for profile in ["debug", "release"] {
        let candidate = root.join("target").join(profile).join("codekb");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The sibling-of-current-exe check described in [`locate_codekb_binary`]'s
/// doc comment (its priority-2 lookup).
fn sibling_of_current_exe() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let dir = current_exe.parent()?;
    let candidate = dir.join("codekb");
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::{CODEKB_BIN_ENV_VAR, locate_codekb_binary};

    /// Serializes tests that touch `CODEKB_BENCH_CODEKB_BIN`:
    /// `std::env::var` is process-global state, so parallel tests mutating
    /// it would race.
    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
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
            std::env::set_var(CODEKB_BIN_ENV_VAR, "/nonexistent/codekb");
        }
        let found = locate_codekb_binary(None);
        // SAFETY: see above.
        unsafe {
            std::env::remove_var(CODEKB_BIN_ENV_VAR);
        }
        assert_eq!(found, Some(std::path::PathBuf::from("/nonexistent/codekb")));
    }

    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::remove_var is unsafe in edition 2024; guarded by env_lock()"
    )]
    fn missing_env_and_unbuilt_repo_root_is_none() {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: see `env_var_wins_and_is_trusted_verbatim`.
        unsafe {
            std::env::remove_var(CODEKB_BIN_ENV_VAR);
        }
        let dir =
            std::env::temp_dir().join(format!("codekb-bench-locate-test-{}", std::process::id()));
        assert_eq!(locate_codekb_binary(Some(&dir)), None);
    }
}
