//! Repository root discovery and path-safety helpers.

use std::path::{Component, Path, PathBuf};

use crate::error::CoreError;

/// Name of the directory that marks an initialized `codekb` repository.
pub const CODEKB_DIR_NAME: &str = ".codekb";

/// Name of the configuration file inside [`CODEKB_DIR_NAME`].
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Name of the snapshot database file inside [`CODEKB_DIR_NAME`].
pub const DB_FILE_NAME: &str = "codekb.sqlite3";

/// Name of the advisory cross-process lock file inside [`CODEKB_DIR_NAME`]
/// that serializes concurrent `codekb update` invocations (plan/codekb.md
/// item 16, Phase 0; see [`crate::acquire_update_lock`]).
pub const UPDATE_LOCK_FILE_NAME: &str = "update.lock";

/// Name of the Unix domain socket inside [`CODEKB_DIR_NAME`] the resident
/// daemon (`codekb daemon run`) listens on (plan/codekb.md item 17, Phase
/// B'-2). `$CODEKB_SOCKET` overrides this path entirely; that override is
/// resolved by the CLI/daemon layer (`codekb-cli`), not here -- this crate
/// only names the repository-relative default.
pub const DAEMON_SOCKET_FILE_NAME: &str = "codekb.sock";

/// Name of the file inside [`CODEKB_DIR_NAME`] the resident daemon writes
/// its process id to while running (plan/codekb.md item 17, Phase B'-2).
pub const DAEMON_PID_FILE_NAME: &str = "daemon.pid";

/// Name of the directory inside [`CODEKB_DIR_NAME`] that holds derived,
/// disposable caches -- currently just `codekb-graph`'s per-snapshot
/// on-disk `CallGraph` cache (plan/codekb.md item 18, Phase C-1). Nothing
/// under this directory is authoritative: it may be deleted at any time
/// (the next reader simply rebuilds whatever it needed) and `codekb update`
/// removes each entry belonging to a garbage-collected snapshot.
pub const GRAPH_CACHE_DIR_NAME: &str = "cache";

/// The root directory of an initialized `codekb` repository.
///
/// A `RepoRoot` is a validated (or, via [`RepoRoot::new_unchecked`],
/// deliberately unvalidated) path to the directory that contains the
/// repository's `.codekb/` state directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoRoot(PathBuf);

impl RepoRoot {
    /// Wrap `path` as a repository root without checking that a `.codekb/`
    /// directory exists there.
    ///
    /// Intended for tests and for tools (such as `codekb init`) that are
    /// about to create the `.codekb/` directory themselves. Prefer
    /// [`RepoRoot::discover`] whenever the repository is expected to already
    /// exist.
    #[must_use]
    pub fn new_unchecked(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Walk upward from `start`, returning the first ancestor (inclusive of
    /// `start` itself) that contains a `.codekb/` directory.
    ///
    /// `start` is not otherwise canonicalized: callers that need a
    /// filesystem-canonical result (for example to resolve symlinks) must
    /// canonicalize `start` themselves before calling this function.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotARepository`] if no ancestor of `start`
    /// (including `start`) contains a `.codekb/` directory.
    pub fn discover(start: &Path) -> Result<Self, CoreError> {
        let mut current = start.to_path_buf();
        loop {
            if current.join(CODEKB_DIR_NAME).is_dir() {
                return Ok(Self(current));
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => {
                    return Err(CoreError::NotARepository {
                        path: start.to_path_buf(),
                    });
                }
            }
        }
    }

    /// The repository root path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The repository's `.codekb/` state directory.
    #[must_use]
    pub fn codekb_dir(&self) -> PathBuf {
        self.0.join(CODEKB_DIR_NAME)
    }

    /// The repository's `.codekb/config.toml` configuration file.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.codekb_dir().join(CONFIG_FILE_NAME)
    }

    /// The repository's `.codekb/codekb.sqlite3` snapshot database.
    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        self.codekb_dir().join(DB_FILE_NAME)
    }

    /// The repository's `.codekb/update.lock` advisory lock file (Phase 0:
    /// mutual exclusion for concurrent `codekb update` processes; see
    /// [`crate::acquire_update_lock`]/[`crate::try_acquire_update_lock`]).
    #[must_use]
    pub fn update_lock_path(&self) -> PathBuf {
        self.codekb_dir().join(UPDATE_LOCK_FILE_NAME)
    }

    /// The repository's default `.codekb/codekb.sock` daemon socket path
    /// (Phase B'-2). Callers that want to honor `$CODEKB_SOCKET` must check
    /// that environment variable themselves before falling back to this
    /// path -- see this module's doc comment.
    #[must_use]
    pub fn daemon_socket_path(&self) -> PathBuf {
        self.codekb_dir().join(DAEMON_SOCKET_FILE_NAME)
    }

    /// The repository's `.codekb/daemon.pid` file path (Phase B'-2): holds
    /// the resident daemon's process id while it is running.
    #[must_use]
    pub fn daemon_pid_path(&self) -> PathBuf {
        self.codekb_dir().join(DAEMON_PID_FILE_NAME)
    }

    /// The repository's `.codekb/cache` directory (plan/codekb.md item 18,
    /// Phase C-1): where `codekb-graph`'s per-snapshot on-disk `CallGraph`
    /// cache lives. The directory is created lazily by the first cache
    /// write, not by this accessor -- callers that need it to exist ahead
    /// of time must create it themselves.
    #[must_use]
    pub fn graph_cache_dir(&self) -> PathBuf {
        self.codekb_dir().join(GRAPH_CACHE_DIR_NAME)
    }

    /// Returns `true` iff `candidate`, after lexical normalization, stays
    /// under this repository root (also lexically normalized).
    ///
    /// Normalization here is purely lexical: `.` components are dropped and
    /// `..` components are resolved against the preceding component without
    /// touching the filesystem. This function does **not** resolve
    /// symlinks; a candidate that lexically stays under the root can still
    /// escape it via a symlink at I/O time. Callers that hand a path to the
    /// filesystem must additionally canonicalize it (for example with
    /// `fs::canonicalize`) and re-check containment against a canonicalized
    /// root before using it.
    ///
    /// A `candidate` that is not absolute (or not rooted the same way as
    /// this repository root) will not be reported as contained, since a
    /// relative path cannot lexically start with an absolute root.
    #[must_use]
    pub fn contains(&self, candidate: &Path) -> bool {
        let root = normalize_lexically(&self.0);
        let candidate = normalize_lexically(candidate);
        candidate.starts_with(&root)
    }
}

/// Lexically resolve `.` and `..` components of `path` without touching the
/// filesystem.
///
/// A `..` that would climb above a root or path prefix is dropped (mirroring
/// how the OS treats `/..` as `/`); a `..` with nothing to cancel in a
/// relative path is preserved.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::CurDir | Component::ParentDir) | None => {
                    stack.push(component);
                }
            },
            other => stack.push(other),
        }
    }
    stack.into_iter().collect()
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
    use std::fs;

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "codekb-core-repo-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn discover_finds_root_from_nested_dir() {
        let root = temp_root("discover-found");
        fs::create_dir_all(root.join(".codekb")).unwrap();
        let nested = root.join("a").join("b").join("c");
        fs::create_dir_all(&nested).unwrap();

        let found = RepoRoot::discover(&nested).unwrap();
        assert_eq!(found.path(), root);
    }

    #[test]
    fn discover_errors_when_not_a_repository() {
        let root = temp_root("discover-missing");
        let nested = root.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();

        // Nothing under `nested` (nor, in a normal test environment, any
        // ancestor up to the filesystem root) has a `.codekb` directory.
        assert!(matches!(
            RepoRoot::discover(&nested),
            Err(CoreError::NotARepository { .. })
        ));
    }

    #[test]
    fn accessors_compute_expected_paths() {
        let root = temp_root("accessors");
        let repo = RepoRoot::new_unchecked(root.clone());
        assert_eq!(repo.path(), root);
        assert_eq!(repo.codekb_dir(), root.join(".codekb"));
        assert_eq!(repo.config_path(), root.join(".codekb").join("config.toml"));
        assert_eq!(repo.db_path(), root.join(".codekb").join("codekb.sqlite3"));
        assert_eq!(
            repo.update_lock_path(),
            root.join(".codekb").join("update.lock")
        );
        assert_eq!(
            repo.daemon_socket_path(),
            root.join(".codekb").join("codekb.sock")
        );
        assert_eq!(
            repo.daemon_pid_path(),
            root.join(".codekb").join("daemon.pid")
        );
        assert_eq!(repo.graph_cache_dir(), root.join(".codekb").join("cache"));
    }

    #[test]
    fn contains_sub_path_is_true() {
        let root = temp_root("contains-sub");
        let repo = RepoRoot::new_unchecked(root.clone());
        assert!(repo.contains(&root.join("sub").join("file")));
    }

    #[test]
    fn contains_parent_escape_is_false() {
        let root = temp_root("contains-escape");
        let repo = RepoRoot::new_unchecked(root.clone());
        assert!(!repo.contains(&root.join("..").join("evil")));
    }

    #[test]
    fn contains_unrelated_absolute_path_is_false() {
        let root = temp_root("contains-unrelated");
        let repo = RepoRoot::new_unchecked(root);
        assert!(!repo.contains(Path::new("/definitely/not/the/repo")));
    }

    #[test]
    fn contains_internal_dotdot_that_stays_inside_is_true() {
        let root = temp_root("contains-internal-dotdot");
        let repo = RepoRoot::new_unchecked(root.clone());
        assert!(repo.contains(&root.join("a").join("..").join("b")));
    }
}
