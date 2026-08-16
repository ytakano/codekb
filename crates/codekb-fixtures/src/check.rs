//! Generic checker: verifies an [`ExpectedFacts`] fixture's assertions
//! against a pool of extracted [`FactBatch`]es, independent of which
//! extractor produced them.
//!
//! [`check`] never treats an expected file as an exhaustive fact dump
//! (`docs/semantic-model.md` section 10: "expected files are assertions
//! about the feature under test, not exhaustive fact dumps"): every
//! violation it reports is the *absence* of something required, never the
//! *presence* of something extra.
//!
//! # Batch pooling and scoped ids
//!
//! `check` takes `&[FactBatch]` rather than a single [`FactBatch`] because a
//! fixture with more than one `compile_commands.json` entry (for example
//! `fixtures/cxx/partial_candidates`) is checked against the union of every
//! translation unit's output. Extractor-assigned ids
//! ([`SymbolId`], [`TypeId`], [`CallSiteId`]) are only unique *within* one
//! driver invocation, so pooling batches naively by raw id would let, say,
//! translation unit 1's `SymbolId(0)` collide with translation unit 2's
//! unrelated `SymbolId(0)`. [`BatchView`] avoids this by keying every fact
//! it indexes on `(batch index, extractor-assigned id)` instead of the bare
//! id.
//!
//! # Matching rules
//!
//! * **Symbol path match**: expected path `P` matches symbol `S` if
//!   `P == S.qualified_name`, or -- only when `P` contains `'('` -- if
//!   `P == reconstruct(S)`, where `reconstruct(S)` is `S.qualified_name`
//!   with a parameter-list suffix appended: the suffix is `S.display_name`
//!   with its leading base name (the last `::`-separated segment of
//!   `S.qualified_name`) stripped. For example `S.qualified_name ==
//!   "app::f"` and `S.display_name == "f(int)"` reconstructs to
//!   `"app::f(int)"`. This lets an expected file disambiguate overloads
//!   that share one parameter-free `qualified_name` without requiring
//!   every extractor to compute a signature-qualified path itself. A kind
//!   check (`expected.kind` must equal `S.kind`'s `snake_case` name) and,
//!   when given, a `has_definition` check (`S.definition.is_some()`) apply
//!   in addition to the path match.
//! * **Relation match**: an expected `(kind, from, to)` matches if some
//!   actual relation has a `kind` whose `snake_case` name equals the
//!   expected one, a subject symbol matching `from`, and an object symbol
//!   matching `to` (symbol matching per the rule above; any actual relation
//!   satisfying all three counts).
//! * **Call match**: the expected `caller` path is resolved to zero or more
//!   symbols; every call site whose caller is one of those symbols and
//!   whose `dispatch` matches the expected `snake_case` dispatch name is a
//!   candidate. The expected call matches if *any* candidate satisfies all
//!   of: its `resolution` tag (`"exact"`/`"candidate_set"`/`"unresolved"`)
//!   equals the expected one; when `completeness` is given, the
//!   resolution's completeness has that `snake_case` name; when
//!   `declared_target` is given, it resolves to a symbol matching that
//!   path; when `receiver_type` is given, it resolves through the pooled
//!   type table to a type whose `name` equals it exactly (not path
//!   matching -- a type name, not a symbol path); and every expected target
//!   has a matching actual [`CallTargetFact`] (matching `modality` and a
//!   target symbol matching the target's path). Extra actual targets are
//!   never a failure. One additional semantic-contract check applies
//!   whenever the expected resolution is `"exact"`: the candidate call site
//!   must have *exactly* one target, since an exact resolution is defined
//!   as resolving to a single declaration.
//! * **Unresolved match**: an expected `(within, reason)` where
//!   `within == "<translation_unit>"` ([`TRANSLATION_UNIT_PLACEHOLDER`]) is
//!   never matched against facts here -- it marks a whole-translation-unit
//!   parse failure, which the golden harness checks against
//!   [`codekb_schema::ExtractorSummary::failed`] instead (see
//!   `codekb-extract-cxx/tests/golden.rs`'s harness exceptions) before this
//!   checker ever sees the expectation. Any other `within` matches if some
//!   call site has a caller matching that path, an unresolved resolution,
//!   and a failure reason whose `snake_case` tag equals the expected
//!   `reason` -- for `ResolutionFailure::Other`, only the `"other"` tag is
//!   compared, never the carried string.

use std::collections::HashMap;

use codekb_schema::{
    CallSiteFact, CallTargetFact, FactBatch, RelationFact, SymbolFact, SymbolId, TypeFact, TypeId,
};
use serde::Serialize;

use crate::{ExpectedCall, ExpectedFacts, ExpectedRelation, ExpectedSymbol, ExpectedUnresolved};

/// The `within`/caller placeholder [`ExpectedUnresolved::within`] uses to
/// mark a whole-translation-unit parse failure. Never matched against facts
/// by [`check`]; see the module docs' "Unresolved match" rule.
pub const TRANSLATION_UNIT_PLACEHOLDER: &str = "<translation_unit>";

/// A fact's extractor-assigned id, qualified by which pooled batch (its
/// index in the `&[FactBatch]` slice [`BatchView::new`] was built from)
/// produced it. See the module docs' "Batch pooling and scoped ids"
/// section for why the bare id is not enough on its own.
type Scoped<T> = (usize, T);

/// An indexed, read-only view over a pool of [`FactBatch`]es, built once per
/// [`check`] call: a symbol id -> fact map, a `qualified_name` index over
/// symbols, and flat, batch-scoped lists of relations, call sites, call
/// targets, and interned types.
pub struct BatchView<'a> {
    symbols_by_id: HashMap<Scoped<SymbolId>, &'a SymbolFact>,
    by_qualified_name: HashMap<&'a str, Vec<Scoped<SymbolId>>>,
    relations: Vec<Scoped<&'a RelationFact>>,
    call_sites: Vec<Scoped<&'a CallSiteFact>>,
    call_targets: Vec<Scoped<&'a CallTargetFact>>,
    types_by_id: HashMap<Scoped<TypeId>, &'a TypeFact>,
}

impl<'a> BatchView<'a> {
    /// Builds a view over every batch in `batches`, keying every fact it
    /// indexes on `(batch index, extractor-assigned id)`.
    #[must_use]
    pub fn new(batches: &'a [FactBatch]) -> Self {
        let mut symbols_by_id = HashMap::new();
        let mut by_qualified_name: HashMap<&'a str, Vec<Scoped<SymbolId>>> = HashMap::new();
        let mut relations = Vec::new();
        let mut call_sites = Vec::new();
        let mut call_targets = Vec::new();
        let mut types_by_id = HashMap::new();

        for (batch_index, batch) in batches.iter().enumerate() {
            for symbol in &batch.symbols {
                let scoped = (batch_index, symbol.id);
                symbols_by_id.insert(scoped, symbol);
                by_qualified_name
                    .entry(symbol.qualified_name.as_str())
                    .or_default()
                    .push(scoped);
            }
            for relation in &batch.relations {
                relations.push((batch_index, relation));
            }
            for call_site in &batch.call_sites {
                call_sites.push((batch_index, call_site));
            }
            for call_target in &batch.call_targets {
                call_targets.push((batch_index, call_target));
            }
            for ty in &batch.types {
                types_by_id.insert((batch_index, ty.id), ty);
            }
        }

        Self {
            symbols_by_id,
            by_qualified_name,
            relations,
            call_sites,
            call_targets,
            types_by_id,
        }
    }

    /// The symbol interned as `id` within its own batch, if any.
    fn symbol(&self, id: Scoped<SymbolId>) -> Option<&'a SymbolFact> {
        self.symbols_by_id.get(&id).copied()
    }

    /// The type name interned as `id` within its own batch, if any.
    fn type_name(&self, id: Scoped<TypeId>) -> Option<&'a str> {
        self.types_by_id.get(&id).map(|ty| ty.name.as_str())
    }

    /// Every batch-scoped id of a symbol whose path matches `path`, per the
    /// module docs' "Symbol path match" rule.
    fn symbols_matching(&self, path: &str) -> Vec<Scoped<SymbolId>> {
        let mut found: Vec<Scoped<SymbolId>> = self
            .by_qualified_name
            .get(path)
            .cloned()
            .unwrap_or_default();
        if path.contains('(') {
            for (&scoped, symbol) in &self.symbols_by_id {
                if !found.contains(&scoped)
                    && reconstruct_signature_path(symbol).as_deref() == Some(path)
                {
                    found.push(scoped);
                }
            }
        }
        found
    }
}

/// Reconstructs the parenthesized, signature-qualified path for `symbol`:
/// `qualified_name` plus the parameter-list suffix implied by
/// `display_name` (see the module docs' "Symbol path match" rule). Returns
/// `None` when `display_name` does not start with `qualified_name`'s base
/// name, which means no extractor-supplied suffix can be identified.
fn reconstruct_signature_path(symbol: &SymbolFact) -> Option<String> {
    let base_name = symbol
        .qualified_name
        .rsplit("::")
        .next()
        .unwrap_or(symbol.qualified_name.as_str());
    let suffix = symbol.display_name.strip_prefix(base_name)?;
    Some(format!("{}{suffix}", symbol.qualified_name))
}

/// Whether `symbol`'s path matches `path`, per the module docs' "Symbol
/// path match" rule.
fn symbol_path_matches(symbol: &SymbolFact, path: &str) -> bool {
    if symbol.qualified_name == path {
        return true;
    }
    path.contains('(') && reconstruct_signature_path(symbol).as_deref() == Some(path)
}

/// The `snake_case` wire tag of a fact enum value: the bare string for a
/// unit variant (e.g. `SymbolKind::Function` -> `"function"`), or the
/// single key of the map for a variant carrying a payload (e.g.
/// `Resolution::CandidateSet(_)` -> `"candidate_set"`,
/// `ResolutionFailure::Other(_)` -> `"other"`, ignoring the payload itself
/// -- exactly the "for tuple failures compare the tag only" rule). Every
/// fact enum in `codekb_schema` serializes this way (`#[serde(rename_all =
/// "snake_case")]`, externally tagged), so this one helper covers symbol
/// kinds, relation kinds, dispatch kinds, resolutions, candidate
/// completeness, edge modality, and resolution failures alike.
fn snake_case_tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(tag)) => tag,
        Ok(serde_json::Value::Object(map)) => map
            .into_iter()
            .next()
            .map_or_else(String::new, |(tag, _)| tag),
        Ok(_) | Err(_) => String::new(),
    }
}

/// Checks every assertion in `expected` against `batches`, returning one
/// human-readable violation string per unsatisfied assertion (empty means
/// every assertion in `expected` is satisfied).
///
/// See the module docs for the exact matching rules, and
/// `codekb-extract-cxx/tests/golden.rs` for the harness-level exceptions
/// (parse-failure translation units, coordinator-scope unresolved sites,
/// and the merge-time `partial` completeness classification) that must be
/// handled by transforming `expected`/`batches` *before* calling this
/// function, since this checker itself has no fixture-specific knowledge.
#[must_use]
pub fn check(expected: &ExpectedFacts, batches: &[FactBatch]) -> Vec<String> {
    let view = BatchView::new(batches);
    let mut violations = Vec::new();

    for symbol in &expected.symbols {
        check_symbol(&view, symbol, &mut violations);
    }
    for relation in &expected.relations {
        check_relation(&view, relation, &mut violations);
    }
    for call in &expected.calls {
        check_call(&view, call, &mut violations);
    }
    for unresolved in &expected.unresolved {
        check_unresolved(&view, unresolved, &mut violations);
    }
    violations
}

fn check_symbol(view: &BatchView<'_>, expected: &ExpectedSymbol, violations: &mut Vec<String>) {
    let satisfied = view.symbols_matching(&expected.path).into_iter().any(|id| {
        let Some(symbol) = view.symbol(id) else {
            return false;
        };
        snake_case_tag(&symbol.kind) == expected.kind
            && expected
                .has_definition
                .is_none_or(|want| want == symbol.definition.is_some())
            && expected
                .language
                .as_deref()
                .is_none_or(|want| snake_case_tag(&symbol.language) == want)
    });
    if !satisfied {
        violations.push(format!(
            "expected symbol `{}` (kind = {:?}, has_definition = {:?}, language = {:?}) \
             was not found",
            expected.path, expected.kind, expected.has_definition, expected.language
        ));
    }
}

fn check_relation(view: &BatchView<'_>, expected: &ExpectedRelation, violations: &mut Vec<String>) {
    let satisfied = view.relations.iter().any(|&(batch_index, relation)| {
        snake_case_tag(&relation.kind) == expected.kind
            && view
                .symbol((batch_index, relation.subject))
                .is_some_and(|s| symbol_path_matches(s, &expected.from))
            && view
                .symbol((batch_index, relation.object))
                .is_some_and(|s| symbol_path_matches(s, &expected.to))
    });
    if !satisfied {
        violations.push(format!(
            "expected relation `{}`: `{}` -> `{}` was not found",
            expected.kind, expected.from, expected.to
        ));
    }
}

fn check_call(view: &BatchView<'_>, expected: &ExpectedCall, violations: &mut Vec<String>) {
    let candidates: Vec<Scoped<&CallSiteFact>> = view
        .call_sites
        .iter()
        .copied()
        .filter(|&(batch_index, site)| {
            view.symbol((batch_index, site.caller))
                .is_some_and(|s| symbol_path_matches(s, &expected.caller))
                && snake_case_tag(&site.dispatch) == expected.dispatch
        })
        .collect();

    if candidates.is_empty() {
        violations.push(format!(
            "no call site found with caller `{}` and dispatch `{}`",
            expected.caller, expected.dispatch
        ));
        return;
    }

    let mut reasons = Vec::new();
    for (batch_index, site) in &candidates {
        match call_site_mismatch(view, *batch_index, site, expected) {
            None => return, // one candidate satisfies every constraint: matched.
            Some(reason) => reasons.push(reason),
        }
    }
    violations.push(format!(
        "expected call from `{}` (dispatch = {}, resolution = {}) matched no candidate call \
         site out of {}: {}",
        expected.caller,
        expected.dispatch,
        expected.resolution,
        candidates.len(),
        reasons.join("; ")
    ));
}

/// Checks one candidate call site (already filtered by caller and dispatch)
/// against every remaining constraint on `expected`, returning `None` when
/// it satisfies all of them or `Some(reason)` naming the first constraint it
/// fails.
fn call_site_mismatch(
    view: &BatchView<'_>,
    batch_index: usize,
    site: &CallSiteFact,
    expected: &ExpectedCall,
) -> Option<String> {
    let resolution_tag = snake_case_tag(&site.resolution);
    if resolution_tag != expected.resolution {
        return Some(format!(
            "resolution was `{resolution_tag}`, expected `{}`",
            expected.resolution
        ));
    }

    if let Some(expected_completeness) = &expected.completeness {
        let actual = site
            .resolution
            .completeness()
            .map(|completeness| snake_case_tag(&completeness));
        if actual.as_deref() != Some(expected_completeness.as_str()) {
            return Some(format!(
                "completeness was {actual:?}, expected `{expected_completeness}`"
            ));
        }
    }

    if let Some(expected_declared) = &expected.declared_target {
        let matches = site
            .declared_target
            .and_then(|id| view.symbol((batch_index, id)))
            .is_some_and(|symbol| symbol_path_matches(symbol, expected_declared));
        if !matches {
            return Some(format!(
                "declared_target did not resolve to `{expected_declared}`"
            ));
        }
    }

    if let Some(expected_receiver) = &expected.receiver_type {
        let actual = site
            .receiver_type
            .and_then(|id| view.type_name((batch_index, id)));
        if actual != Some(expected_receiver.as_str()) {
            return Some(format!(
                "receiver_type was {actual:?}, expected `{expected_receiver}`"
            ));
        }
    }

    for expected_target in &expected.targets {
        let has_target = view.call_targets.iter().any(|&(target_batch, target)| {
            target_batch == batch_index
                && target.call_site == site.id
                && snake_case_tag(&target.modality) == expected_target.modality
                && view
                    .symbol((batch_index, target.target))
                    .is_some_and(|symbol| symbol_path_matches(symbol, &expected_target.symbol))
        });
        if !has_target {
            return Some(format!(
                "missing target `{}` (modality = {})",
                expected_target.symbol, expected_target.modality
            ));
        }
    }

    if expected.resolution == "exact" {
        let target_count = view
            .call_targets
            .iter()
            .filter(|&&(target_batch, target)| {
                target_batch == batch_index && target.call_site == site.id
            })
            .count();
        if target_count != 1 {
            return Some(format!(
                "an exact call site must have exactly one target, found {target_count}"
            ));
        }
    }

    None
}

fn check_unresolved(
    view: &BatchView<'_>,
    expected: &ExpectedUnresolved,
    violations: &mut Vec<String>,
) {
    if expected.within == TRANSLATION_UNIT_PLACEHOLDER {
        // Never matched against facts here; see the module docs'
        // "Unresolved match" rule and `golden.rs`'s harness exceptions.
        return;
    }
    let satisfied = view.call_sites.iter().any(|&(batch_index, site)| {
        view.symbol((batch_index, site.caller))
            .is_some_and(|s| symbol_path_matches(s, &expected.within))
            && site
                .resolution
                .failure()
                .is_some_and(|failure| snake_case_tag(failure) == expected.reason)
    });
    if !satisfied {
        violations.push(format!(
            "expected unresolved call within `{}` with reason `{}` was not found",
            expected.within, expected.reason
        ));
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use codekb_schema::{
        CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind, EdgeModality, EvidenceId,
        FileId, Language, RelationKind, Resolution, ResolutionFailure, SourceSpan, StableSymbolKey,
        SymbolKind, TypeId, Visibility,
    };

    use super::*;
    use crate::FixtureLanguage;

    fn span() -> SourceSpan {
        SourceSpan {
            file: FileId(0),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 1,
        }
    }

    fn key(path: &str, kind: SymbolKind) -> StableSymbolKey {
        StableSymbolKey {
            schema_version: 1,
            language: Language::Cxx,
            package_or_crate: ".".to_owned(),
            semantic_path: path.to_owned(),
            kind,
            signature_fingerprint: 0,
        }
    }

    fn symbol(id: u32, path: &str, display: &str, kind: SymbolKind, defined: bool) -> SymbolFact {
        SymbolFact {
            id: SymbolId(id),
            stable_key: key(path, kind),
            language: Language::Cxx,
            kind,
            display_name: display.to_owned(),
            qualified_name: path.to_owned(),
            definition: defined.then(span),
            build_context: codekb_schema::BuildContextId(0),
            visibility: Visibility::Public,
            evidence: EvidenceId(0),
        }
    }

    fn empty_batch() -> FactBatch {
        FactBatch {
            files: Vec::new(),
            types: Vec::new(),
            symbols: Vec::new(),
            relations: Vec::new(),
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: Vec::new(),
        }
    }

    fn expected(toml_text: &str) -> ExpectedFacts {
        let mut header = String::from("schema = 1\nlanguage = \"cxx\"\nfeature = \"test\"\n");
        header.push_str(toml_text);
        toml::from_str(&header).expect("valid expected/facts.toml body")
    }

    #[test]
    fn empty_expectations_are_always_satisfied() {
        let expected = expected("");
        assert!(check(&expected, &[empty_batch()]).is_empty());
    }

    // --- symbol matching ---

    #[test]
    fn plain_symbol_path_matches_qualified_name() {
        let batch = FactBatch {
            symbols: vec![symbol(0, "app::run", "run", SymbolKind::Function, true)],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[symbol]]
path = "app::run"
kind = "function"
has_definition = true
"#,
        );
        assert!(check(&expected, &[batch]).is_empty());
    }

    #[test]
    fn signature_suffixed_symbol_path_matches_reconstructed_overload() {
        let batch = FactBatch {
            symbols: vec![
                symbol(0, "app::f", "f(int)", SymbolKind::Function, true),
                symbol(1, "app::f", "f(double)", SymbolKind::Function, true),
            ],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[symbol]]
path = "app::f(int)"
kind = "function"
"#,
        );
        assert!(check(&expected, &[batch]).is_empty());
    }

    #[test]
    fn missing_symbol_is_a_violation() {
        let expected = expected(
            r#"
[[symbol]]
path = "app::missing"
kind = "function"
"#,
        );
        let violations = check(&expected, &[empty_batch()]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("app::missing"));
    }

    #[test]
    fn wrong_kind_is_a_violation() {
        let batch = FactBatch {
            symbols: vec![symbol(0, "app::Widget", "Widget", SymbolKind::Class, true)],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[symbol]]
path = "app::Widget"
kind = "struct"
"#,
        );
        // The actual symbol's kind is `class`, not `struct`, so the kind
        // check must fail even though the path matches.
        assert_eq!(check(&expected, &[batch]).len(), 1);
    }

    #[test]
    fn has_definition_mismatch_is_a_violation() {
        let batch = FactBatch {
            symbols: vec![symbol(
                0,
                "app::decl_only",
                "decl_only",
                SymbolKind::Function,
                false,
            )],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[symbol]]
path = "app::decl_only"
kind = "function"
has_definition = true
"#,
        );
        assert_eq!(check(&expected, &[batch]).len(), 1);
    }

    // --- relation matching ---

    #[test]
    fn matching_relation_is_satisfied() {
        let batch = FactBatch {
            symbols: vec![
                symbol(0, "app::Derived", "Derived", SymbolKind::Class, true),
                symbol(1, "app::Base", "Base", SymbolKind::Class, true),
            ],
            relations: vec![RelationFact {
                subject: SymbolId(0),
                kind: RelationKind::Inherits,
                object: SymbolId(1),
                build_context: codekb_schema::BuildContextId(0),
                evidence: EvidenceId(0),
            }],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[relation]]
kind = "inherits"
from = "app::Derived"
to = "app::Base"
"#,
        );
        assert!(check(&expected, &[batch]).is_empty());
    }

    #[test]
    fn missing_relation_is_a_violation() {
        let expected = expected(
            r#"
[[relation]]
kind = "inherits"
from = "app::Derived"
to = "app::Base"
"#,
        );
        assert_eq!(check(&expected, &[empty_batch()]).len(), 1);
    }

    // --- call matching ---

    fn call_batch() -> FactBatch {
        FactBatch {
            symbols: vec![
                symbol(0, "app::caller", "caller()", SymbolKind::Function, true),
                symbol(1, "app::callee", "callee()", SymbolKind::Function, true),
            ],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: codekb_schema::BuildContextId(0),
                evidence: EvidenceId(0),
            }],
            call_targets: vec![CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(1),
                modality: EdgeModality::Must,
                evidence: EvidenceId(0),
            }],
            ..empty_batch()
        }
    }

    #[test]
    fn exact_call_with_matching_target_is_satisfied() {
        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "exact"
targets = [{ symbol = "app::callee", modality = "must" }]
"#,
        );
        assert!(check(&expected, &[call_batch()]).is_empty());
    }

    #[test]
    fn no_matching_caller_or_dispatch_is_a_violation() {
        let expected = expected(
            r#"
[[call]]
caller = "app::nobody"
dispatch = "direct"
resolution = "exact"
"#,
        );
        let violations = check(&expected, &[call_batch()]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("no call site found"));
    }

    #[test]
    fn resolution_mismatch_is_a_violation() {
        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "unresolved"
"#,
        );
        let violations = check(&expected, &[call_batch()]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("resolution was"));
    }

    #[test]
    fn missing_target_is_a_violation() {
        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "exact"
targets = [{ symbol = "app::not_the_callee", modality = "must" }]
"#,
        );
        let violations = check(&expected, &[call_batch()]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("missing target"));
    }

    #[test]
    fn exact_call_with_more_than_one_target_violates_the_semantic_contract() {
        let mut batch = call_batch();
        batch.symbols.push(symbol(
            2,
            "app::other_callee",
            "other_callee()",
            SymbolKind::Function,
            true,
        ));
        batch.call_targets.push(CallTargetFact {
            call_site: CallSiteId(0),
            target: SymbolId(2),
            modality: EdgeModality::Must,
            evidence: EvidenceId(0),
        });
        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "exact"
targets = [{ symbol = "app::callee", modality = "must" }]
"#,
        );
        let violations = check(&expected, &[batch]);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("exactly one target"));
    }

    #[test]
    fn extra_actual_targets_beyond_expected_are_not_a_failure() {
        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "exact"
"#,
        );
        // No `targets` asserted at all, even though the batch has one: the
        // expected file is an assertion, not an exhaustive dump.
        assert!(check(&expected, &[call_batch()]).is_empty());
    }

    #[test]
    fn declared_target_and_receiver_type_and_completeness_are_checked() {
        let batch = FactBatch {
            symbols: vec![
                symbol(0, "app::invoke", "invoke()", SymbolKind::Function, true),
                symbol(1, "app::Base::run", "run()", SymbolKind::Method, true),
                symbol(2, "app::Derived::run", "run()", SymbolKind::Method, true),
            ],
            types: vec![TypeFact {
                id: TypeId(0),
                name: "app::Base".to_owned(),
                symbol: None,
            }],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(1)),
                receiver_type: Some(TypeId(0)),
                resolution: Resolution::CandidateSet(
                    CandidateCompleteness::CompleteWithinBuildContext,
                ),
                build_context: codekb_schema::BuildContextId(0),
                evidence: EvidenceId(0),
            }],
            call_targets: vec![CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(2),
                modality: EdgeModality::May,
                evidence: EvidenceId(0),
            }],
            ..empty_batch()
        };
        let good = expected(
            r#"
[[call]]
caller = "app::invoke"
dispatch = "cxx_virtual"
resolution = "candidate_set"
declared_target = "app::Base::run"
receiver_type = "app::Base"
completeness = "complete_within_build_context"
targets = [{ symbol = "app::Derived::run", modality = "may" }]
"#,
        );
        assert!(check(&good, &[batch]).is_empty());

        // A wrong receiver type name is a violation.
        let bad_receiver = expected(
            r#"
[[call]]
caller = "app::invoke"
dispatch = "cxx_virtual"
resolution = "candidate_set"
receiver_type = "app::NotBase"
"#,
        );
        assert_eq!(
            check(
                &bad_receiver,
                &[FactBatch {
                    types: vec![TypeFact {
                        id: TypeId(0),
                        name: "app::Base".to_owned(),
                        symbol: None
                    }],
                    symbols: vec![
                        symbol(0, "app::invoke", "invoke()", SymbolKind::Function, true),
                        symbol(1, "app::Base::run", "run()", SymbolKind::Method, true),
                    ],
                    call_sites: vec![CallSiteFact {
                        id: CallSiteId(0),
                        caller: SymbolId(0),
                        span: span(),
                        dispatch: DispatchKind::CxxVirtual,
                        declared_target: None,
                        receiver_type: Some(TypeId(0)),
                        resolution: Resolution::CandidateSet(CandidateCompleteness::Unknown),
                        build_context: codekb_schema::BuildContextId(0),
                        evidence: EvidenceId(0),
                    }],
                    ..empty_batch()
                }]
            )
            .len(),
            1
        );
    }

    // --- unresolved matching ---

    #[test]
    fn matching_unresolved_call_is_satisfied() {
        let batch = FactBatch {
            symbols: vec![symbol(
                0,
                "app::use_dlopen",
                "use_dlopen()",
                SymbolKind::Function,
                true,
            )],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnsupportedDynamicLoading),
                build_context: codekb_schema::BuildContextId(0),
                evidence: EvidenceId(0),
            }],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[unresolved]]
within = "app::use_dlopen"
reason = "unsupported_dynamic_loading"
"#,
        );
        assert!(check(&expected, &[batch]).is_empty());
    }

    #[test]
    fn other_reason_is_matched_by_tag_only() {
        let batch = FactBatch {
            symbols: vec![symbol(
                0,
                "app::weird",
                "weird()",
                SymbolKind::Function,
                true,
            )],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(0),
                span: span(),
                dispatch: DispatchKind::Unknown,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::Other("anything".to_owned())),
                build_context: codekb_schema::BuildContextId(0),
                evidence: EvidenceId(0),
            }],
            ..empty_batch()
        };
        let expected = expected(
            r#"
[[unresolved]]
within = "app::weird"
reason = "other"
"#,
        );
        assert!(check(&expected, &[batch]).is_empty());
    }

    #[test]
    fn translation_unit_placeholder_is_never_a_violation() {
        let expected = expected(
            r#"
[[unresolved]]
within = "<translation_unit>"
reason = "parse_failure"
"#,
        );
        assert!(check(&expected, &[empty_batch()]).is_empty());
    }

    #[test]
    fn missing_unresolved_call_is_a_violation() {
        let expected = expected(
            r#"
[[unresolved]]
within = "app::somewhere"
reason = "parse_failure"
"#,
        );
        assert_eq!(check(&expected, &[empty_batch()]).len(), 1);
    }

    // --- batch pooling ---

    #[test]
    fn scoped_ids_do_not_collide_across_pooled_batches() {
        // Two independent batches both using SymbolId(0)/CallSiteId(0):
        // pooling must not let batch 1's call resolve against batch 0's
        // symbol of the same raw id.
        let batch0 = FactBatch {
            symbols: vec![symbol(
                0,
                "app::from_tu0",
                "from_tu0()",
                SymbolKind::Function,
                true,
            )],
            ..empty_batch()
        };
        let batch1 = call_batch(); // uses SymbolId(0)/SymbolId(1)/CallSiteId(0) again.

        let expected = expected(
            r#"
[[call]]
caller = "app::caller"
dispatch = "direct"
resolution = "exact"
targets = [{ symbol = "app::callee", modality = "must" }]
"#,
        );
        assert!(check(&expected, &[batch0, batch1]).is_empty());
    }

    #[test]
    fn batch_view_symbols_matching_covers_plain_and_signature_suffixed_paths() {
        let batch = FactBatch {
            symbols: vec![symbol(0, "app::f", "f(int)", SymbolKind::Function, true)],
            ..empty_batch()
        };
        let view = BatchView::new(std::slice::from_ref(&batch));
        assert_eq!(view.symbols_matching("app::f"), vec![(0, SymbolId(0))]);
        assert_eq!(view.symbols_matching("app::f(int)"), vec![(0, SymbolId(0))]);
        assert!(view.symbols_matching("app::g").is_empty());
        // Exercise the `FixtureLanguage` re-export path used elsewhere in
        // this crate, so this test module's own `use` of it stays live.
        assert_eq!(FixtureLanguage::Cxx.dir_name(), "cxx");
    }
}
