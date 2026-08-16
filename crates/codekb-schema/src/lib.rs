//! Versioned semantic fact schema (plan section 7; docs/semantic-model.md).
//!
//! This crate defines the wire- and storage-level types for codekb's semantic
//! facts: snapshot-local dense IDs ([`SymbolId`], [`FileId`], ...), the core
//! enums (symbol kinds, relation kinds, dispatch kinds, and the
//! resolution/modality/completeness/authority vocabulary), and the fact structs
//! that carry them ([`SymbolFact`], [`CallSiteFact`], [`Evidence`], ...). It has
//! no behavior beyond construction, (de)serialization, and a handful of
//! convenience predicates that carry semantic weight (`Resolution::is_exact`,
//! `EdgeModality::combine`, ...).
//!
//! Extractors, the normalizer, the validator, and the query layer all exchange
//! facts through these types, so a breaking change here is a breaking change to
//! the whole pipeline; bump [`SCHEMA_VERSION`] when the wire representation of a
//! fact changes incompatibly.
//!
//! The protocol module builds the versioned, length-prefixed wire format
//! extractors use to stream these facts to the core process
//! ([`ExtractorMessage`], [`ExtractorSession`], [`ExtractorWriter`]).

mod enums;
mod facts;
mod ids;
mod protocol;

pub use enums::{
    CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance, FactOrigin, Language,
    RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotState, SymbolKind,
    SymbolMatchQuality, Visibility,
};
pub use facts::{
    CallSiteFact, CallTargetFact, Evidence, RelationFact, SemanticShardKey, SourceSpan,
    StableSymbolKey, SymbolFact,
};
pub use ids::{BuildContextId, CallSiteId, EvidenceId, FileId, SnapshotId, SymbolId, TypeId};
pub use protocol::{
    DiagnosticSeverity, ExtractorCapability, ExtractorDiagnostic, ExtractorMessage,
    ExtractorOutputHeader, ExtractorSession, ExtractorSummary, ExtractorWriter, FactBatch,
    FactsGroup, FileFact, MAX_FRAME_LEN, PROTOCOL_VERSION, ProtocolError, SessionEvent, TypeFact,
    read_frame, read_frame_with_payload, write_frame,
};

/// The current version of the semantic fact schema.
///
/// Stored on every [`StableSymbolKey`] and checked wherever normalized facts are
/// read back, so a schema change cannot be silently misread as an older or newer
/// layout.
pub const SCHEMA_VERSION: u32 = 1;
