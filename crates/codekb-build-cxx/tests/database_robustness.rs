//! Randomized no-panic robustness tests for
//! [`codekb_build_cxx::load_compilation_database`] (`plan/codekb.md` Phase
//! 15 "Test categories": "Fuzz tests: extractor protocol, SCIP,
//! configuration").
//!
//! `compile_commands.json` is produced by external build tooling (`CMake`,
//! Bazel, Buck, or hand-written) and is untrusted input; a malformed or
//! corrupted database must never crash `codekb`, only surface as a typed
//! [`codekb_build_cxx::CompileCommandsError`]. Two input families:
//!
//! 1. 500 uniformly random byte buffers, lengths `0..4096` (not necessarily
//!    valid UTF-8, let alone valid JSON), each written to a temp file and
//!    loaded.
//! 2. 200 mutations of one known-valid compilation-database JSON text, each
//!    flipping 1-8 random bytes before being written and loaded.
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

use codekb_build_cxx::load_compilation_database;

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

/// A small but genuinely valid `compile_commands.json`, both entry forms
/// (`arguments` and `command`) so a mutation has more structure to land on.
fn valid_database_text() -> &'static str {
    r#"[
  {
    "directory": ".",
    "file": "src/app.cpp",
    "arguments": ["clang++", "-std=c++17", "-Iinclude", "-DFOO=1", "-c", "src/app.cpp"]
  },
  {
    "directory": ".",
    "file": "src/other.cpp",
    "command": "clang++ -std=c++17 -c src/other.cpp -o src/other.o"
  }
]
"#
}

/// A fresh temp file path for one test case, unique per `tag`/`i`.
fn temp_path(tag: &str, i: usize) -> PathBuf {
    std::env::temp_dir().join(format!(
        "codekb-build-cxx-database-robustness-{tag}-{}-{i}.json",
        std::process::id()
    ))
}

/// Writes `bytes` to `path`, calls [`load_compilation_database`], and
/// asserts only that it returns rather than panicking; the `Result` itself
/// is not otherwise inspected -- any `Err` must be a typed
/// `CompileCommandsError`, which is guaranteed by the return type itself.
fn load_no_panic(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).expect("write temp compile_commands.json file");
    match load_compilation_database(path) {
        Ok(_) | Err(_) => {}
    }
    // Best-effort cleanup: a failure here has no bearing on the test.
    match std::fs::remove_file(path) {
        Ok(()) | Err(_) => {}
    }
}

#[test]
fn random_byte_buffers_never_panic() {
    let mut rng = Lcg::new(0xDB0C_0001);
    for i in 0..500 {
        let len = usize::try_from(rng.next_below(4096)).unwrap_or(0);
        let bytes = random_bytes(&mut rng, len);
        load_no_panic(&temp_path("random", i), &bytes);
    }
}

#[test]
fn mutated_valid_database_never_panics() {
    let base = valid_database_text().as_bytes().to_vec();
    assert!(
        !base.is_empty(),
        "a valid compile_commands.json must be non-empty"
    );
    let mut rng = Lcg::new(0xDB0C_0002);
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
        load_no_panic(&temp_path("mutated", i), &mutated);
    }
}

#[test]
fn truncated_valid_database_never_panics_at_any_prefix_length() {
    let base = valid_database_text().as_bytes().to_vec();
    let limit = base.len().min(200);
    for prefix_len in 0..=limit {
        let prefix = base.get(..prefix_len).expect("prefix_len <= base.len()");
        load_no_panic(&temp_path("truncated", prefix_len), prefix);
    }
}
