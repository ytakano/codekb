//! Base semantic fact records (plan sections 7.1-7.7).

use serde::{Deserialize, Serialize};

use crate::enums::{
    DispatchKind, EdgeModality, FactOrigin, Language, RelationKind, Resolution, SemanticAuthority,
    SymbolKind, Visibility,
};
use crate::ids::{BuildContextId, CallSiteId, EvidenceId, FileId, SymbolId, TypeId};

/// A contiguous region of source text.
///
/// Lines and columns are 1-based; the end position is exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: FileId,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

/// Encodes a `u128` as a 32-character lowercase hex string.
///
/// Neither JSON nor TOML has a native 128-bit integer type, so
/// [`StableSymbolKey::signature_fingerprint`] is serialized through this module
/// via `#[serde(with = "hex128")]`.
mod hex128 {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S>(value: &u128, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{value:032x}"))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<u128, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        u128::from_str_radix(&text, 16).map_err(D::Error::custom)
    }
}

/// Cross-snapshot symbol identity (docs/semantic-model.md section 4.3).
///
/// Deliberately excludes the build context: the same symbol seen from two
/// contexts shares one key. Context-dependent facts stay separate because facts,
/// not keys, carry the context.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StableSymbolKey {
    pub schema_version: u32,
    pub language: Language,
    pub package_or_crate: String,
    pub semantic_path: String,
    pub kind: SymbolKind,
    /// Hashes the canonical signature (parameter types, return type,
    /// const/ref qualifiers, ABI) so overloads get distinct keys. Serialized as
    /// a 32-character lowercase hex string; see the `hex128` module.
    #[serde(with = "hex128")]
    pub signature_fingerprint: u128,
}

/// A symbol interned in a snapshot (plan section 7.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SymbolFact {
    pub id: SymbolId,
    pub stable_key: StableSymbolKey,
    pub language: Language,
    pub kind: SymbolKind,
    pub display_name: String,
    pub qualified_name: String,
    pub definition: Option<SourceSpan>,
    pub build_context: BuildContextId,
    pub visibility: Visibility,
    pub evidence: EvidenceId,
}

/// One syntactic call expression (plan section 7.4).
///
/// `declared_target` holds the statically resolved declaration for dynamic
/// dispatch, such as the virtual method named at a C++ call site or the trait
/// method named at a Rust trait-object call site. `receiver_type` holds the
/// static receiver type where one exists. Candidate targets are normalized into
/// separate [`CallTargetFact`] records; candidate completeness and unresolved
/// reasons live inside `resolution`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CallSiteFact {
    pub id: CallSiteId,
    pub caller: SymbolId,
    pub span: SourceSpan,
    pub dispatch: DispatchKind,
    pub declared_target: Option<SymbolId>,
    pub receiver_type: Option<TypeId>,
    pub resolution: Resolution,
    pub build_context: BuildContextId,
    pub evidence: EvidenceId,
}

/// One possible target of a call site.
///
/// `modality` is `Must` iff `resolution` on the owning [`CallSiteFact`] is
/// `Exact`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CallTargetFact {
    pub call_site: CallSiteId,
    pub target: SymbolId,
    pub modality: EdgeModality,
    pub evidence: EvidenceId,
}

/// The generic non-call relation edge (docs/semantic-model.md section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RelationFact {
    pub subject: SymbolId,
    pub kind: RelationKind,
    pub object: SymbolId,
    pub build_context: BuildContextId,
    pub evidence: EvidenceId,
}

/// Provenance for a base fact (plan section 7.6).
///
/// `expansion_span` is populated only when the fact exists solely
/// post-macro-expansion, alongside the spelling location in `source_span`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Evidence {
    pub id: EvidenceId,
    pub source_span: Option<SourceSpan>,
    pub expansion_span: Option<SourceSpan>,
    pub origin: FactOrigin,
    pub extractor_version: String,
    pub build_context: BuildContextId,
    pub semantic_authority: SemanticAuthority,
}

/// The invalidation unit for incremental updates (plan Phase 11).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticShardKey {
    CxxTranslationUnit {
        context: BuildContextId,
        main_file: FileId,
    },
    RustCrateInstance {
        context: BuildContextId,
        crate_key: String,
    },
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

    use super::{
        CallSiteFact, CallTargetFact, Evidence, RelationFact, SemanticShardKey, SourceSpan,
        StableSymbolKey, SymbolFact,
    };
    use crate::enums::{
        CandidateCompleteness, DispatchKind, EdgeModality, FactOrigin, Language, RelationKind,
        Resolution, ResolutionFailure, SemanticAuthority, SymbolKind, Visibility,
    };
    use crate::ids::{BuildContextId, CallSiteId, EvidenceId, FileId, SymbolId, TypeId};

    fn roundtrip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(value, &back, "roundtrip mismatch for {json}");
    }

    fn sample_span() -> SourceSpan {
        SourceSpan {
            file: FileId(1),
            start_line: 10,
            start_col: 5,
            end_line: 10,
            end_col: 20,
        }
    }

    fn sample_key() -> StableSymbolKey {
        StableSymbolKey {
            schema_version: crate::SCHEMA_VERSION,
            language: Language::Cxx,
            package_or_crate: "app".to_owned(),
            semantic_path: "app::Controller::run".to_owned(),
            kind: SymbolKind::Method,
            signature_fingerprint: 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
        }
    }

    #[test]
    fn source_span_roundtrips() {
        roundtrip(&sample_span());
    }

    #[test]
    fn stable_symbol_key_roundtrips() {
        roundtrip(&sample_key());
    }

    #[test]
    fn symbol_fact_roundtrips() {
        let fact = SymbolFact {
            id: SymbolId(1),
            stable_key: sample_key(),
            language: Language::Cxx,
            kind: SymbolKind::Method,
            display_name: "run".to_owned(),
            qualified_name: "app::Controller::run".to_owned(),
            definition: Some(sample_span()),
            build_context: BuildContextId(1),
            visibility: Visibility::Public,
            evidence: EvidenceId(1),
        };
        roundtrip(&fact);
    }

    #[test]
    fn call_site_fact_roundtrips() {
        let fact = CallSiteFact {
            id: CallSiteId(1),
            caller: SymbolId(1),
            span: sample_span(),
            dispatch: DispatchKind::CxxVirtual,
            declared_target: Some(SymbolId(2)),
            receiver_type: Some(TypeId(3)),
            resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
            build_context: BuildContextId(1),
            evidence: EvidenceId(1),
        };
        roundtrip(&fact);

        let unresolved = CallSiteFact {
            resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
            declared_target: None,
            receiver_type: None,
            ..fact
        };
        roundtrip(&unresolved);
    }

    #[test]
    fn call_target_fact_roundtrips() {
        let fact = CallTargetFact {
            call_site: CallSiteId(1),
            target: SymbolId(2),
            modality: EdgeModality::May,
            evidence: EvidenceId(1),
        };
        roundtrip(&fact);
    }

    #[test]
    fn relation_fact_roundtrips() {
        let fact = RelationFact {
            subject: SymbolId(1),
            kind: RelationKind::Overrides,
            object: SymbolId(2),
            build_context: BuildContextId(1),
            evidence: EvidenceId(1),
        };
        roundtrip(&fact);
    }

    #[test]
    fn evidence_roundtrips() {
        let evidence = Evidence {
            id: EvidenceId(1),
            source_span: Some(sample_span()),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "1.2.3".to_owned(),
            build_context: BuildContextId(1),
            semantic_authority: SemanticAuthority::CompilerResolved,
        };
        roundtrip(&evidence);

        let macro_evidence = Evidence {
            expansion_span: Some(sample_span()),
            origin: FactOrigin::RustAnalyzer,
            ..evidence
        };
        roundtrip(&macro_evidence);
    }

    #[test]
    fn semantic_shard_key_roundtrips() {
        roundtrip(&SemanticShardKey::CxxTranslationUnit {
            context: BuildContextId(1),
            main_file: FileId(1),
        });
        roundtrip(&SemanticShardKey::RustCrateInstance {
            context: BuildContextId(2),
            crate_key: "app[features=production]".to_owned(),
        });
    }

    #[test]
    fn signature_fingerprint_hex_roundtrips_including_leading_zeros() {
        for fingerprint in [
            0u128,
            1u128,
            u128::MAX,
            0x0000_0000_0000_0000_0000_0000_0000_00ffu128,
        ] {
            let key = StableSymbolKey {
                signature_fingerprint: fingerprint,
                ..sample_key()
            };
            let json = serde_json::to_value(&key).expect("serialize");
            let hex = json
                .get("signature_fingerprint")
                .and_then(serde_json::Value::as_str)
                .expect("signature_fingerprint must serialize as a string");
            assert_eq!(
                hex.len(),
                32,
                "hex encoding must be 32 chars for {fingerprint}"
            );
            assert_eq!(hex, format!("{fingerprint:032x}"));
            let back: StableSymbolKey = serde_json::from_value(json).expect("deserialize");
            assert_eq!(back.signature_fingerprint, fingerprint);
        }
    }

    #[test]
    fn stable_symbol_key_roundtrips_through_toml() {
        let key = sample_key();
        let text = toml::to_string(&key).expect("serialize to toml");
        let back: StableSymbolKey = toml::from_str(&text).expect("deserialize from toml");
        assert_eq!(back, key);
    }
}
