//! [`SymbolRef`]: the one rendering every symbol appearing in a query result
//! goes through (OBJECTIVE C: "every symbol in results rendered as
//! `SymbolRef`... resolved via canonical symbols").
//!
//! Also holds the small `snake_case` text renderers shared by
//! [`crate::response::FrontierSite::reason`] and the Phase 9 explanation
//! engine's `String`-typed fields -- see each function's doc comment for why
//! they are hand-written matches rather than a `serde_json` round trip (the
//! technique `codekb-store` uses internally): a public API-facing text
//! rendering should not depend on an internal serde representation staying
//! exactly as it is today.

use codekb_schema::{
    CandidateCompleteness, DispatchKind, Language, ResolutionFailure, SymbolKind, Visibility,
};
use serde::Serialize;

/// A source location rendered for external consumption: a repository-
/// relative file path (or the `"file#N"` fallback -- see
/// [`crate::response::FrontierSite::file`]) and a 1-based line number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceLocation {
    /// Repository-relative file path, or `"file#N"` fallback.
    pub file: String,
    /// 1-based source line.
    pub line: u32,
}

/// A symbol rendered for a query result: stable-key-group identity
/// (`norm_id`) plus the canonical representative's display data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolRef {
    /// Dense norm id of this symbol's stable-key group within the queried
    /// snapshot. Valid only for that snapshot (docs/semantic-model.md
    /// section 4.2).
    pub norm_id: u32,
    /// Qualified name of the canonical representative.
    pub qualified_name: String,
    /// Kind of the canonical representative.
    pub kind: SymbolKind,
    /// Source language of the canonical representative.
    pub language: Language,
    /// Definition site of the canonical representative, when it has one.
    pub definition: Option<SourceLocation>,
}

/// One session (per-build-context) symbol backing a [`SymbolRef`]'s
/// stable-key group, as returned by
/// [`crate::QueryService::get_symbol`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSymbol {
    /// Build context this session symbol was extracted in.
    pub build_context: u32,
    /// Visibility recorded for this session symbol.
    pub visibility: Visibility,
    /// Definition site recorded for this session symbol, when it has one.
    pub definition: Option<SourceLocation>,
}

/// Full detail for one norm symbol, as returned by
/// [`crate::QueryService::get_symbol`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolDetails {
    /// The rendered symbol.
    pub symbol: SymbolRef,
    /// The cross-snapshot stable key every session symbol in this group
    /// shares (docs/semantic-model.md section 4.3).
    pub stable_key: codekb_schema::StableSymbolKey,
    /// Every session symbol in this stable-key group, ordered by build
    /// context.
    pub sessions: Vec<SessionSymbol>,
}

/// Renders a [`DispatchKind`] as its `snake_case` wire tag.
///
/// `DispatchKind` carries no per-variant data, so this could in principle
/// round-trip through `serde_json` the way `codekb-store` encodes its `TEXT`
/// columns; a hand-written match is used here instead so this crate's
/// external text rendering cannot silently drift if `codekb-schema`'s
/// `Serialize` impl ever changes for internal storage reasons.
#[must_use]
pub(crate) fn dispatch_kind_text(kind: DispatchKind) -> String {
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
    .to_owned()
}

/// Renders a [`CandidateCompleteness`] as its `snake_case` wire tag.
#[must_use]
pub(crate) fn candidate_completeness_text(completeness: CandidateCompleteness) -> String {
    match completeness {
        CandidateCompleteness::CompleteWithinBuildContext => "complete_within_build_context",
        CandidateCompleteness::CompleteWithinRepository => "complete_within_repository",
        CandidateCompleteness::RepositoryLocal => "repository_local",
        CandidateCompleteness::Partial => "partial",
        CandidateCompleteness::Unknown => "unknown",
    }
    .to_owned()
}

/// Renders a [`ResolutionFailure`] as its `snake_case` wire tag, or
/// `"other: <message>"` for [`ResolutionFailure::Other`] (whose message has
/// no fixed vocabulary to render as a bare tag).
#[must_use]
pub(crate) fn resolution_failure_text(failure: &ResolutionFailure) -> String {
    match failure {
        ResolutionFailure::MissingBuildContext => "missing_build_context".to_owned(),
        ResolutionFailure::ParseFailure => "parse_failure".to_owned(),
        ResolutionFailure::TypeInferenceFailure => "type_inference_failure".to_owned(),
        ResolutionFailure::UnresolvedMacroExpansion => "unresolved_macro_expansion".to_owned(),
        ResolutionFailure::UnknownFunctionPointerTarget => {
            "unknown_function_pointer_target".to_owned()
        }
        ResolutionFailure::UnsupportedDynamicLoading => "unsupported_dynamic_loading".to_owned(),
        ResolutionFailure::IncompleteDependencySource => "incomplete_dependency_source".to_owned(),
        ResolutionFailure::ExtractorFailure => "extractor_failure".to_owned(),
        ResolutionFailure::Other(message) => format!("other: {message}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{
        CandidateCompleteness, DispatchKind, ResolutionFailure, candidate_completeness_text,
        dispatch_kind_text, resolution_failure_text,
    };

    #[test]
    fn dispatch_kind_text_matches_schema_vocabulary() {
        assert_eq!(dispatch_kind_text(DispatchKind::CxxVirtual), "cxx_virtual");
        assert_eq!(
            dispatch_kind_text(DispatchKind::RustTraitObject),
            "rust_trait_object"
        );
        assert_eq!(dispatch_kind_text(DispatchKind::Unknown), "unknown");
    }

    /// Every [`DispatchKind`] variant must render to its own distinct,
    /// documented `snake_case` tag: this is this crate's public wire
    /// vocabulary (agents and the CLI match against these exact strings), so
    /// a spot check of a few variants would miss a copy-paste mistake in any
    /// arm the spot check did not happen to cover.
    #[test]
    fn dispatch_kind_text_covers_every_variant_with_a_distinct_tag() {
        let variants = [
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
        let mut seen = std::collections::HashSet::new();
        for kind in variants {
            let text = dispatch_kind_text(kind);
            assert!(!text.is_empty(), "{kind:?} must render a non-empty tag");
            assert_eq!(
                text,
                text.to_lowercase(),
                "{kind:?}'s tag must already be snake_case/lowercase"
            );
            assert!(
                seen.insert(text.clone()),
                "{kind:?}'s tag {text:?} collides with another variant's tag"
            );
        }
    }

    #[test]
    fn candidate_completeness_text_matches_schema_vocabulary() {
        assert_eq!(
            candidate_completeness_text(CandidateCompleteness::RepositoryLocal),
            "repository_local"
        );
        assert_eq!(
            candidate_completeness_text(CandidateCompleteness::Partial),
            "partial"
        );
    }

    /// Every [`CandidateCompleteness`] variant renders to its own distinct
    /// tag (same rationale as the `DispatchKind` exhaustiveness test above).
    #[test]
    fn candidate_completeness_text_covers_every_variant_with_a_distinct_tag() {
        let variants = [
            CandidateCompleteness::CompleteWithinBuildContext,
            CandidateCompleteness::CompleteWithinRepository,
            CandidateCompleteness::RepositoryLocal,
            CandidateCompleteness::Partial,
            CandidateCompleteness::Unknown,
        ];
        let mut seen = std::collections::HashSet::new();
        for completeness in variants {
            let text = candidate_completeness_text(completeness);
            assert!(
                seen.insert(text.clone()),
                "{completeness:?}'s tag {text:?} collides with another variant's tag"
            );
        }
    }

    #[test]
    fn resolution_failure_text_renders_other_with_message() {
        assert_eq!(
            resolution_failure_text(&ResolutionFailure::UnknownFunctionPointerTarget),
            "unknown_function_pointer_target"
        );
        assert_eq!(
            resolution_failure_text(&ResolutionFailure::Other("custom".to_owned())),
            "other: custom"
        );
    }

    /// Every fixed-vocabulary [`ResolutionFailure`] variant (everything but
    /// `Other`, whose message is caller-supplied) renders to its own
    /// distinct tag, and none of them collides with the `"other: "`-prefixed
    /// rendering `Other` produces.
    #[test]
    fn resolution_failure_text_covers_every_fixed_variant_with_a_distinct_tag() {
        let variants = [
            ResolutionFailure::MissingBuildContext,
            ResolutionFailure::ParseFailure,
            ResolutionFailure::TypeInferenceFailure,
            ResolutionFailure::UnresolvedMacroExpansion,
            ResolutionFailure::UnknownFunctionPointerTarget,
            ResolutionFailure::UnsupportedDynamicLoading,
            ResolutionFailure::IncompleteDependencySource,
            ResolutionFailure::ExtractorFailure,
        ];
        let mut seen = std::collections::HashSet::new();
        for failure in &variants {
            let text = resolution_failure_text(failure);
            assert!(
                !text.starts_with("other:"),
                "{failure:?} must not render like `Other`'s message tag"
            );
            assert!(
                seen.insert(text.clone()),
                "{failure:?}'s tag {text:?} collides with another variant's tag"
            );
        }
    }
}
