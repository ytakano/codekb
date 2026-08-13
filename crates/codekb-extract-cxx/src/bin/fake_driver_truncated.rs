//! A fake "codekb-clang-driver" that declares a frame payload of 100 bytes,
//! writes only 10 of them, then exits cleanly -- a mid-frame truncation --
//! for the driver-runner-level robustness test in
//! `tests/fake_driver_protocol_garbage.rs`.
//!
//! One binary per garbage shape (rather than one binary switching on an
//! environment variable) deliberately avoids a process-global-state race
//! between this crate's three protocol-garbage tests running concurrently
//! under `cargo test`'s default parallelism: each test spawns a distinct,
//! fixed binary instead of racing to set the same env var before spawning
//! a shared one. Ignores every command-line argument: unlike the real
//! driver, it never parses a translation unit, so
//! `--compile-commands`/`--file`/`--build-context`/`--repo-root` are
//! accepted (for a realistic [`std::process::Command`] invocation) but
//! never read.

use std::io::Write;

fn main() -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(&100_u32.to_be_bytes())?;
    out.write_all(&[0xAA_u8; 10])?;
    out.flush()
}
