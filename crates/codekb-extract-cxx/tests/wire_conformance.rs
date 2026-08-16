//! Wire-encoding conformance test for foreign (non-`rmp_serde`) emitters of
//! the extractor protocol.
//!
//! `codekb-clang-driver` is a C++ executable with no `MessagePack` library
//! available to it (plan/codekb.md Phase 3), so it hand-rolls a minimal
//! encoder rather than linking `rmp-serde`. Before any C++ is written
//! against that encoder, this test proves the wire contract documented in
//! `codekb_schema::protocol`'s "Wire encoding for foreign emitters" section
//! by hand-assembling the exact bytes such an encoder would produce —
//! map-keyed structs with string field names, externally tagged enums as
//! plain strings (unit variants) or single-entry maps (variants with a
//! payload) — using a tiny test-local byte builder that does not go
//! through `rmp_serde` at all, and decoding the result with
//! [`codekb_schema::protocol::ExtractorSession`].
//!
//! If `rmp-serde`'s derived `Deserialize` ever stopped accepting map-keyed
//! structs or plain-string unit variants, this test is what would catch it:
//! everything else in this crate (and eventually the real
//! `codekb-clang-driver`) depends on the contract holding.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::io::Cursor;

use codekb_schema::{
    BuildContextId, DiagnosticSeverity, EvidenceId, ExtractorCapability, ExtractorDiagnostic,
    ExtractorOutputHeader, ExtractorSession, ExtractorSummary, FactBatch, FactOrigin, FactsGroup,
    FileId, Language, PROTOCOL_VERSION, SCHEMA_VERSION, SemanticAuthority, SessionEvent,
    SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};

/// A tiny hand-rolled `MessagePack` byte builder, mirroring the design of
/// `codekb-clang-driver`'s `MsgpackWriter` (`src/msgpack.hpp`): it selects
/// the narrowest format byte for each value rather than always emitting the
/// widest encoding, so this test exercises the same format-byte selection
/// logic the C++ encoder will use. It deliberately does not use `rmp_serde`
/// or the `rmp` crate to produce these bytes — the point of this test is to
/// validate decoding of bytes an independent encoder could plausibly
/// produce, not to round-trip through the same library twice.
mod msgpack {
    #[derive(Default)]
    pub struct Builder {
        pub buf: Vec<u8>,
    }

    impl Builder {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn map(&mut self, len: usize) -> &mut Self {
            if let Ok(n) = u8::try_from(len)
                && n <= 0x0f
            {
                self.buf.push(0x80 | n);
                return self;
            }
            if let Ok(n) = u16::try_from(len) {
                self.buf.push(0xde);
                self.buf.extend_from_slice(&n.to_be_bytes());
            } else {
                self.buf.push(0xdf);
                self.buf
                    .extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
            }
            self
        }

        pub fn array(&mut self, len: usize) -> &mut Self {
            if let Ok(n) = u8::try_from(len)
                && n <= 0x0f
            {
                self.buf.push(0x90 | n);
                return self;
            }
            if let Ok(n) = u16::try_from(len) {
                self.buf.push(0xdc);
                self.buf.extend_from_slice(&n.to_be_bytes());
            } else {
                self.buf.push(0xdd);
                self.buf
                    .extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
            }
            self
        }

        pub fn str(&mut self, s: &str) -> &mut Self {
            let bytes = s.as_bytes();
            let len = bytes.len();
            if let Ok(n) = u8::try_from(len) {
                if n <= 0x1f {
                    self.buf.push(0xa0 | n);
                    self.buf.extend_from_slice(bytes);
                    return self;
                }
                self.buf.push(0xd9);
                self.buf.push(n);
                self.buf.extend_from_slice(bytes);
                return self;
            }
            if let Ok(n) = u16::try_from(len) {
                self.buf.push(0xda);
                self.buf.extend_from_slice(&n.to_be_bytes());
            } else {
                self.buf.push(0xdb);
                self.buf
                    .extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
            }
            self.buf.extend_from_slice(bytes);
            self
        }

        pub fn uint(&mut self, v: u64) -> &mut Self {
            if v <= 0x7f {
                self.buf.push(u8::try_from(v).unwrap_or(0));
            } else if let Ok(n) = u8::try_from(v) {
                self.buf.push(0xcc);
                self.buf.push(n);
            } else if let Ok(n) = u16::try_from(v) {
                self.buf.push(0xcd);
                self.buf.extend_from_slice(&n.to_be_bytes());
            } else if let Ok(n) = u32::try_from(v) {
                self.buf.push(0xce);
                self.buf.extend_from_slice(&n.to_be_bytes());
            } else {
                self.buf.push(0xcf);
                self.buf.extend_from_slice(&v.to_be_bytes());
            }
            self
        }

        pub fn boolean(&mut self, v: bool) -> &mut Self {
            self.buf.push(if v { 0xc3 } else { 0xc2 });
            self
        }

        pub fn nil(&mut self) -> &mut Self {
            self.buf.push(0xc0);
            self
        }

        /// Appends another builder's already-encoded bytes as a nested
        /// value (used to splice a nested map/array in place).
        pub fn raw(&mut self, other: &[u8]) -> &mut Self {
            self.buf.extend_from_slice(other);
            self
        }
    }
}

use msgpack::Builder;

/// Wraps `payload` (an already-encoded `MessagePack` value) as the
/// single-entry map `{tag: payload}` that serde's default externally
/// tagged representation uses for an enum variant carrying data.
fn tagged(tag: &str, payload: &[u8]) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(1).str(tag).raw(payload);
    b.buf
}

/// Wraps `payload` with the 4-byte big-endian length prefix
/// `codekb_schema::protocol::{read_frame, write_frame}` use for framing.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len().saturating_add(4));
    let len = u32::try_from(payload.len()).expect("test payload fits in u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn encode_source_span(span: SourceSpan) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(5)
        .str("file")
        .uint(u64::from(span.file.0))
        .str("start_line")
        .uint(u64::from(span.start_line))
        .str("start_col")
        .uint(u64::from(span.start_col))
        .str("end_line")
        .uint(u64::from(span.end_line))
        .str("end_col")
        .uint(u64::from(span.end_col));
    b.buf
}

fn encode_stable_key(key: &StableSymbolKey) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(6)
        .str("schema_version")
        .uint(u64::from(key.schema_version))
        .str("language")
        .str("cxx")
        .str("package_or_crate")
        .str(&key.package_or_crate)
        .str("semantic_path")
        .str(&key.semantic_path)
        .str("kind")
        .str("function")
        .str("signature_fingerprint")
        .str(&format!("{:032x}", key.signature_fingerprint));
    b.buf
}

fn encode_symbol_fact(fact: &SymbolFact, span: SourceSpan) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(10)
        .str("id")
        .uint(u64::from(fact.id.0))
        .str("stable_key")
        .raw(&encode_stable_key(&fact.stable_key))
        .str("language")
        .str("cxx")
        .str("kind")
        .str("function")
        .str("display_name")
        .str(&fact.display_name)
        .str("qualified_name")
        .str(&fact.qualified_name);
    b.str("definition").raw(&encode_source_span(span));
    b.str("build_context")
        .uint(u64::from(fact.build_context.0))
        .str("visibility")
        .str("public")
        .str("evidence")
        .uint(fact.evidence.0);
    b.buf
}

fn encode_evidence(id: EvidenceId, span: SourceSpan, build_context: BuildContextId) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(7).str("id").uint(id.0).str("source_span");
    b.raw(&encode_source_span(span));
    b.str("expansion_span").nil();
    b.str("origin").str("clang");
    b.str("extractor_version").str("0.1.0-test");
    b.str("build_context").uint(u64::from(build_context.0));
    b.str("semantic_authority").str("compiler_resolved");
    b.buf
}

fn encode_header(build_context: BuildContextId) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(8)
        .str("protocol_version")
        .uint(u64::from(PROTOCOL_VERSION))
        .str("schema_version")
        .uint(u64::from(SCHEMA_VERSION))
        .str("extractor_name")
        .str("codekb-clang-driver")
        .str("extractor_version")
        .str("0.1.0-test")
        .str("language")
        .str("cxx")
        .str("build_context")
        .uint(u64::from(build_context.0))
        .str("capabilities")
        .array(2)
        .str("symbols")
        .str("calls")
        .str("active_cfgs")
        .array(1)
        .str("target_os=\"linux\"");
    b.buf
}

/// The old (pre-`active_cfgs`) header shape: `map(7)`, omitting the field
/// entirely, proving [`codekb_schema::ExtractorOutputHeader::active_cfgs`]'s
/// `#[serde(default)]` additive-field contract holds for a foreign encoder
/// built before this field existed.
fn encode_header_without_active_cfgs(build_context: BuildContextId) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(7)
        .str("protocol_version")
        .uint(u64::from(PROTOCOL_VERSION))
        .str("schema_version")
        .uint(u64::from(SCHEMA_VERSION))
        .str("extractor_name")
        .str("codekb-clang-driver")
        .str("extractor_version")
        .str("0.1.0-test")
        .str("language")
        .str("cxx")
        .str("build_context")
        .uint(u64::from(build_context.0))
        .str("capabilities")
        .array(2)
        .str("symbols")
        .str("calls");
    b.buf
}

fn encode_diagnostic() -> Vec<u8> {
    let mut b = Builder::new();
    b.map(4)
        .str("severity")
        .str("warning")
        .str("message")
        .str("unresolved include")
        .str("file")
        .str("app.cpp")
        .str("line")
        .uint(12);
    b.buf
}

fn encode_summary() -> Vec<u8> {
    let mut b = Builder::new();
    b.map(4)
        .str("batches_sent")
        .uint(1)
        .str("facts_sent")
        .uint(2)
        .str("failed")
        .boolean(false)
        .str("failure_reason")
        .nil();
    b.buf
}

fn sample_span() -> SourceSpan {
    SourceSpan {
        file: FileId(1),
        start_line: 10,
        start_col: 5,
        end_line: 10,
        end_col: 20,
    }
}

fn sample_symbol_fact() -> SymbolFact {
    SymbolFact {
        id: SymbolId(1),
        stable_key: StableSymbolKey {
            schema_version: SCHEMA_VERSION,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: "app::run".to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: 0x1234,
        },
        language: Language::Cxx,
        kind: SymbolKind::Function,
        display_name: "run".to_owned(),
        qualified_name: "app::run".to_owned(),
        definition: Some(sample_span()),
        build_context: BuildContextId(1),
        visibility: Visibility::Public,
        evidence: EvidenceId(1),
    }
}

fn sample_header() -> ExtractorOutputHeader {
    ExtractorOutputHeader {
        protocol_version: PROTOCOL_VERSION,
        schema_version: SCHEMA_VERSION,
        extractor_name: "codekb-clang-driver".to_owned(),
        extractor_version: "0.1.0-test".to_owned(),
        language: Language::Cxx,
        build_context: BuildContextId(1),
        capabilities: vec![ExtractorCapability::Symbols, ExtractorCapability::Calls],
        active_cfgs: vec!["target_os=\"linux\"".to_owned()],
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

fn sample_summary() -> ExtractorSummary {
    ExtractorSummary {
        batches_sent: 1,
        facts_sent: 2,
        failed: false,
        failure_reason: None,
    }
}

#[test]
fn hand_assembled_foreign_encoded_session_decodes_fully() {
    let symbol = sample_symbol_fact();
    let evidence_id = EvidenceId(1);
    let span = sample_span();
    let build_context = BuildContextId(1);

    let symbol_bytes = encode_symbol_fact(&symbol, span);
    let evidence_bytes = encode_evidence(evidence_id, span, build_context);

    let mut facts_builder = Builder::new();
    facts_builder
        .map(5)
        .str("symbols")
        .array(1)
        .raw(&symbol_bytes)
        .str("relations")
        .array(0)
        .str("call_sites")
        .array(0)
        .str("call_targets")
        .array(0)
        .str("evidence")
        .array(1)
        .raw(&evidence_bytes);

    let header_bytes = encode_header(build_context);
    let diagnostic_bytes = encode_diagnostic();
    let summary_bytes = encode_summary();

    let mut stream = Vec::new();
    stream.extend_from_slice(&frame(&tagged("header", &header_bytes)));
    stream.extend_from_slice(&frame(&tagged("facts", &facts_builder.buf)));
    stream.extend_from_slice(&frame(&tagged("diagnostic", &diagnostic_bytes)));
    stream.extend_from_slice(&frame(&tagged("done", &summary_bytes)));

    let mut session = ExtractorSession::new(Cursor::new(stream));

    let header = session.header().expect("header decodes");
    assert_eq!(header, &sample_header());

    let expected_batch = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![symbol],
        relations: vec![],
        call_sites: vec![],
        call_targets: vec![],
        evidence: vec![codekb_schema::Evidence {
            id: evidence_id,
            source_span: Some(span),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "0.1.0-test".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        }],
    };
    assert_eq!(
        session.next_event().expect("facts event decodes"),
        Some(SessionEvent::Facts(expected_batch))
    );

    assert_eq!(
        session.next_event().expect("diagnostic event decodes"),
        Some(SessionEvent::Diagnostic(sample_diagnostic()))
    );

    assert_eq!(
        session.next_event().expect("done event decodes"),
        Some(SessionEvent::Done(sample_summary()))
    );

    assert_eq!(
        session.next_event().expect("clean end of stream"),
        None,
        "the stream must end cleanly right after Done"
    );
}

/// Wraps an already-encoded `batch` sub-map with `anchor_path` (`nil` for
/// `None`, a `str` otherwise), mirroring `codekb-clang-driver`'s
/// `FrameWriter::emit_facts_group` -- the per-header-dedup plan Stage 2
/// message (`codekb_schema::protocol::ExtractorMessage::FactsGroup`) this
/// test proves a foreign (non-`rmp_serde`) encoder can produce.
fn encode_facts_group(anchor_path: Option<&str>, batch_bytes: &[u8]) -> Vec<u8> {
    let mut b = Builder::new();
    b.map(2).str("anchor_path");
    match anchor_path {
        Some(path) => {
            b.str(path);
        }
        None => {
            b.nil();
        }
    }
    b.str("batch").raw(batch_bytes);
    b.buf
}

/// Proves the `facts_group` message this crate's `codekb-clang-driver`
/// support now decodes (`codekb_extract_cxx::CxxExtraction::groups`) round
/// trips through a hand-assembled, non-`rmp_serde` encoding for both an
/// anchor-less (main) group and an anchored (block) one -- the same
/// foreign-encoder contract `hand_assembled_foreign_encoded_session_decodes_fully`
/// proves for the older `facts` message.
#[test]
fn hand_assembled_facts_group_decodes_fully() {
    let symbol = sample_symbol_fact();
    let evidence_id = EvidenceId(1);
    let span = sample_span();
    let build_context = BuildContextId(1);

    let symbol_bytes = encode_symbol_fact(&symbol, span);
    let evidence_bytes = encode_evidence(evidence_id, span, build_context);

    let mut main_batch_builder = Builder::new();
    main_batch_builder
        .map(7)
        .str("files")
        .array(0)
        .str("types")
        .array(0)
        .str("symbols")
        .array(1)
        .raw(&symbol_bytes)
        .str("relations")
        .array(0)
        .str("call_sites")
        .array(0)
        .str("call_targets")
        .array(0)
        .str("evidence")
        .array(1)
        .raw(&evidence_bytes);

    let mut empty_batch_builder = Builder::new();
    empty_batch_builder
        .map(7)
        .str("files")
        .array(0)
        .str("types")
        .array(0)
        .str("symbols")
        .array(0)
        .str("relations")
        .array(0)
        .str("call_sites")
        .array(0)
        .str("call_targets")
        .array(0)
        .str("evidence")
        .array(0);

    let header_bytes = encode_header(build_context);
    let main_group_bytes = encode_facts_group(None, &main_batch_builder.buf);
    let block_group_bytes =
        encode_facts_group(Some("include/widget.hpp"), &empty_batch_builder.buf);
    let summary_bytes = encode_summary();

    let mut stream = Vec::new();
    stream.extend_from_slice(&frame(&tagged("header", &header_bytes)));
    stream.extend_from_slice(&frame(&tagged("facts_group", &main_group_bytes)));
    stream.extend_from_slice(&frame(&tagged("facts_group", &block_group_bytes)));
    stream.extend_from_slice(&frame(&tagged("done", &summary_bytes)));

    let mut session = ExtractorSession::new(Cursor::new(stream));
    session.header().expect("header decodes");

    let expected_main_batch = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: vec![symbol],
        relations: vec![],
        call_sites: vec![],
        call_targets: vec![],
        evidence: vec![codekb_schema::Evidence {
            id: evidence_id,
            source_span: Some(span),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "0.1.0-test".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        }],
    };
    assert_eq!(
        session.next_event().expect("main facts_group decodes"),
        Some(SessionEvent::FactsGroup(FactsGroup {
            anchor_path: None,
            batch: expected_main_batch,
        }))
    );

    let expected_block_batch = FactBatch {
        files: Vec::new(),
        types: Vec::new(),
        symbols: Vec::new(),
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: Vec::new(),
    };
    assert_eq!(
        session.next_event().expect("block facts_group decodes"),
        Some(SessionEvent::FactsGroup(FactsGroup {
            anchor_path: Some("include/widget.hpp".to_owned()),
            batch: expected_block_batch,
        }))
    );

    assert_eq!(
        session.next_event().expect("done event decodes"),
        Some(SessionEvent::Done(sample_summary()))
    );
}

#[test]
fn header_without_active_cfgs_field_decodes_with_an_empty_default() {
    let header_bytes = encode_header_without_active_cfgs(BuildContextId(1));
    let stream = frame(&tagged("header", &header_bytes));

    let mut session = ExtractorSession::new(Cursor::new(stream));
    let header = session.header().expect("header decodes");
    assert!(
        header.active_cfgs.is_empty(),
        "a header encoded before active_cfgs existed must decode with an empty default, \
         got {:?}",
        header.active_cfgs
    );
}
