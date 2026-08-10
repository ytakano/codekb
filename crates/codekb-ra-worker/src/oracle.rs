//! `codekb-ra-worker --oracle` (plan/codekb.md Remaining-work #1): a
//! differential-testing reference oracle for `codekb-bench eval`.
//!
//! Loads a rust-analyzer workspace exactly once -- the same
//! [`crate::workspace::load_workspace`] a `--batch` group uses -- then
//! answers a stream of call-hierarchy requests against it using
//! rust-analyzer's own [`ra_ap_ide::Analysis::incoming_calls`], so `codekb`'s
//! `find_callers` answers can be checked against a second, independently
//! implemented resolver over the same source.
//!
//! # Wire format
//!
//! One JSON object per line on both sides (stdin is not used; requests come
//! from the `--oracle <PATH>` file, responses go to stdout).
//!
//! Request: `{"kind":"callers","file":"<workspace-relative path>",
//! "line":<1-based>,"col":<1-based>}`, positioned ANYWHERE within a
//! function item's full definition span (1-based line, 1-based UTF-8-byte
//! column) -- exactly what [`crate::emit`]'s `SourceSpan::start_line`/
//! `start_col` already produce for a definition: `HasSource::source_with_range`
//! (`emit.rs`'s `definition_span` caller) reports the whole item's syntax
//! range (doc comments, attributes, visibility, the `fn` keyword, and the
//! body), not its name token specifically. [`resolve_position`] locates the
//! enclosing `fn` item at the given offset and retargets to ITS name
//! token's position before calling `incoming_calls` (which only matches a
//! `Name`/`NameRef` AST node exactly at the given offset) -- this is why a
//! request need not (and in practice usually does not) point at the name
//! token directly.
//!
//! Response: `{"target":{"file":<echoed request file>,"line":<echoed
//! request line>},"callers":[{"file":"<absolute path>","line":<1-based def
//! line of the calling function>,"name":"<caller name>"}, ...],
//! "error":null}` -- or, when the request cannot be resolved,
//! `{"target":...,"callers":[],"error":"<reason>"}`. A per-request failure
//! never aborts the stream: this mirrors `--batch`'s per-entry failure
//! contract (`main.rs::emit_batch_entry`), so one bad request never loses
//! the rest of the run.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context as _, Result};
use ra_ap_ide::{
    Analysis, AnalysisHost, CallHierarchyConfig, CallItem, FileId, FilePosition, LineCol, TextSize,
};
use ra_ap_paths::AbsPathBuf;
use ra_ap_syntax::AstNode;
use ra_ap_syntax::ast::{self, HasName as _};
use ra_ap_vfs::{Vfs, VfsPath};
use serde::{Deserialize, Serialize};

use crate::workspace::LoadedWorkspace;

/// One line of the `--oracle` requests file.
#[derive(Debug, Deserialize)]
struct Request {
    kind: String,
    file: String,
    line: u32,
    col: u32,
}

/// The request's own position, echoed back on every [`Response`] (including
/// failed ones) so the caller can match a response to the request that
/// produced it without re-parsing the request line.
#[derive(Debug, Serialize)]
struct TargetRef {
    file: String,
    line: u32,
}

/// One calling function, as [`ra_ap_ide::Analysis::incoming_calls`] reports
/// it: the calling function's own definition position (its navigation
/// target's focus range), never the individual call-site range.
///
/// `line` is the name-token (focus) line. `item_start_line`/`item_end_line`
/// span the whole item (`full_range`: doc comments, attributes, body), so a
/// consumer can match a definition position that points anywhere within the
/// item -- codekb's stored definition spans start at the item's leading
/// edge, which on a doc-commented function can be dozens of lines above the
/// name token, and a caller nested in a closure lies strictly inside its
/// enclosing named function's item range (rust-analyzer attributes incoming
/// calls to the nearest named function, codekb to the closure itself).
#[derive(Debug, Serialize)]
struct CallerRef {
    file: String,
    line: u32,
    item_start_line: u32,
    item_end_line: u32,
    name: String,
}

/// One line of `--oracle` output.
#[derive(Debug, Serialize)]
struct Response {
    target: TargetRef,
    callers: Vec<CallerRef>,
    error: Option<String>,
}

/// Runs the oracle: reads newline-delimited [`Request`]s from
/// `requests_path`, writes one newline-delimited [`Response`] per
/// non-blank request line to `out`. Consumes `loaded` because
/// [`AnalysisHost::with_database`] needs to take its `RootDatabase` by
/// value; that database is loaded once, before this function is called, and
/// never mutated again.
///
/// # Errors
///
/// Returns an error only for a failure that prevents the stream from being
/// processed at all: reading `requests_path`, encoding a response, or
/// writing to `out`. A single request's own resolution failure is reported
/// in that request's `Response::error` field instead (see this module's doc
/// comment) and never aborts the loop.
pub fn run(loaded: LoadedWorkspace, requests_path: &Path, out: &mut impl Write) -> Result<()> {
    let contents = fs::read_to_string(requests_path).with_context(|| {
        format!(
            "failed to read oracle requests file {}",
            requests_path.display()
        )
    })?;

    let vfs = loaded.vfs;
    let workspace_root = loaded.workspace_root;
    // `AnalysisHost::analysis()` clones the database into an independent,
    // read-only snapshot; the host itself is not needed past this point
    // since this worker never applies a change to it.
    let analysis = AnalysisHost::with_database(loaded.db).analysis();

    for (line_no, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(line) {
            Ok(request) => answer(&analysis, &vfs, &workspace_root, &request),
            Err(err) => {
                let display_line = line_no.checked_add(1).with_context(|| {
                    format!("{} has too many lines to index", requests_path.display())
                })?;
                Response {
                    target: TargetRef {
                        file: String::new(),
                        line: 0,
                    },
                    callers: Vec::new(),
                    error: Some(format!(
                        "requests file line {display_line}: failed to parse request: {err}"
                    )),
                }
            }
        };
        let encoded =
            serde_json::to_string(&response).context("failed to encode oracle response")?;
        writeln!(out, "{encoded}").context("failed to write oracle response")?;
    }
    Ok(())
}

/// Answers one successfully-parsed [`Request`], never failing: any
/// resolution problem becomes `Response::error` instead of an `Err`
/// ([`run`]'s per-request failure contract).
fn answer(
    analysis: &Analysis,
    vfs: &Vfs,
    workspace_root: &AbsPathBuf,
    request: &Request,
) -> Response {
    let target = TargetRef {
        file: request.file.clone(),
        line: request.line,
    };
    if request.kind != "callers" {
        return Response {
            target,
            callers: Vec::new(),
            error: Some(format!(
                "unsupported request kind {:?} (only \"callers\" is implemented)",
                request.kind
            )),
        };
    }
    match callers_for(analysis, vfs, workspace_root, request) {
        Ok(callers) => Response {
            target,
            callers,
            error: None,
        },
        Err(reason) => Response {
            target,
            callers: Vec::new(),
            error: Some(reason),
        },
    }
}

/// Resolves `request`'s position and returns rust-analyzer's own incoming-
/// call answer for the function defined there.
fn callers_for(
    analysis: &Analysis,
    vfs: &Vfs,
    workspace_root: &AbsPathBuf,
    request: &Request,
) -> Result<Vec<CallerRef>, String> {
    let position = resolve_position(
        vfs,
        workspace_root,
        analysis,
        &request.file,
        request.line,
        request.col,
    )?;
    let config = CallHierarchyConfig {
        exclude_tests: false,
        ra_fixture: ra_ap_ide::RaFixtureConfig::default(),
    };
    let items = analysis
        .incoming_calls(&config, position)
        .map_err(|err| format!("analysis canceled while computing incoming calls: {err}"))?
        // This worker's pinned `ra_ap_ide` (0.0.345) implements
        // `incoming_calls` to always return `Some(vec)` -- an empty vec is
        // its "no callers found" answer, and the outer `Option` has no
        // `None`-producing path in that implementation. Treating `None` as
        // an error (rather than defaulting to empty) keeps that assumption
        // honest: if a future pinned version ever does return `None`, this
        // surfaces as a reported oracle error instead of silently reporting
        // "zero callers" for a request that was never actually answered.
        .ok_or_else(|| {
            "incoming_calls returned no result (unexpected on this rust-analyzer version)"
                .to_owned()
        })?;

    let mut callers = Vec::with_capacity(items.len());
    for item in &items {
        callers.push(render_caller(analysis, vfs, item)?);
    }
    Ok(callers)
}

/// Resolves a workspace-relative `file`/1-based `line`/1-based `col` request
/// position into a rust-analyzer [`FilePosition`].
fn resolve_position(
    vfs: &Vfs,
    workspace_root: &AbsPathBuf,
    analysis: &Analysis,
    file: &str,
    line: u32,
    col: u32,
) -> Result<FilePosition, String> {
    let abs_path = workspace_root.join(file);
    let vfs_path = VfsPath::from(abs_path);
    let file_id = vfs
        .file_id(&vfs_path)
        .map(|(file_id, _excluded)| file_id)
        .ok_or_else(|| format!("file not found in the loaded workspace: {file}"))?;
    let line_index = analysis
        .file_line_index(file_id)
        .map_err(|err| format!("analysis canceled while reading {file}'s line index: {err}"))?;
    let line0 = line
        .checked_sub(1)
        .ok_or_else(|| "line must be 1-based (>= 1)".to_owned())?;
    let col0 = col
        .checked_sub(1)
        .ok_or_else(|| "col must be 1-based (>= 1)".to_owned())?;
    let offset = line_index
        .offset(LineCol {
            line: line0,
            col: col0,
        })
        .ok_or_else(|| format!("no offset found for {file}:{line}:{col}"))?;
    let name_offset = resolve_name_offset(analysis, file_id, offset, file, line, col)?;
    Ok(FilePosition {
        file_id,
        offset: name_offset,
    })
}

/// Retargets `offset` (anywhere within a function item's full definition
/// span, per this module's doc comment) to the offset of that item's own
/// name token: parses `file_id`, finds the enclosing `ast::Fn` at `offset`,
/// and returns the start of its `name()` token's range.
fn resolve_name_offset(
    analysis: &Analysis,
    file_id: FileId,
    offset: TextSize,
    file: &str,
    line: u32,
    col: u32,
) -> Result<TextSize, String> {
    let parsed = analysis
        .parse(file_id)
        .map_err(|err| format!("analysis canceled while parsing {file}: {err}"))?;
    let function = ra_ap_syntax::algo::find_node_at_offset::<ast::Fn>(parsed.syntax(), offset)
        .ok_or_else(|| format!("no enclosing fn item found at {file}:{line}:{col}"))?;
    let name = function.name().ok_or_else(|| {
        format!("fn item at {file}:{line}:{col} has no name token (should not happen)")
    })?;
    Ok(name.syntax().text_range().start())
}

/// Renders one [`CallItem`] (a calling function) as a [`CallerRef`]: its
/// navigation target's focus position (falling back to the full range when
/// there is no narrower focus range), converted to an absolute path and a
/// 1-based definition line.
fn render_caller(analysis: &Analysis, vfs: &Vfs, item: &CallItem) -> Result<CallerRef, String> {
    let target = &item.target;
    let anchor = target.focus_range.unwrap_or(target.full_range);
    let line_index = analysis
        .file_line_index(target.file_id)
        .map_err(|err| format!("analysis canceled while resolving a caller's position: {err}"))?;
    let one_based_line = |offset, what: &str| -> Result<u32, String> {
        let line_col = line_index
            .try_line_col(offset)
            .ok_or_else(|| format!("caller {what} offset has no line/column"))?;
        line_col
            .line
            .checked_add(1)
            .ok_or_else(|| format!("caller {what} line overflowed u32"))
    };
    let line = one_based_line(anchor.start(), "definition")?;
    let item_start_line = one_based_line(target.full_range.start(), "item start")?;
    let item_end_line = one_based_line(target.full_range.end(), "item end")?;
    let vfs_path = vfs.file_path(target.file_id);
    let abs_path = vfs_path
        .as_path()
        .ok_or_else(|| "caller file is not a real filesystem path".to_owned())?;
    Ok(CallerRef {
        file: abs_path.to_string(),
        line,
        item_start_line,
        item_end_line,
        name: target.name.as_str().to_owned(),
    })
}
