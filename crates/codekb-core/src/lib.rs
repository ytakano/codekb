//! Configuration, repository model, and shared error types.
//!
//! This crate implements the `codekb` repository bootstrap described in
//! `plan/codekb.md` Phase 1 ("`codekb init`: repository configuration
//! bootstrap", "Repository discovery"): locating an initialized repository's
//! `.codekb/` state directory, loading and saving its `config.toml`, and the
//! path-safety helper ([`RepoRoot::contains`]) that later repository-root
//! path validation builds on.

mod config;
mod error;
mod lock;
mod repo;

use std::fs;
use std::path::Path;

pub use config::{
    CONFIG_VERSION, Config, CxxSection, DaemonSection, PchMode, RepositorySection, RustContextSpec,
    RustSection, ScipSection,
};
pub use error::CoreError;
pub use lock::{UpdateLock, acquire_update_lock, try_acquire_update_lock};
pub use repo::{
    CODEKB_DIR_NAME, CONFIG_FILE_NAME, DAEMON_PID_FILE_NAME, DAEMON_SOCKET_FILE_NAME, DB_FILE_NAME,
    RepoRoot, UPDATE_LOCK_FILE_NAME,
};

/// Initialize a new `codekb` repository at `root`: create its `.codekb/`
/// state directory and write `config`.
///
/// # Errors
///
/// Returns [`CoreError::AlreadyInitialized`] if `root` already has a
/// `.codekb/config.toml`, or [`CoreError::Io`] if the `.codekb/` directory
/// cannot be created or the configuration cannot be written.
pub fn init_repository(root: &Path, config: &Config) -> Result<RepoRoot, CoreError> {
    let repo = RepoRoot::new_unchecked(root.to_path_buf());
    let config_path = repo.config_path();
    if config_path.is_file() {
        return Err(CoreError::AlreadyInitialized { path: config_path });
    }

    let codekb_dir = repo.codekb_dir();
    fs::create_dir_all(&codekb_dir).map_err(|source| CoreError::Io {
        path: codekb_dir,
        source,
    })?;
    config.save(&config_path)?;
    Ok(repo)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codekb-core-init-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn init_then_load_round_trips_defaults() {
        let root = temp_dir("init-round-trip");
        let repo_name = "init-round-trip";
        let config = Config::default_for(repo_name);

        let repo = init_repository(&root, &config).unwrap();
        assert_eq!(repo.path(), root);
        assert!(repo.codekb_dir().is_dir());
        assert!(repo.config_path().is_file());

        let loaded = Config::load(&repo.config_path()).unwrap();
        assert_eq!(loaded, config);

        let discovered = RepoRoot::discover(&root).unwrap();
        assert_eq!(discovered.path(), root);
    }

    #[test]
    fn second_init_errors_already_initialized() {
        let root = temp_dir("init-twice");
        init_repository(&root, &Config::default_for("init-twice")).unwrap();

        let err = init_repository(&root, &Config::default_for("init-twice"));
        assert!(matches!(err, Err(CoreError::AlreadyInitialized { .. })));
    }
}
