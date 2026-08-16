//! Semantic fixture harness and golden outputs.
//!
//! Fixture projects live under `fixtures/{cxx,rust}/<feature>/` at the
//! repository root, outside the Cargo workspace. Each fixture is a standalone
//! build accompanied by `expected/facts.toml`, a set of assertions about the
//! semantic facts an extractor must produce for that feature. Expected files
//! are deliberately partial: they pin down the facts the feature is about,
//! and extractors are free to produce more.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

mod check;

pub use check::{BatchView, TRANSLATION_UNIT_PLACEHOLDER, check};

/// Errors produced while discovering or parsing fixtures.
#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error("failed to read {path}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse {path}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("fixture {path} declares language {declared:?} but lives under {actual:?}")]
    LanguageMismatch {
        path: PathBuf,
        declared: FixtureLanguage,
        actual: FixtureLanguage,
    },
    #[error("unsupported expected-facts schema version {found} in {path} (supported: {supported})")]
    UnsupportedSchema {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
}

/// The expected-facts schema version this harness understands.
pub const SUPPORTED_SCHEMA: u32 = 1;

/// Language of a fixture project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureLanguage {
    Cxx,
    Rust,
}

impl FixtureLanguage {
    /// Directory name under `fixtures/` for this language.
    #[must_use]
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Cxx => "cxx",
            Self::Rust => "rust",
        }
    }
}

/// One fixture project with its parsed expectations.
#[derive(Debug)]
pub struct Fixture {
    /// Feature name; equals the fixture directory name.
    pub name: String,
    /// Language subtree the fixture lives in.
    pub language: FixtureLanguage,
    /// Absolute path to the fixture project directory.
    pub dir: PathBuf,
    /// Parsed contents of `expected/facts.toml`.
    pub expected: ExpectedFacts,
}

/// Root of `expected/facts.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedFacts {
    /// Schema version of the expected-facts format.
    pub schema: u32,
    /// Language the fixture exercises.
    pub language: FixtureLanguage,
    /// Feature under test; must match the directory name.
    pub feature: String,
    /// Free-form note on what the fixture demonstrates.
    #[serde(default)]
    pub note: Option<String>,
    /// Symbols that must exist.
    #[serde(default, rename = "symbol")]
    pub symbols: Vec<ExpectedSymbol>,
    /// Non-call relations that must exist.
    #[serde(default, rename = "relation")]
    pub relations: Vec<ExpectedRelation>,
    /// Call sites that must exist with the stated resolution.
    #[serde(default, rename = "call")]
    pub calls: Vec<ExpectedCall>,
    /// Sites that must be recorded as unresolved, with reasons.
    #[serde(default, rename = "unresolved")]
    pub unresolved: Vec<ExpectedUnresolved>,
}

/// A symbol the extractor must produce.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedSymbol {
    /// Canonical semantic path (see docs/semantic-model.md section 4.3).
    pub path: String,
    /// Core symbol kind in `snake_case` (e.g. `"method"`, `"trait"`, `"class"`).
    pub kind: String,
    /// Whether a definition (not just declarations) must be found.
    #[serde(default)]
    pub has_definition: Option<bool>,
    /// The symbol's own precise [`codekb_schema::Language`] in
    /// `snake_case` (e.g. `"c"`, `"cxx"`, `"rust"`) -- subset semantics like
    /// `has_definition`: checked only when given, so a fixture predating
    /// this field is unaffected. Distinct from this fixture's own
    /// [`FixtureLanguage`] header field, which names the harness subtree
    /// (`fixtures/cxx/` vs. `fixtures/rust/`), not any individual symbol's
    /// language -- a `fixtures/cxx/` fixture can assert `language = "c"` on
    /// one symbol and `language = "cxx"` on another (see
    /// `fixtures/cxx/c_basics`).
    #[serde(default)]
    pub language: Option<String>,
}

/// A non-call relation edge the extractor must produce.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedRelation {
    /// Relation kind in `snake_case` (e.g. `"overrides"`, `"implements"`).
    pub kind: String,
    /// Semantic path of the subject.
    pub from: String,
    /// Semantic path of the object.
    pub to: String,
}

/// A call site the extractor must produce.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCall {
    /// Semantic path of the calling symbol.
    pub caller: String,
    /// Dispatch kind in `snake_case` (e.g. `"direct"`, `"cxx_virtual"`).
    pub dispatch: String,
    /// Resolution state: `"exact"`, `"candidate_set"`, or `"unresolved"`.
    pub resolution: String,
    /// Statically declared target for dynamic dispatch, when applicable.
    #[serde(default)]
    pub declared_target: Option<String>,
    /// Static receiver type, when applicable.
    #[serde(default)]
    pub receiver_type: Option<String>,
    /// Required completeness when resolution is `"candidate_set"`.
    #[serde(default)]
    pub completeness: Option<String>,
    /// Target edges that must exist for this call site.
    #[serde(default)]
    pub targets: Vec<ExpectedCallTarget>,
}

/// One required target edge of an expected call.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCallTarget {
    /// Semantic path of the target symbol.
    pub symbol: String,
    /// Edge modality: "must" or "may".
    pub modality: String,
}

/// A site that must be recorded as unresolved.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedUnresolved {
    /// Semantic path of the enclosing symbol.
    pub within: String,
    /// `ResolutionFailure` reason in `snake_case`
    /// (e.g. `"unknown_function_pointer_target"`).
    pub reason: String,
}

/// Discover and parse every fixture under `<repo_root>/fixtures`.
///
/// Returns fixtures sorted by (language, name) so output is deterministic.
/// A missing `fixtures/` directory or language subtree yields an empty or
/// partial list rather than an error, so the harness works while the matrix
/// is still being populated.
///
/// # Errors
///
/// Returns a [`FixtureError`] when a fixture directory cannot be read, its
/// `expected/facts.toml` is missing or malformed, its schema version is
/// unsupported, or its declared language contradicts its location.
pub fn discover(repo_root: &Path) -> Result<Vec<Fixture>, FixtureError> {
    let mut fixtures = Vec::new();
    for language in [FixtureLanguage::Cxx, FixtureLanguage::Rust] {
        let lang_dir = repo_root.join("fixtures").join(language.dir_name());
        if !lang_dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&lang_dir).map_err(|source| FixtureError::Io {
            path: lang_dir.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| FixtureError::Io {
                path: lang_dir.clone(),
                source,
            })?;
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            fixtures.push(load_fixture(language, &dir)?);
        }
    }
    fixtures
        .sort_by(|a, b| (a.language.dir_name(), &a.name).cmp(&(b.language.dir_name(), &b.name)));
    Ok(fixtures)
}

/// Parse a single fixture directory.
fn load_fixture(language: FixtureLanguage, dir: &Path) -> Result<Fixture, FixtureError> {
    let expected_path = dir.join("expected").join("facts.toml");
    let text = fs::read_to_string(&expected_path).map_err(|source| FixtureError::Io {
        path: expected_path.clone(),
        source,
    })?;
    let expected: ExpectedFacts = toml::from_str(&text).map_err(|source| FixtureError::Parse {
        path: expected_path.clone(),
        source: Box::new(source),
    })?;
    if expected.schema != SUPPORTED_SCHEMA {
        return Err(FixtureError::UnsupportedSchema {
            path: expected_path,
            found: expected.schema,
            supported: SUPPORTED_SCHEMA,
        });
    }
    if expected.language != language {
        return Err(FixtureError::LanguageMismatch {
            path: expected_path,
            declared: expected.language,
            actual: language,
        });
    }
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Fixture {
        name,
        language,
        dir: dir.to_path_buf(),
        expected,
    })
}

/// Locate the repository root from this crate's manifest directory.
#[must_use]
pub fn repo_root() -> PathBuf {
    // crates/codekb-fixtures -> crates -> repo root
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn write_fixture(root: &Path, lang: &str, name: &str, contents: &str) {
        let dir = root.join("fixtures").join(lang).join(name).join("expected");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("facts.toml"), contents).unwrap();
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("codekb-fixtures-test-{tag}-{}", std::process::id()));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean
        }
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn missing_fixtures_dir_is_empty() {
        let root = temp_root("empty");
        assert!(discover(&root).unwrap().is_empty());
    }

    #[test]
    fn parses_full_expected_file() {
        let root = temp_root("full");
        write_fixture(
            &root,
            "cxx",
            "virtual_override",
            r#"
schema = 1
language = "cxx"
feature = "virtual_override"
note = "virtual dispatch produces a candidate set"

[[symbol]]
path = "app::Base::run"
kind = "method"
has_definition = true

[[relation]]
kind = "overrides"
from = "app::Derived::run"
to = "app::Base::run"

[[call]]
caller = "app::invoke"
dispatch = "cxx_virtual"
resolution = "candidate_set"
declared_target = "app::Base::run"
receiver_type = "app::Base"
completeness = "repository_local"
targets = [
    { symbol = "app::Derived::run", modality = "may" },
    { symbol = "app::Base::run", modality = "may" },
]

[[unresolved]]
within = "app::indirect"
reason = "unknown_function_pointer_target"
"#,
        );
        let fixtures = discover(&root).unwrap();
        assert_eq!(fixtures.len(), 1);
        let f = &fixtures[0];
        assert_eq!(f.name, "virtual_override");
        assert_eq!(f.language, FixtureLanguage::Cxx);
        assert_eq!(f.expected.symbols.len(), 1);
        assert_eq!(f.expected.relations.len(), 1);
        assert_eq!(f.expected.calls.len(), 1);
        assert_eq!(f.expected.calls[0].targets.len(), 2);
        assert_eq!(f.expected.unresolved.len(), 1);
    }

    #[test]
    fn rejects_language_mismatch() {
        let root = temp_root("mismatch");
        write_fixture(
            &root,
            "rust",
            "modules",
            "schema = 1\nlanguage = \"cxx\"\nfeature = \"modules\"\n",
        );
        assert!(matches!(
            discover(&root),
            Err(FixtureError::LanguageMismatch { .. })
        ));
    }

    #[test]
    fn rejects_unknown_schema() {
        let root = temp_root("schema");
        write_fixture(
            &root,
            "rust",
            "modules",
            "schema = 99\nlanguage = \"rust\"\nfeature = \"modules\"\n",
        );
        assert!(matches!(
            discover(&root),
            Err(FixtureError::UnsupportedSchema { found: 99, .. })
        ));
    }

    #[test]
    fn rejects_unknown_fields() {
        let root = temp_root("unknown");
        write_fixture(
            &root,
            "rust",
            "modules",
            "schema = 1\nlanguage = \"rust\"\nfeature = \"modules\"\nbogus = true\n",
        );
        assert!(matches!(discover(&root), Err(FixtureError::Parse { .. })));
    }

    #[test]
    fn fixtures_sorted_deterministically() {
        let root = temp_root("sort");
        for (lang, name) in [
            ("rust", "modules"),
            ("cxx", "macros"),
            ("cxx", "inheritance"),
        ] {
            write_fixture(
                &root,
                lang,
                name,
                &format!("schema = 1\nlanguage = \"{lang}\"\nfeature = \"{name}\"\n"),
            );
        }
        let names: Vec<_> = discover(&root)
            .unwrap()
            .into_iter()
            .map(|f| format!("{}/{}", f.language.dir_name(), f.name))
            .collect();
        assert_eq!(names, ["cxx/inheritance", "cxx/macros", "rust/modules"]);
    }
}
