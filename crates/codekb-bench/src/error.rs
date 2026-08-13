//! Errors produced by the `codekb-bench` harness.

use std::path::PathBuf;
use std::process::ExitStatus;

/// Errors produced by [`crate::run_timing_bench`], [`crate::run_accuracy_bench`],
/// [`crate::build_merged_cxx_repo`], and [`crate::write_json_report`].
///
/// `#[non_exhaustive]` so a future refinement can add a variant without
/// breaking downstream `match` expressions.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    /// A filesystem operation failed.
    #[error("I/O error at {path:?}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A JSON value could not be parsed or serialized.
    #[error("invalid JSON at {path:?}")]
    Json {
        path: PathBuf,
        #[source]
        source: Box<serde_json::Error>,
    },

    /// A subprocess (`codekb`) could not be started.
    #[error("failed to spawn: {command}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },

    /// A subprocess exited with a non-zero status.
    #[error("`{command}` exited with {status}\n--- stderr ---\n{stderr}")]
    CommandFailed {
        command: String,
        status: ExitStatus,
        stderr: String,
    },

    /// The `codekb` binary could not be located. See
    /// [`crate::CODEKB_BIN_ENV_VAR`].
    #[error(
        "could not locate the `codekb` binary; run `cargo build` first, or set \
         CODEKB_BENCH_CODEKB_BIN"
    )]
    CodekbBinaryNotFound,

    /// The `codekb-clang-driver` binary could not be located. See
    /// [`codekb_extract_cxx::DRIVER_ENV_VAR`].
    #[error(
        "could not locate codekb-clang-driver; run tools/build-clang-driver.sh first, or set \
         CODEKB_CLANG_DRIVER"
    )]
    ClangDriverNotFound,

    /// A subprocess's `--json` output did not have the shape this harness
    /// expected (for example, an empty `results` array where at least one
    /// entry was needed to discover a symbol id to query further).
    #[error("unexpected JSON shape in the output of `{command}`")]
    ResponseShape { command: String },

    /// An internal invariant (e.g. a non-empty sample set for a min/median
    /// computation) did not hold. Modeled as a typed error rather than a
    /// panic per the project's hardening rules, even though it documents a
    /// case this code believes cannot occur.
    #[error("internal invariant violated in codekb-bench: {0}")]
    Internal(String),

    /// Discovering or parsing the fixture matrix failed.
    #[error(transparent)]
    Fixture(#[from] codekb_fixtures::FixtureError),

    /// Loading a fixture's own `compile_commands.json` failed.
    #[error(transparent)]
    CompileCommands(#[from] codekb_build_cxx::CompileCommandsError),

    /// A `codekb-store` operation failed while building or reading a
    /// synthetic corpus (`crate::synthetic`) or one of the micro metrics.
    #[error(transparent)]
    Store(#[from] codekb_store::StoreError),

    /// Normalizing a synthetic snapshot failed.
    #[error(transparent)]
    Normalize(#[from] codekb_normalize::NormalizeError),

    /// Validating a synthetic snapshot failed.
    #[error(transparent)]
    Validate(#[from] codekb_validate::ValidateError),

    /// Loading or querying a synthetic snapshot's call graph failed.
    #[error(transparent)]
    Graph(#[from] codekb_graph::GraphError),

    /// Extracting or evaluating Ascent logic inputs failed.
    #[error(transparent)]
    Logic(#[from] codekb_logic::LogicError),

    /// A `codekb-query` service call failed.
    #[error(transparent)]
    Query(#[from] codekb_query::QueryError),

    /// A baseline file (`crate::baseline`) could not be read or written.
    #[error("baseline I/O error at {path:?}")]
    BaselineIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A baseline file's contents were not valid JSON in the expected shape.
    #[error("invalid baseline JSON at {path:?}")]
    BaselineJson {
        path: PathBuf,
        #[source]
        source: Box<serde_json::Error>,
    },

    /// Discovering a repository, or loading its `.codekb/config.toml`,
    /// failed (`crate::eval`).
    #[error(transparent)]
    Core(#[from] codekb_core::CoreError),

    /// `codekb-bench eval` was run against a repository with no active
    /// snapshot (mirrors `codekb-cli`'s own `NoActiveSnapshot` message).
    #[error("no active snapshot; run codekb update")]
    NoActiveSnapshot,

    /// The `codekb-ra-worker` binary could not be located. See
    /// [`codekb_extract_rust::WORKER_ENV_VAR`].
    #[error(
        "could not locate codekb-ra-worker; run `cargo build -p codekb-ra-worker` first, or set \
         CODEKB_RA_WORKER"
    )]
    RaWorkerNotFound,

    /// The `codekb-ra-worker --oracle` subprocess produced a stdout line
    /// this harness could not parse as its documented response JSON, or
    /// produced a different number of response lines than requests were
    /// sent (both would indicate a `codekb-ra-worker --oracle` protocol
    /// defect, not a normal eval outcome).
    #[error("oracle protocol violation: {0}")]
    OracleProtocol(String),

    /// An `eval --labels` file's contents were not valid TOML in the
    /// documented shape (schema version, `[[case]]` tables; unknown fields
    /// rejected) -- see `crate::eval`'s labels-file-format doc comment.
    #[error("invalid labels TOML at {path:?}")]
    LabelsToml {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    /// An `eval --labels` file declared a `schema` version this harness
    /// does not understand.
    #[error("unsupported labels schema {found} at {path:?} (expected {expected})")]
    LabelsSchema {
        path: PathBuf,
        found: u32,
        expected: u32,
    },

    /// A labeled case named a `query` other than `"callers"`, the only
    /// query the labeled-sample check supports today.
    #[error("labeled case '{target}': unsupported query '{query}' (only \"callers\" is supported)")]
    LabelsQuery { target: String, query: String },

    /// A labeled case's `target` symbol did not resolve against the
    /// snapshot. A hard error rather than an excluded case: the labels
    /// dataset is repo-versioned, so a renamed or removed symbol must fail
    /// loudly rather than silently skew the aggregate ratios.
    #[error("labeled case target '{target}' failed to resolve")]
    LabelsResolve {
        target: String,
        #[source]
        source: codekb_query::ResolveError,
    },

    /// A labeled case's `definition` disambiguator did not select exactly
    /// one of the case's same-named `target` matches (C++ overloads). Same
    /// hard-error rationale as [`BenchError::LabelsResolve`]: a stale
    /// disambiguator (the overload moved) must fail loudly.
    #[error(
        "labeled case target '{target}': definition disambiguator '{definition}' matched \
         {matched} of the exact-name candidates (need exactly 1)"
    )]
    LabelsDefinition {
        target: String,
        definition: String,
        matched: usize,
    },
}
