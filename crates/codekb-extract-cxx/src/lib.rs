//! Clang-driver lifecycle management and C++ fact ingestion (plan
//! section 6: `codekb-extract-cxx`; plan/codekb.md Phase 3: "codekb-extract-cxx
//! process lifecycle").
//!
//! This crate owns the boundary between the core Rust process and the
//! out-of-process `codekb-clang-driver` executable (plan section 5: "The
//! C++ semantic adapter is an isolated Clang `LibTooling` executable with a
//! versioned IPC protocol"): locating the driver binary
//! ([`locate_driver`]), spawning it with an exact compile command
//! ([`run_driver`]), and decoding the [`codekb_schema`] protocol session
//! it streams back, including enforcing a wall-clock timeout. The wire
//! format itself, and the message-ordering contract that makes a malformed
//! or truncated stream a typed error rather than corrupted data, live in
//! `codekb-schema`; this crate only manages the process that speaks it.

mod config;
mod driver;
mod error;

pub use config::{DRIVER_ENV_VAR, DriverConfig, locate_driver};
pub use driver::{
    CxxExtraction, FactsGroupReceived, KnownBlocks, ReaderTimings, ReaderTimingsSnapshot,
    canonical_group_content_hash, probe_extractor_version, run_driver, run_driver_with_timings,
    run_emit_pch,
};
pub use error::ExtractCxxError;
