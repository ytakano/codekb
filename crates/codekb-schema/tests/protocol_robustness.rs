//! Randomized no-panic robustness tests for the extractor wire protocol
//! (`plan/codekb.md` Phase 15 "Test categories": "Fuzz tests: extractor
//! protocol, SCIP, configuration").
//!
//! [`read_frame`] and [`ExtractorSession`] are the first thing that touches
//! bytes coming from an out-of-process extractor, so they must never panic
//! or perform an unbounded allocation no matter how malformed the input is
//! -- only ever return a typed [`ProtocolError`] (or, for a clean
//! end-of-stream, `Ok(None)`). [`MAX_FRAME_LEN`]'s allocation cap itself is
//! already covered by a dedicated unit test in `src/protocol.rs`
//! (`oversize_declared_length_is_rejected_without_allocating_the_payload`);
//! this suite instead exercises the space of malformed/mutated/truncated
//! byte streams a hostile or corrupted extractor could produce, checking
//! only that every case terminates in `Ok(_)`/`Err(_)` rather than a panic.
//!
//! Three input families, per the plan's fuzz-test category:
//!
//! 1. 500 uniformly random byte buffers, lengths `0..4096`.
//! 2. 200 mutations of one known-valid session byte stream, each flipping
//!    1-8 random bytes.
//! 3. Every prefix length of that same valid stream's first 200 bytes
//!    (truncation).
//!
//! Randomness is a tiny deterministic LCG (copied from
//! `codekb-logic/src/tests/lcg.rs`, not pulled in as a dependency), so a
//! failure is exactly reproducible from the fixed seeds below.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use std::io::Cursor;

use codekb_schema::{
    BuildContextId, DiagnosticSeverity, ExtractorCapability, ExtractorDiagnostic,
    ExtractorOutputHeader, ExtractorSession, ExtractorSummary, ExtractorWriter, FactBatch,
    Language, PROTOCOL_VERSION, SCHEMA_VERSION, read_frame,
};

/// PCG/Numerical-Recipes-style 64-bit LCG. Not suitable for anything but
/// generating small test inputs. Copied from
/// `codekb-logic/src/tests/lcg.rs` (see that file's doc comment) since
/// integration tests in a different crate cannot reach a `pub(super)` item
/// there, and this is small enough not to warrant a shared dev-dependency.
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        // Constants from Knuth's MMIX generator.
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.state
    }

    /// A pseudo-random value in `0..bound`. Returns `0` for `bound == 0`.
    fn next_below(&mut self, bound: u32) -> u32 {
        if bound == 0 {
            return 0;
        }
        let value = self.next_u64() % u64::from(bound);
        u32::try_from(value).unwrap_or(0)
    }
}

/// `n` pseudo-random bytes drawn from `rng`.
fn random_bytes(rng: &mut Lcg, n: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(n);
    for _ in 0..n {
        bytes.push(u8::try_from(rng.next_below(256)).unwrap_or(0));
    }
    bytes
}

/// Builds one well-formed extractor session byte stream: header, one
/// non-empty facts batch, one diagnostic, and a terminal `Done`.
fn build_valid_stream() -> Vec<u8> {
    let mut buf = Vec::new();
    let header = ExtractorOutputHeader {
        protocol_version: PROTOCOL_VERSION,
        schema_version: SCHEMA_VERSION,
        extractor_name: "codekb-clang-driver".to_owned(),
        extractor_version: "0.1.0".to_owned(),
        language: Language::Cxx,
        build_context: BuildContextId(1),
        capabilities: vec![ExtractorCapability::Symbols, ExtractorCapability::Calls],
        active_cfgs: vec![],
    };
    let mut writer = ExtractorWriter::new(&mut buf, header).expect("valid header");
    writer
        .send_facts(FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        })
        .expect("send facts");
    writer
        .send_diagnostic(ExtractorDiagnostic {
            severity: DiagnosticSeverity::Warning,
            message: "unresolved include".to_owned(),
            file: Some("app.cpp".to_owned()),
            line: Some(12),
        })
        .expect("send diagnostic");
    writer
        .finish(ExtractorSummary {
            batches_sent: 1,
            facts_sent: 0,
            failed: false,
            failure_reason: None,
        })
        .expect("finish");
    buf
}

/// Drains a full [`ExtractorSession`] over `bytes` to completion (`Ok(None)`
/// or the first `Err`), the assertion being solely that this call returns
/// rather than panicking. Bounded to `bytes.len() + 4` iterations: every
/// successful `next_event` call consumes at least the 4-byte length prefix
/// forward through the reader, so the loop is provably finite for a
/// `Cursor` over a fixed-size buffer; the explicit cap just turns a
/// hypothetical future logic bug (an iteration that fails to advance the
/// reader) into a test failure instead of a hang.
fn drain_session_no_panic(bytes: &[u8]) {
    let mut session = ExtractorSession::new(Cursor::new(bytes));
    let max_iters = bytes.len().saturating_add(4);
    for _ in 0..=max_iters {
        match session.next_event() {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return,
        }
    }
    panic!(
        "session over {} bytes did not terminate within {max_iters} iterations",
        bytes.len()
    );
}

/// Calls [`read_frame`] once over `bytes` and asserts only that it returns
/// rather than panicking; the `Result` itself is not otherwise inspected.
fn read_frame_no_panic(bytes: &[u8]) {
    let mut cursor = Cursor::new(bytes);
    match read_frame(&mut cursor) {
        Ok(_) | Err(_) => {}
    }
}

#[test]
fn random_byte_buffers_never_panic() {
    let mut rng = Lcg::new(0x5EED_0001);
    for _ in 0..500 {
        let len = usize::try_from(rng.next_below(4096)).unwrap_or(0);
        let bytes = random_bytes(&mut rng, len);
        read_frame_no_panic(&bytes);
        drain_session_no_panic(&bytes);
    }
}

#[test]
fn mutated_valid_stream_never_panics() {
    let base = build_valid_stream();
    assert!(!base.is_empty(), "a valid session stream must be non-empty");
    let mut rng = Lcg::new(0x5EED_0002);
    for _ in 0..200 {
        let mut mutated = base.clone();
        let flips = rng.next_below(8).saturating_add(1); // 1..=8
        for _ in 0..flips {
            let len = u32::try_from(mutated.len()).unwrap_or(1);
            let idx = usize::try_from(rng.next_below(len)).unwrap_or(0);
            if let Some(byte) = mutated.get_mut(idx) {
                let flip = u8::try_from(rng.next_below(256)).unwrap_or(1);
                *byte ^= flip.max(1);
            }
        }
        read_frame_no_panic(&mutated);
        drain_session_no_panic(&mutated);
    }
}

#[test]
fn truncated_valid_stream_never_panics_at_any_prefix_length() {
    let base = build_valid_stream();
    let limit = base.len().min(200);
    for prefix_len in 0..=limit {
        let prefix = base.get(..prefix_len).expect("prefix_len <= base.len()");
        read_frame_no_panic(prefix);
        drain_session_no_panic(prefix);
    }
}
