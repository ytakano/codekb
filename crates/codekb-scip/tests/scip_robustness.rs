//! Randomized no-panic robustness tests for [`codekb_scip::load_index`]
//! (`plan/codekb.md` Phase 15 "Test categories": "Fuzz tests: extractor
//! protocol, SCIP, configuration").
//!
//! A SCIP index file is untrusted input from a third-party indexer (or a
//! corrupted file on disk); `load_index` must never panic on it, only
//! return a typed `ScipError`. Two input families:
//!
//! 1. 500 uniformly random byte buffers, lengths `0..4096`, each written to
//!    a temp file and loaded.
//! 2. 200 mutations of one small, genuinely valid SCIP index (built with the
//!    `scip`/`protobuf` crates, matching `src/tests.rs`'s fixture style),
//!    each flipping 1-8 random bytes before being written and loaded.
//!
//! Randomness is a tiny deterministic LCG (copied from
//! `codekb-logic/src/tests/lcg.rs`), so a failure is exactly reproducible
//! from the fixed seeds below.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use std::path::{Path, PathBuf};

use codekb_scip::load_index;
use protobuf::{Enum, Message, MessageField};
use scip::types::symbol_information::Kind as ScipKind;
use scip::types::{Document, Index, Metadata, Occurrence, SymbolInformation, SymbolRole, ToolInfo};

/// PCG/Numerical-Recipes-style 64-bit LCG. Not suitable for anything but
/// generating small test inputs. Copied from
/// `codekb-logic/src/tests/lcg.rs` (see that file's doc comment).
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

/// A small but genuinely valid SCIP index: one Rust document defining and
/// referencing one struct symbol.
fn valid_index_bytes() -> Vec<u8> {
    const SYMBOL: &str = "rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#";
    let document = Document {
        language: "rust".to_owned(),
        relative_path: "src/lib.rs".to_owned(),
        symbols: vec![SymbolInformation {
            symbol: SYMBOL.to_owned(),
            kind: ScipKind::Struct.into(),
            display_name: "MyStruct".to_owned(),
            ..Default::default()
        }],
        occurrences: vec![
            Occurrence {
                range: vec![0, 7, 15],
                symbol: SYMBOL.to_owned(),
                symbol_roles: SymbolRole::Definition.value(),
                ..Default::default()
            },
            Occurrence {
                range: vec![3, 0, 3, 8],
                symbol: SYMBOL.to_owned(),
                symbol_roles: SymbolRole::ReadAccess.value(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let index = Index {
        metadata: MessageField::some(Metadata {
            tool_info: MessageField::some(ToolInfo {
                name: "test-indexer".to_owned(),
                version: "1.2.3".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        documents: vec![document],
        ..Default::default()
    };
    index.write_to_bytes().expect("serialize a valid index")
}

/// A fresh temp file path for one test case, unique per `tag`/`i` so
/// sequential iterations of the same test (and other tests running in
/// parallel) never collide.
fn temp_path(tag: &str, i: usize) -> PathBuf {
    std::env::temp_dir().join(format!(
        "codekb-scip-robustness-{tag}-{}-{i}.scip",
        std::process::id()
    ))
}

/// Writes `bytes` to `path`, calls [`load_index`], and asserts only that it
/// returns rather than panicking; the `Result` itself is not otherwise
/// inspected -- any `Err` must be a typed `ScipError`, which is guaranteed
/// by the return type itself.
fn load_index_no_panic(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).expect("write temp SCIP index file");
    match load_index(path) {
        Ok(_) | Err(_) => {}
    }
    // Best-effort cleanup: a failure here has no bearing on the test.
    match std::fs::remove_file(path) {
        Ok(()) | Err(_) => {}
    }
}

#[test]
fn random_byte_buffers_never_panic() {
    let mut rng = Lcg::new(0x5C1D_0001);
    for i in 0..500 {
        let len = usize::try_from(rng.next_below(4096)).unwrap_or(0);
        let bytes = random_bytes(&mut rng, len);
        load_index_no_panic(&temp_path("random", i), &bytes);
    }
}

#[test]
fn mutated_valid_index_never_panics() {
    let base = valid_index_bytes();
    assert!(!base.is_empty(), "a valid SCIP index must be non-empty");
    let mut rng = Lcg::new(0x5C1D_0002);
    for i in 0..200 {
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
        load_index_no_panic(&temp_path("mutated", i), &mutated);
    }
}
