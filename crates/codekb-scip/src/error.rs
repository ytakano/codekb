//! Errors produced while importing a SCIP index.

use std::path::PathBuf;

/// An opaque error a [`crate::FileResolver`] can raise to abort an import.
///
/// The resolver often needs to do its own fallible I/O (hashing a file,
/// recording it in the snapshot store) that has nothing to do with SCIP
/// parsing; this type lets it propagate that failure through
/// [`crate::ScipIndex::import`] without [`crate::ScipError`] having to know
/// about the caller's own error types. `Send + Sync` keeps the wrapped
/// error usable from any context that might run the import.
#[derive(Debug)]
pub struct ScipImportAbort(Box<dyn std::error::Error + Send + Sync>);

impl ScipImportAbort {
    /// Wraps `source` as an abort reason.
    pub fn new(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(source))
    }
}

impl std::fmt::Display for ScipImportAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the file resolver aborted the import: {}", self.0)
    }
}

impl std::error::Error for ScipImportAbort {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Errors produced by [`crate::load_index`] and [`crate::ScipIndex::import`].
///
/// `#[non_exhaustive]` so a future refinement (for example, a stricter
/// occurrence-range check) can add a variant without breaking downstream
/// `match` expressions.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ScipError {
    /// The index file could not be read.
    #[error("failed to read SCIP index {path}")]
    Io {
        /// The path that could not be read.
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The index file's contents are not a valid SCIP protobuf message.
    #[error("failed to decode SCIP protobuf index {path}")]
    Protobuf {
        /// The path that failed to decode.
        path: PathBuf,
        #[source]
        source: Box<protobuf::Error>,
    },

    /// A SCIP symbol string does not conform to the SCIP symbol grammar.
    ///
    /// The parse error is `Debug`-formatted into the message (rather than
    /// carried as `#[source]`) because `scip::symbol::SymbolError` does not
    /// implement `Display` or `std::error::Error`.
    #[error("failed to parse SCIP symbol {symbol:?}: {parse_error:?}")]
    Symbol {
        /// The raw symbol string that failed to parse.
        symbol: String,
        /// The underlying parser error.
        parse_error: scip::symbol::SymbolError,
    },

    /// A parsed local symbol unexpectedly carried no `local` descriptor.
    ///
    /// The SCIP crate's own symbol grammar guarantees this cannot happen for
    /// a string `scip::symbol::is_local_symbol` accepts, so this variant
    /// documents a defensive check rather than a case expected to occur.
    #[error("local SCIP symbol {symbol:?} has no local descriptor")]
    MalformedLocalSymbol {
        /// The raw local symbol string.
        symbol: String,
    },

    /// An occurrence's `range` was not the 3- or 4-element form the SCIP
    /// specification requires, or a coordinate did not fit the schema's
    /// `u32` span fields.
    #[error("SCIP occurrence for symbol {symbol:?} in {path} has an invalid range {range:?}")]
    InvalidRange {
        /// The document-relative path the occurrence appeared in.
        path: String,
        /// The symbol the occurrence refers to.
        symbol: String,
        /// The raw (deprecated) `range` field that failed to convert.
        range: Vec<i32>,
    },

    /// A counter overflowed its storage width: a dense `SymbolId`/
    /// `EvidenceId` allocator, or one of [`crate::ScipImport`]'s `usize`
    /// summary counts.
    ///
    /// Not expected in practice: it would require more distinct SCIP
    /// symbols, facts, or documents in one import than fit in the
    /// counter's width. Counters are still incremented with checked
    /// arithmetic per the project's hardening rules.
    #[error("an internal counter overflowed while importing a SCIP index")]
    IdOverflow,

    /// An internal invariant that the SCIP crate's own grammar and this
    /// module's construction should guarantee did not hold.
    ///
    /// Modeled as a typed error (rather than `unreachable!`/`unwrap`) per
    /// the project's hardening rules, even though it documents a case this
    /// code believes cannot occur.
    #[error("internal invariant violated while importing a SCIP index: {0}")]
    Internal(&'static str),

    /// The [`crate::FileResolver`] aborted the import.
    #[error(transparent)]
    Aborted(#[from] ScipImportAbort),
}
