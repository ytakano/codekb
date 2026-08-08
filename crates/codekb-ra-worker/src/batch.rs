//! Parsing a `codekb-ra-worker --batch` input file (plan/codekb.md
//! Remaining-work #12): a JSON-Lines file, one entry per crate instance to
//! extract from the single rust-analyzer workspace load `--batch` triggers
//! (see `workspace::load_workspace`/`workspace::find_crate_instance`, and
//! `main.rs`'s `run_batch`).

use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

use crate::cli::{TargetSelector, parse_target};

/// One entry of a `--batch` file: the `BuildContextId` (an opaque `u32`
/// here, exactly as `--build-context` is for the non-batch path) this
/// entry's session's facts belong to, and which package/target to extract
/// for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchEntry {
    pub build_context: u32,
    pub package: String,
    pub target: TargetSelector,
}

/// The on-disk JSON shape of one [`BatchEntry`] line, before `target` is
/// parsed via [`parse_target`] (identical `lib`/`bin:NAME`/`proc-macro`
/// syntax to `--target`'s).
#[derive(Debug, Deserialize)]
struct WireBatchEntry {
    build_context: u32,
    package: String,
    target: String,
}

/// Reads and parses `path` as a `--batch` JSON-Lines file: one JSON object
/// per non-blank line, `{"build_context": u32, "package": "name", "target":
/// "lib"|"bin:NAME"|"proc-macro"}`, in file order.
///
/// # Errors
///
/// Returns an error if `path` cannot be read, if any non-blank line is not
/// valid JSON in this shape, if a line's `target` does not match
/// `lib`/`bin:NAME`/`proc-macro`, or if the file contains no entries at
/// all.
pub fn parse_batch_file(path: &Path) -> Result<Vec<BatchEntry>> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read batch file {}", path.display()))?;

    let mut entries = Vec::new();
    for (line_no, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let display_line = line_no
            .checked_add(1)
            .ok_or_else(|| anyhow!("batch file {} has too many lines to index", path.display()))?;
        let wire: WireBatchEntry = serde_json::from_str(line).with_context(|| {
            format!(
                "failed to parse batch file {} line {display_line}",
                path.display()
            )
        })?;
        let target = parse_target(&wire.target).map_err(|message| {
            anyhow!(
                "batch file {} line {display_line}: {message}",
                path.display()
            )
        })?;
        entries.push(BatchEntry {
            build_context: wire.build_context,
            package: wire.package,
            target,
        });
    }

    if entries.is_empty() {
        bail!("batch file {} contains no entries", path.display());
    }
    Ok(entries)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use std::path::PathBuf;

    use super::{BatchEntry, TargetSelector, parse_batch_file};

    fn write_temp(tag: &str, contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "codekb-ra-worker-batch-parse-test-{tag}-{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, contents).expect("write temp batch file");
        path
    }

    #[test]
    fn parses_entries_in_order_and_skips_blank_lines() {
        let path = write_temp(
            "ok",
            "{\"build_context\": 1, \"package\": \"a\", \"target\": \"lib\"}\n\n\
             {\"build_context\": 2, \"package\": \"b\", \"target\": \"bin:tool\"}\n",
        );
        let entries = parse_batch_file(&path).expect("parse batch file");
        assert_eq!(
            entries,
            vec![
                BatchEntry {
                    build_context: 1,
                    package: "a".to_owned(),
                    target: TargetSelector::Lib,
                },
                BatchEntry {
                    build_context: 2,
                    package: "b".to_owned(),
                    target: TargetSelector::Bin("tool".to_owned()),
                },
            ]
        );
        std::fs::remove_file(&path).expect("remove temp batch file");
    }

    #[test]
    fn rejects_an_unknown_target_syntax() {
        let path = write_temp(
            "bad-target",
            "{\"build_context\": 1, \"package\": \"a\", \"target\": \"dylib\"}\n",
        );
        assert!(parse_batch_file(&path).is_err());
        std::fs::remove_file(&path).expect("remove temp batch file");
    }

    #[test]
    fn rejects_malformed_json() {
        let path = write_temp("bad-json", "not json\n");
        assert!(parse_batch_file(&path).is_err());
        std::fs::remove_file(&path).expect("remove temp batch file");
    }

    #[test]
    fn rejects_an_empty_file() {
        let path = write_temp("empty", "");
        assert!(parse_batch_file(&path).is_err());
        std::fs::remove_file(&path).expect("remove temp batch file");
    }
}
