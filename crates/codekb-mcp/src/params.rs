//! Input parameter types for every MCP tool in [`crate::tools`].
//!
//! Every type here derives `schemars::JsonSchema` (the input schema `rmcp`
//! publishes through `tools/list`), `serde::Deserialize` (what `rmcp`
//! decodes a `tools/call` request's `arguments` into), and `serde::Serialize`
//! (used only by this crate's own round-trip tests, not by the wire
//! protocol). Doc comments on every field become the schema's
//! per-property `description`.
//!
//! Every `limit`/`max_depth`/`max_paths` field is `Option`: `None` means
//! "use the query service's documented default", not "unbounded" -- see
//! [`crate::limits::clamp`], which additionally clamps any caller-supplied
//! value down to that same default as a maximum (`plan/codekb.md` Phase 10:
//! "MCP callers cannot exceed the bounded defaults").

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Parameters for `search_symbols`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchSymbolsParams {
    /// Substring to search for in a symbol's qualified name or semantic
    /// path (case-sensitive).
    pub pattern: String,
    /// Maximum number of results. Capped at the query service's documented
    /// default (100) even if a larger value is given.
    pub limit: Option<usize>,
}

/// Parameters for `get_symbol`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetSymbolParams {
    /// A numeric norm id (as a string or number), or a search pattern
    /// naming exactly one symbol.
    pub symbol: String,
}

/// Parameters for `find_references`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindReferencesParams {
    /// A numeric norm id, or a search pattern naming exactly one symbol.
    pub symbol: String,
    /// Maximum number of results. Capped at the query service's documented
    /// default (100) even if a larger value is given.
    pub limit: Option<usize>,
}

/// Parameters for `find_callers` and `find_callees`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindCallsParams {
    /// A numeric norm id, or a search pattern naming exactly one symbol.
    pub symbol: String,
    /// Include `May` (candidate-set) edges, not just `Must` (exact) ones.
    /// Defaults to `false`.
    #[serde(default)]
    pub include_candidates: bool,
    /// Maximum number of results. Capped at the query service's documented
    /// default (100) even if a larger value is given.
    pub limit: Option<usize>,
}

/// Parameters for `find_implementations` and `find_overrides`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindRelationParams {
    /// A numeric norm id, or a search pattern naming exactly one symbol.
    pub symbol: String,
}

/// Parameters for `find_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindPathsParams {
    /// Source symbol: a numeric norm id, or a search pattern naming exactly
    /// one symbol.
    pub from: String,
    /// Destination symbol: a numeric norm id, or a search pattern naming
    /// exactly one symbol.
    pub to: String,
    /// Allow the search to cross `May` (candidate-set) edges. Defaults to
    /// `false`.
    #[serde(default)]
    pub include_candidates: bool,
    /// Minimum candidate-set completeness a crossed `May` edge must have
    /// (`snake_case`, e.g. `"repository_local"`).
    pub min_completeness: Option<String>,
    /// Maximum number of edges on any returned path. Capped at the query
    /// service's documented default (12) even if a larger value is given.
    pub max_depth: Option<u32>,
    /// Maximum number of paths returned. Capped at the query service's
    /// documented default (10) even if a larger value is given.
    pub max_paths: Option<usize>,
}

/// Parameters for `change_impact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeImpactParams {
    /// Changed symbols, each a numeric norm id or a search pattern naming
    /// exactly one symbol.
    pub changed: Vec<String>,
    /// Maximum number of items in each of the response's four result
    /// lists. Capped at the query service's documented default (100) even
    /// if a larger value is given.
    pub limit: Option<usize>,
}

/// Parameters for `explain_relation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExplainRelationParams {
    /// Changed root symbol: a numeric norm id, or a search pattern naming
    /// exactly one symbol.
    pub root: String,
    /// Affected symbol to explain: a numeric norm id, or a search pattern
    /// naming exactly one symbol.
    pub affected: String,
}

/// Parameters for `find_effects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindEffectsParams {
    /// The effect name, `snake_case` (e.g. `"panics"`, `"allocates"`,
    /// `"contains_unsafe_operation"`).
    pub effect: String,
    /// Maximum number of items in each of the response's three result
    /// lists. Capped at the query service's documented default (100) even
    /// if a larger value is given.
    pub limit: Option<usize>,
}

/// Parameters for `explain_effect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExplainEffectParams {
    /// The effect name, `snake_case` (e.g. `"panics"`, `"allocates"`,
    /// `"contains_unsafe_operation"`).
    pub effect: String,
    /// Symbol to explain: a numeric norm id, or a search pattern naming
    /// exactly one symbol.
    pub symbol: String,
}

/// Parameters for `get_context_bundle` (plan/codekb.md Phase 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetContextBundleParams {
    /// A numeric norm id, or a search pattern naming exactly one symbol.
    pub symbol: String,
    /// Why context is wanted, as a `snake_case`
    /// [`codekb_context::ContextPurpose`] name (`"understand"`, `"modify"`,
    /// `"debug"`, `"review"`, `"test"`, or `"refactor"`).
    pub purpose: String,
    /// Maximum total estimated tokens across every included snippet.
    /// Defaults to [`codekb_context::DEFAULT_BUDGET_TOKENS`] (12,000);
    /// capped at 50,000 even if a larger value is given.
    pub budget: Option<usize>,
}

/// Parameters for `run_update` (Phase B'-2, daemon mode only).
///
/// Deliberately not `Copy` (unlike its two `bool`/`u64` fields might
/// suggest): every other tool's params struct in this module is taken by
/// reference in `crate::tools`, and a `Copy` params type on one tool alone
/// would make `clippy::trivially_copy_pass_by_ref` flag that one function
/// for taking `&RunUpdateParams` instead of `RunUpdateParams` -- keeping it
/// `Clone`-only keeps every `tool_*` function's signature uniform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunUpdateParams {
    /// Force re-extraction of every discovered build context, mirroring
    /// `codekb update --full`. Defaults to `false` (incremental).
    #[serde(default)]
    pub full: bool,
}

/// Parameters for `update_job_status` (Phase B'-2, daemon mode only). See
/// [`RunUpdateParams`]'s doc comment for why this is not `Copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateJobStatusParams {
    /// The job id `run_update` returned.
    pub job_id: u64,
}

/// Parameters for `monitor_poll` (the live-monitoring dashboard's daemon-side
/// read API, `codekb-viz`'s rewrite): long-polls the event ring for anything
/// recorded at or after `cursor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MonitorPollParams {
    /// Resume from this sequence number (inclusive); `0` to start from the
    /// beginning of whatever the ring still holds.
    pub cursor: u64,
    /// How long to wait for at least one new event before returning an empty
    /// batch. `None` defaults to ~25 seconds; capped at 30 seconds even if a
    /// larger value is given. `Some(0)` returns immediately with whatever is
    /// already available (a non-blocking snapshot, e.g. for a backlog
    /// fetch).
    pub timeout_ms: Option<u64>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    //! Serde round-trip tests for every params struct (OBJECTIVE C: "tool
    //! input deserialization (serde round-trip of each params struct)").

    use super::{
        ChangeImpactParams, ExplainEffectParams, ExplainRelationParams, FindCallsParams,
        FindEffectsParams, FindPathsParams, FindReferencesParams, FindRelationParams,
        GetContextBundleParams, GetSymbolParams, MonitorPollParams, RunUpdateParams,
        SearchSymbolsParams, UpdateJobStatusParams,
    };

    fn round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, value);
    }

    #[test]
    fn search_symbols_params_round_trips() {
        round_trip(&SearchSymbolsParams {
            pattern: "Matcher::align".to_owned(),
            limit: Some(10),
        });
        round_trip(&SearchSymbolsParams {
            pattern: "x".to_owned(),
            limit: None,
        });
    }

    #[test]
    fn search_symbols_params_deserializes_with_omitted_limit() {
        let params: SearchSymbolsParams = serde_json::from_str(r#"{"pattern":"x"}"#).unwrap();
        assert_eq!(params.limit, None);
    }

    #[test]
    fn get_symbol_params_round_trips() {
        round_trip(&GetSymbolParams {
            symbol: "42".to_owned(),
        });
    }

    #[test]
    fn find_references_params_round_trips() {
        round_trip(&FindReferencesParams {
            symbol: "app::Base".to_owned(),
            limit: None,
        });
    }

    #[test]
    fn find_calls_params_round_trips() {
        round_trip(&FindCallsParams {
            symbol: "app::Base".to_owned(),
            include_candidates: true,
            limit: Some(5),
        });
    }

    #[test]
    fn find_calls_params_defaults_include_candidates_to_false_when_omitted() {
        let params: FindCallsParams =
            serde_json::from_str(r#"{"symbol":"app::Base","limit":null}"#).unwrap();
        assert!(!params.include_candidates);
    }

    #[test]
    fn find_relation_params_round_trips() {
        round_trip(&FindRelationParams {
            symbol: "app::IFace".to_owned(),
        });
    }

    #[test]
    fn find_paths_params_round_trips() {
        round_trip(&FindPathsParams {
            from: "1".to_owned(),
            to: "2".to_owned(),
            include_candidates: true,
            min_completeness: Some("repository_local".to_owned()),
            max_depth: Some(6),
            max_paths: Some(3),
        });
    }

    #[test]
    fn change_impact_params_round_trips() {
        round_trip(&ChangeImpactParams {
            changed: vec!["1".to_owned(), "app::Base".to_owned()],
            limit: Some(50),
        });
    }

    #[test]
    fn explain_relation_params_round_trips() {
        round_trip(&ExplainRelationParams {
            root: "1".to_owned(),
            affected: "2".to_owned(),
        });
    }

    #[test]
    fn find_effects_params_round_trips() {
        round_trip(&FindEffectsParams {
            effect: "panics".to_owned(),
            limit: Some(10),
        });
        round_trip(&FindEffectsParams {
            effect: "allocates".to_owned(),
            limit: None,
        });
    }

    #[test]
    fn find_effects_params_deserializes_with_omitted_limit() {
        let params: FindEffectsParams = serde_json::from_str(r#"{"effect":"panics"}"#).unwrap();
        assert_eq!(params.limit, None);
    }

    #[test]
    fn explain_effect_params_round_trips() {
        round_trip(&ExplainEffectParams {
            effect: "panics".to_owned(),
            symbol: "app::Base::run".to_owned(),
        });
    }

    #[test]
    fn get_context_bundle_params_round_trips() {
        round_trip(&GetContextBundleParams {
            symbol: "app::Base::run".to_owned(),
            purpose: "modify".to_owned(),
            budget: Some(20_000),
        });
        round_trip(&GetContextBundleParams {
            symbol: "1".to_owned(),
            purpose: "understand".to_owned(),
            budget: None,
        });
    }

    #[test]
    fn get_context_bundle_params_deserializes_with_omitted_budget() {
        let params: GetContextBundleParams =
            serde_json::from_str(r#"{"symbol":"1","purpose":"understand"}"#).unwrap();
        assert_eq!(params.budget, None);
    }

    #[test]
    fn run_update_params_round_trips() {
        round_trip(&RunUpdateParams { full: true });
        round_trip(&RunUpdateParams { full: false });
    }

    #[test]
    fn run_update_params_defaults_full_to_false_when_omitted() {
        let params: RunUpdateParams = serde_json::from_str("{}").unwrap();
        assert!(!params.full);
    }

    #[test]
    fn update_job_status_params_round_trips() {
        round_trip(&UpdateJobStatusParams { job_id: 7 });
    }

    #[test]
    fn monitor_poll_params_round_trips() {
        round_trip(&MonitorPollParams {
            cursor: 42,
            timeout_ms: Some(1_000),
        });
        round_trip(&MonitorPollParams {
            cursor: 0,
            timeout_ms: None,
        });
    }
}
