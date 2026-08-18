//! Core semantic enums (plan section 7; docs/semantic-model.md sections 3-6, 8).
//!
//! Every enum here serializes with `snake_case` variant names, matching the
//! vocabulary that `docs/semantic-model.md` defines and that
//! `crates/codekb-fixtures/tests/matrix.rs` checks fixture data against.

use serde::{Deserialize, Serialize};

/// The source language a fact was extracted from.
///
/// `C` is additive (no migration; TEXT storage, `snake_case` wire `"c"`),
/// following the same pattern `RelationKind::TestGated` did. It matters only
/// on [`crate::facts::SymbolFact::language`] and other *fact*-level fields:
/// [`crate::facts::StableSymbolKey::language`] deliberately stays `Cxx` for
/// facts extracted from EITHER a C or a C++ translation unit, never `C`.
/// This is load-bearing, not an oversight -- a header shared by a `.c` and a
/// `.cpp` translation unit declares the same symbol, and per
/// `docs/semantic-model.md` section 4.3 ("facts, not keys, carry the
/// context") those two extraction sessions must unify into one cross-
/// snapshot identity; splitting the stable key by C vs. C++ would fracture
/// "callers of foo" into two disjoint answers in a mixed C/C++ repository.
/// So `language` on the stable key names a *unification family*
/// (c-family vs. Rust) rather than a precise source language: every fact
/// still carries its own precise [`Language`] (including `C`), only the
/// cross-snapshot identity groups C and C++ together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Cxx,
    Rust,
    /// A C translation unit's fact, detected authoritatively from Clang's
    /// parsed `LangOptions` (`!LangOptions::CPlusPlus`), never from a file
    /// extension. Never appears on a [`crate::facts::StableSymbolKey`] --
    /// see this enum's own doc comment.
    C,
}

/// The kind of a symbol (docs/semantic-model.md section 4.1).
///
/// Extractors may emit finer-grained language-specific kinds only through the
/// extension tables (plan section 7.7); this core kind is mandatory for every
/// symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Namespace,
    Module,
    Struct,
    Class,
    Union,
    Enum,
    EnumVariant,
    TypeAlias,
    Trait,
    Concept,
    Function,
    Method,
    Constructor,
    Destructor,
    Operator,
    Field,
    Variable,
    Macro,
    TemplateParameter,
    GenericParameter,
    Impl,
    Crate,
    Package,
    File,
}

/// The kind of a non-call relation edge (docs/semantic-model.md section 5).
///
/// ## Effect relation emission status (plan Phase 13a)
///
/// Phase 13's `data`/`effects`/`boundaries` base facts add a set of relation
/// kinds ahead of full extractor support, so storage/query/inference code can
/// be written against the whole vocabulary before every kind has a producer.
/// As of Phase 13a:
///
/// * Emitted by the C++ driver (`codekb-clang-driver`): `Constructs`,
///   `Destroys` (pre-existing), plus `Throws` (`CXXThrowExpr`; a rethrow
///   `throw;` counts, propagation through a callee does not -- that is Phase
///   13b's transitive derivation), `Allocates` (`CXXNewExpr`), and
///   `AccessesGlobalState` (a reference to a non-`const`/`constexpr`
///   namespace-scope global; function-local statics and class-scope static
///   data members are excluded). Plan item 43 Stage FP-1 adds
///   `BindsFunctionPointer` (a concrete function bound into a function-
///   pointer struct/union field, via a designated/positional initializer or
///   an explicit assignment); no widening happens yet, so the call site
///   through such a field stays `Unresolved` even once its binding edges
///   exist.
/// * Emitted by the Rust worker (`codekb-ra-worker`): `Awaits`,
///   `CrossesFfiBoundary` (pre-existing), plus `ContainsUnsafeOperation` (an
///   `unsafe fn` or an `unsafe` block, syntactic -- it does not classify
///   which operation inside is unsafe), `Spawns` (`std::thread::spawn`/
///   `core::thread::spawn` only; other runtime spawners such as tokio are
///   project policy, out of this core rule pack), `Panics` (`panic!`/
///   `unreachable!`/`todo!`/`unimplemented!` by macro-path match, or a method
///   call resolved to `Option`/`Result::{unwrap,expect}`; index-out-of-bounds
///   and arithmetic-overflow panics are not detected), and
///   `AccessesGlobalState` (a reference to a `hir::Static`, mutable or not --
///   distinguishing interior mutability cheaply is not attempted).
/// * **RESERVED** -- no extractor emits these yet: `Reads`, `Writes`,
///   `Borrows`, `Moves`, `Blocks`, `Locks`, `PerformsIo`,
///   `CallsExternalSymbol`. Their absence from a snapshot must not be read as
///   proof the corresponding effect does not occur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Contains,
    Declares,
    Defines,
    References,
    Imports,
    Includes,
    Reexports,
    DependsOn,
    HasType,
    Inherits,
    Implements,
    Overrides,
    Specializes,
    Instantiates,
    SatisfiesBound,
    CallSite,
    CallTarget,
    Constructs,
    Destroys,
    /// RESERVED: no extractor emits this yet.
    Reads,
    /// RESERVED: no extractor emits this yet.
    Writes,
    /// RESERVED: no extractor emits this yet.
    Borrows,
    /// RESERVED: no extractor emits this yet.
    Moves,
    Awaits,
    Spawns,
    Allocates,
    /// RESERVED: no extractor emits this yet.
    Blocks,
    /// RESERVED: no extractor emits this yet.
    Locks,
    Throws,
    Panics,
    /// RESERVED: no extractor emits this yet.
    PerformsIo,
    ContainsUnsafeOperation,
    ExportsSymbol,
    ImportsSymbol,
    CrossesFfiBoundary,
    /// RESERVED: no extractor emits this yet.
    CallsExternalSymbol,
    AccessesGlobalState,
    DeclaresTest,
    ReferencesTestTarget,
    /// Emitted by the Rust worker (`codekb-ra-worker`) for every associated
    /// item of an `impl` block that only exists in a build with `cfg(test)`
    /// enabled -- the impl itself, or a lexically containing module, carries
    /// a `#[cfg(...)]` attribute that cannot be satisfied unless `test` is
    /// (plan/codekb.md item 28; docs/semantic-model.md section 5.5). Subject
    /// is the crate symbol, object is the test-gated item, mirroring
    /// `Defines`'s convention. Distinct from `DeclaresTest` (which marks a
    /// `#[test]`-attributed function itself): a `TestGated` impl method is
    /// not a test function, it is production-shaped code that simply cannot
    /// be reached outside a test binary, and must not be offered as a
    /// dyn-dispatch candidate to a call site reachable from a non-test
    /// binary.
    TestGated,
    /// Subject = a function-pointer-typed struct/union field symbol; object =
    /// a concrete function assigned/initialized into that field somewhere in
    /// the corpus. Emitted by extractors at every designated/positional
    /// initializer and explicit assignment binding a function to the field.
    /// Merge-time widening (later stage) derives May candidate sets for calls
    /// through the field from these edges.
    BindsFunctionPointer,
}

/// The dispatch mechanism at a call site and its expected resolution contract
/// (docs/semantic-model.md section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchKind {
    Direct,
    CxxVirtual,
    CxxMemberPointer,
    FunctionPointer,
    RustInherentMethod,
    RustTraitStatic,
    RustTraitObject,
    Closure,
    Constructor,
    Destructor,
    Operator,
    MacroGenerated,
    ForeignFunction,
    Unknown,
}

/// Whether a relation holds on every execution that reaches the site (`Must`) or
/// only possibly holds (`May`), per docs/semantic-model.md section 3.4.
///
/// Modality is orthogonal to [`Resolution`]: an `Exact` call target is `Must`;
/// each member of a candidate set is `May`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeModality {
    Must,
    May,
}

impl EdgeModality {
    /// Combines the modality of two edges on the same derived path
    /// (docs/semantic-model.md section 3.4): a path is `Must` only when every
    /// edge on it is `Must`; any `May` edge makes the whole path `May`.
    #[must_use]
    pub fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Must, Self::Must) => Self::Must,
            (Self::Must | Self::May, Self::May | Self::Must) => Self::May,
        }
    }
}

/// How complete a `Resolution::CandidateSet` is (docs/semantic-model.md
/// section 3.2).
///
/// Prevents a repository-local set of implementations from being presented as a
/// complete whole-program dispatch set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateCompleteness {
    CompleteWithinBuildContext,
    CompleteWithinRepository,
    RepositoryLocal,
    Partial,
    Unknown,
}

/// Why a reference or call site could not be resolved (docs/semantic-model.md
/// section 3.3).
///
/// `Other` carries a string naming the concrete cause; every other variant is a
/// fixed reason recognized across extractors.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionFailure {
    MissingBuildContext,
    ParseFailure,
    TypeInferenceFailure,
    UnresolvedMacroExpansion,
    UnknownFunctionPointerTarget,
    UnsupportedDynamicLoading,
    IncompleteDependencySource,
    ExtractorFailure,
    Other(String),
}

/// The resolution state of a reference or call site (docs/semantic-model.md
/// section 3.1).
///
/// The payloads are part of the enum so that invalid combinations — an `Exact`
/// result carrying a completeness classification, or an `Unresolved` result
/// without a reason — are unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Exact,
    CandidateSet(CandidateCompleteness),
    Unresolved(ResolutionFailure),
}

impl Resolution {
    /// Returns `true` if the extractor resolved a single target in the selected
    /// build context.
    #[must_use]
    pub fn is_exact(&self) -> bool {
        matches!(self, Self::Exact)
    }

    /// Returns `true` if no supported target set could be produced.
    #[must_use]
    pub fn is_unresolved(&self) -> bool {
        matches!(self, Self::Unresolved(_))
    }

    /// Returns the candidate-set completeness, when this resolution is a
    /// candidate set.
    #[must_use]
    pub fn completeness(&self) -> Option<CandidateCompleteness> {
        match self {
            Self::CandidateSet(completeness) => Some(*completeness),
            Self::Exact | Self::Unresolved(_) => None,
        }
    }

    /// Returns the failure reason, when this resolution is unresolved.
    #[must_use]
    pub fn failure(&self) -> Option<&ResolutionFailure> {
        match self {
            Self::Unresolved(failure) => Some(failure),
            Self::Exact | Self::CandidateSet(_) => None,
        }
    }
}

/// Provenance of one derived call-graph edge (docs/semantic-model.md section
/// 3.2's merge-time candidate-set widening overlay): whether it comes
/// directly from a stored `call_target` fact (`Base`), or was added by
/// merge-time candidate-set widening -- `codekb-normalize` closing a
/// candidate-set call site's declared target over the snapshot-wide
/// `overrides` chain and finding a target no single build context's own
/// `call_target` facts named (`CrossContext`).
///
/// Also the vocabulary stored in `codekb-store`'s `widened_call_targets.
/// provenance` column (a `Base` edge is simply the untouched `call_targets`
/// table, never copied into the overlay): `CrossContext` for the virtual
/// override widening above, and `FunctionPointerBinding` (plan/codekb.md
/// item 43 Stage FP-2) for a DIFFERENT overlay source -- a call site whose
/// resolution is `Unresolved(UnknownFunctionPointerTarget)` and whose
/// `declared_target` names a function-pointer struct/union field
/// (docs/semantic-model.md's Stage FP-1) that at least one
/// `RelationKind::BindsFunctionPointer` relation somewhere in the snapshot
/// binds to a concrete function. Unlike `CrossContext`, this overlay never
/// touches a `candidate_set` call site: its base resolution stays
/// `Unresolved`, and the derived `May` candidates live only in this overlay
/// (see `codekb-normalize`'s widening pass doc comment). The column stays
/// `TEXT` so a future widening source can be added without a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeProvenance {
    Base,
    CrossContext,
    FunctionPointerBinding,
}

/// Cross-snapshot symbol match quality (docs/semantic-model.md section 4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolMatchQuality {
    ExactStableKey,
    SemanticFingerprint,
    SourceAnchor,
    Heuristic,
    Unmatched,
}

/// Which extractor or process produced a fact (plan section 7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactOrigin {
    Clang,
    RustAnalyzer,
    Scip,
    CargoMetadata,
    CompilationDatabase,
    DerivedRule,
    RuntimeTrace,
}

/// How strongly a fact's producer can be trusted (docs/semantic-model.md
/// section 8).
///
/// Precedence for duplicate facts about the same subject in the same build
/// context: `CompilerResolved` > `SemanticIndexer` > `SyntaxFallback`.
/// `Derived` and `Observed` never replace base facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticAuthority {
    CompilerResolved,
    SemanticIndexer,
    Derived,
    Observed,
    SyntaxFallback,
}

/// The lifecycle state of a snapshot (plan Phase 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotState {
    Creating,
    Extracting,
    Normalizing,
    Validating,
    Ready,
    Active,
    Failed,
    GarbageCollectable,
}

/// Visibility of a symbol as seen from outside its defining scope.
///
/// C++ mapping: `public` and external-linkage symbols map to `Public`;
/// `protected` maps to `Restricted`; `private` maps to `Private`. Rust mapping:
/// `pub` maps to `Public`; `pub(crate)` maps to `Crate`; `pub(super)`/
/// `pub(in path)` maps to `Restricted`; unmarked items map to `Private`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Crate,
    Restricted,
    Private,
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::{
        CandidateCompleteness, DispatchKind, EdgeModality, EdgeProvenance, FactOrigin, Language,
        RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotState, SymbolKind,
        SymbolMatchQuality, Visibility,
    };

    fn roundtrip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(value, &back, "roundtrip mismatch for {json}");
    }

    #[test]
    fn language_roundtrips() {
        roundtrip(&Language::Cxx);
        roundtrip(&Language::Rust);
        roundtrip(&Language::C);
    }

    #[test]
    fn every_symbol_kind_roundtrips() {
        for kind in [
            SymbolKind::Namespace,
            SymbolKind::Module,
            SymbolKind::Struct,
            SymbolKind::Class,
            SymbolKind::Union,
            SymbolKind::Enum,
            SymbolKind::EnumVariant,
            SymbolKind::TypeAlias,
            SymbolKind::Trait,
            SymbolKind::Concept,
            SymbolKind::Function,
            SymbolKind::Method,
            SymbolKind::Constructor,
            SymbolKind::Destructor,
            SymbolKind::Operator,
            SymbolKind::Field,
            SymbolKind::Variable,
            SymbolKind::Macro,
            SymbolKind::TemplateParameter,
            SymbolKind::GenericParameter,
            SymbolKind::Impl,
            SymbolKind::Crate,
            SymbolKind::Package,
            SymbolKind::File,
        ] {
            roundtrip(&kind);
        }
    }

    #[test]
    fn every_relation_kind_roundtrips() {
        for kind in [
            RelationKind::Contains,
            RelationKind::Declares,
            RelationKind::Defines,
            RelationKind::References,
            RelationKind::Imports,
            RelationKind::Includes,
            RelationKind::Reexports,
            RelationKind::DependsOn,
            RelationKind::HasType,
            RelationKind::Inherits,
            RelationKind::Implements,
            RelationKind::Overrides,
            RelationKind::Specializes,
            RelationKind::Instantiates,
            RelationKind::SatisfiesBound,
            RelationKind::CallSite,
            RelationKind::CallTarget,
            RelationKind::Constructs,
            RelationKind::Destroys,
            RelationKind::Reads,
            RelationKind::Writes,
            RelationKind::Borrows,
            RelationKind::Moves,
            RelationKind::Awaits,
            RelationKind::Spawns,
            RelationKind::Allocates,
            RelationKind::Blocks,
            RelationKind::Locks,
            RelationKind::Throws,
            RelationKind::Panics,
            RelationKind::PerformsIo,
            RelationKind::ContainsUnsafeOperation,
            RelationKind::ExportsSymbol,
            RelationKind::ImportsSymbol,
            RelationKind::CrossesFfiBoundary,
            RelationKind::CallsExternalSymbol,
            RelationKind::AccessesGlobalState,
            RelationKind::DeclaresTest,
            RelationKind::ReferencesTestTarget,
            RelationKind::TestGated,
        ] {
            roundtrip(&kind);
        }
    }

    #[test]
    fn every_dispatch_kind_roundtrips() {
        for kind in [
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
        ] {
            roundtrip(&kind);
        }
    }

    #[test]
    fn every_candidate_completeness_roundtrips() {
        for completeness in [
            CandidateCompleteness::CompleteWithinBuildContext,
            CandidateCompleteness::CompleteWithinRepository,
            CandidateCompleteness::RepositoryLocal,
            CandidateCompleteness::Partial,
            CandidateCompleteness::Unknown,
        ] {
            roundtrip(&completeness);
        }
    }

    #[test]
    fn every_resolution_failure_roundtrips() {
        for failure in [
            ResolutionFailure::MissingBuildContext,
            ResolutionFailure::ParseFailure,
            ResolutionFailure::TypeInferenceFailure,
            ResolutionFailure::UnresolvedMacroExpansion,
            ResolutionFailure::UnknownFunctionPointerTarget,
            ResolutionFailure::UnsupportedDynamicLoading,
            ResolutionFailure::IncompleteDependencySource,
            ResolutionFailure::ExtractorFailure,
            ResolutionFailure::Other("custom reason".to_owned()),
        ] {
            roundtrip(&failure);
        }
    }

    #[test]
    fn every_resolution_variant_roundtrips() {
        for resolution in [
            Resolution::Exact,
            Resolution::CandidateSet(CandidateCompleteness::Partial),
            Resolution::Unresolved(ResolutionFailure::ParseFailure),
            Resolution::Unresolved(ResolutionFailure::Other("x".to_owned())),
        ] {
            roundtrip(&resolution);
        }
    }

    #[test]
    fn every_symbol_match_quality_roundtrips() {
        for quality in [
            SymbolMatchQuality::ExactStableKey,
            SymbolMatchQuality::SemanticFingerprint,
            SymbolMatchQuality::SourceAnchor,
            SymbolMatchQuality::Heuristic,
            SymbolMatchQuality::Unmatched,
        ] {
            roundtrip(&quality);
        }
    }

    #[test]
    fn every_fact_origin_roundtrips() {
        for origin in [
            FactOrigin::Clang,
            FactOrigin::RustAnalyzer,
            FactOrigin::Scip,
            FactOrigin::CargoMetadata,
            FactOrigin::CompilationDatabase,
            FactOrigin::DerivedRule,
            FactOrigin::RuntimeTrace,
        ] {
            roundtrip(&origin);
        }
    }

    #[test]
    fn every_semantic_authority_roundtrips() {
        for authority in [
            SemanticAuthority::CompilerResolved,
            SemanticAuthority::SemanticIndexer,
            SemanticAuthority::Derived,
            SemanticAuthority::Observed,
            SemanticAuthority::SyntaxFallback,
        ] {
            roundtrip(&authority);
        }
    }

    #[test]
    fn every_snapshot_state_roundtrips() {
        for state in [
            SnapshotState::Creating,
            SnapshotState::Extracting,
            SnapshotState::Normalizing,
            SnapshotState::Validating,
            SnapshotState::Ready,
            SnapshotState::Active,
            SnapshotState::Failed,
            SnapshotState::GarbageCollectable,
        ] {
            roundtrip(&state);
        }
    }

    #[test]
    fn every_visibility_roundtrips() {
        for visibility in [
            Visibility::Public,
            Visibility::Crate,
            Visibility::Restricted,
            Visibility::Private,
        ] {
            roundtrip(&visibility);
        }
    }

    #[test]
    fn edge_modality_roundtrips_and_matches_snake_case() {
        roundtrip(&EdgeModality::Must);
        roundtrip(&EdgeModality::May);
        assert_eq!(
            serde_json::to_value(EdgeModality::May).unwrap(),
            json!("may")
        );
    }

    #[test]
    fn edge_provenance_roundtrips_and_matches_snake_case() {
        roundtrip(&EdgeProvenance::Base);
        roundtrip(&EdgeProvenance::CrossContext);
        roundtrip(&EdgeProvenance::FunctionPointerBinding);
        assert_eq!(
            serde_json::to_value(EdgeProvenance::CrossContext).unwrap(),
            json!("cross_context")
        );
        assert_eq!(
            serde_json::to_value(EdgeProvenance::FunctionPointerBinding).unwrap(),
            json!("function_pointer_binding")
        );
    }

    #[test]
    fn snake_case_string_spot_checks() {
        assert_eq!(
            serde_json::to_value(SymbolKind::TypeAlias).unwrap(),
            json!("type_alias")
        );
        assert_eq!(
            serde_json::to_value(DispatchKind::CxxVirtual).unwrap(),
            json!("cxx_virtual")
        );
        assert_eq!(
            serde_json::to_value(Resolution::Exact).unwrap(),
            json!("exact")
        );
        assert_eq!(
            serde_json::to_value(Resolution::CandidateSet(
                CandidateCompleteness::RepositoryLocal
            ))
            .unwrap(),
            json!({"candidate_set": "repository_local"})
        );
        assert_eq!(
            serde_json::to_value(Resolution::Unresolved(ResolutionFailure::ParseFailure)).unwrap(),
            json!({"unresolved": "parse_failure"})
        );
        assert_eq!(
            serde_json::to_value(ResolutionFailure::Other("x".to_owned())).unwrap(),
            json!({"other": "x"})
        );
        assert_eq!(
            serde_json::to_value(EdgeModality::May).unwrap(),
            json!("may")
        );
    }

    #[test]
    fn fixture_symbol_kind_vocabulary_deserializes() {
        const SYMBOL_KINDS: &[&str] = &[
            "namespace",
            "module",
            "struct",
            "class",
            "union",
            "enum",
            "enum_variant",
            "type_alias",
            "trait",
            "concept",
            "function",
            "method",
            "constructor",
            "destructor",
            "operator",
            "field",
            "variable",
            "macro",
            "template_parameter",
            "generic_parameter",
            "impl",
            "crate",
            "package",
            "file",
        ];
        for s in SYMBOL_KINDS {
            assert!(
                serde_json::from_value::<SymbolKind>(json!(s)).is_ok(),
                "SymbolKind must accept {s:?}"
            );
        }
    }

    #[test]
    fn fixture_relation_kind_vocabulary_deserializes() {
        const RELATION_KINDS: &[&str] = &[
            "contains",
            "declares",
            "defines",
            "references",
            "imports",
            "includes",
            "reexports",
            "depends_on",
            "has_type",
            "inherits",
            "implements",
            "overrides",
            "specializes",
            "instantiates",
            "satisfies_bound",
            "call_site",
            "call_target",
            "constructs",
            "destroys",
            "reads",
            "writes",
            "borrows",
            "moves",
            "awaits",
            "spawns",
            "allocates",
            "blocks",
            "locks",
            "throws",
            "panics",
            "performs_io",
            "contains_unsafe_operation",
            "exports_symbol",
            "imports_symbol",
            "crosses_ffi_boundary",
            "calls_external_symbol",
            "accesses_global_state",
            "declares_test",
            "references_test_target",
        ];
        for s in RELATION_KINDS {
            assert!(
                serde_json::from_value::<RelationKind>(json!(s)).is_ok(),
                "RelationKind must accept {s:?}"
            );
        }
    }

    #[test]
    fn fixture_dispatch_kind_vocabulary_deserializes() {
        const DISPATCH_KINDS: &[&str] = &[
            "direct",
            "cxx_virtual",
            "cxx_member_pointer",
            "function_pointer",
            "rust_inherent_method",
            "rust_trait_static",
            "rust_trait_object",
            "closure",
            "constructor",
            "destructor",
            "operator",
            "macro_generated",
            "foreign_function",
            "unknown",
        ];
        for s in DISPATCH_KINDS {
            assert!(
                serde_json::from_value::<DispatchKind>(json!(s)).is_ok(),
                "DispatchKind must accept {s:?}"
            );
        }
    }

    #[test]
    fn fixture_modality_vocabulary_deserializes() {
        for s in ["must", "may"] {
            assert!(
                serde_json::from_value::<EdgeModality>(json!(s)).is_ok(),
                "EdgeModality must accept {s:?}"
            );
        }
    }

    #[test]
    fn fixture_completeness_vocabulary_deserializes() {
        const COMPLETENESS: &[&str] = &[
            "complete_within_build_context",
            "complete_within_repository",
            "repository_local",
            "partial",
            "unknown",
        ];
        for s in COMPLETENESS {
            assert!(
                serde_json::from_value::<CandidateCompleteness>(json!(s)).is_ok(),
                "CandidateCompleteness must accept {s:?}"
            );
        }
    }

    #[test]
    fn fixture_non_other_reason_vocabulary_deserializes() {
        const ALL_REASONS: &[&str] = &[
            "missing_build_context",
            "parse_failure",
            "type_inference_failure",
            "unresolved_macro_expansion",
            "unknown_function_pointer_target",
            "unsupported_dynamic_loading",
            "incomplete_dependency_source",
            "extractor_failure",
        ];
        for s in ALL_REASONS {
            assert!(
                serde_json::from_value::<ResolutionFailure>(json!(s)).is_ok(),
                "ResolutionFailure must accept {s:?}"
            );
        }
    }

    #[test]
    fn edge_modality_combine_truth_table() {
        assert_eq!(
            EdgeModality::Must.combine(EdgeModality::Must),
            EdgeModality::Must
        );
        assert_eq!(
            EdgeModality::Must.combine(EdgeModality::May),
            EdgeModality::May
        );
        assert_eq!(
            EdgeModality::May.combine(EdgeModality::Must),
            EdgeModality::May
        );
        assert_eq!(
            EdgeModality::May.combine(EdgeModality::May),
            EdgeModality::May
        );
    }

    #[test]
    fn resolution_convenience_predicates() {
        assert!(Resolution::Exact.is_exact());
        assert!(!Resolution::Exact.is_unresolved());
        assert_eq!(Resolution::Exact.completeness(), None);
        assert_eq!(Resolution::Exact.failure(), None);

        let candidate = Resolution::CandidateSet(CandidateCompleteness::Unknown);
        assert!(!candidate.is_exact());
        assert!(!candidate.is_unresolved());
        assert_eq!(
            candidate.completeness(),
            Some(CandidateCompleteness::Unknown)
        );
        assert_eq!(candidate.failure(), None);

        let unresolved = Resolution::Unresolved(ResolutionFailure::ExtractorFailure);
        assert!(!unresolved.is_exact());
        assert!(unresolved.is_unresolved());
        assert_eq!(unresolved.completeness(), None);
        assert_eq!(
            unresolved.failure(),
            Some(&ResolutionFailure::ExtractorFailure)
        );
    }
}
