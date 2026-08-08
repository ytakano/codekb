//! Locating and configuring the `codekb-ra-worker` binary.

use std::path::{Path, PathBuf};
use std::time::Duration;

use codekb_schema::BuildContextId;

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

/// Default `RLIMIT_AS` (virtual address-space) limit applied to the
/// `codekb-ra-worker` child process, in bytes: 8 GiB (`8 * 1024^3`).
///
/// Larger than `codekb-extract-cxx`'s 4 GiB default: rust-analyzer loads an
/// entire crate graph (plus, when enabled, build-script/proc-macro output)
/// into memory at once, rather than one translation unit at a time, and is
/// considerably hungrier as a result (`plan/codekb.md` Phase 15 security
/// requirement: "Extractor CPU, memory, and time limits"). See
/// [`crate::run_worker`]'s module docs for how this is enforced (`setrlimit`
/// from a `pre_exec` hook, Unix only).
const DEFAULT_MEMORY_LIMIT_BYTES: u64 = 8_589_934_592;

/// Default `RLIMIT_CPU` (CPU time) limit applied to the `codekb-ra-worker`
/// child process, in seconds.
const DEFAULT_CPU_TIME_LIMIT_SECS: u64 = 600;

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
    /// `RLIMIT_AS` (virtual address-space) limit applied to the worker
    /// child process, in bytes. `None` leaves the limit unset. Enforced
    /// only on Unix, via a `pre_exec` hook in [`crate::run_worker`];
    /// silently ignored on other platforms (`setrlimit` has no portable
    /// equivalent there -- full sandboxing beyond rlimits is
    /// `plan/codekb.md` Phase 15 future work, not implemented by this
    /// field).
    pub memory_limit_bytes: Option<u64>,
    /// `RLIMIT_CPU` (CPU time) limit applied to the worker child process, in
    /// seconds. `None` leaves the limit unset. Enforced only on Unix; see
    /// [`RaWorkerConfig::memory_limit_bytes`].
    pub cpu_time_limit_secs: Option<u64>,
}

impl RaWorkerConfig {
    /// Builds a config that runs `binary` with the default timeout (see
    /// [`DEFAULT_TIMEOUT_SECS`]), build scripts disabled, and the default
    /// resource limits (see [`DEFAULT_MEMORY_LIMIT_BYTES`],
    /// [`DEFAULT_CPU_TIME_LIMIT_SECS`]).
    #[must_use]
    pub fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            run_build_scripts: false,
            memory_limit_bytes: Some(DEFAULT_MEMORY_LIMIT_BYTES),
            cpu_time_limit_secs: Some(DEFAULT_CPU_TIME_LIMIT_SECS),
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

/// One requested crate instance within a [`crate::run_worker_batch`]
/// invocation (plan/codekb.md Remaining-work #12: "one process per
/// (workspace, spec) emitting consecutive protocol sessions from a single
/// rust-analyzer load"): the [`BuildContextId`] this entry's session's
/// facts belong to, and which Cargo package/target to extract for it.
/// Every entry in one [`crate::run_worker_batch`] call shares the same
/// workspace root, features, `no_default_features`, target triple, and
/// `run_build_scripts` -- those are process-level flags for the whole
/// invocation, not per-entry, since a batch is built from crate instances
/// that already share one spec by construction (see
/// `codekb-cli`'s per-spec grouping).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchEntry {
    /// The `BuildContextId` this entry's session's facts are recorded
    /// under. Opaque to the worker: echoed back verbatim on that session's
    /// header and every fact it emits.
    pub build_context: BuildContextId,
    /// Cargo package name (as it appears in that package's `Cargo.toml`)
    /// to extract.
    pub package: String,
    /// Which target of `package` to extract.
    pub target: RustTarget,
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
///    needing to know which profile produced either binary;
/// 3. `<repo_root>/target/debug/codekb-ra-worker`, then
///    `<repo_root>/target/release/codekb-ra-worker`, each returned only if
///    it actually exists there -- a fallback for a caller that knows the
///    repository root but is not itself running from a
///    `target/{debug,release}/` directory. Mirrors
///    `codekb_extract_cxx::locate_driver`'s `repo_root` parameter, even
///    though (unlike the clang driver's single CMake-built location)
///    `codekb-ra-worker` can land in either Cargo profile directory.
///
/// Returns `None` if the environment variable is unset and none of the
/// above locations has a file (including when `repo_root` is `None`).
///
/// Integration tests should not rely on this function: `cargo test` does
/// not run the test binary from `target/{debug,release}/` in a way that
/// makes a `codekb-ra-worker` sibling discoverable, and in any case Cargo
/// only sets a `CARGO_BIN_EXE_<name>` environment variable for binaries
/// within the *same* package as the test. `codekb-ra-worker`'s own
/// `tests/integration.rs` uses `env!("CARGO_BIN_EXE_codekb-ra-worker")` and
/// passes the resulting path directly to [`crate::run_worker`] instead.
#[must_use]
pub fn locate_worker(repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var(WORKER_ENV_VAR) {
        return Some(PathBuf::from(from_env));
    }
    if let Some(candidate) = sibling_of_current_exe() {
        return Some(candidate);
    }
    let root = repo_root?;
    for profile in ["debug", "release"] {
        let candidate = root.join("target").join(profile).join("codekb-ra-worker");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The sibling-of-current-exe check described in [`locate_worker`]'s doc
/// comment (its priority-2 lookup), factored out so that function's control
/// flow reads as a flat list of fallbacks.
fn sibling_of_current_exe() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let dir = current_exe.parent()?;
    let candidate = dir.join("codekb-ra-worker");
    candidate.is_file().then_some(candidate)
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
    fn worker_config_new_sets_sensible_default_resource_limits() {
        let config = RaWorkerConfig::new("worker".into());
        // Larger than the clang driver's default: rust-analyzer loads an
        // entire crate graph at once, not one translation unit.
        assert_eq!(config.memory_limit_bytes, Some(8_589_934_592));
        assert_eq!(config.cpu_time_limit_secs, Some(600));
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
        let found = locate_worker(None);
        // SAFETY: see above.
        unsafe {
            std::env::remove_var(WORKER_ENV_VAR);
        }
        assert_eq!(found, Some(std::path::PathBuf::from("/nonexistent/worker")));
    }

    /// When the environment variable is unset and there is no
    /// `codekb-ra-worker` next to the test binary itself (a plain `cargo
    /// test` run does not produce one; see [`locate_worker`]'s doc comment),
    /// a `repo_root` whose `target/{debug,release}/` has no worker binary
    /// either must report `None`, not a false positive.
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
            std::env::remove_var(WORKER_ENV_VAR);
        }
        let dir = std::env::temp_dir().join(format!(
            "codekb-extract-rust-locate-worker-test-{}",
            std::process::id()
        ));
        assert_eq!(locate_worker(Some(&dir)), None);
    }

    /// `repo_root`'s `target/debug/codekb-ra-worker` fallback is used only
    /// when nothing was found via the environment variable or the
    /// sibling-of-current-exe check; it must still be found when actually
    /// present there.
    #[test]
    #[allow(
        unsafe_code,
        reason = "test code: std::env::remove_var is unsafe in edition 2024; guarded by env_lock()"
    )]
    fn repo_root_debug_fallback_is_found_when_present() {
        let _guard = env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: see `env_var_wins_and_is_trusted_verbatim`.
        unsafe {
            std::env::remove_var(WORKER_ENV_VAR);
        }
        let dir = std::env::temp_dir().join(format!(
            "codekb-extract-rust-locate-worker-repo-root-test-{}",
            std::process::id()
        ));
        let debug_dir = dir.join("target").join("debug");
        std::fs::create_dir_all(&debug_dir).unwrap();
        let candidate = debug_dir.join("codekb-ra-worker");
        std::fs::write(&candidate, b"").unwrap();

        assert_eq!(locate_worker(Some(&dir)), Some(candidate));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
