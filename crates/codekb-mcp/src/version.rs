//! Daemon version handshake (plan/codekb.md item 17, Phase B'-2).
//!
//! The daemon's rmcp `initialize` handshake reports [`expected_server_version`]
//! as its `serverInfo.version` (see `CodekbServer`'s `ServerHandler::get_info` impl);
//! the thin CLI client (`codekb-cli`'s `commands::daemon`) computes the same
//! string on every invocation and compares it, via [`version_matches`],
//! against whatever server it just connected to reports. A mismatch means
//! the running daemon was built from different sources than the CLI binary
//! that just ran -- most commonly, `cargo build` produced a fresh
//! `codekb`/`codekb-mcp` binary while an old daemon process, still running
//! the previous binary's code, is still resident. The CLI's response to a
//! mismatch is to stop the stale daemon and let auto-spawn bring up a fresh
//! one (see `codekb-cli`'s `commands::daemon` and the `codekb` skill docs).
//!
//! # Why more than `CARGO_PKG_VERSION+schema.N`
//!
//! plan/codekb.md's Phase B'-2 design names the version string
//! `CARGO_PKG_VERSION+schema.N`. That alone cannot detect the common
//! dogfooding case this handshake exists for: every crate in this workspace
//! is an unpublished `0.1.0`, so a `cargo build` that changes source but not
//! `Cargo.toml`'s version produces an identical `CARGO_PKG_VERSION`, and the
//! schema version changes far less often than the code does. Appended here
//! is a `+build.<fingerprint>` component: the modification time of the
//! running process's own executable file, read once via
//! [`std::env::current_exe`] whenever [`expected_server_version`] is called.
//! A long-running daemon process keeps reporting the fingerprint of the
//! binary it was actually loaded from; a freshly spawned CLI process
//! computes the fingerprint of whatever binary is on disk *now* -- which
//! differs the instant a rebuild replaces that file, even when neither the
//! crate version nor the schema version changed. This is a deliberate
//! extension of the plan's literal format, not a replacement: the
//! `CARGO_PKG_VERSION+schema.N` prefix is unchanged, so a schema or crate
//! version bump is still visible in the string too.

use std::time::UNIX_EPOCH;

/// The daemon version handshake string this build expects to see (and
/// reports as its own `serverInfo.version`): see this module's docs for the
/// `+build.<fingerprint>` extension beyond the plan's literal
/// `CARGO_PKG_VERSION+schema.N` format.
#[must_use]
pub fn expected_server_version() -> String {
    format!(
        "{}+schema.{}+build.{}",
        env!("CARGO_PKG_VERSION"),
        codekb_schema::SCHEMA_VERSION,
        build_fingerprint()
    )
}

/// Returns `true` iff `reported` (a connected peer's `serverInfo.version`)
/// matches [`expected_server_version`] for this process.
#[must_use]
pub fn version_matches(reported: &str) -> bool {
    reported == expected_server_version()
}

/// A fingerprint that changes whenever the running process's own executable
/// file is replaced on disk (see this module's docs): the file's
/// last-modified time, in whole seconds since the Unix epoch, rendered as
/// decimal.
///
/// `"unknown"` if the running executable's path or metadata cannot be
/// determined -- a documented fallback, not a swallowed failure:
/// [`expected_server_version`] is called from `rmcp::ServerHandler::get_info`,
/// which has no `Result` to propagate through, and a fixed fallback string
/// still participates correctly in [`version_matches`]'s equality check (it
/// simply stops being rebuild-sensitive on whatever rare platform cannot
/// report its own executable's mtime).
fn build_fingerprint() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "unknown".to_owned();
    };
    let Ok(metadata) = exe.metadata() else {
        return "unknown".to_owned();
    };
    let Ok(modified) = metadata.modified() else {
        return "unknown".to_owned();
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().to_string(),
        Err(_) => "unknown".to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{expected_server_version, version_matches};

    #[test]
    fn expected_version_is_stable_within_one_process() {
        assert_eq!(expected_server_version(), expected_server_version());
    }

    #[test]
    fn expected_version_carries_the_schema_version() {
        let version = expected_server_version();
        assert!(version.contains(&format!("+schema.{}", codekb_schema::SCHEMA_VERSION)));
    }

    #[test]
    fn version_matches_is_true_for_this_process_own_string() {
        assert!(version_matches(&expected_server_version()));
    }

    #[test]
    fn version_matches_is_false_for_a_different_string() {
        assert!(!version_matches("not-a-real-version"));
    }
}
