//! A fake "codekb-clang-driver" that declares a small, correctly sized
//! frame whose payload is not valid `MessagePack` -- for the
//! driver-runner-level robustness test in
//! `tests/fake_driver_protocol_garbage.rs`.
//!
//! See `fake_driver_truncated.rs`'s doc comment for why this is a separate
//! binary per garbage shape rather than one binary switching on an
//! environment variable. Ignores every command-line argument.

use std::io::Write;

fn main() -> std::io::Result<()> {
    let payload = [0xFF_u8; 16];
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(&len.to_be_bytes())?;
    out.write_all(&payload)?;
    out.flush()
}
