//! `codekb init`: repository configuration bootstrap
//! (`plan/codekb.md` Phase 1).

use std::path::Path;

use codekb_core::{Config, init_repository};

use super::resolve_dir;
use crate::error::CliError;

/// Runs `codekb init --dir <dir>`.
///
/// Creates `<dir>/.codekb/` and writes its default `config.toml`
/// (`Config::default_for` named after `dir`'s final path component), then
/// prints the path of the config file it created.
///
/// # Errors
///
/// Returns [`CliError::ResolveDir`] if `dir` cannot be resolved to an
/// absolute path, or [`CliError::Core`] (wrapping
/// [`codekb_core::CoreError::AlreadyInitialized`]) if `dir` is already an
/// initialized repository.
pub fn run(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let config = Config::default_for(&repo_name(&target));
    let repo = init_repository(&target, &config)?;
    println!("Created {}", repo.config_path().display());
    Ok(())
}

/// The repository name `codekb init` writes into `config.toml`: the final
/// path component of the (already absolute) repository root, or
/// `"repository"` if the root has none (for example, the filesystem root).
fn repo_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || "repository".to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::fs;

    use codekb_core::CoreError;

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("codekb-cli-init-test-{tag}-{}", std::process::id()));
        if fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn run_creates_config() {
        let dir = temp_dir("run-creates-config");
        run(Some(&dir)).unwrap();
        assert!(dir.join(".codekb").join("config.toml").is_file());
    }

    #[test]
    fn run_twice_errors_already_initialized() {
        let dir = temp_dir("run-twice");
        run(Some(&dir)).unwrap();
        let err = run(Some(&dir)).unwrap_err();
        assert!(matches!(
            err,
            CliError::Core(CoreError::AlreadyInitialized { .. })
        ));
    }

    #[test]
    fn repo_name_uses_final_component() {
        assert_eq!(repo_name(Path::new("/a/b/my-repo")), "my-repo");
    }

    #[test]
    fn repo_name_falls_back_for_root() {
        assert_eq!(repo_name(Path::new("/")), "repository");
    }
}
