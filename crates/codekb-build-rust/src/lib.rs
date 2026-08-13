//! Cargo metadata and Rust crate-context discovery.
//!
//! Implements the Phase 1 "Cargo workspace and crate-context discovery" and
//! "Toolchain fingerprinting" milestones (`plan/codekb.md`): probing the
//! active Rust toolchain ([`probe_toolchain`]) and, for a Cargo workspace,
//! discovering the default set of [`RustBuildContext`]s
//! (`docs/semantic-model.md` sections 2.2 and 2.3) via [`discover_contexts`].

mod context;
mod error;
mod toolchain;

pub use context::{
    DiscoveredContexts, RustBuildContext, RustContextSpec, TargetKind, discover_contexts,
    resolve_default_features,
};
pub use error::RustDiscoveryError;
pub use toolchain::{CommandRunner, SystemRunner, ToolchainInfo, probe_toolchain};
