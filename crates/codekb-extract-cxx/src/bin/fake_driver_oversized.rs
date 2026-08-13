//! A fake "codekb-clang-driver" that declares a frame length prefix over
//! `codekb_schema::MAX_FRAME_LEN` (`u32::MAX`) and writes nothing else --
//! for the driver-runner-level robustness test in
//! `tests/fake_driver_protocol_garbage.rs`.
//!
//! See `fake_driver_truncated.rs`'s doc comment for why this is a separate
//! binary per garbage shape rather than one binary switching on an
//! environment variable. Ignores every command-line argument.

use std::io::Write;

fn main() -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(&u32::MAX.to_be_bytes())?;
    out.flush()
}
