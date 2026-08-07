//! Builds one temp repository merging every fixture under a `fixtures/cxx`
//! directory into a single `compile_commands.json`, for `codekb update`
//! timing (see [`crate::timing`]).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::BenchError;

/// Copies every fixture subdirectory of `fixtures_cxx_dir` into its own
/// subdirectory of `repo_dir` (named after the fixture) and writes a merged
/// `<repo_dir>/compile_commands.json` whose entries' `directory` field
/// points at each fixture's own copied subdirectory.
///
/// Only `directory` needs adjusting: `codekb-build-cxx`'s loader resolves a
/// relative entry's `file`/`command` paths against `directory`
/// (`codekb-build-cxx/src/database.rs`'s `anchor_directory`), so leaving an
/// absolute, fixture-specific `directory` on each merged entry keeps every
/// other field exactly as the fixture wrote it.
///
/// Returns the number of fixtures merged (subdirectories that had their own
/// `compile_commands.json`; anything else under `fixtures_cxx_dir` is
/// skipped).
///
/// # Errors
///
/// Returns [`BenchError::Io`] if `fixtures_cxx_dir` cannot be read, a
/// fixture cannot be copied, or the merged database cannot be written, or
/// [`BenchError::Json`] if a fixture's own `compile_commands.json` is not a
/// valid JSON array.
pub fn build_merged_cxx_repo(
    fixtures_cxx_dir: &Path,
    repo_dir: &Path,
) -> Result<usize, BenchError> {
    fs::create_dir_all(repo_dir).map_err(|source| BenchError::Io {
        path: repo_dir.to_path_buf(),
        source,
    })?;

    let mut fixture_dirs: Vec<PathBuf> = fs::read_dir(fixtures_cxx_dir)
        .map_err(|source| BenchError::Io {
            path: fixtures_cxx_dir.to_path_buf(),
            source,
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // Deterministic merge order, independent of the OS directory listing
    // order.
    fixture_dirs.sort();

    let mut merged = Vec::new();
    let mut fixture_count = 0_usize;
    for fixture_dir in fixture_dirs {
        let Some(name) = fixture_dir.file_name() else {
            continue;
        };
        let compile_commands_path = fixture_dir.join("compile_commands.json");
        if !compile_commands_path.is_file() {
            continue;
        }

        let dest_dir = repo_dir.join(name);
        copy_dir_recursive(&fixture_dir, &dest_dir)?;

        let entries = load_entries(&compile_commands_path)?;
        let dest_dir_str = dest_dir.to_string_lossy().into_owned();
        for mut entry in entries {
            if let Value::Object(map) = &mut entry {
                map.insert("directory".to_owned(), Value::String(dest_dir_str.clone()));
            }
            merged.push(entry);
        }
        fixture_count = fixture_count
            .checked_add(1)
            .ok_or_else(|| BenchError::Internal("fixture counter overflowed".to_owned()))?;
    }

    write_merged(repo_dir, &merged)?;
    Ok(fixture_count)
}

/// Reads and parses one fixture's `compile_commands.json` as a bare JSON
/// array of entries (not validated further -- this harness only rewrites
/// `directory`, it never interprets the rest of an entry itself).
fn load_entries(path: &Path) -> Result<Vec<Value>, BenchError> {
    let text = fs::read_to_string(path).map_err(|source| BenchError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| BenchError::Json {
        path: path.to_path_buf(),
        source: Box::new(source),
    })
}

/// Writes `entries` as `<repo_dir>/compile_commands.json`.
fn write_merged(repo_dir: &Path, entries: &[Value]) -> Result<(), BenchError> {
    let merged_path = repo_dir.join("compile_commands.json");
    let text = serde_json::to_string_pretty(entries).map_err(|source| BenchError::Json {
        path: merged_path.clone(),
        source: Box::new(source),
    })?;
    fs::write(&merged_path, text).map_err(|source| BenchError::Io {
        path: merged_path,
        source,
    })
}

/// Recursively copies every file under `src` into `dst` (created if
/// necessary), preserving the directory structure.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), BenchError> {
    fs::create_dir_all(dst).map_err(|source| BenchError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    let entries = fs::read_dir(src).map_err(|source| BenchError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| BenchError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let file_type = entry.file_type().map_err(|source| BenchError::Io {
            path: entry.path(),
            source,
        })?;
        let dest_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            fs::copy(entry.path(), &dest_path).map_err(|source| BenchError::Io {
                path: entry.path(),
                source,
            })?;
        }
    }
    Ok(())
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
        let dir = std::env::temp_dir().join(format!(
            "codekb-bench-merge-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        dir
    }

    fn write_fixture(fixtures_dir: &Path, name: &str, directory: &str, file: &str) {
        let dir = fixtures_dir.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src").join("main.cpp"),
            "int main() { return 0; }\n",
        )
        .unwrap();
        fs::write(
            dir.join("compile_commands.json"),
            format!(
                r#"[{{"directory": "{directory}", "file": "{file}", "arguments": ["clang++", "-c", "{file}"]}}]"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn merges_two_fixtures_and_rewrites_directory() {
        let root = temp_dir("two-fixtures");
        let fixtures_dir = root.join("fixtures");
        write_fixture(&fixtures_dir, "alpha", ".", "src/main.cpp");
        write_fixture(&fixtures_dir, "beta", ".", "src/main.cpp");

        let repo_dir = root.join("repo");
        let count = build_merged_cxx_repo(&fixtures_dir, &repo_dir).unwrap();
        assert_eq!(count, 2);

        assert!(
            repo_dir
                .join("alpha")
                .join("src")
                .join("main.cpp")
                .is_file()
        );
        assert!(repo_dir.join("beta").join("src").join("main.cpp").is_file());

        let merged_text = fs::read_to_string(repo_dir.join("compile_commands.json")).unwrap();
        let merged: Vec<Value> = serde_json::from_str(&merged_text).unwrap();
        assert_eq!(merged.len(), 2);
        for entry in &merged {
            let directory = entry.get("directory").and_then(Value::as_str).unwrap();
            assert!(
                directory.ends_with("alpha") || directory.ends_with("beta"),
                "unexpected directory: {directory}"
            );
        }
    }

    #[test]
    fn skips_subdirectories_without_a_compile_commands_json() {
        let root = temp_dir("skip-non-fixture");
        let fixtures_dir = root.join("fixtures");
        write_fixture(&fixtures_dir, "alpha", ".", "src/main.cpp");
        fs::create_dir_all(fixtures_dir.join("not_a_fixture")).unwrap();

        let repo_dir = root.join("repo");
        let count = build_merged_cxx_repo(&fixtures_dir, &repo_dir).unwrap();
        assert_eq!(count, 1);
    }
}
