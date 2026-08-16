//! Versioned extractor wire protocol (plan section "Phase 2: Versioned
//! Extractor Protocol and SCIP Bootstrap").
//!
//! Out-of-process extractors (`codekb-clang-driver`, the pinned
//! `codekb-ra-worker`) speak this protocol to hand semantic facts back to the
//! core Rust application. It defines:
//!
//! * the message vocabulary ([`ExtractorMessage`] and its payloads),
//! * a length-prefixed framing format for streaming those messages over a
//!   pipe, and
//! * two small stateful helpers, [`ExtractorSession`] (read side) and
//!   [`ExtractorWriter`] (write side), that enforce the message-ordering
//!   contract so a malformed or out-of-order stream is rejected with a typed
//!   error rather than silently corrupting a snapshot.
//!
//! # Wire format
//!
//! Each frame is a 4-byte big-endian `u32` payload length, followed by that
//! many bytes of a MessagePack-encoded [`ExtractorMessage`]. The plan leaves
//! the choice between Protobuf and `MessagePack` open; this module picks
//! `MessagePack` because `msgpack-c` is available for the future C++ driver
//! (`codekb-clang-driver`) without pulling in a schema compiler and code
//! generator, and `rmp-serde` lets the Rust side reuse the existing
//! [`serde`]-derived fact types directly. The dependency is added directly to
//! this schema crate (rather than a higher-level crate) because it is a core
//! wire concern shared by every process that reads or writes this protocol.
//!
//! The length prefix lets a reader resynchronize to the next frame boundary
//! without scanning for a delimiter, and [`MAX_FRAME_LEN`] bounds how much
//! memory a single frame can make a reader allocate: a corrupted or hostile
//! length prefix is rejected as [`ProtocolError::FrameTooLarge`] before any
//! payload buffer is allocated, not after.
//!
//! # Wire encoding for foreign emitters
//!
//! `codekb-clang-driver` is a C++ executable with no `MessagePack` library
//! available in its build environment, so it hand-rolls a minimal encoder
//! (`src/msgpack.hpp`) rather than linking a `MessagePack` implementation.
//! This section pins down, precisely, the subset of `MessagePack` that a
//! foreign (non-`rmp_serde`) emitter must produce for [`read_frame`] /
//! [`ExtractorSession`] to decode it — verified by
//! `codekb-extract-cxx/tests/wire_conformance.rs`, which hand-assembles raw
//! bytes in exactly this shape (bypassing `rmp_serde` entirely on the
//! encode side) and decodes them through this module. **The C++ encoder's
//! header comment must describe the same contract; if the two documents
//! ever disagree, this one is authoritative** because it is verified
//! against the actual `rmp_serde` decoder this module uses.
//!
//! * **Structs** (e.g. [`ExtractorOutputHeader`], [`FactBatch`],
//!   [`crate::facts::SymbolFact`]) are `MessagePack` **maps** keyed by the
//!   Rust field name as a string, in any order — `rmp_serde`'s derived
//!   `Deserialize` reads a struct from either a map or an array, and the
//!   map form does not require field order to match the struct
//!   declaration. Prefer this form over the array form: it degrades
//!   gracefully (via `#[serde(default)]` or, for `Option<T>` fields,
//!   automatically) if a field is added on one side before the other.
//! * **Externally tagged enums** (every enum in [`crate::enums`] and
//!   [`ExtractorMessage`], all `#[serde(rename_all = "snake_case")]`) use
//!   serde's default external tagging:
//!   * A **unit variant** (no payload), such as `Language::Cxx`, is a bare
//!     `MessagePack` **string** of the `snake_case` variant name: `"cxx"`.
//!   * A variant **with a payload**, such as
//!     `ExtractorMessage::Header(header)` or
//!     `Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal)`,
//!     is a single-entry **map** from the `snake_case` variant name to the
//!     payload: `{"header": {...}}`, `{"candidate_set":
//!     "repository_local"}`.
//! * **`Option<T>`** is `MessagePack` `nil` for `None`, or the encoded `T`
//!   directly for `Some` — never wrapped in a variant tag.
//! * **`Vec<T>`** is a `MessagePack` array of encoded `T`.
//! * **Transparent newtype IDs** ([`crate::ids::SymbolId`],
//!   [`crate::ids::BuildContextId`], ...; every one is
//!   `#[serde(transparent)]`) encode as their inner integer directly, not
//!   as a single-field map or a one-element array.
//! * **`u32`/`u64`** encode as the narrowest `MessagePack` unsigned-integer
//!   format that fits (positive fixint, `uint8`, `uint16`, `uint32`, or
//!   `uint64`); the decoder accepts any width, so a narrower encoding than
//!   the field's Rust type is fine (and expected — `MessagePack` has no
//!   native `u32` marker, only `uint8`/`16`/`32`/`64`).
//! * **`String`** encodes as a `MessagePack` string (`fixstr`/`str8`/`str16`/
//!   `str32`, selected by length); this also covers
//!   [`crate::facts::StableSymbolKey::signature_fingerprint`], which is a
//!   `u128` serialized through `#[serde(with = "hex128")]` as a
//!   32-character lowercase hex string, since `MessagePack` has no native
//!   128-bit integer type.
//!
//! # Scope: framing and sequencing only
//!
//! [`write_frame`]/[`read_frame`] and the [`ExtractorSession`]/
//! [`ExtractorWriter`] helpers are built entirely on `std::io::{Read,
//! Write}` — there is no async runtime dependency here. Process lifecycle
//! concerns (spawning the extractor, enforcing a wall-clock timeout, killing
//! a hung or cancelled extractor) belong to the process-management crate
//! that owns the child process, not to the wire format. That crate is
//! expected to run extractor I/O on a thread (or a blocking-friendly async
//! executor) and enforce timeouts/cancellation by cutting off or dropping the
//! pipe, which surfaces here as an ordinary I/O error or a clean/unclean
//! end-of-stream.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

use crate::SCHEMA_VERSION;
use crate::enums::Language;
use crate::facts::{CallSiteFact, CallTargetFact, Evidence, RelationFact, SymbolFact};
use crate::ids::BuildContextId;

/// The version of this wire protocol.
///
/// Carried on every [`ExtractorOutputHeader`] and checked against the
/// reader's own `PROTOCOL_VERSION` before anything else is read, so an
/// incompatible extractor build fails clearly instead of having its bytes
/// misinterpreted under the wrong layout.
///
/// Bumped to 2 for the per-header-dedup plan's Stage 2 (item 43's
/// architectural-limit follow-up): the new [`ExtractorMessage::FactsGroup`]
/// variant. Any reader built against version 1 would silently mis-decode an
/// externally tagged enum carrying a variant it does not know, so this is a
/// breaking wire change even though every *existing* message shape
/// ([`ExtractorMessage::Facts`] included) is unchanged.
pub const PROTOCOL_VERSION: u32 = 2;

/// Maximum permitted length of one frame's `MessagePack` payload, in bytes (64
/// MiB).
///
/// A declared frame length greater than this is
/// [`ProtocolError::FrameTooLarge`], rejected before a payload buffer of
/// that size is allocated. This bounds the damage a corrupted or hostile
/// length prefix can do: without a cap, a 4-byte prefix of `0xffff_ffff`
/// would otherwise make a reader attempt a multi-gigabyte allocation.
pub const MAX_FRAME_LEN: u32 = 64 * 1024 * 1024;

/// The first message an extractor sends, describing what follows.
///
/// Mirrors the plan's `ExtractorOutputHeader` with one addition:
/// `schema_version`, the [`SCHEMA_VERSION`] the extractor was built against.
/// Without it, an extractor built against an old fact schema could stream
/// wire-compatible but semantically stale facts that decode successfully and
/// still corrupt a snapshot; checking it alongside `protocol_version` lets
/// [`ExtractorSession::header`] reject that case with
/// [`ProtocolError::SchemaVersionMismatch`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExtractorOutputHeader {
    pub protocol_version: u32,
    pub schema_version: u32,
    pub extractor_name: String,
    pub extractor_version: String,
    pub language: Language,
    pub build_context: BuildContextId,
    pub capabilities: Vec<ExtractorCapability>,
    /// The cfg atoms rust-analyzer actually applied to this crate instance
    /// (`docs/semantic-model.md` section 2.2's "active cfg values"; Remaining-
    /// work item 11), rendered as canonical strings (`feature="alt"`,
    /// `target_arch="aarch64"`, bare flags like `unix` or `true`), sorted and
    /// deduplicated. Always empty for `codekb-clang-driver` (C++ has no cfg
    /// concept). `#[serde(default)]` so an older extractor build that predates
    /// this field decodes as an empty list rather than failing.
    #[serde(default)]
    pub active_cfgs: Vec<String>,
}

/// A feature an extractor advertises support for in its
/// [`ExtractorOutputHeader`].
///
/// `#[non_exhaustive]` because the set of capabilities is expected to grow
/// (per-language extractors will support different subsets) without that
/// being a breaking change to this enum's existing variants.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractorCapability {
    Symbols,
    References,
    Calls,
    Types,
    Inheritance,
    Overrides,
    Templates,
    MacroProvenance,
    Diagnostics,
    Cancellation,
}

/// One message in the extractor output stream.
///
/// A valid stream is exactly: one [`ExtractorMessage::Header`] first, then
/// any interleaving of [`ExtractorMessage::Facts`]/
/// [`ExtractorMessage::FactsGroup`] and [`ExtractorMessage::Diagnostic`],
/// then exactly one [`ExtractorMessage::Done`]. [`ExtractorSession`] and
/// [`ExtractorWriter`] enforce that ordering; this enum only defines the
/// message shapes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractorMessage {
    Header(ExtractorOutputHeader),
    Facts(FactBatch),
    /// A batch anchored at one file within a translation unit
    /// (per-header-dedup plan Stage 2, plan/codekb.md item 43): every
    /// `codekb-clang-driver` session now partitions its facts by anchor file
    /// (the TU's own main file, or one in-repo header it declared something
    /// in) and sends one `FactsGroup` per anchor, main file first, then the
    /// rest sorted ascending by [`FactsGroup::anchor_path`]. See
    /// [`FactsGroup`]'s own doc comment for why this is a distinct variant
    /// rather than a field added to [`FactBatch`] itself.
    ///
    /// `codekb-ra-worker` and the SCIP importer are unaffected: they have no
    /// per-file grouping concept and continue to send a single plain
    /// [`ExtractorMessage::Facts`] (still legal — a session may interleave
    /// any number of `Facts`/`FactsGroup` messages of either shape).
    FactsGroup(FactsGroup),
    Diagnostic(ExtractorDiagnostic),
    Done(ExtractorSummary),
}

/// One [`FactBatch`] anchored at a specific file within its translation
/// unit, per [`ExtractorMessage::FactsGroup`].
///
/// # Why a new message instead of a field on [`FactBatch`]
///
/// `FactBatch` is constructed as a struct literal at well over a hundred call
/// sites across this workspace (extractors, tests, benches, fixtures); adding
/// a field to it — even an `Option` defaulted by `#[serde(default)]` for
/// deserialization — would still force every one of those literals to name
/// the new field, for a concept (`anchor_path`) that is meaningful only to
/// `codekb-clang-driver`'s grouped output. Wrapping the existing,
/// already-unchanged `FactBatch` in a small new type confines that concept to
/// the one message variant that produces it, leaving every other emitter
/// (`codekb-ra-worker`, the SCIP importer) and every existing `FactBatch`
/// construction site untouched.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FactsGroup {
    /// `None` for the translation unit's own main-file group; `Some(path)`
    /// for a group anchored at a specific file other than the main file —
    /// a repository-relative path for an in-repo header, or an absolute
    /// path for a file outside the repository (mirroring
    /// [`FileFact::relative_path`]'s own convention).
    pub anchor_path: Option<String>,
    pub batch: FactBatch,
}

/// One batch of facts streamed from an extractor.
///
/// A batch may be empty (for example, a keepalive or a translation unit that
/// contributed no new facts); [`FactBatch`] places no minimum on its fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FactBatch {
    /// The extractor's file table: every [`crate::FileId`] used by a span in
    /// this batch (or an earlier batch of the same session) must have been
    /// declared here. IDs are extractor-assigned and session-local;
    /// normalization reconciles them with the snapshot file table.
    #[serde(default)]
    pub files: Vec<FileFact>,
    /// The extractor's type table (see [`TypeFact`]).
    #[serde(default)]
    pub types: Vec<TypeFact>,
    pub symbols: Vec<SymbolFact>,
    pub relations: Vec<RelationFact>,
    pub call_sites: Vec<CallSiteFact>,
    pub call_targets: Vec<CallTargetFact>,
    pub evidence: Vec<Evidence>,
}

/// One entry of an extractor's session-local type table.
///
/// Types referenced by [`CallSiteFact::receiver_type`] (and later
/// `has_type` facts) are declared here. `symbol` links the type to its
/// declaring symbol when one exists in the same session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TypeFact {
    /// Extractor-assigned, session-local type ID.
    pub id: crate::TypeId,
    /// Canonical display name of the type (e.g. `"app::Base"`).
    pub name: String,
    /// The declaring symbol, when the type is declared in this session.
    #[serde(default)]
    pub symbol: Option<crate::SymbolId>,
}

/// One entry of an extractor's session-local file table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileFact {
    /// Extractor-assigned, session-local file ID referenced by spans.
    pub id: crate::FileId,
    /// Path relative to the repository root (or absolute when the file lies
    /// outside it, e.g. a system header).
    pub relative_path: String,
}

/// The severity of an [`ExtractorDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Note,
}

/// A human-readable diagnostic emitted by an extractor, interleaved freely
/// with [`ExtractorMessage::Facts`] after the header.
///
/// Diagnostics are informational: they do not by themselves mark the shard
/// failed. An extractor that cannot continue reports that through
/// [`ExtractorSummary::failed`] on its terminal [`ExtractorMessage::Done`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExtractorDiagnostic {
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<u32>,
}

/// The terminal message of an extractor session.
///
/// `failed` and `failure_reason` let an extractor that ran to completion
/// (rather than crashing or being killed) still mark its shard as not
/// usable, e.g. because it hit an internal limit partway through.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExtractorSummary {
    pub batches_sent: u64,
    pub facts_sent: u64,
    pub failed: bool,
    pub failure_reason: Option<String>,
}

/// An error reading or writing the extractor wire protocol.
///
/// `#[non_exhaustive]` so a future protocol refinement can add a variant
/// without breaking downstream `match` expressions.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("frame length {len} exceeds the maximum of {max} bytes")]
    FrameTooLarge { len: u32, max: u32 },

    #[error("truncated frame: the stream ended before the frame was fully read")]
    Truncated,

    #[error("failed to decode a MessagePack frame")]
    Decode {
        #[source]
        source: Box<rmp_serde::decode::Error>,
    },

    #[error("failed to encode a MessagePack frame")]
    Encode {
        #[source]
        source: Box<rmp_serde::encode::Error>,
    },

    #[error("unsupported protocol version {found}; this build supports version {supported}")]
    UnsupportedProtocolVersion { found: u32, supported: u32 },

    #[error(
        "schema version mismatch: the extractor was built against schema version {found}, \
         this build supports {supported}"
    )]
    SchemaVersionMismatch { found: u32, supported: u32 },

    #[error("unexpected message: expected {expected}, got {got}")]
    UnexpectedMessage {
        expected: &'static str,
        got: &'static str,
    },

    #[error("stream ended before a header message was received")]
    MissingHeader,

    #[error("a second header message was received after the first")]
    DuplicateHeader,

    #[error("a message was received after the session's `Done` message")]
    MessageAfterDone,
}

/// Writes one length-prefixed `MessagePack` frame of `msg` to `w`.
///
/// # Errors
///
/// Returns [`ProtocolError::Encode`] if `msg` cannot be serialized,
/// [`ProtocolError::FrameTooLarge`] if the encoded payload exceeds
/// [`MAX_FRAME_LEN`], or [`ProtocolError::Io`] if writing to `w` fails.
pub fn write_frame(w: &mut impl Write, msg: &ExtractorMessage) -> Result<(), ProtocolError> {
    let payload = rmp_serde::to_vec(msg).map_err(|source| ProtocolError::Encode {
        source: Box::new(source),
    })?;
    // `payload.len()` is a `usize`; clamp to `u32::MAX` when it does not fit
    // so the oversize case is still reported (rather than panicking or
    // wrapping) even on a platform where `usize` is wider than `u32`. The
    // clamped value only ever feeds the `FrameTooLarge` error below, never a
    // successful write, so this is not silently discarding a failure.
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    w.write_all(&len.to_be_bytes())?;
    w.write_all(&payload)?;
    Ok(())
}

/// Reads one length-prefixed `MessagePack` frame from `r`.
///
/// Returns `Ok(None)` when the stream ends cleanly exactly at a frame
/// boundary (no bytes of a new length prefix were read). A stream that ends
/// partway through a length prefix or a payload is
/// [`ProtocolError::Truncated`]. A declared length over [`MAX_FRAME_LEN`] is
/// rejected as [`ProtocolError::FrameTooLarge`] before the payload buffer is
/// allocated, so a corrupted length prefix cannot force an unbounded
/// allocation.
///
/// # Errors
///
/// Returns [`ProtocolError::FrameTooLarge`] for an oversize declared length,
/// [`ProtocolError::Truncated`] for a stream that ends mid-frame,
/// [`ProtocolError::Decode`] if the payload is not a valid
/// [`ExtractorMessage`], or [`ProtocolError::Io`] for an underlying I/O
/// failure.
pub fn read_frame(r: &mut impl Read) -> Result<Option<ExtractorMessage>, ProtocolError> {
    Ok(read_frame_with_payload(r)?.map(|(_, msg)| msg))
}

/// Like [`read_frame`], but also returns the exact raw payload bytes the
/// message was decoded from.
///
/// Per-header-dedup plan Stage 3 (plan/codekb.md item 43): a BLOCK group's
/// content hash is defined as `sha256` of its
/// [`ExtractorMessage::FactsGroup`] frame's raw encoded payload — the same
/// bytes this function hands back alongside the decoded
/// [`ExtractorMessage`] — so `codekb-extract-cxx`'s reader can hash a group
/// without a second encode pass, and without needing the payload to be
/// re-serialized from the decoded value (which would not be guaranteed
/// byte-identical to the original wire bytes in general). [`read_frame`]
/// itself stays the plain decode-only entry point every other caller
/// already uses.
///
/// # Errors
///
/// Same as [`read_frame`].
pub fn read_frame_with_payload(
    r: &mut impl Read,
) -> Result<Option<(Vec<u8>, ExtractorMessage)>, ProtocolError> {
    let mut len_buf = [0_u8; 4];
    match fill_or_eof(r, &mut len_buf)? {
        Fill::Eof => return Ok(None),
        Fill::Partial => return Err(ProtocolError::Truncated),
        Fill::Full => {}
    }
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    let len_usize = usize::try_from(len).map_err(|_| ProtocolError::FrameTooLarge {
        len,
        max: MAX_FRAME_LEN,
    })?;
    let mut payload = vec![0_u8; len_usize];
    match fill_or_eof(r, &mut payload)? {
        Fill::Full => {}
        Fill::Partial | Fill::Eof => return Err(ProtocolError::Truncated),
    }
    let msg = rmp_serde::from_slice(&payload).map_err(|source| ProtocolError::Decode {
        source: Box::new(source),
    })?;
    Ok(Some((payload, msg)))
}

/// The outcome of trying to fill `buf` completely from `r`.
enum Fill {
    /// `buf` was filled completely.
    Full,
    /// The stream ended after filling zero bytes of `buf`.
    Eof,
    /// The stream ended after filling one or more, but not all, bytes.
    Partial,
}

/// Fills `buf` completely from `r`, distinguishing a clean end-of-stream
/// (zero bytes read before EOF) from a stream that ends partway through
/// `buf`. `Read::read_exact` cannot make this distinction on its own: it
/// reports `UnexpectedEof` either way.
fn fill_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<Fill, ProtocolError> {
    let mut filled = 0_usize;
    while filled < buf.len() {
        let slot = buf.get_mut(filled..).ok_or(ProtocolError::Truncated)?;
        match r.read(slot) {
            Ok(0) => {
                return Ok(if filled == 0 {
                    Fill::Eof
                } else {
                    Fill::Partial
                });
            }
            Ok(n) => {
                filled = filled.checked_add(n).ok_or(ProtocolError::Truncated)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(ProtocolError::Io(err)),
        }
    }
    Ok(Fill::Full)
}

/// One event yielded by [`ExtractorSession::next_event`].
///
/// Excludes the header: that is read separately by
/// [`ExtractorSession::header`], since every session has exactly one and
/// callers typically need it before processing any event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Facts(FactBatch),
    FactsGroup(FactsGroup),
    Diagnostic(ExtractorDiagnostic),
    Done(ExtractorSummary),
}

/// A stateful reader over one extractor output stream.
///
/// Enforces the protocol's message ordering while reading: the first message
/// must be a [`ExtractorMessage::Header`] whose `protocol_version` and
/// `schema_version` match this build's [`PROTOCOL_VERSION`] and
/// [`SCHEMA_VERSION`]; after that, [`ExtractorMessage::Facts`] and
/// [`ExtractorMessage::Diagnostic`] messages may appear in any order and any
/// count until a single terminal [`ExtractorMessage::Done`]. Violating this
/// (a second header, a message after `Done`, or the stream ending before
/// `Done`) is a typed [`ProtocolError`] rather than a panic or silently
/// accepted garbage, per the protocol's "malformed extractor output cannot
/// corrupt a snapshot" contract.
#[derive(Debug)]
pub struct ExtractorSession<R> {
    reader: R,
    header: Option<ExtractorOutputHeader>,
    done: bool,
}

impl<R: Read> ExtractorSession<R> {
    /// Creates a session over `reader`. The header is not read until the
    /// first call to [`ExtractorSession::header`] or
    /// [`ExtractorSession::next_event`].
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            header: None,
            done: false,
        }
    }

    /// Returns the session's header, reading it from the stream on the first
    /// call.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::MissingHeader`] if the stream ends, or its
    /// first message is not a header, before a header is read;
    /// [`ProtocolError::UnsupportedProtocolVersion`] or
    /// [`ProtocolError::SchemaVersionMismatch`] if the header's versions
    /// disagree with this build's; or a framing/I/O error from the
    /// underlying read.
    pub fn header(&mut self) -> Result<&ExtractorOutputHeader, ProtocolError> {
        if self.header.is_none() {
            let header = self.read_and_validate_header()?;
            self.header = Some(header);
        }
        self.header.as_ref().ok_or(ProtocolError::MissingHeader)
    }

    fn read_and_validate_header(&mut self) -> Result<ExtractorOutputHeader, ProtocolError> {
        let Some(ExtractorMessage::Header(header)) = read_frame(&mut self.reader)? else {
            return Err(ProtocolError::MissingHeader);
        };
        if header.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                found: header.protocol_version,
                supported: PROTOCOL_VERSION,
            });
        }
        if header.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::SchemaVersionMismatch {
                found: header.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        Ok(header)
    }

    /// Reads the next event from the stream.
    ///
    /// Reads and validates the header first if it has not been read yet.
    /// Returns `Ok(None)` once the session's `Done` message has already been
    /// yielded and the stream has since ended cleanly. Every other case
    /// after `Done` — another frame actually arriving on the stream — is
    /// [`ProtocolError::MessageAfterDone`], not `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Truncated`] if the stream ends before a
    /// `Done` message is seen, [`ProtocolError::DuplicateHeader`] if a
    /// second header is received, [`ProtocolError::MessageAfterDone`] if any
    /// message is received after `Done`, or the header errors documented on
    /// [`ExtractorSession::header`].
    pub fn next_event(&mut self) -> Result<Option<SessionEvent>, ProtocolError> {
        Ok(self.next_event_with_payload()?.map(|(_, event)| event))
    }

    /// Like [`Self::next_event`], but also returns the raw bytes of the
    /// frame's encoded payload (see [`read_frame_with_payload`]'s doc
    /// comment for why a caller — `codekb-extract-cxx`'s reader, per-header-
    /// dedup plan Stage 3 — needs these instead of re-encoding the decoded
    /// event).
    ///
    /// # Errors
    ///
    /// Same as [`Self::next_event`].
    pub fn next_event_with_payload(
        &mut self,
    ) -> Result<Option<(Vec<u8>, SessionEvent)>, ProtocolError> {
        self.header()?;
        match read_frame_with_payload(&mut self.reader)? {
            None if self.done => Ok(None),
            None => Err(ProtocolError::Truncated),
            Some((_, ExtractorMessage::Header(_))) => Err(ProtocolError::DuplicateHeader),
            Some((_, _)) if self.done => Err(ProtocolError::MessageAfterDone),
            Some((payload, ExtractorMessage::Facts(batch))) => {
                Ok(Some((payload, SessionEvent::Facts(batch))))
            }
            Some((payload, ExtractorMessage::FactsGroup(group))) => {
                Ok(Some((payload, SessionEvent::FactsGroup(group))))
            }
            Some((payload, ExtractorMessage::Diagnostic(diagnostic))) => {
                Ok(Some((payload, SessionEvent::Diagnostic(diagnostic))))
            }
            Some((payload, ExtractorMessage::Done(summary))) => {
                self.done = true;
                Ok(Some((payload, SessionEvent::Done(summary))))
            }
        }
    }
}

/// A stateful writer over one extractor output stream.
///
/// Sequencing is enforced by construction rather than at run time:
/// [`ExtractorWriter::new`] writes the (validated) header eagerly, so there
/// is no separate "write header" call that could be skipped, repeated, or
/// reordered, and [`ExtractorWriter::finish`] consumes `self` by value, so
/// calling any sending method — including `finish` itself — a second time
/// after finishing is a compile error rather than a runtime one: there is no
/// `self` left to call it on.
#[derive(Debug)]
pub struct ExtractorWriter<W> {
    writer: W,
}

impl<W: Write> ExtractorWriter<W> {
    /// Creates a writer over `writer`, validating and writing `header`
    /// immediately.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::UnsupportedProtocolVersion`] or
    /// [`ProtocolError::SchemaVersionMismatch`] if `header`'s versions
    /// disagree with this build's [`PROTOCOL_VERSION`]/[`SCHEMA_VERSION`],
    /// or a framing/I/O error if the header cannot be written.
    pub fn new(mut writer: W, header: ExtractorOutputHeader) -> Result<Self, ProtocolError> {
        if header.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                found: header.protocol_version,
                supported: PROTOCOL_VERSION,
            });
        }
        if header.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::SchemaVersionMismatch {
                found: header.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        write_frame(&mut writer, &ExtractorMessage::Header(header))?;
        Ok(Self { writer })
    }

    /// Sends one batch of facts.
    ///
    /// # Errors
    ///
    /// Returns a framing or I/O error if `batch` cannot be written.
    pub fn send_facts(&mut self, batch: FactBatch) -> Result<(), ProtocolError> {
        write_frame(&mut self.writer, &ExtractorMessage::Facts(batch))
    }

    /// Sends one anchored fact group (see [`FactsGroup`]).
    ///
    /// # Errors
    ///
    /// Returns a framing or I/O error if `group` cannot be written.
    pub fn send_facts_group(&mut self, group: FactsGroup) -> Result<(), ProtocolError> {
        write_frame(&mut self.writer, &ExtractorMessage::FactsGroup(group))
    }

    /// Sends one diagnostic.
    ///
    /// # Errors
    ///
    /// Returns a framing or I/O error if `diagnostic` cannot be written.
    pub fn send_diagnostic(
        &mut self,
        diagnostic: ExtractorDiagnostic,
    ) -> Result<(), ProtocolError> {
        write_frame(&mut self.writer, &ExtractorMessage::Diagnostic(diagnostic))
    }

    /// Sends the terminal `summary` and consumes the writer.
    ///
    /// # Errors
    ///
    /// Returns a framing or I/O error if `summary` cannot be written.
    pub fn finish(mut self, summary: ExtractorSummary) -> Result<(), ProtocolError> {
        write_frame(&mut self.writer, &ExtractorMessage::Done(summary))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::io::Cursor;

    use super::{
        DiagnosticSeverity, ExtractorCapability, ExtractorDiagnostic, ExtractorMessage,
        ExtractorOutputHeader, ExtractorSession, ExtractorSummary, ExtractorWriter, FactBatch,
        FactsGroup, MAX_FRAME_LEN, PROTOCOL_VERSION, ProtocolError, SessionEvent, read_frame,
        write_frame,
    };
    use crate::SCHEMA_VERSION;
    use crate::enums::{
        DispatchKind, EdgeModality, FactOrigin, Language, RelationKind, Resolution,
        SemanticAuthority, SymbolKind, Visibility,
    };
    use crate::facts::{
        CallSiteFact, CallTargetFact, Evidence, RelationFact, SourceSpan, StableSymbolKey,
        SymbolFact,
    };
    use crate::ids::{BuildContextId, CallSiteId, EvidenceId, FileId, SymbolId, TypeId};

    fn sample_header() -> ExtractorOutputHeader {
        ExtractorOutputHeader {
            protocol_version: PROTOCOL_VERSION,
            schema_version: SCHEMA_VERSION,
            extractor_name: "codekb-clang-driver".to_owned(),
            extractor_version: "0.1.0".to_owned(),
            language: Language::Cxx,
            build_context: BuildContextId(1),
            capabilities: vec![ExtractorCapability::Symbols, ExtractorCapability::Calls],
            active_cfgs: vec![],
        }
    }

    fn sample_span() -> SourceSpan {
        SourceSpan {
            file: FileId(1),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 10,
        }
    }

    fn sample_key() -> StableSymbolKey {
        StableSymbolKey {
            schema_version: SCHEMA_VERSION,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: "app::run".to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: 0x1234,
        }
    }

    fn sample_fact_batch() -> FactBatch {
        FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: vec![SymbolFact {
                id: SymbolId(1),
                stable_key: sample_key(),
                language: Language::Cxx,
                kind: SymbolKind::Function,
                display_name: "run".to_owned(),
                qualified_name: "app::run".to_owned(),
                definition: Some(sample_span()),
                build_context: BuildContextId(1),
                visibility: Visibility::Public,
                evidence: EvidenceId(1),
            }],
            relations: vec![RelationFact {
                subject: SymbolId(1),
                kind: RelationKind::Contains,
                object: SymbolId(2),
                build_context: BuildContextId(1),
                evidence: EvidenceId(1),
            }],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(1),
                caller: SymbolId(1),
                span: sample_span(),
                dispatch: DispatchKind::Direct,
                declared_target: Some(SymbolId(2)),
                receiver_type: Some(TypeId(1)),
                resolution: Resolution::Exact,
                build_context: BuildContextId(1),
                evidence: EvidenceId(1),
            }],
            call_targets: vec![CallTargetFact {
                call_site: CallSiteId(1),
                target: SymbolId(2),
                modality: EdgeModality::Must,
                evidence: EvidenceId(1),
            }],
            evidence: vec![Evidence {
                id: EvidenceId(1),
                source_span: Some(sample_span()),
                expansion_span: None,
                origin: FactOrigin::Clang,
                extractor_version: "0.1.0".to_owned(),
                build_context: BuildContextId(1),
                semantic_authority: SemanticAuthority::CompilerResolved,
            }],
        }
    }

    fn empty_fact_batch() -> FactBatch {
        FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: vec![],
            relations: vec![],
            call_sites: vec![],
            call_targets: vec![],
            evidence: vec![],
        }
    }

    fn sample_diagnostic() -> ExtractorDiagnostic {
        ExtractorDiagnostic {
            severity: DiagnosticSeverity::Warning,
            message: "unresolved include".to_owned(),
            file: Some("app.cpp".to_owned()),
            line: Some(12),
        }
    }

    /// Writes a raw frame directly, bypassing [`ExtractorWriter`]'s own
    /// header validation, so tests can put an invalid or out-of-order
    /// message on the wire.
    fn raw_frame(buf: &mut Vec<u8>, msg: &ExtractorMessage) {
        write_frame(buf, msg).expect("write raw frame");
    }

    #[test]
    fn full_session_roundtrips_through_a_byte_buffer() {
        let mut buf = Vec::new();
        let header = sample_header();
        let mut writer = ExtractorWriter::new(&mut buf, header.clone()).expect("writer header");
        writer
            .send_facts(sample_fact_batch())
            .expect("send facts 1");
        writer.send_facts(empty_fact_batch()).expect("send facts 2");
        writer
            .send_diagnostic(sample_diagnostic())
            .expect("send diagnostic");
        let summary = ExtractorSummary {
            batches_sent: 2,
            facts_sent: 5,
            failed: false,
            failure_reason: None,
        };
        writer.finish(summary.clone()).expect("finish");

        let mut session = ExtractorSession::new(Cursor::new(buf));
        assert_eq!(session.header().expect("header"), &header);

        assert_eq!(
            session.next_event().expect("event 1"),
            Some(SessionEvent::Facts(sample_fact_batch()))
        );
        assert_eq!(
            session.next_event().expect("event 2"),
            Some(SessionEvent::Facts(empty_fact_batch()))
        );
        assert_eq!(
            session.next_event().expect("event 3"),
            Some(SessionEvent::Diagnostic(sample_diagnostic()))
        );
        assert_eq!(
            session.next_event().expect("event 4"),
            Some(SessionEvent::Done(summary))
        );
        assert_eq!(session.next_event().expect("event 5"), None);
    }

    #[test]
    fn facts_group_roundtrips_through_a_byte_buffer() {
        let mut buf = Vec::new();
        let header = sample_header();
        let mut writer = ExtractorWriter::new(&mut buf, header.clone()).expect("writer header");
        let main_group = FactsGroup {
            anchor_path: None,
            batch: sample_fact_batch(),
        };
        let block_group = FactsGroup {
            anchor_path: Some("include/widget.hpp".to_owned()),
            batch: empty_fact_batch(),
        };
        writer
            .send_facts_group(main_group.clone())
            .expect("send main group");
        writer
            .send_facts_group(block_group.clone())
            .expect("send block group");
        let summary = ExtractorSummary {
            batches_sent: 2,
            facts_sent: 5,
            failed: false,
            failure_reason: None,
        };
        writer.finish(summary.clone()).expect("finish");

        let mut session = ExtractorSession::new(Cursor::new(buf));
        assert_eq!(session.header().expect("header"), &header);
        assert_eq!(
            session.next_event().expect("event 1"),
            Some(SessionEvent::FactsGroup(main_group))
        );
        assert_eq!(
            session.next_event().expect("event 2"),
            Some(SessionEvent::FactsGroup(block_group))
        );
        assert_eq!(
            session.next_event().expect("event 3"),
            Some(SessionEvent::Done(summary))
        );
    }

    #[test]
    fn empty_fact_batch_roundtrips() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &ExtractorMessage::Facts(empty_fact_batch())).expect("write");
        let mut cursor = Cursor::new(buf);
        let msg = read_frame(&mut cursor).expect("read").expect("some");
        assert_eq!(msg, ExtractorMessage::Facts(empty_fact_batch()));
    }

    #[test]
    fn unsupported_protocol_version_is_rejected_by_the_session() {
        let mut buf = Vec::new();
        let bad_header = ExtractorOutputHeader {
            protocol_version: 999,
            ..sample_header()
        };
        raw_frame(&mut buf, &ExtractorMessage::Header(bad_header));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        let err = session.header().expect_err("must reject");
        assert!(matches!(
            err,
            ProtocolError::UnsupportedProtocolVersion {
                found: 999,
                supported: PROTOCOL_VERSION,
            }
        ));
    }

    #[test]
    fn schema_version_mismatch_is_rejected_by_the_session() {
        let mut buf = Vec::new();
        let bad_header = ExtractorOutputHeader {
            schema_version: SCHEMA_VERSION.wrapping_add(1),
            ..sample_header()
        };
        raw_frame(&mut buf, &ExtractorMessage::Header(bad_header));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        let err = session.header().expect_err("must reject");
        match err {
            ProtocolError::SchemaVersionMismatch { found, supported } => {
                assert_eq!(found, SCHEMA_VERSION.wrapping_add(1));
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("expected SchemaVersionMismatch, got {other:?}"),
        }
    }

    #[test]
    fn writer_rejects_unsupported_protocol_version_header() {
        let mut buf = Vec::new();
        let bad_header = ExtractorOutputHeader {
            protocol_version: 999,
            ..sample_header()
        };
        let err = ExtractorWriter::new(&mut buf, bad_header).expect_err("must reject");
        assert!(matches!(
            err,
            ProtocolError::UnsupportedProtocolVersion {
                found: 999,
                supported: PROTOCOL_VERSION,
            }
        ));
    }

    #[test]
    fn facts_before_header_is_missing_header() {
        let mut buf = Vec::new();
        raw_frame(&mut buf, &ExtractorMessage::Facts(empty_fact_batch()));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        let err = session.header().expect_err("must reject");
        assert!(matches!(err, ProtocolError::MissingHeader));
    }

    #[test]
    fn two_headers_is_duplicate_header() {
        let mut buf = Vec::new();
        raw_frame(&mut buf, &ExtractorMessage::Header(sample_header()));
        raw_frame(&mut buf, &ExtractorMessage::Header(sample_header()));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        session.header().expect("first header ok");
        let err = session.next_event().expect_err("must reject");
        assert!(matches!(err, ProtocolError::DuplicateHeader));
    }

    #[test]
    fn message_after_done_is_rejected() {
        let mut buf = Vec::new();
        raw_frame(&mut buf, &ExtractorMessage::Header(sample_header()));
        let summary = ExtractorSummary {
            batches_sent: 0,
            facts_sent: 0,
            failed: false,
            failure_reason: None,
        };
        raw_frame(&mut buf, &ExtractorMessage::Done(summary));
        raw_frame(&mut buf, &ExtractorMessage::Facts(empty_fact_batch()));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        session.header().expect("header ok");
        session.next_event().expect("done event");
        let err = session.next_event().expect_err("must reject");
        assert!(matches!(err, ProtocolError::MessageAfterDone));
    }

    #[test]
    fn eof_without_done_is_truncated() {
        let mut buf = Vec::new();
        raw_frame(&mut buf, &ExtractorMessage::Header(sample_header()));
        raw_frame(&mut buf, &ExtractorMessage::Facts(empty_fact_batch()));

        let mut session = ExtractorSession::new(Cursor::new(buf));
        session.header().expect("header ok");
        session.next_event().expect("facts event");
        let err = session.next_event().expect_err("must reject");
        assert!(matches!(err, ProtocolError::Truncated));
    }

    #[test]
    fn oversize_declared_length_is_rejected_without_allocating_the_payload() {
        // A length prefix declaring `u32::MAX` bytes with nothing following.
        // If the implementation allocated the payload buffer before
        // checking the declared length against `MAX_FRAME_LEN`, this would
        // either hang/OOM trying to allocate ~4 GiB or surface as
        // `Truncated` once the (much smaller) empty remainder failed to
        // fill it. Getting `FrameTooLarge` instead proves the length check
        // runs first.
        let buf = u32::MAX.to_be_bytes().to_vec();
        let mut cursor = Cursor::new(buf);
        let err = read_frame(&mut cursor).expect_err("must reject");
        match err {
            ProtocolError::FrameTooLarge { len, max } => {
                assert_eq!(len, u32::MAX);
                assert_eq!(max, MAX_FRAME_LEN);
            }
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn truncated_payload_is_rejected() {
        let mut buf = 10_u32.to_be_bytes().to_vec();
        buf.extend_from_slice(&[1, 2, 3]);
        let mut cursor = Cursor::new(buf);
        let err = read_frame(&mut cursor).expect_err("must reject");
        assert!(matches!(err, ProtocolError::Truncated));
    }

    #[test]
    fn garbage_payload_is_a_decode_error() {
        let garbage = [0xff_u8; 8];
        let mut buf = u32::try_from(garbage.len())
            .expect("len fits u32")
            .to_be_bytes()
            .to_vec();
        buf.extend_from_slice(&garbage);
        let mut cursor = Cursor::new(buf);
        let err = read_frame(&mut cursor).expect_err("must reject");
        assert!(matches!(err, ProtocolError::Decode { .. }));
    }

    #[test]
    fn next_event_with_payload_returns_the_exact_encoded_frame_bytes() {
        let mut buf = Vec::new();
        let header = sample_header();
        let mut writer = ExtractorWriter::new(&mut buf, header).expect("writer header");
        let group = FactsGroup {
            anchor_path: Some("include/widget.hpp".to_owned()),
            batch: sample_fact_batch(),
        };
        writer.send_facts_group(group.clone()).expect("send group");
        let summary = ExtractorSummary {
            batches_sent: 1,
            facts_sent: 5,
            failed: false,
            failure_reason: None,
        };
        writer.finish(summary).expect("finish");

        let mut session = ExtractorSession::new(Cursor::new(buf));
        session.header().expect("header");
        let (payload, event) = session
            .next_event_with_payload()
            .expect("event")
            .expect("some");
        assert_eq!(event, SessionEvent::FactsGroup(group.clone()));
        // The returned payload independently decodes to the exact same
        // `FactsGroup` -- proving it is the group's own encoded bytes, not
        // some other frame's or a re-encoding of the decoded value.
        let redecoded: ExtractorMessage = rmp_serde::from_slice(&payload).expect("payload decodes");
        assert_eq!(redecoded, ExtractorMessage::FactsGroup(group));
    }

    #[test]
    fn clean_eof_at_frame_boundary_is_ok_none_and_session_reports_missing_header() {
        let mut cursor = Cursor::new(Vec::new());
        assert_eq!(read_frame(&mut cursor).expect("read"), None);

        let mut session = ExtractorSession::new(Cursor::new(Vec::new()));
        let err = session.header().expect_err("must reject");
        assert!(matches!(err, ProtocolError::MissingHeader));
    }
}
