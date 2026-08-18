//! One-off seed-corpus generator for the `frame_stream` and `message_decode`
//! fuzz targets (plan/codekb.md item 43's DEFECT-D investigation).
//!
//! Not itself a fuzz target and deliberately its own crate (a member of
//! `fuzz/Cargo.toml`'s local `[workspace]`, not the `codekb-schema-fuzz`
//! package cargo-fuzz scans for `[[bin]]`s) so `cargo fuzz list`/`cargo fuzz
//! run` never see it. Run with `cd fuzz && cargo run -p gen-corpus` --
//! writes are relative to the current directory, so it must be run from
//! `fuzz/` to land in `fuzz/corpus/`. Builds a handful of genuinely valid
//! Header/Facts/`FactsGroup`/Done frames through `codekb-schema`'s own
//! public writer API (`ExtractorWriter`/`write_frame`) -- the same
//! hand-constructed-valid-frame idea as
//! `codekb-extract-cxx/tests/wire_conformance.rs`, minus that test's
//! from-scratch byte builder, since seeding only needs valid bytes, not an
//! independent encoder -- then writes:
//!
//! * `corpus/frame_stream/*` -- complete, length-prefixed, multi-frame
//!   sessions (exactly what a real extractor's stdout looks like), so
//!   `frame_stream`'s mutations start from a structurally valid stream
//!   instead of from nothing.
//! * `corpus/message_decode/*` -- single raw (unframed) `MessagePack`
//!   payloads, one per `ExtractorMessage` variant, matching what
//!   `message_decode` decodes directly.
//!
//! Seeded inputs make mutation vastly more effective than starting from an
//! empty corpus: the fuzzer only has to perturb a valid frame instead of
//! discovering the whole map-keyed, externally-tagged-enum wire shape by
//! chance.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "one-off corpus-generation tool, not shipped production code"
)]

use std::fs;
use std::path::Path;

use codekb_schema::{
    BuildContextId, CallSiteFact, CallTargetFact, DiagnosticSeverity, DispatchKind, EdgeModality,
    EvidenceId, ExtractorCapability, ExtractorDiagnostic, ExtractorMessage, ExtractorOutputHeader,
    ExtractorSummary, ExtractorWriter, FactBatch, FactOrigin, FactsGroup, FileId, Language,
    PROTOCOL_VERSION, RelationFact, RelationKind, Resolution, SCHEMA_VERSION, SemanticAuthority,
    SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility, write_frame,
};

fn sample_header() -> ExtractorOutputHeader {
    ExtractorOutputHeader {
        protocol_version: PROTOCOL_VERSION,
        schema_version: SCHEMA_VERSION,
        extractor_name: "codekb-clang-driver".to_owned(),
        extractor_version: "0.1.0".to_owned(),
        language: Language::Cxx,
        build_context: BuildContextId(1),
        capabilities: vec![ExtractorCapability::Symbols, ExtractorCapability::Calls],
        active_cfgs: vec!["feature=\"alt\"".to_owned()],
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
            id: codekb_schema::CallSiteId(1),
            caller: SymbolId(1),
            span: sample_span(),
            dispatch: DispatchKind::Direct,
            declared_target: Some(SymbolId(2)),
            receiver_type: Some(codekb_schema::TypeId(1)),
            resolution: Resolution::Exact,
            build_context: BuildContextId(1),
            evidence: EvidenceId(1),
        }],
        call_targets: vec![CallTargetFact {
            call_site: codekb_schema::CallSiteId(1),
            target: SymbolId(2),
            modality: EdgeModality::Must,
            evidence: EvidenceId(1),
        }],
        evidence: vec![codekb_schema::Evidence {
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

fn sample_summary(batches_sent: u64, facts_sent: u64) -> ExtractorSummary {
    ExtractorSummary {
        batches_sent,
        facts_sent,
        failed: false,
        failure_reason: None,
    }
}

fn write_seed(dir: &Path, name: &str, bytes: &[u8]) {
    fs::create_dir_all(dir).expect("create corpus dir");
    fs::write(dir.join(name), bytes).expect("write seed");
}

fn main() {
    let frame_stream_dir = Path::new("corpus/frame_stream");
    let message_decode_dir = Path::new("corpus/message_decode");

    // --- frame_stream: complete, length-prefixed multi-frame sessions ---

    // Minimal: header, then immediately done.
    {
        let mut buf = Vec::new();
        let writer = ExtractorWriter::new(&mut buf, sample_header()).expect("writer");
        writer.finish(sample_summary(0, 0)).expect("finish");
        write_seed(frame_stream_dir, "header_done", &buf);
    }

    // Header, one non-empty Facts batch, one empty Facts batch, done.
    {
        let mut buf = Vec::new();
        let mut writer = ExtractorWriter::new(&mut buf, sample_header()).expect("writer");
        writer.send_facts(sample_fact_batch()).expect("facts 1");
        writer.send_facts(empty_fact_batch()).expect("facts 2");
        writer.finish(sample_summary(2, 5)).expect("finish");
        write_seed(frame_stream_dir, "header_facts_done", &buf);
    }

    // Header, a diagnostic interleaved with facts, done.
    {
        let mut buf = Vec::new();
        let mut writer = ExtractorWriter::new(&mut buf, sample_header()).expect("writer");
        writer.send_facts(sample_fact_batch()).expect("facts");
        writer
            .send_diagnostic(sample_diagnostic())
            .expect("diagnostic");
        writer.finish(sample_summary(1, 5)).expect("finish");
        write_seed(frame_stream_dir, "header_facts_diagnostic_done", &buf);
    }

    // Header, a main FactsGroup and a block FactsGroup, done -- exercises
    // the `FactsGroup` variant (protocol version 2).
    {
        let mut buf = Vec::new();
        let mut writer = ExtractorWriter::new(&mut buf, sample_header()).expect("writer");
        writer
            .send_facts_group(FactsGroup {
                anchor_path: None,
                batch: sample_fact_batch(),
            })
            .expect("main group");
        writer
            .send_facts_group(FactsGroup {
                anchor_path: Some("include/widget.hpp".to_owned()),
                batch: empty_fact_batch(),
            })
            .expect("block group");
        writer.finish(sample_summary(2, 5)).expect("finish");
        write_seed(frame_stream_dir, "header_factsgroup_done", &buf);
    }

    // --- message_decode: single raw (unframed) MessagePack payloads ---

    let seed_messages: Vec<(&str, ExtractorMessage)> = vec![
        ("header", ExtractorMessage::Header(sample_header())),
        ("facts", ExtractorMessage::Facts(sample_fact_batch())),
        ("empty_facts", ExtractorMessage::Facts(empty_fact_batch())),
        (
            "facts_group_main",
            ExtractorMessage::FactsGroup(FactsGroup {
                anchor_path: None,
                batch: sample_fact_batch(),
            }),
        ),
        (
            "facts_group_block",
            ExtractorMessage::FactsGroup(FactsGroup {
                anchor_path: Some("include/widget.hpp".to_owned()),
                batch: sample_fact_batch(),
            }),
        ),
        (
            "diagnostic",
            ExtractorMessage::Diagnostic(sample_diagnostic()),
        ),
        ("done", ExtractorMessage::Done(sample_summary(2, 5))),
    ];
    for (name, msg) in seed_messages {
        let payload = rmp_serde::to_vec(&msg).expect("encode payload");
        write_seed(message_decode_dir, name, &payload);
    }

    // Also feed message_decode a couple of complete *framed* sessions with
    // the length prefix stripped off each frame, so it has FactsGroup
    // payloads identical to what frame_stream exercises framed.
    {
        let mut framed = Vec::new();
        write_frame(
            &mut framed,
            &ExtractorMessage::FactsGroup(FactsGroup {
                anchor_path: Some("include/widget.hpp".to_owned()),
                batch: sample_fact_batch(),
            }),
        )
        .expect("write frame");
        // Strip the 4-byte big-endian length prefix `write_frame` prepends.
        let payload = framed.get(4..).expect("payload present");
        write_seed(
            message_decode_dir,
            "facts_group_block_via_write_frame",
            payload,
        );
    }

    println!("wrote seed corpora to corpus/frame_stream and corpus/message_decode");
}
