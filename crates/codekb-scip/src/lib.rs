//! SCIP import and compatibility validation (`plan/codekb.md` Phase 2:
//! "Import SCIP symbols, definitions, references, and implementation
//! relations"; section 4: SCIP serves as a navigation bootstrap and
//! compatibility input, while codekb's own schema remains richer than
//! SCIP).
//!
//! [`load_index`] parses a SCIP `Index` protobuf file; [`ScipIndex::import`]
//! turns one language's documents into a [`codekb_schema::FactBatch`] with
//! [`codekb_schema::SemanticAuthority::SemanticIndexer`] authority
//! (`docs/semantic-model.md` section 8: `SemanticIndexer` ranks below
//! `CompilerResolved`, so compiler-backed extraction in later phases
//! supersedes these facts deterministically). File-ID resolution is
//! injected through [`FileResolver`] rather than performed here, so this
//! crate has no dependency on `codekb-store` or the filesystem layout of a
//! particular snapshot; see `import.rs`'s module docs for the full mapping
//! and determinism rules.

mod error;
mod import;
mod key;
mod kind;
mod resolver;
mod span;

pub use error::{ScipError, ScipImportAbort};
pub use import::{ScipImport, ScipIndex, from_index, load_index};
pub use resolver::FileResolver;

#[cfg(test)]
mod tests;
