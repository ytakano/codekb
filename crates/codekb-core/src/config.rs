//! Repository configuration (`.codekb/config.toml`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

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
    /// Resident-daemon configuration (`plan/codekb.md` item 18, Phase C-2).
    pub daemon: DaemonSection,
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
    /// Repository-relative path(s) to `compile_commands.json`, or glob
    /// pattern(s) resolved against the repository root at `codekb
    /// update`/`codekb doctor` time. A colcon/ROS 2 workspace writes one
    /// compilation database per package under `build/<pkg>/`, so its
    /// natural spelling is a single glob entry:
    /// `compile_commands = ["build/*/compile_commands.json"]`.
    ///
    /// Accepts either a single path/pattern (a plain TOML string) or an
    /// array of them; both forms normalize to this field's `Vec<PathBuf>`
    /// (see `deserialize_compile_commands`). An empty list -- the
    /// default -- means C++ indexing is disabled, same as a single omitted
    /// value.
    ///
    /// A literal (non-glob) entry that does not resolve to an existing file
    /// is a hard error, same as before multiple entries were supported. A
    /// glob entry that matches zero files is only a warning: a colcon
    /// workspace before its first build legitimately has none yet.
    /// `codekb update`'s multi-database contexts are chained in entry
    /// order, with one glob entry's own matches sorted lexicographically
    /// for determinism (`commands::update::expand_compile_commands` in
    /// `codekb-cli`).
    ///
    /// [`Config::save`] emits a single-element list as a plain string --
    /// so `codekb init`'s single-path output round-trips unchanged -- and
    /// every other length (zero, or more than one) as an array (see
    /// `serialize_compile_commands`).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_compile_commands",
        deserialize_with = "deserialize_compile_commands"
    )]
    pub compile_commands: Vec<PathBuf>,
    /// Whether PCH-accelerated C++ extraction (plan/codekb.md item 30,
    /// Stage 2) is enabled. See [`PchMode`].
    #[serde(default)]
    pub pch: PchMode,
}

/// `cxx.pch`: whether `codekb update`'s C++ extraction path groups
/// Extract-decided translation units into flag-compatibility classes and
/// accelerates them with a shared precompiled header (plan/codekb.md item
/// 30, Stage 2; `codekb-cli`'s `commands::update::pch` module).
///
/// Defaults to [`PchMode::Off`] because the Autoware full-core measurement
/// (plan item 30, Stage 3) showed shared-prefix PCH is a net loss on real
/// code, twice over: the full index was 22% *slower* (17m41s -> 21m38s;
/// the ~4s flat PCH deserialization cost exceeds the parse saving on
/// average-sized TUs, and 108 PCH builds cost 415s on top), and -- worse
/// -- the extracted facts *differed* (+11%), because a shared prefix
/// header changes each member TU's include order and macro environment,
/// which non-hermetic real-world headers (X11's `None`, Boost config
/// macros) observably depend on. clangd sidesteps exactly this by using
/// per-file preambles, which cannot be shared across TUs. `Auto` remains
/// available for hermetic-header codebases where the per-class win
/// measured in isolation (47% on a heavy 9-TU class) may hold, but it can
/// change facts on header sets that are include-order sensitive -- see
/// plan item 30's Stage 3 record before enabling it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PchMode {
    /// Build and use a shared PCH for every flag-compatibility class of
    /// this run's Extract-decided C++ translation units large enough to be
    /// worth it (`codekb-cli`'s `commands::update::pch::MIN_CLASS_MEMBERS`).
    /// See the enum-level doc comment: on include-order-sensitive header
    /// sets this can change extracted facts; measure before enabling.
    Auto,
    /// Never build or use a PCH (the default; see the enum-level doc
    /// comment for the measurement that decided it).
    #[default]
    Off,
}

/// On-disk shape [`CxxSection::compile_commands`] accepts: either a single
/// path/pattern, or a list of them. Purely a deserialization helper for
/// [`deserialize_compile_commands`]; never constructed directly.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrManyPaths {
    One(PathBuf),
    Many(Vec<PathBuf>),
}

/// Deserializes [`CxxSection::compile_commands`] from either a plain TOML
/// string or an array of strings, normalizing both forms to a `Vec`. Only
/// invoked when the `[cxx]` table has a `compile_commands` key at all --
/// the field's `#[serde(default)]` handles the absent case (an empty
/// `Vec`) directly, without going through [`OneOrManyPaths`].
fn deserialize_compile_commands<'de, D>(deserializer: D) -> Result<Vec<PathBuf>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match OneOrManyPaths::deserialize(deserializer)? {
        OneOrManyPaths::One(path) => vec![path],
        OneOrManyPaths::Many(paths) => paths,
    })
}

/// Serializes [`CxxSection::compile_commands`] as a plain string when it
/// holds exactly one entry (keeping `codekb init`'s single-path output
/// unchanged) and as an array otherwise. The field's own
/// `skip_serializing_if = "Vec::is_empty"` keeps the empty (disabled) case
/// from calling this at all, but `many` below still handles it correctly
/// (as an empty array) if that ever changes.
fn serialize_compile_commands<S>(paths: &[PathBuf], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match paths {
        [single] => single.serialize(serializer),
        many => many.serialize(serializer),
    }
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
    /// Explicit, named Rust build-context configurations
    /// (`docs/semantic-model.md` section 2.3's "explicit opt-in" mechanism
    /// for "every additional feature set, target triple").
    ///
    /// **Replace, not merge**: when this is non-empty, it *replaces* the
    /// implicit default context (host triple, default features) rather than
    /// adding to it. A user who wants the default context indexed alongside
    /// their custom ones must add an entry for it explicitly (e.g.
    /// `features = []`, no `target`). An empty list -- the common case --
    /// means "use the implicit default", unchanged from a repository with no
    /// `[[rust.contexts]]` at all.
    #[serde(default)]
    pub contexts: Vec<RustContextSpec>,
}

impl Default for RustSection {
    fn default() -> Self {
        Self {
            enabled: default_rust_enabled(),
            workspace_root: default_workspace_root(),
            run_build_scripts: false,
            contexts: Vec::new(),
        }
    }
}

/// One `[[rust.contexts]]` entry: an explicit opt-in Rust build-context
/// configuration (`docs/semantic-model.md` section 2.3's "explicit opt-in"
/// mechanism). See [`RustSection::contexts`] for the replace-not-merge
/// semantics of the list this belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustContextSpec {
    /// This context's name, used to identify it in build-context payloads
    /// and diagnostics. Must be non-empty, match `[a-z0-9_-]+`, and be
    /// unique among a config's `[[rust.contexts]]` entries (enforced by
    /// [`Config::load`]).
    pub name: String,
    /// Cargo features to activate for this context.
    #[serde(default)]
    pub features: Vec<String>,
    /// Whether to pass `--no-default-features` for this context.
    #[serde(default)]
    pub no_default_features: bool,
    /// Cargo target triple to build this context for. `None` means the host
    /// triple, resolved the same way the implicit default context is.
    #[serde(default)]
    pub target: Option<String>,
    /// Cargo package selection for this context, like `cargo -p`/`cargo
    /// build -p`.
    ///
    /// Empty (the default) means this context is discovered and resolved
    /// across the **whole workspace**: cargo's resolver unifies every
    /// workspace member's feature requirements into one graph, so a
    /// dependency shared by two members with mutually exclusive features
    /// (e.g. two mutually exclusive architecture features) ends up built
    /// with the union of both -- whole-workspace unification is simply this
    /// context's truth, unchanged from a repository with no `packages` set
    /// at all.
    ///
    /// Non-empty restricts this context to the **selected-package
    /// closure**: exactly the packages reachable from the named packages
    /// under cargo's resolver-v2 selected-package semantics, the same
    /// narrower resolution `cargo build -p <pkg>` performs. This defeats
    /// whole-workspace feature unification for members outside that
    /// closure (`docs/semantic-model.md` section 2.3;
    /// `codekb_build_rust::discover_contexts` restricts the discovered
    /// `lib`/`proc-macro` targets to closure members and `bin` targets to
    /// the named packages, and `codekb-ra-worker`'s `--select` flag
    /// forwards this same set to defeat the identical unification inside
    /// rust-analyzer's own crate graph).
    #[serde(default)]
    pub packages: Vec<String>,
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

/// `[daemon]` section: resident-daemon configuration (`plan/codekb.md` item
/// 18, Phase C-2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonSection {
    /// Whether `codekb daemon run` watches the repository for source changes
    /// and turns debounced changes into incremental update jobs
    /// (`codekb_mcp::daemon`'s "File watching" doc section). Defaults to
    /// `false`: watching is opt-in, since it keeps a filesystem watcher and a
    /// background task alive for the daemon's whole lifetime. `codekb daemon
    /// run --watch` overrides this to `true` regardless of what is
    /// configured here.
    #[serde(default)]
    pub watch: bool,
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
    #[serde(default)]
    daemon: DaemonSection,
}

/// `[config]` table: schema metadata.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigMeta {
    version: u32,
}

/// Validates `contexts` (a `file.rust.contexts` list read by
/// [`Config::load`]): every name is non-empty, matches `[a-z0-9_-]+`
/// (checked byte-by-byte against the ASCII ranges, rather than pulling in a
/// `regex` dependency for one small pattern), and is unique among the list.
///
/// Not part of [`Config`]'s general constructor path (mirroring how
/// [`CoreError::UnsupportedConfigVersion`] is only checked in
/// [`Config::load`], not enforced by the `Config` type itself): a `Config`
/// built programmatically (e.g. in tests) is not required to go through this
/// check.
fn validate_rust_contexts(contexts: &[RustContextSpec]) -> Result<(), CoreError> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for context in contexts {
        if !is_valid_rust_context_name(&context.name) {
            return Err(CoreError::InvalidRustContextName {
                name: context.name.clone(),
            });
        }
        if !seen.insert(context.name.as_str()) {
            return Err(CoreError::DuplicateRustContextName {
                name: context.name.clone(),
            });
        }
    }
    Ok(())
}

/// Whether `name` is non-empty and every byte is an ASCII lowercase letter,
/// digit, `_`, or `-` (i.e. matches `[a-z0-9_-]+`).
fn is_valid_rust_context_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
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
            daemon: DaemonSection::default(),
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
        validate_rust_contexts(&file.rust.contexts)?;
        Ok(Self {
            version: file.config.version,
            repository: file.repository,
            cxx: file.cxx,
            rust: file.rust,
            scip: file.scip,
            daemon: file.daemon,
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
            daemon: self.daemon.clone(),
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
        assert_eq!(config.cxx.compile_commands, Vec::<PathBuf>::new());
        assert_eq!(config.cxx.pch, PchMode::Off);
        assert!(config.rust.enabled);
        assert!(!config.rust.run_build_scripts);
        assert_eq!(config.rust.workspace_root, PathBuf::from("."));
        assert_eq!(config.rust.contexts, Vec::<RustContextSpec>::new());
        assert_eq!(config.scip.indexes, Vec::<PathBuf>::new());
        assert!(!config.daemon.watch);
    }

    #[test]
    fn daemon_section_parses_watch_true() {
        let dir = temp_dir("daemon-watch-true");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[daemon]\nwatch = true\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert!(config.daemon.watch);
    }

    #[test]
    fn daemon_section_absent_defaults_to_watch_false() {
        let dir = temp_dir("daemon-section-absent");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert!(!config.daemon.watch);
    }

    #[test]
    fn daemon_section_rejects_unknown_key() {
        let dir = temp_dir("daemon-unknown-key");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[daemon]\nwatch = true\nbogus = 1\n",
        )
        .unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::ConfigParse { .. })
        ));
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
                compile_commands: vec![PathBuf::from("build/compile_commands.json")],
                pch: PchMode::Off,
            },
            rust: RustSection {
                enabled: true,
                workspace_root: PathBuf::from("."),
                run_build_scripts: true,
                contexts: Vec::new(),
            },
            scip: ScipSection {
                indexes: vec![PathBuf::from("index.scip")],
            },
            daemon: DaemonSection { watch: true },
        };

        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn cxx_compile_commands_single_string_parses() {
        let dir = temp_dir("cxx-cc-single-string");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[cxx]\ncompile_commands = \"build/compile_commands.json\"\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(
            config.cxx.compile_commands,
            vec![PathBuf::from("build/compile_commands.json")]
        );
    }

    #[test]
    fn cxx_compile_commands_array_parses() {
        let dir = temp_dir("cxx-cc-array");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[cxx]\ncompile_commands = [\"build/a/compile_commands.json\", \"build/b/compile_commands.json\"]\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(
            config.cxx.compile_commands,
            vec![
                PathBuf::from("build/a/compile_commands.json"),
                PathBuf::from("build/b/compile_commands.json"),
            ]
        );
    }

    #[test]
    fn cxx_compile_commands_empty_array_parses_as_disabled() {
        let dir = temp_dir("cxx-cc-empty-array");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[cxx]\ncompile_commands = []\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.cxx.compile_commands, Vec::<PathBuf>::new());
    }

    #[test]
    fn cxx_compile_commands_absent_parses_as_disabled() {
        let dir = temp_dir("cxx-cc-absent");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[cxx]\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.cxx.compile_commands, Vec::<PathBuf>::new());
    }

    #[test]
    fn cxx_compile_commands_single_entry_round_trips_as_plain_string() {
        let dir = temp_dir("cxx-cc-single-round-trip");
        let path = dir.join("config.toml");
        let mut config = Config::default_for("single");
        config.cxx.compile_commands = vec![PathBuf::from("build/compile_commands.json")];

        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("compile_commands = \"build/compile_commands.json\""),
            "expected a plain string, got:\n{text}"
        );

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn cxx_compile_commands_multi_entry_round_trips_as_array() {
        let dir = temp_dir("cxx-cc-multi-round-trip");
        let path = dir.join("config.toml");
        let mut config = Config::default_for("multi");
        config.cxx.compile_commands = vec![
            PathBuf::from("build/a/compile_commands.json"),
            PathBuf::from("build/b/compile_commands.json"),
        ];

        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("compile_commands = ["),
            "expected an array, got:\n{text}"
        );

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn cxx_compile_commands_empty_is_omitted_from_saved_output() {
        let dir = temp_dir("cxx-cc-empty-omitted");
        let path = dir.join("config.toml");
        let config = Config::default_for("empty-cxx");
        assert_eq!(config.cxx.compile_commands, Vec::<PathBuf>::new());

        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("compile_commands"),
            "expected no compile_commands key, got:\n{text}"
        );
    }

    #[test]
    fn cxx_pch_absent_defaults_to_off() {
        let dir = temp_dir("cxx-pch-absent");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[cxx]\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.cxx.pch, PchMode::Off);
    }

    #[test]
    fn cxx_pch_parses_auto() {
        let dir = temp_dir("cxx-pch-auto");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[cxx]\npch = \"auto\"\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.cxx.pch, PchMode::Auto);
    }

    #[test]
    fn cxx_pch_parses_off() {
        let dir = temp_dir("cxx-pch-off");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[cxx]\npch = \"off\"\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.cxx.pch, PchMode::Off);
    }

    #[test]
    fn cxx_pch_rejects_garbage_value() {
        let dir = temp_dir("cxx-pch-garbage");
        let path = dir.join("config.toml");
        fs::write(&path, "[config]\nversion = 1\n[cxx]\npch = \"bogus\"\n").unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::ConfigParse { .. })
        ));
    }

    #[test]
    fn cxx_pch_round_trips_through_save_and_load() {
        let dir = temp_dir("cxx-pch-round-trip");
        let path = dir.join("config.toml");
        let mut config = Config::default_for("pch-round-trip");
        config.cxx.pch = PchMode::Off;

        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.cxx.pch, PchMode::Off);
    }

    #[test]
    fn rust_contexts_round_trip_through_save_and_load() {
        let dir = temp_dir("rust-contexts-round-trip");
        let path = dir.join("config.toml");
        let config = Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                contexts: vec![
                    RustContextSpec {
                        name: "x86".to_string(),
                        features: vec!["arch-x86".to_string()],
                        no_default_features: true,
                        target: Some("x86_64-unknown-linux-gnu".to_string()),
                        packages: vec!["awkernel".to_string()],
                    },
                    RustContextSpec {
                        name: "aarch64".to_string(),
                        features: vec!["arch-aarch64".to_string()],
                        no_default_features: true,
                        target: Some("aarch64-unknown-linux-gnu".to_string()),
                        packages: Vec::new(),
                    },
                ],
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        };

        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn rejects_duplicate_rust_context_names() {
        let dir = temp_dir("rust-contexts-duplicate");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n\
             [[rust.contexts]]\nname = \"x86\"\n\
             [[rust.contexts]]\nname = \"x86\"\n",
        )
        .unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::DuplicateRustContextName { name }) if name == "x86"
        ));
    }

    #[test]
    fn rejects_invalid_rust_context_name() {
        let dir = temp_dir("rust-contexts-invalid-name");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[[rust.contexts]]\nname = \"Bad.Name\"\n",
        )
        .unwrap();

        assert!(matches!(
            Config::load(&path),
            Err(CoreError::InvalidRustContextName { name }) if name == "Bad.Name"
        ));
    }

    #[test]
    fn rust_context_packages_defaults_to_empty_when_absent() {
        let dir = temp_dir("rust-contexts-packages-default");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[config]\nversion = 1\n[[rust.contexts]]\nname = \"default-ish\"\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.rust.contexts.len(), 1);
        assert_eq!(config.rust.contexts[0].packages, Vec::<String>::new());
    }

    #[test]
    fn rust_context_packages_round_trip_through_save_and_load() {
        let dir = temp_dir("rust-contexts-packages-round-trip");
        let path = dir.join("config.toml");
        let config = Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                contexts: vec![RustContextSpec {
                    name: "x86".to_string(),
                    features: vec!["x86".to_string()],
                    no_default_features: true,
                    target: Some("targets/x86_64-kernel.json".to_string()),
                    packages: vec!["awkernel".to_string()],
                }],
                ..RustSection::default()
            },
            scip: ScipSection::default(),
            daemon: DaemonSection::default(),
        };

        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.rust.contexts[0].packages, vec!["awkernel"]);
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
