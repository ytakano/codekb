//! Driver-runner-level protocol-garbage robustness tests (hardening
//! campaign: "a codekb repository survives any process death or corrupted
//! input without wedging").
//!
//! `codekb-schema/src/protocol.rs`'s own unit tests
//! (`oversize_declared_length_is_rejected_without_allocating_the_payload`,
//! `truncated_payload_is_rejected`, `garbage_payload_is_a_decode_error`)
//! already prove [`codekb_schema::protocol::read_frame`]/
//! [`codekb_schema::ExtractorSession`] reject these three byte shapes when
//! decoding directly from an in-memory `Cursor`. What they do not cover is
//! [`run_driver`]'s own process-lifecycle handling of the same garbage
//! arriving from a real *child process*: the reader thread, the `mpsc`
//! channel back to the calling thread, and the exit-status-aware mapping to
//! [`ExtractCxxError::Protocol`] vs. [`ExtractCxxError::DriverExit`]
//! (`src/driver.rs`'s `pump_session`/`run_driver`). This file closes that
//! gap using three fake `codekb-clang-driver` stand-ins
//! (`src/bin/fake_driver_{truncated,oversized,garbage}.rs`) that never
//! parse a translation unit and instead each emit exactly one garbage shape
//! on stdout, then exit cleanly (status 0) -- isolating the
//! protocol-violation path from the unrelated `DriverExit`/non-zero-exit
//! path `driver_integration.rs`'s resource-limit test already exercises.
//! One binary per shape (rather than one binary switching on an environment
//! variable) avoids a process-global-state race between these three tests
//! running concurrently under `cargo test`'s default parallelism.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codekb_extract_cxx::{DriverConfig, ExtractCxxError, KnownBlocks, run_driver};
use codekb_schema::{BuildContextId, ProtocolError};

/// None of these tests exercise per-header-dedup interning at all; a fresh,
/// never-populated registry is the neutral choice.
fn no_known_blocks() -> Arc<KnownBlocks> {
    Arc::new(KnownBlocks::default())
}

/// `run_driver` only ever passes these paths through as command-line
/// arguments to the configured binary; none of the fake drivers in this
/// file read them, so they need not exist on disk.
fn dummy_path(name: &str) -> PathBuf {
    PathBuf::from("/nonexistent").join(name)
}

fn fake_driver_config(binary: &'static str) -> DriverConfig {
    let mut config = DriverConfig::new(PathBuf::from(binary));
    config.timeout = Duration::from_secs(10);
    config
}

/// A truncated frame -- the fake driver declares a 100-byte payload but
/// writes only 10 bytes before closing stdout -- must surface as
/// [`ExtractCxxError::Protocol`] wrapping [`ProtocolError::Truncated`], not
/// a panic, a hang, or a silently empty extraction.
#[test]
fn truncated_frame_from_a_real_child_process_is_a_clean_protocol_error() {
    let config = fake_driver_config(env!("CARGO_BIN_EXE_codekb-fake-driver-truncated"));
    let err = run_driver(
        &config,
        &dummy_path("compile_commands.json"),
        &dummy_path("main.cpp"),
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect_err("a truncated frame must not be accepted as a successful extraction");
    match err {
        ExtractCxxError::Protocol {
            source: ProtocolError::Truncated,
        } => {}
        other => panic!("expected Protocol(Truncated), got {other:?}"),
    }
}

/// A declared frame length over `MAX_FRAME_LEN` must surface as
/// [`ExtractCxxError::Protocol`] wrapping [`ProtocolError::FrameTooLarge`],
/// proving the same allocation-avoiding length check `codekb-schema`'s own
/// unit test pins for [`codekb_schema::protocol::read_frame`] still applies
/// when the bytes arrive from a real child process's pipe rather than an
/// in-memory buffer.
#[test]
fn oversized_length_prefix_from_a_real_child_process_is_a_clean_protocol_error() {
    let config = fake_driver_config(env!("CARGO_BIN_EXE_codekb-fake-driver-oversized"));
    let err = run_driver(
        &config,
        &dummy_path("compile_commands.json"),
        &dummy_path("main.cpp"),
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect_err("an oversized declared frame length must be rejected");
    match err {
        ExtractCxxError::Protocol {
            source: ProtocolError::FrameTooLarge { len, max },
        } => {
            assert_eq!(len, u32::MAX);
            assert_eq!(max, codekb_schema::MAX_FRAME_LEN);
        }
        other => panic!("expected Protocol(FrameTooLarge), got {other:?}"),
    }
}

/// A correctly framed but non-`MessagePack` payload must surface as
/// [`ExtractCxxError::Protocol`] wrapping [`ProtocolError::Decode`].
#[test]
fn non_messagepack_bytes_from_a_real_child_process_is_a_clean_protocol_error() {
    let config = fake_driver_config(env!("CARGO_BIN_EXE_codekb-fake-driver-garbage"));
    let err = run_driver(
        &config,
        &dummy_path("compile_commands.json"),
        &dummy_path("main.cpp"),
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect_err("non-MessagePack bytes must not decode as a header");
    match err {
        ExtractCxxError::Protocol {
            source: ProtocolError::Decode { .. },
        } => {}
        other => panic!("expected Protocol(Decode), got {other:?}"),
    }
}
