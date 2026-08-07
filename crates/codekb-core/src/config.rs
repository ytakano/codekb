//! Repository configuration (`.codekb/config.toml`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// The `[config] version` this crate reads and writes.
///
/// [`Config::load`] rejects any other version with
/// [`CoreError::UnsupportedConfigVersion`].
pub const CONFIG_VERSION: u32 = 1;

/// A repository's `codekb` configuration.
///
/// Corresponds to `.codekb/config.toml`. See [`Config::default_for`] for the
/// defaults written by `codekb init`, and [`Config::load`] / [`Config::save`]
/// for reading and writing the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Configuration schema version; currently always [`CONFIG_VERSION`].
    pub version: u32,
    /// Repository-level overrides.
    pub repository: RepositorySection,
    /// C++ indexing configuration.
    pub cxx: CxxSection,
    /// Rust indexing configuration.
    pub rust: RustSection,
    /// SCIP navigation-bootstrap import configuration.
    pub scip: ScipSection,
}

/// `[repository]` section: optional overrides for repository-level metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositorySection {
    /// Repository name. Defaults to the root directory's name when absent.
    #[serde(default)]
    pub name: Option<String>,
}

/// `[cxx]` section: C++ indexing configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CxxSection {
    /// Repository-relative path to `compile_commands.json`.
    ///
    /// `None` means C++ indexing is disabled.
    #[serde(default)]
    pub compile_commands: Option<PathBuf>,
}

/// `[rust]` section: Rust indexing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustSection {
    /// Whether Rust indexing is enabled.
    #[serde(default = "default_rust_enabled")]
    pub enabled: bool,
    /// Repository-relative path to the Cargo workspace root.
    #[serde(default = "default_workspace_root")]
    pub workspace_root: PathBuf,
    /// Whether to run build scripts and proc macros during extraction.
    ///
    /// Full Rust extraction requires executing build scripts and proc
    /// macros, which is arbitrary code execution; this defaults to `false`
    /// and requires explicit opt-in (see `docs/semantic-model.md` and
    /// `plan/codekb.md` Phase 4's build-script and proc-macro execution
    /// policy).
    #[serde(default)]
    pub run_build_scripts: bool,
}

impl Default for RustSection {
    fn default() -> Self {
        Self {
            enabled: default_rust_enabled(),
            workspace_root: default_workspace_root(),
            run_build_scripts: false,
        }
    }
}

fn default_rust_enabled() -> bool {
    true
}

fn default_workspace_root() -> PathBuf {
    PathBuf::from(".")
}

/// `[scip]` section: SCIP navigation-bootstrap import configuration
/// (`plan/codekb.md` Phase 2: "Import SCIP symbols, definitions,
/// references, and implementation relations").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScipSection {
    /// Repository-relative paths to SCIP index files (`index.scip`) to
    /// import on every `codekb update`.
    ///
    /// Empty by default: SCIP import is opt-in, since it requires the user
    /// to have already run a SCIP indexer. A configured path that cannot be
    /// read or parsed is a hard error (explicit configuration means an
    /// unusable configured index is a real failure, not something to skip
    /// quietly).
    #[serde(default)]
    pub indexes: Vec<PathBuf>,
}

/// On-disk shape of `config.toml`: the `[config]` table carries the version,
/// keeping it separate from [`Config`]'s flattened, caller-friendly shape.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    config: ConfigMeta,
    #[serde(default)]
    repository: RepositorySection,
    #[serde(default)]
    cxx: CxxSection,
    #[serde(default)]
    rust: RustSection,
    #[serde(default)]
    scip: ScipSection,
}

/// `[config]` table: schema metadata.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigMeta {
    version: u32,
}

impl Config {
    /// Build the default configuration written by `codekb init` for a
    /// repository whose root directory is named `repo_name`.
    #[must_use]
    pub fn default_for(repo_name: &str) -> Self {
        Self {
            version: CONFIG_VERSION,
            repository: RepositorySection {
                name: Some(repo_name.to_string()),
            },
            cxx: CxxSection::default(),
            rust: RustSection::default(),
            scip: ScipSection::default(),
        }
    }

    /// Load and parse the configuration file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Io`] if `path` cannot be read,
    /// [`CoreError::ConfigParse`] if its contents are not a valid
    /// configuration file, and [`CoreError::UnsupportedConfigVersion`] if
    /// its `[config] version` is not [`CONFIG_VERSION`].
    pub fn load(path: &Path) -> Result<Self, CoreError> {
        let text = fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let file: ConfigFile = toml::from_str(&text).map_err(|source| CoreError::ConfigParse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
        if file.config.version != CONFIG_VERSION {
            return Err(CoreError::UnsupportedConfigVersion {
                found: file.config.version,
                supported: CONFIG_VERSION,
            });
        }
        Ok(Self {
            version: file.config.version,
            repository: file.repository,
            cxx: file.cxx,
            rust: file.rust,
            scip: file.scip,
        })
    }

    /// Write the configuration to `path` as pretty-printed TOML.
    ///
    /// The write is atomic with respect to concurrent readers of `path`: the
    /// serialized contents are written to a sibling temporary file first,
    /// then renamed into place, so a reader never observes a partially
    /// written file. An existing file at `path` is overwritten.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::ConfigSerialize`] if the configuration cannot be
    /// serialized, or [`CoreError::Io`] if the temporary file cannot be
    /// written or renamed into place.
    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        let file = ConfigFile {
            config: ConfigMeta {
                version: self.version,
            },
            repository: self.repository.clone(),
            cxx: self.cxx.clone(),
            rust: self.rust.clone(),
            scip: self.scip.clone(),
        };
        let text = toml::to_string_pretty(&file).map_err(|source| CoreError::ConfigSerialize {
            source: Box::new(source),
        })?;

        let parent = path.parent().ok_or_else(|| CoreError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "config path has no parent directory",
            ),
        })?;
        let file_name = path.file_name().ok_or_else(|| CoreError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "config path has no file name"),
        })?;
        let temp_path = parent.join(format!(
            ".{}.tmp-{}",
            file_name.to_string_lossy(),
            process::id()
        ));

        fs::write(&temp_path, &text).map_err(|source| CoreError::Io {
            path: temp_path.clone(),
            source,
        })?;
        fs::rename(&temp_path, path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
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

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("codekb-core-config-test-{tag}-{}", process::id()));
        if fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn minimal_file_parses_with_defaults() {
        let dir = temp_dir("minimal");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.version, 1);
        assert_eq!(config.repository.name, None);
        assert_eq!(config.cxx.compile_commands, None);
        assert!(config.rust.enabled);
        assert!(!config.rust.run_build_scripts);
        assert_eq!(config.rust.workspace_root, PathBuf::from("."));
        assert_eq!(config.scip.indexes, Vec::<PathBuf>::new());
    }

    #[test]
    fn scip_section_parses_configured_indexes() {
        let dir = temp_dir("scip-indexes");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[scip]\nindexes = [\"index.scip\", \"vendor/index.scip\"]\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(
            config.scip.indexes,
            vec![
                PathBuf::from("index.scip"),
                PathBuf::from("vendor/index.scip")
            ]
        );
    }

    #[test]
    fn rejects_unsupported_version() {
        let dir = temp_dir("bad-version");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 2\n").unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::UnsupportedConfigVersion {
                found: 2,
                supported: 1
            })
        ));
    }

    #[test]
    fn rejects_unknown_top_level_key() {
        let dir = temp_dir("unknown-key");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\nbogus = true\n").unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::ConfigParse { .. })
        ));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("round-trip");
        let path = dir.join("config.toml");
        let config = Config {
            version: CONFIG_VERSION,
            repository: RepositorySection {
                name: Some("demo".to_string()),
            },
            cxx: CxxSection {
                compile_commands: Some(PathBuf::from("build/compile_commands.json")),
            },
            rust: RustSection {
                enabled: true,
                workspace_root: PathBuf::from("."),
                run_build_scripts: true,
            },
            scip: ScipSection {
                indexes: vec![PathBuf::from("index.scip")],
            },
        };

        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn save_is_atomic_and_overwrite_allowed() {
        let dir = temp_dir("atomic-save");
        let path = dir.join("config.toml");
        let first = Config::default_for("first");
        first.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), first);

        let second = Config::default_for("second");
        second.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, second);

        // No leftover temp files after either save.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
