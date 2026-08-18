//! Human-readable rendering for `codekb query` responses (`plan/codekb.md`
//! Phase 10 acceptance criterion: "timeouts, truncation, and incomplete
//! coverage are explicit").
//!
//! [`emit`] is the one place every subcommand in [`super`] goes through to
//! print its answer, so the coverage line, truncation notice, and
//! unresolved frontier are never accidentally left out of the
//! human-readable rendering path. `--json` bypasses all of this and prints
//! the [`Response`] envelope verbatim, since the envelope already carries
//! the same information as typed fields.
//!
//! The `*_text` helpers duplicate `codekb-query`'s own (crate-private)
//! `snake_case` renderers for the same reason its module doc explains: a
//! public-facing text rendering should not depend on an internal `Serialize`
//! impl staying exactly as it is today.

use codekb_context::{ContextBundle, OmittedCandidate, Snippet};
use codekb_query::{
    CallRef, Derivation, EffectReport, EmptyCandidateSite, ImpactPair, ImpactResponse, Overrides,
    Path, Response, SourceLocation, SymbolDetails, SymbolRef,
};
use codekb_schema::{
    CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance, Language, SymbolKind,
    Visibility,
};
use serde::Serialize;
use serde_json::Value;

use crate::error::CliError;

/// Prints `response`: as pretty JSON when `json`, otherwise a
/// human-readable rendering built from `print_results` plus this module's
/// shared coverage/truncation/frontier reporting.
///
/// # Errors
///
/// Returns [`CliError::QueryJsonRender`] if `json` is set and `response`
/// cannot be serialized (never expected in practice: every `Response<T>`
/// this crate builds is composed entirely of `Serialize`-derived types).
pub(super) fn emit<T, F>(
    response: &Response<T>,
    json: bool,
    print_results: F,
) -> Result<(), CliError>
where
    T: Serialize,
    F: FnOnce(&T),
{
    if json {
        let text = serde_json::to_string_pretty(response).map_err(CliError::QueryJsonRender)?;
        println!("{text}");
    } else {
        print_header(response);
        print_results(&response.results);
        print_frontier(response);
        print_empty_candidates(response);
    }
    Ok(())
}

/// Prints a [`ContextBundle`] (`codekb query context`): as pretty JSON when
/// `json`, otherwise a header (target, purpose, budget, estimated tokens),
/// every primary/supporting snippet's role/reason/file:lines, and the
/// unresolved/omitted sections -- [`ContextBundle`] is `codekb-context`'s
/// own output shape, not a `codekb-query` [`Response`], so it does not go
/// through [`emit`].
///
/// # Errors
///
/// Returns [`CliError::QueryJsonRender`] if `json` is set and `bundle`
/// cannot be serialized (never expected in practice: every field of
/// [`ContextBundle`] is composed of `Serialize`-derived types).
/// Renders a daemon tool's raw JSON answer (Phase B'-2, plan/codekb.md item
/// 17): as pretty JSON when `json` -- byte-identical to what the direct
/// path's [`emit`] would print for the same query, since `codekb-mcp`'s
/// `serde_json` dependency enables the `preserve_order` feature specifically
/// so this round trip (`Response<T>` -> `serde_json::Value` on the daemon
/// side -> back to text here) does not reorder any keys -- or a generic,
/// best-effort human summary otherwise.
///
/// # Why not the same typed tables [`emit`] uses
///
/// [`emit`]'s human rendering (`print_symbol_table`, `print_call_refs`, ...)
/// takes a concrete `codekb-query` result type, which requires
/// `Deserialize` to reconstruct from JSON -- `codekb-query`'s `Response<T>`
/// and its result types (`CallRef`, `SymbolRef`, ...) only derive
/// `Serialize` today, and adding `Deserialize` there is out of this phase's
/// scope. This function instead reads the small set of fields every
/// `Response<T>` envelope shares (`semantic_coverage`, `unresolved_frontier`,
/// `empty_candidates`, `truncated`) directly off the `Value`, so the
/// CLAUDE.md/`docs/semantic-model.md` contract ("coverage/frontier/
/// truncation are never silently dropped") still holds for the daemon path,
/// and prints `results` as pretty JSON rather than a query-specific table.
///
/// # Errors
///
/// Returns [`CliError::QueryJsonRender`] if `json` is set and `value`
/// cannot be serialized (never expected: `value` was itself already
/// deserialized from JSON the daemon sent).
pub(super) fn emit_remote(value: &Value, json: bool) -> Result<(), CliError> {
    if json {
        let text = serde_json::to_string_pretty(value).map_err(CliError::QueryJsonRender)?;
        println!("{text}");
        return Ok(());
    }

    if let Some(coverage) = value.get("semantic_coverage") {
        println!("coverage: {coverage}");
    }
    if let Some(snapshot_id) = value.get("snapshot_id") {
        println!("snapshot: {snapshot_id}");
    }
    if let Some(true) = value.get("truncated").and_then(Value::as_bool) {
        println!("truncated: true (results may be incomplete)");
    }
    if let Some(frontier) = value.get("unresolved_frontier").and_then(Value::as_array)
        && !frontier.is_empty()
    {
        println!("unresolved_frontier: {} site(s)", frontier.len());
    }
    if let Some(empty_candidates) = value.get("empty_candidates").and_then(Value::as_array)
        && !empty_candidates.is_empty()
    {
        println!("empty_candidates: {} site(s)", empty_candidates.len());
    }
    // `results` is present on every `Response<T>` envelope, and is the
    // whole answer for `codekb query context` (this function is also used
    // there, on the already-unwrapped bundle -- see `run_context` -- so
    // `results` is absent in that case and the bundle itself is printed).
    let payload = value.get("results").unwrap_or(value);
    let text = serde_json::to_string_pretty(payload).map_err(CliError::QueryJsonRender)?;
    println!("results:\n{text}");
    Ok(())
}

pub(super) fn emit_context_bundle(bundle: &ContextBundle, json: bool) -> Result<(), CliError> {
    if json {
        let text = serde_json::to_string_pretty(bundle).map_err(CliError::QueryJsonRender)?;
        println!("{text}");
        return Ok(());
    }

    println!(
        "target: {} (norm {})",
        bundle.target.qualified_name, bundle.target.norm_id
    );
    println!("purpose: {}", bundle.purpose);
    println!(
        "budget: {} estimated_tokens: {}",
        bundle.budget, bundle.estimated_tokens
    );

    println!("primary ({}):", bundle.primary.len());
    for snippet in &bundle.primary {
        print_snippet(snippet);
    }
    println!("supporting ({}):", bundle.supporting.len());
    for snippet in &bundle.supporting {
        print_snippet(snippet);
    }

    println!("unresolved ({}):", bundle.unresolved.len());
    for site in &bundle.unresolved {
        println!(
            "  {}:{} caller={} reason={}",
            site.file, site.line, site.caller, site.reason
        );
    }

    println!("omitted ({}):", bundle.omitted.len());
    for candidate in &bundle.omitted {
        print_omitted_candidate(candidate);
    }
    Ok(())
}

fn print_snippet(snippet: &Snippet) {
    println!(
        "  role={} {}:{}-{} reason={}",
        snippet.role, snippet.file, snippet.start_line, snippet.end_line, snippet.reason
    );
    println!(
        "    {} (norm {})",
        snippet.symbol.qualified_name, snippet.symbol.norm_id
    );
}

fn print_omitted_candidate(candidate: &OmittedCandidate) {
    println!(
        "  {} (norm {}) score={} reason={}",
        candidate.symbol.qualified_name,
        candidate.symbol.norm_id,
        candidate.score,
        candidate.reason_included_would_be
    );
}

/// Prints the coverage line every human-readable response starts with, plus
/// a truncation notice and any diagnostics.
fn print_header<T>(response: &Response<T>) {
    let coverage = &response.semantic_coverage;
    print!(
        "coverage: requested={} indexed={} failed={}",
        coverage.requested_contexts, coverage.indexed_contexts, coverage.failed_contexts
    );
    if !coverage.excluded_target_kinds.is_empty() {
        print!(" excluded:");
        for excluded in &coverage.excluded_target_kinds {
            print!(" {}={}", excluded.kind, excluded.count);
        }
    }
    println!();
    if response.truncated {
        println!("truncated: results were cut off by a query limit");
    }
    for diagnostic in &response.diagnostics {
        println!("note: {diagnostic}");
    }
}

/// Prints one line per unresolved call site the query touched, so
/// incompleteness is never silent.
fn print_frontier<T>(response: &Response<T>) {
    for site in &response.unresolved_frontier {
        println!(
            "unresolved: {}:{} caller={} reason={}",
            site.file, site.line, site.caller, site.reason
        );
    }
}

/// Prints one line per empty candidate-set call site the query touched
/// (docs/semantic-model.md section 3.1): a legitimate dynamic-dispatch site
/// with zero visible candidates, kept visibly distinct from
/// [`print_frontier`]'s unresolved sites since it is not a resolution
/// failure.
fn print_empty_candidates<T>(response: &Response<T>) {
    for site in &response.empty_candidates {
        println!("{}", format_empty_candidate_line(site));
    }
}

/// Builds the one line [`print_empty_candidates`] prints per site, factored
/// out so its exact format is unit-testable without capturing stdout.
fn format_empty_candidate_line(site: &EmptyCandidateSite) -> String {
    format!(
        "empty-candidates: {}:{} caller={} dispatch={} completeness={}",
        site.file,
        site.line,
        site.caller,
        dispatch_kind_text(site.dispatch),
        candidate_completeness_text(site.completeness)
    )
}

/// `norm_id, kind, qualified name, definition file:line when present` --
/// shared by `search-symbols`, `references`, and `implementations`.
pub(super) fn print_symbol_table(symbols: &[SymbolRef]) {
    if symbols.is_empty() {
        println!("(no results)");
        return;
    }
    for symbol in symbols {
        println!(
            "{}\t{}\t{}\t{}",
            symbol.norm_id,
            symbol_kind_text(symbol.kind),
            symbol.qualified_name,
            format_location(symbol.definition.as_ref())
        );
    }
}

/// `codekb query symbol`: the symbol reference, its stable key, and every
/// per-build-context session.
pub(super) fn print_symbol_details(details: &SymbolDetails) {
    let symbol = &details.symbol;
    println!("norm_id: {}", symbol.norm_id);
    println!("qualified_name: {}", symbol.qualified_name);
    println!("kind: {}", symbol_kind_text(symbol.kind));
    println!("language: {}", language_text(symbol.language));
    println!(
        "definition: {}",
        format_location(symbol.definition.as_ref())
    );

    let key = &details.stable_key;
    println!("stable_key:");
    println!("  schema_version: {}", key.schema_version);
    println!("  language: {}", language_text(key.language));
    println!("  package_or_crate: {}", key.package_or_crate);
    println!("  semantic_path: {}", key.semantic_path);
    println!("  kind: {}", symbol_kind_text(key.kind));
    println!(
        "  signature_fingerprint: {:032x}",
        key.signature_fingerprint
    );

    println!("sessions ({}):", details.sessions.len());
    for session in &details.sessions {
        println!(
            "  build_context={} visibility={} definition={}",
            session.build_context,
            visibility_text(session.visibility),
            format_location(session.definition.as_ref())
        );
    }
}

/// `from -> to, dispatch, modality, completeness when present, provenance,
/// file:line` -- shared by `callers`, `callees`, and each path's edges.
/// `provenance` is always shown (never a `-` placeholder): `base` is the
/// overwhelmingly common case, but showing it uniformly matches this
/// crate's "incompleteness is always explicit" rendering policy rather than
/// only marking the unusual `cross-context` case.
pub(super) fn print_call_refs(edges: &[CallRef]) {
    if edges.is_empty() {
        println!("(no results)");
        return;
    }
    for edge in edges {
        println!("{}", format_call_ref_line(edge));
    }
}

/// Builds the one line [`print_call_refs`] prints per edge, factored out so
/// its exact format is unit-testable without capturing stdout (mirrors
/// [`format_empty_candidate_line`]).
fn format_call_ref_line(edge: &CallRef) -> String {
    format!(
        "{} -> {}  dispatch={} modality={} completeness={} via={} at {}",
        edge.from.qualified_name,
        edge.to.qualified_name,
        dispatch_kind_text(edge.dispatch),
        edge_modality_text(edge.modality),
        edge.completeness
            .map_or_else(|| "-".to_owned(), candidate_completeness_text),
        edge_provenance_text(edge.provenance),
        format_location(Some(&edge.call_site))
    )
}

/// `codekb query overrides`: both directions, labeled.
pub(super) fn print_overrides(overrides: &Overrides) {
    println!("overriders (symbols that override this symbol):");
    print_symbol_table(&overrides.overriders);
    println!("overridden (symbols this symbol overrides):");
    print_symbol_table(&overrides.overridden);
}

/// `codekb query paths`: every path, numbered, each with its folded
/// modality and edge list.
pub(super) fn print_paths(paths: &[Path]) {
    if paths.is_empty() {
        println!("(no paths)");
        return;
    }
    for (index, path) in paths.iter().enumerate() {
        // Display-only counter: `saturating_add` documents that a stuck
        // count at `usize::MAX` (never reachable in practice, bounded by
        // `--max-paths`) degrades to a repeated label rather than
        // overflowing.
        println!(
            "path {} (modality={}):",
            index.saturating_add(1),
            edge_modality_text(path.modality)
        );
        print_call_refs(&path.edges);
    }
}

/// `codekb query impact`: definitely / possibly / affected public API /
/// affected tests, each capped list labeled with its size.
pub(super) fn print_impact(impact: &ImpactResponse) {
    print_impact_section("definitely", &impact.definitely);
    print_impact_section("possibly", &impact.possibly);
    print_impact_section("affected public api", &impact.affected_public_api);
    print_impact_section("affected tests", &impact.affected_tests);
}

fn print_impact_section(label: &str, pairs: &[ImpactPair]) {
    println!("{label} ({}):", pairs.len());
    for pair in pairs {
        println!(
            "  {} -> {} [{}]",
            pair.root.qualified_name,
            pair.affected.qualified_name,
            edge_modality_text(pair.modality)
        );
    }
}

/// `codekb query effects`: direct / definitely / possibly, each capped list
/// labeled with its size (mirrors `codekb query impact`'s rendering).
pub(super) fn print_effects(report: &EffectReport) {
    println!("effect: {}", report.effect);
    print_symbol_section("direct", &report.direct);
    print_symbol_section("definitely", &report.definitely);
    print_symbol_section("possibly", &report.possibly);
}

fn print_symbol_section(label: &str, symbols: &[SymbolRef]) {
    println!("{label} ({}):", symbols.len());
    for symbol in symbols {
        println!("  {}", symbol.qualified_name);
    }
}

/// `codekb query explain`/`codekb query explain-effect`: one derivation step
/// per line (relation, from -> to, source, reason, completeness, context).
pub(super) fn print_derivation(derivation: &Derivation) {
    println!(
        "{}: {} => {} [{}]",
        derivation.relation,
        derivation.root.qualified_name,
        derivation.result.qualified_name,
        derivation.modality
    );
    if derivation.steps.is_empty() {
        println!("(no steps; trivial reflexive pair)");
    }
    for step in &derivation.steps {
        println!(
            "  {}: {} -> {} source={} reason={} completeness={} context={}",
            step.relation,
            step.from.qualified_name,
            step.to.qualified_name,
            step.source.as_deref().unwrap_or("-"),
            step.reason.as_deref().unwrap_or("-"),
            step.candidate_completeness.as_deref().unwrap_or("-"),
            step.build_context
                .map_or_else(|| "-".to_owned(), |context| context.to_string())
        );
    }
}

fn format_location(location: Option<&SourceLocation>) -> String {
    location.map_or_else(
        || "-".to_owned(),
        |loc| format!("{}:{}", loc.file, loc.line),
    )
}

fn symbol_kind_text(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Namespace => "namespace",
        SymbolKind::Module => "module",
        SymbolKind::Struct => "struct",
        SymbolKind::Class => "class",
        SymbolKind::Union => "union",
        SymbolKind::Enum => "enum",
        SymbolKind::EnumVariant => "enum_variant",
        SymbolKind::TypeAlias => "type_alias",
        SymbolKind::Trait => "trait",
        SymbolKind::Concept => "concept",
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Constructor => "constructor",
        SymbolKind::Destructor => "destructor",
        SymbolKind::Operator => "operator",
        SymbolKind::Field => "field",
        SymbolKind::Variable => "variable",
        SymbolKind::Macro => "macro",
        SymbolKind::TemplateParameter => "template_parameter",
        SymbolKind::GenericParameter => "generic_parameter",
        SymbolKind::Impl => "impl",
        SymbolKind::Crate => "crate",
        SymbolKind::Package => "package",
        SymbolKind::File => "file",
    }
}

fn language_text(language: Language) -> &'static str {
    match language {
        Language::Cxx => "cxx",
        Language::Rust => "rust",
        Language::C => "c",
    }
}

fn visibility_text(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Public => "public",
        Visibility::Crate => "crate",
        Visibility::Restricted => "restricted",
        Visibility::Private => "private",
    }
}

fn edge_modality_text(modality: EdgeModality) -> &'static str {
    match modality {
        EdgeModality::Must => "must",
        EdgeModality::May => "may",
    }
}

fn edge_provenance_text(provenance: EdgeProvenance) -> &'static str {
    match provenance {
        EdgeProvenance::Base => "base",
        EdgeProvenance::CrossContext => "cross-context",
        EdgeProvenance::FunctionPointerBinding => "function-pointer-binding",
    }
}

fn dispatch_kind_text(kind: DispatchKind) -> &'static str {
    match kind {
        DispatchKind::Direct => "direct",
        DispatchKind::CxxVirtual => "cxx_virtual",
        DispatchKind::CxxMemberPointer => "cxx_member_pointer",
        DispatchKind::FunctionPointer => "function_pointer",
        DispatchKind::RustInherentMethod => "rust_inherent_method",
        DispatchKind::RustTraitStatic => "rust_trait_static",
        DispatchKind::RustTraitObject => "rust_trait_object",
        DispatchKind::Closure => "closure",
        DispatchKind::Constructor => "constructor",
        DispatchKind::Destructor => "destructor",
        DispatchKind::Operator => "operator",
        DispatchKind::MacroGenerated => "macro_generated",
        DispatchKind::ForeignFunction => "foreign_function",
        DispatchKind::Unknown => "unknown",
    }
}

fn candidate_completeness_text(completeness: CandidateCompleteness) -> String {
    match completeness {
        CandidateCompleteness::CompleteWithinBuildContext => "complete_within_build_context",
        CandidateCompleteness::CompleteWithinRepository => "complete_within_repository",
        CandidateCompleteness::RepositoryLocal => "repository_local",
        CandidateCompleteness::Partial => "partial",
        CandidateCompleteness::Unknown => "unknown",
    }
    .to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{format_call_ref_line, format_empty_candidate_line};
    use codekb_query::{CallRef, EmptyCandidateSite, SourceLocation, SymbolRef};
    use codekb_schema::{
        CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance, Language, SymbolKind,
    };

    /// Locks down the exact `empty-candidates:` line format (file, line,
    /// caller, dispatch, completeness) so a future refactor of this
    /// module's text renderers cannot silently drop a field a human reading
    /// `codekb query callers`/`callees`/`paths` output depends on.
    #[test]
    fn format_empty_candidate_line_reports_location_caller_dispatch_and_completeness() {
        let site = EmptyCandidateSite {
            file: "src/app.rs".to_owned(),
            line: 42,
            caller: "app::Caller".to_owned(),
            dispatch: DispatchKind::RustTraitObject,
            completeness: CandidateCompleteness::RepositoryLocal,
        };

        assert_eq!(
            format_empty_candidate_line(&site),
            "empty-candidates: src/app.rs:42 caller=app::Caller dispatch=rust_trait_object \
             completeness=repository_local"
        );
    }

    /// Every [`DispatchKind`]/[`CandidateCompleteness`] variant must render
    /// without panicking (the `match`es in `dispatch_kind_text`/
    /// `candidate_completeness_text` are exhaustive, so this also catches a
    /// future variant added to either enum without a corresponding arm).
    #[test]
    fn format_empty_candidate_line_never_panics_across_every_dispatch_and_completeness() {
        const DISPATCH_KINDS: &[DispatchKind] = &[
            DispatchKind::Direct,
            DispatchKind::CxxVirtual,
            DispatchKind::CxxMemberPointer,
            DispatchKind::FunctionPointer,
            DispatchKind::RustInherentMethod,
            DispatchKind::RustTraitStatic,
            DispatchKind::RustTraitObject,
            DispatchKind::Closure,
            DispatchKind::Constructor,
            DispatchKind::Destructor,
            DispatchKind::Operator,
            DispatchKind::MacroGenerated,
            DispatchKind::ForeignFunction,
            DispatchKind::Unknown,
        ];
        const COMPLETENESS_LEVELS: &[CandidateCompleteness] = &[
            CandidateCompleteness::CompleteWithinBuildContext,
            CandidateCompleteness::CompleteWithinRepository,
            CandidateCompleteness::RepositoryLocal,
            CandidateCompleteness::Partial,
            CandidateCompleteness::Unknown,
        ];

        for &dispatch in DISPATCH_KINDS {
            for &completeness in COMPLETENESS_LEVELS {
                let site = EmptyCandidateSite {
                    file: "src/app.rs".to_owned(),
                    line: 1,
                    caller: "app::Caller".to_owned(),
                    dispatch,
                    completeness,
                };
                let line = format_empty_candidate_line(&site);
                assert!(line.starts_with("empty-candidates: src/app.rs:1 caller=app::Caller"));
            }
        }
    }

    fn sample_symbol_ref(norm_id: u32, qualified_name: &str) -> SymbolRef {
        SymbolRef {
            norm_id,
            qualified_name: qualified_name.to_owned(),
            kind: SymbolKind::Function,
            language: Language::Cxx,
            definition: Some(SourceLocation {
                file: "src/app.cpp".to_owned(),
                line: 1,
            }),
        }
    }

    /// Locks down `print_call_refs`'s exact per-edge line format, including
    /// the `via=` provenance marker Part 3 (merge-time candidate-set
    /// widening) adds -- always shown, `base` in the common case.
    #[test]
    fn format_call_ref_line_reports_dispatch_modality_completeness_and_provenance() {
        let edge = CallRef {
            from: sample_symbol_ref(1, "app::Caller"),
            to: sample_symbol_ref(2, "app::Callee"),
            modality: EdgeModality::May,
            dispatch: DispatchKind::CxxVirtual,
            completeness: Some(CandidateCompleteness::Partial),
            provenance: EdgeProvenance::CrossContext,
            call_site: SourceLocation {
                file: "src/app.cpp".to_owned(),
                line: 25,
            },
            build_context: 0,
        };

        assert_eq!(
            format_call_ref_line(&edge),
            "app::Caller -> app::Callee  dispatch=cxx_virtual modality=may \
             completeness=partial via=cross-context at src/app.cpp:25"
        );
    }

    /// A `Base`-provenance `Must` edge (no completeness) still always shows
    /// `via=base` -- provenance is never omitted, matching this crate's
    /// "incompleteness is always explicit" rendering policy.
    #[test]
    fn format_call_ref_line_always_shows_base_provenance() {
        let edge = CallRef {
            from: sample_symbol_ref(1, "app::Caller"),
            to: sample_symbol_ref(2, "app::Callee"),
            modality: EdgeModality::Must,
            dispatch: DispatchKind::Direct,
            completeness: None,
            provenance: EdgeProvenance::Base,
            call_site: SourceLocation {
                file: "src/app.cpp".to_owned(),
                line: 10,
            },
            build_context: 0,
        };

        assert_eq!(
            format_call_ref_line(&edge),
            "app::Caller -> app::Callee  dispatch=direct modality=must completeness=- \
             via=base at src/app.cpp:10"
        );
    }

    /// Plan/codekb.md item 43 Stage FP-2: a function-pointer-binding-derived
    /// `May` edge shows `via=function-pointer-binding`, mirroring the
    /// `cross-context` case above -- the two prior tests together make
    /// `edge_provenance_text`'s match exhaustive across every
    /// [`EdgeProvenance`] variant.
    #[test]
    fn format_call_ref_line_shows_function_pointer_binding_provenance() {
        let edge = CallRef {
            from: sample_symbol_ref(1, "call_read"),
            to: sample_symbol_ref(2, "read_impl"),
            modality: EdgeModality::May,
            dispatch: DispatchKind::FunctionPointer,
            completeness: Some(CandidateCompleteness::Unknown),
            provenance: EdgeProvenance::FunctionPointerBinding,
            call_site: SourceLocation {
                file: "src/caller.c".to_owned(),
                line: 1,
            },
            build_context: 0,
        };

        assert_eq!(
            format_call_ref_line(&edge),
            "call_read -> read_impl  dispatch=function_pointer modality=may \
             completeness=unknown via=function-pointer-binding at src/caller.c:1"
        );
    }
}
