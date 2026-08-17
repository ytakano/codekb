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

/// Assembler source extensions a Clang JSON Compilation Database entry's
/// `file` can carry (`plan/codekb.md` item 43 DEFECT-A): `gen_compile_commands.py`-style
/// tooling -- notably the Linux kernel's -- emits
/// `compile_commands.json` entries for assembler translation units
/// alongside C/C++ ones. Clang can only ever fail to parse assembler as
/// C/C++ (it has no C/C++ grammar in common with GNU `as` syntax), so
/// [`parse_compilation_database`] excludes them at discovery rather than
/// interning a build context [`crate::CxxBuildContext`] that can never
/// succeed. Checked
/// case-sensitively against the entry's extension, matching GCC/Clang's own
/// convention: `.S` (preprocessed assembly, uppercase) and `.s` (plain
/// assembly, lowercase) are genuinely distinct, `.sx` is the analogous
/// glibc/BSD convention for position-independent assembly, and `.asm` covers
/// NASM/MASM-style sources some non-GNU build systems emit.
const ASSEMBLY_EXTENSIONS: [&str; 4] = ["S", "s", "sx", "asm"];

/// Whether `file`'s extension marks it as an assembler source -- see
/// [`ASSEMBLY_EXTENSIONS`]'s doc comment. A `file` with no extension at all
/// (or one that is not valid Unicode) is never assembly.
fn is_assembly_source(file: &str) -> bool {
    std::path::Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ASSEMBLY_EXTENSIONS.contains(&ext))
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

/// [`load_compilation_database`]'s result: every non-assembly entry's
/// normalized [`CxxBuildContext`], plus how many entries were excluded
/// because their source is assembler, not C/C++ (`plan/codekb.md` item 43
/// DEFECT-A). Mirrors `codekb-build-rust`'s `DiscoveredContexts`/
/// `excluded_targets` shape: a caller that persists
/// [`Self::excluded_assembly`] (`codekb-cli`'s `commands::update::decide_cxx`)
/// can surface this structural blind spot in coverage metadata instead of
/// leaving it invisible, exactly as the Rust side already does for its own
/// `test`/`bench`/`example`/`custom-build` exclusions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedCompilationDatabase {
    /// The normalized, deduplicated build contexts, in database order.
    pub contexts: Vec<CxxBuildContext>,
    /// How many entries were excluded from `contexts` because their source
    /// is an assembler extension (`.S`/`.s`/`.sx`/`.asm`).
    pub excluded_assembly: u32,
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
/// to ingestion. An entry whose `file` is an assembler source (`.S`/`.s`/
/// `.sx`/`.asm`) is excluded entirely -- never normalized, never
/// interned -- and counted in the returned
/// [`LoadedCompilationDatabase::excluded_assembly`] instead
/// (`plan/codekb.md` item 43 DEFECT-A): Clang has no C/C++ grammar in
/// common with GNU `as` syntax, so a build context for one of these entries
/// could only ever fail to parse.
///
/// # Errors
///
/// Returns [`CompileCommandsError::Io`] if `path` cannot be read,
/// [`CompileCommandsError::Json`] if its contents are not a valid
/// compilation database, [`CompileCommandsError::EmptyCommand`] if an
/// entry's command line has no tokens,
/// [`CompileCommandsError::UnsupportedEntry`] if an entry has neither
/// `arguments` nor `command`, its `command` cannot be conservatively split
/// into shell words, or one of its flags requires a value that is not
/// present, and [`CompileCommandsError::ExcludedAssemblyCountOverflow`] if
/// the excluded-assembly count would not fit a `u32`.
pub fn load_compilation_database(
    path: &Path,
) -> Result<LoadedCompilationDatabase, CompileCommandsError> {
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
) -> Result<LoadedCompilationDatabase, CompileCommandsError> {
    let entries: Vec<RawEntry> =
        serde_json::from_str(content).map_err(|source| CompileCommandsError::Json {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;

    let mut contexts = Vec::new();
    let mut seen = HashSet::new();
    let mut excluded_assembly: u32 = 0;
    for entry in entries {
        if is_assembly_source(&entry.file) {
            excluded_assembly = excluded_assembly
                .checked_add(1)
                .ok_or(CompileCommandsError::ExcludedAssemblyCountOverflow)?;
            continue;
        }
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
    Ok(LoadedCompilationDatabase {
        contexts,
        excluded_assembly,
    })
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
