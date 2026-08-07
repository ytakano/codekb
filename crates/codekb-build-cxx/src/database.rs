//! Loading a Clang JSON Compilation Database
//! (<https://clang.llvm.org/docs/JSONCompilationDatabase.html>) into
//! normalized [`CxxBuildContext`] values (plan/codekb.md Phase 1: "C++
//! compilation-database ingestion").

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::context::CxxBuildContext;
use crate::error::CompileCommandsError;
use crate::normalize::build_context;
use crate::shell::split_shell_words;

/// One raw entry of a Clang JSON Compilation Database, before
/// normalization.
///
/// Deliberately does *not* set `#[serde(deny_unknown_fields)]`: real-world
/// compilation databases (Bazel, `CMake`, Buck) routinely carry extra
/// vendor-specific fields, which must be ignored rather than rejected.
#[derive(Debug, Deserialize)]
struct RawEntry {
    directory: String,
    file: String,
    #[serde(default)]
    arguments: Option<Vec<String>>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    output: Option<String>,
}

/// Resolve one entry's command line: `arguments` if present, otherwise a
/// conservative shell-word split of `command`.
fn argv_for_entry(entry: &RawEntry) -> Result<Vec<String>, CompileCommandsError> {
    let argv = match (&entry.arguments, &entry.command) {
        (Some(args), _) => args.clone(),
        (None, Some(command)) => {
            split_shell_words(command).map_err(|reason| CompileCommandsError::UnsupportedEntry {
                file: entry.file.clone(),
                reason,
            })?
        }
        (None, None) => {
            return Err(CompileCommandsError::UnsupportedEntry {
                file: entry.file.clone(),
                reason: "entry has neither `arguments` nor `command`".to_owned(),
            });
        }
    };
    if argv.is_empty() {
        return Err(CompileCommandsError::EmptyCommand {
            file: entry.file.clone(),
        });
    }
    Ok(argv)
}

/// Parse and normalize every entry of the Clang JSON Compilation Database
/// at `path`, preserving database order.
///
/// Supports both the `"arguments": [...]` and `"command": "..."` entry
/// forms. Duplicate entries — the same `file` normalizing to an identical
/// [`CxxBuildContext::identity_hash`] — are deduplicated; the same `file`
/// compiled multiple different ways (a multi-config database) keeps every
/// distinct context, since docs/semantic-model.md section 2.3 assigns
/// picking a default context set to a higher layer (`codekb init`), not
/// to ingestion.
///
/// # Errors
///
/// Returns [`CompileCommandsError::Io`] if `path` cannot be read,
/// [`CompileCommandsError::Json`] if its contents are not a valid
/// compilation database, [`CompileCommandsError::EmptyCommand`] if an
/// entry's command line has no tokens, and
/// [`CompileCommandsError::UnsupportedEntry`] if an entry has neither
/// `arguments` nor `command`, its `command` cannot be conservatively split
/// into shell words, or one of its flags requires a value that is not
/// present.
pub fn load_compilation_database(
    path: &Path,
) -> Result<Vec<CxxBuildContext>, CompileCommandsError> {
    let content = fs::read_to_string(path).map_err(|source| CompileCommandsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_compilation_database(&content, path)
}

/// The parsing and normalization core of [`load_compilation_database`],
/// split out so it can be exercised directly on an in-memory JSON string
/// (`path` is only used to attribute [`CompileCommandsError::Json`]).
pub(crate) fn parse_compilation_database(
    content: &str,
    path: &Path,
) -> Result<Vec<CxxBuildContext>, CompileCommandsError> {
    let entries: Vec<RawEntry> =
        serde_json::from_str(content).map_err(|source| CompileCommandsError::Json {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;

    let mut contexts = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let argv = argv_for_entry(&entry)?;
        // The spec makes `directory` the base for every relative path in the
        // entry, but says nothing about `directory` itself being relative.
        // Real databases written by hand (and our fixtures) sometimes use
        // ".", so anchor a relative `directory` at the database's own
        // location before it anchors anything else.
        let directory = anchor_directory(&entry.directory, path);
        let normalized = build_context(&directory, &entry.file, entry.output.as_deref(), &argv)?;
        let key = (normalized.main_file.clone(), normalized.identity_hash());
        if seen.insert(key) {
            contexts.push(normalized);
        }
    }
    Ok(contexts)
}

/// Resolves a relative entry `directory` against the compilation database's
/// own parent directory; absolute directories pass through unchanged.
fn anchor_directory(directory: &str, database_path: &Path) -> String {
    let dir = Path::new(directory);
    if dir.is_absolute() {
        return directory.to_owned();
    }
    let base = database_path.parent().unwrap_or_else(|| Path::new("."));
    // `directory` itself came out of a JSON string, so the only non-UTF-8
    // component can be the database path; a lossy rendering of that is
    // acceptable for the working-directory string.
    base.join(dir).to_string_lossy().into_owned()
}
