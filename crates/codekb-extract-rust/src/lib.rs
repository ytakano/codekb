//! rust-analyzer worker lifecycle management and Rust fact ingestion (plan
//! section 6: `codekb-extract-rust`; plan/codekb.md Phase 4:
//! "codekb-extract-rust lifecycle management"; Remaining-work #12: batch
//! extraction).
//!
//! This crate owns the boundary between the core Rust process and the
//! out-of-process, pinned-rust-analyzer `codekb-ra-worker` executable (plan
//! section 5: "The Rust semantic adapter is a Rust executable built against
//! a pinned rust-analyzer revision"): locating the worker binary
//! ([`locate_worker`]), spawning it against one Cargo package/target
//! ([`run_worker`]) or against many crate instances sharing one workspace
//! load ([`run_worker_batch`]), and decoding the [`codekb_schema`] protocol
//! session(s) it streams back, including enforcing a wall-clock timeout.
//! The wire format itself, and the message-ordering contract that makes a
//! malformed or truncated stream a typed error rather than corrupted data,
//! live in `codekb-schema`; this crate only manages the process(es) that
//! speak it -- mirroring `codekb-extract-cxx`'s relationship to
//! `codekb-clang-driver`.

mod config;
mod error;
mod worker;

pub use config::{BatchEntry, RaWorkerConfig, RustTarget, WORKER_ENV_VAR, locate_worker};
pub use error::ExtractRustError;
pub use worker::{RustExtraction, probe_extractor_version, run_worker, run_worker_batch};
