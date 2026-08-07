//! Snippet extraction: turning a candidate's definition location into
//! actual source text (plan/codekb.md Phase 12 "Candidate sources": "Target
//! definition", "Signature and documentation", ...).
//!
//! # Snippet extraction
//!
//! A candidate's definition is expanded to whole lines, from its recorded
//! start line through its recorded end line (or, when the end line is not
//! known -- see [`crate::definitions::DefinitionIndex::end_line`] -- just
//! the start line alone), capped at [`MAX_SNIPPET_LINES`] lines total. The
//! cap keeps one pathologically large definition (a generated file, a huge
//! match statement) from consuming an entire bundle's budget by itself;
//! 120 was chosen as generous enough for the overwhelming majority of real
//! function/type definitions while still bounding worst-case cost.
//!
//! [`codekb_schema::SourceSpan`] documents its end position as *exclusive*,
//! but this planner always expands to whole lines regardless of column, so
//! it treats the recorded `end_line` as the last line to include -- at
//! most one trailing line (often blank, or just a closing brace) beyond the
//! column-exact end position. That imprecision is acceptable for a context
//! snippet; it is not used for anything requiring exact source reproduction.
//!
//! # Token estimation
//!
//! `estimated_tokens = ceil(snippet_bytes / 4)`: a fixed, well-known rule of
//! thumb for English-like source text (roughly 4 bytes per token) used
//! because this crate has no tokenizer dependency and does not need one --
//! the budget only needs a consistent, monotonic proxy for "how much of the
//! budget would this cost", not an exact count for any specific model.
//!
//! # Path safety
//!
//! Every read joins the candidate's repository-relative file path onto
//! [`codekb_core::RepoRoot::path`] and rejects the result unless
//! [`codekb_core::RepoRoot::contains`] confirms it stays under the
//! repository root -- the same guard `codekb-cli`/`codekb-mcp` use for any
//! path built from a stored relative path, since a corrupted or
//! adversarially-crafted fact could otherwise name a `../../etc/passwd`-
//! style escape.

use codekb_core::RepoRoot;

use crate::error::ContextError;

/// Maximum number of lines any single snippet may span, regardless of its
/// candidate's recorded definition length (see this module's docs).
pub(crate) const MAX_SNIPPET_LINES: u32 = 120;

/// One line short of [`MAX_SNIPPET_LINES`], kept as a separate named
/// constant (rather than computed with `- 1` at each use site) so the cap
/// computation in [`extract`] needs no runtime arithmetic at all.
const MAX_SNIPPET_LINES_LESS_ONE: u32 = MAX_SNIPPET_LINES - 1;

/// A successfully read snippet: its text and the actual (possibly capped)
/// line range it covers.
pub(crate) struct Extracted {
    pub(crate) text: String,
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
}

/// Reads `file_rel` (repository-relative) under `repo` and extracts the
/// whole-line range `start_line..=end_line_hint.unwrap_or(start_line)`,
/// capped at [`MAX_SNIPPET_LINES`] lines and at the file's actual line
/// count.
///
/// Returns `Ok(None)` -- not an error -- for every "this candidate's
/// definition cannot be read" outcome this crate treats as an
/// `"no readable definition"` omission rather than a hard failure:
/// `file_rel` resolves outside `repo` ([`RepoRoot::contains`] rejects it),
/// the file cannot be read at all, `start_line` is `0` (not a valid 1-based
/// line), or the resulting range is empty (the file is shorter than
/// `start_line`). This mirrors the plan's guidance to reject repo-escaping
/// paths "via `contains()` -> treat as unreadable" and to treat external
/// stubs/missing files as omitted candidates, not failures.
///
/// # Errors
///
/// Returns [`ContextError::Internal`] only if a line-count-derived numeric
/// conversion overflows `u32`/`usize` -- not expected given `start_line`
/// and the returned range are already bounded by [`MAX_SNIPPET_LINES`] and
/// the file's own line count.
pub(crate) fn extract(
    repo: &RepoRoot,
    file_rel: &str,
    start_line: u32,
    end_line_hint: Option<u32>,
) -> Result<Option<Extracted>, ContextError> {
    if start_line == 0 {
        return Ok(None);
    }
    let path = repo.path().join(file_rel);
    if !repo.contains(&path) {
        return Ok(None);
    }
    let Ok(content) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };

    let start_index = match start_line.checked_sub(1) {
        Some(zero_based) => match usize::try_from(zero_based) {
            Ok(index) => index,
            Err(err) => return Err(ContextError::Internal(err.to_string())),
        },
        None => return Ok(None),
    };

    // Saturating: a `start_line` near `u32::MAX` would just saturate this
    // window bound to `u32::MAX`, which the `.min(file line count)` below
    // clamps to something real regardless -- see this module's docs.
    let window_end = start_line.saturating_add(MAX_SNIPPET_LINES_LESS_ONE);
    let requested_end = end_line_hint.unwrap_or(start_line).max(start_line);
    let capped_end = requested_end.min(window_end);
    let end_bound = match usize::try_from(capped_end) {
        Ok(bound) => bound,
        Err(err) => return Err(ContextError::Internal(err.to_string())),
    };

    let lines: Vec<&str> = content.lines().collect();
    let end_bound = end_bound.min(lines.len());
    let Some(selected) = lines.get(start_index..end_bound) else {
        return Ok(None);
    };
    if selected.is_empty() {
        return Ok(None);
    }

    let end_line = match u32::try_from(end_bound) {
        Ok(line) => line,
        Err(err) => return Err(ContextError::Internal(err.to_string())),
    };
    Ok(Some(Extracted {
        text: selected.join("\n"),
        start_line,
        end_line,
    }))
}

/// `ceil(byte_len / 4)` (this module's "Token estimation" section).
///
/// # Errors
///
/// Returns [`ContextError::Internal`] only if `byte_len` is within 3 of
/// `usize::MAX` -- not expected given every snippet is capped at
/// [`MAX_SNIPPET_LINES`] lines.
pub(crate) fn estimate_tokens(byte_len: usize) -> Result<usize, ContextError> {
    byte_len
        .checked_add(3)
        .and_then(|rounded| rounded.checked_div(4))
        .ok_or_else(|| ContextError::Internal("token estimate overflowed usize".to_owned()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{estimate_tokens, extract};
    use codekb_core::RepoRoot;
    use std::fs;

    fn temp_repo(tag: &str) -> RepoRoot {
        let dir = std::env::temp_dir().join(format!(
            "codekb-context-snippet-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&dir).unwrap();
        RepoRoot::new_unchecked(dir)
    }

    #[test]
    fn extract_reads_the_requested_whole_line_range() {
        let repo = temp_repo("range");
        fs::write(repo.path().join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let extracted = extract(&repo, "a.txt", 2, Some(3)).unwrap().unwrap();
        assert_eq!(extracted.text, "two\nthree");
        assert_eq!(extracted.start_line, 2);
        assert_eq!(extracted.end_line, 3);
    }

    #[test]
    fn extract_falls_back_to_a_single_line_without_an_end_hint() {
        let repo = temp_repo("single-line");
        fs::write(repo.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let extracted = extract(&repo, "a.txt", 2, None).unwrap().unwrap();
        assert_eq!(extracted.text, "two");
        assert_eq!(extracted.end_line, 2);
    }

    #[test]
    fn extract_caps_at_max_snippet_lines() {
        let repo = temp_repo("cap");
        let content = (1..=200)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(repo.path().join("a.txt"), content).unwrap();
        let extracted = extract(&repo, "a.txt", 1, Some(200)).unwrap().unwrap();
        assert_eq!(extracted.start_line, 1);
        assert_eq!(extracted.end_line, 120);
    }

    #[test]
    fn extract_rejects_a_path_escaping_the_repo_root() {
        let repo = temp_repo("escape");
        let extracted = extract(&repo, "../outside.txt", 1, Some(1)).unwrap();
        assert!(extracted.is_none());
    }

    #[test]
    fn extract_is_none_for_a_missing_file() {
        let repo = temp_repo("missing");
        let extracted = extract(&repo, "does-not-exist.txt", 1, Some(1)).unwrap();
        assert!(extracted.is_none());
    }

    #[test]
    fn extract_is_none_when_start_line_is_past_the_end_of_the_file() {
        let repo = temp_repo("past-end");
        fs::write(repo.path().join("a.txt"), "one\ntwo\n").unwrap();
        let extracted = extract(&repo, "a.txt", 10, Some(12)).unwrap();
        assert!(extracted.is_none());
    }

    #[test]
    fn estimate_tokens_rounds_up() {
        assert_eq!(estimate_tokens(0).unwrap(), 0);
        assert_eq!(estimate_tokens(1).unwrap(), 1);
        assert_eq!(estimate_tokens(4).unwrap(), 1);
        assert_eq!(estimate_tokens(5).unwrap(), 2);
    }
}
