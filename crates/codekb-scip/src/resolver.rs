//! Injecting file-ID resolution into a SCIP import.
//!
//! [`crate::ScipIndex::import`] is pure with respect to snapshot storage: it
//! never touches the filesystem or the store itself. Instead, the caller
//! supplies a [`FileResolver`] that turns a SCIP document's
//! `relative_path` into the snapshot-local [`FileId`](codekb_schema::FileId)
//! the caller already recorded for it (typically by hashing the file on
//! disk and calling `Store::record_file`).

use crate::error::ScipImportAbort;

/// Resolves a SCIP document's `relative_path` to a snapshot
/// [`FileId`](codekb_schema::FileId).
///
/// Implementations decide what "resolvable" means (usually: the file exists
/// on disk under the repository root and could be hashed and recorded).
pub trait FileResolver {
    /// Returns the snapshot [`FileId`](codekb_schema::FileId) for a
    /// document-relative path, or `None` when the file cannot be recorded
    /// (missing on disk, escapes the repository root, etc.).
    ///
    /// # Errors
    ///
    /// Returns [`ScipImportAbort`] to abort the whole import with an
    /// arbitrary underlying cause (for example, an I/O error unrelated to
    /// the file simply being absent).
    fn resolve(
        &mut self,
        relative_path: &str,
    ) -> Result<Option<codekb_schema::FileId>, ScipImportAbort>;
}
