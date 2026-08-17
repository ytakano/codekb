//! Compilation-database ingestion and C++ build-context discovery
//! (`plan/codekb.md` Phase 1: "C++ compilation-database ingestion";
//! `docs/semantic-model.md` section 2.1: "C++ build-context identity").
//!
//! [`load_compilation_database`] parses a Clang JSON Compilation Database
//! (both the `"arguments"` and `"command"` entry forms) and normalizes
//! each entry into a [`CxxBuildContext`]: GCC-only and irrelevant flags
//! are stripped or translated, the driver mode is resolved, and the
//! identity fields docs/semantic-model.md section 2.1 lists are extracted
//! into dedicated struct fields *before* [`CxxBuildContext::identity_hash`]
//! is computed, so the hash reflects the command Clang actually runs.
//!
//! Injecting sysroot and builtin include paths, and probing the
//! compiler's version, are explicitly out of scope here: `plan/codekb.md`
//! Phase 3 assigns the former to the Clang driver and the latter to
//! extraction orchestration. This crate only parses and normalizes what
//! the compilation database itself says.

mod context;
mod database;
mod error;
mod normalize;
mod shell;

#[cfg(test)]
mod tests;

pub use context::{CxxBuildContext, Define, DriverMode, IncludeDir, IncludeKind};
pub use database::{LoadedCompilationDatabase, load_compilation_database};
pub use error::CompileCommandsError;
pub use normalize::REMOVED_GCC_ONLY;
