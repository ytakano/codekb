//! Integration test for `codekb-ra-worker --oracle` (plan/codekb.md
//! Remaining-work #1): spawns the real worker binary directly (its
//! `--oracle` wire format is a small custom JSON-Lines protocol, not the
//! `codekb-schema` extractor protocol `codekb_extract_rust::run_worker*`
//! wraps, so there is no higher-level Rust helper to drive it through)
//! against a scratch single-crate workspace, mirroring `tests/batch.rs`'s
//! scratch-workspace pattern for a controlled, known source layout.
//!
//! Checks:
//! * a request positioned at a function's definition returns both of its
//!   known callers;
//! * a request naming a file the workspace does not contain reports
//!   `error != null` instead of aborting the process;
//! * a later, valid request in the same file still gets answered --
//!   one bad request never kills the stream;
//! * a request positioned at the very START of the item (column 1, the
//!   `f` of `fn`) resolves exactly like one positioned at the name token
//!   -- `codekb_schema::SourceSpan`'s stored definition span covers the
//!   whole item (`HasSource::source_with_range`'s documented behavior),
//!   not the name token specifically, so `codekb-bench eval` sends
//!   positions from that span's *start*; found via dogfooding (see
//!   `oracle::resolve_name_offset`'s doc comment) when an early eval run
//!   against the self-repo reported zero oracle callers for every single
//!   sampled target -- this test pins the fix as a regression test.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const CARGO_TOML: &str = r#"[package]
name = "fixture_oracle"
version = "0.1.0"
edition = "2021"
"#;

// Line/col map (1-based), relied on by the requests built below:
//   line 1: `fn callee() {}`               -- "callee" name starts at col 4
//   line 3: `pub fn caller1() {`           -- "caller1" name starts at col 8
//   line 4: `    callee();`
//   line 5: `}`
//   line 7: `pub fn caller2() {`
//   line 8: `    callee();`
//   line 9: `}`
const LIB_RS: &str = "fn callee() {}\n\npub fn caller1() {\n    callee();\n}\n\npub fn caller2() {\n    callee();\n}\n";

/// A fresh scratch single-crate cargo workspace under the system temp dir,
/// tagged so parallel test runs do not collide on disk.
fn scratch_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-ra-worker-oracle-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    let src = dir.join("src");
    fs::create_dir_all(&src).expect("create scratch src dir");
    fs::write(dir.join("Cargo.toml"), CARGO_TOML).expect("write Cargo.toml");
    fs::write(src.join("lib.rs"), LIB_RS).expect("write src/lib.rs");
    dir
}

#[test]
fn oracle_reports_known_callers_and_survives_an_unresolvable_request() {
    let dir = scratch_workspace("basic");
    let requests_path = dir.join("requests.jsonl");
    let requests = format!(
        "{}\n{}\n{}\n",
        serde_json::json!({"kind": "callers", "file": "src/lib.rs", "line": 1, "col": 4}),
        serde_json::json!({"kind": "callers", "file": "src/does_not_exist.rs", "line": 1, "col": 1}),
        serde_json::json!({"kind": "callers", "file": "src/lib.rs", "line": 3, "col": 8}),
    );
    fs::write(&requests_path, requests).expect("write requests file");

    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let output = Command::new(worker_binary)
        .arg("--workspace-root")
        .arg(&dir)
        .arg("--oracle")
        .arg(&requests_path)
        .output()
        .expect("spawn codekb-ra-worker --oracle");
    assert!(
        output.status.success(),
        "oracle mode must exit 0 even with per-request errors: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("oracle stdout is valid UTF-8");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "one response per request line, in order: stdout={stdout}"
    );

    // Request 0: `callee`'s definition -- both `caller1` and `caller2` call it.
    let resp0: serde_json::Value = serde_json::from_str(lines[0]).expect("parse response 0");
    assert!(
        resp0["error"].is_null(),
        "callee's incoming-calls request must not error: {resp0}"
    );
    let names0: Vec<&str> = resp0["callers"]
        .as_array()
        .expect("callers is a JSON array")
        .iter()
        .map(|caller| caller["name"].as_str().expect("caller name is a string"))
        .collect();
    assert!(
        names0.contains(&"caller1"),
        "expected caller1 among callee's callers: {resp0}"
    );
    assert!(
        names0.contains(&"caller2"),
        "expected caller2 among callee's callers: {resp0}"
    );

    // Request 1: a file the workspace does not contain -- must report an
    // error, not kill the process or the rest of the stream.
    let resp1: serde_json::Value = serde_json::from_str(lines[1]).expect("parse response 1");
    assert!(
        !resp1["error"].is_null(),
        "a request naming a nonexistent file must report an error: {resp1}"
    );
    assert!(
        resp1["callers"]
            .as_array()
            .expect("callers is a JSON array")
            .is_empty(),
        "an errored request must report no callers: {resp1}"
    );

    // Request 2: `caller1`'s own definition -- processed even though the
    // request right before it failed to resolve; nothing calls `caller1`.
    let resp2: serde_json::Value = serde_json::from_str(lines[2]).expect("parse response 2");
    assert!(
        resp2["error"].is_null(),
        "caller1's incoming-calls request must not error: {resp2}"
    );
    assert!(
        resp2["callers"]
            .as_array()
            .expect("callers is a JSON array")
            .is_empty(),
        "nothing calls caller1: {resp2}"
    );
}

/// Regression test for a dogfooding-discovered defect (see this file's
/// module doc comment): a request positioned at the very start of the item
/// -- not its name token -- must still resolve, because that is what
/// `codekb_schema::SourceSpan::start_line`/`start_col` actually stores for
/// a definition.
#[test]
fn oracle_resolves_a_position_at_the_item_start_not_just_the_name_token() {
    let dir = scratch_workspace("item-start");
    let requests_path = dir.join("requests.jsonl");
    // Column 1 of line 1 is the `f` of `fn callee`, not `callee`'s own name
    // token (column 4) -- exactly what `SourceSpan::start_col` would record
    // for this item, since it has no doc comments/attributes/visibility
    // keyword ahead of `fn`.
    let requests = format!(
        "{}\n",
        serde_json::json!({"kind": "callers", "file": "src/lib.rs", "line": 1, "col": 1}),
    );
    fs::write(&requests_path, requests).expect("write requests file");

    let worker_binary = env!("CARGO_BIN_EXE_codekb-ra-worker");
    let output = Command::new(worker_binary)
        .arg("--workspace-root")
        .arg(&dir)
        .arg("--oracle")
        .arg(&requests_path)
        .output()
        .expect("spawn codekb-ra-worker --oracle");
    assert!(
        output.status.success(),
        "oracle mode must exit 0: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("oracle stdout is valid UTF-8");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one response per request: stdout={stdout}");

    let response: serde_json::Value = serde_json::from_str(lines[0]).expect("parse response");
    assert!(
        response["error"].is_null(),
        "an item-start position must resolve, not error: {response}"
    );
    let names: Vec<&str> = response["callers"]
        .as_array()
        .expect("callers is a JSON array")
        .iter()
        .map(|caller| caller["name"].as_str().expect("caller name is a string"))
        .collect();
    assert!(
        names.contains(&"caller1") && names.contains(&"caller2"),
        "an item-start position must find the same callers as the name-token position: {response}"
    );
}
