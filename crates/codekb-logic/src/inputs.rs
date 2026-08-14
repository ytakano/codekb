//! [`LogicInputs`]: the seeded, norm-id, deduplicated fact slices every
//! Ascent program in this crate consumes (plan/codekb.md Phase 8, "seed
//! symbol-level analyses from inputs" -- no global all-pairs recomputation).
//!
//! [`load_inputs`] is the only fallible operation in this crate: every
//! Ascent program downstream ([`crate::compute_hierarchy`],
//! [`crate::transitive_contains`], [`crate::reaches_from`],
//! [`crate::change_impact`]) is a total function over an already-extracted
//! [`LogicInputs`].
//!
//! Relation endpoints are session [`SymbolId`]s in the store; every pair
//! here is translated through the snapshot's norm map first (the same
//! translation `codekb-graph` performs when loading a [`CallGraph`]), so
//! inference operates over one dense node space per snapshot rather than
//! per-build-context symbol identities.
//!
//! This translation is deliberately cross-context: a `RelationFact` from
//! build context A and an equivalent fact from build context B collapse to
//! the same `(u32, u32)` pair once both endpoints resolve to the same norm
//! ids. Base facts keep their per-context detail (`codekb-store`'s
//! `all_relations`/`all_call_sites` etc. still return every context's
//! copy); only this derived-inference input layer merges them, and pairs
//! are deduplicated and sorted for determinism.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use codekb_graph::{CallGraph, callees_of};
use codekb_schema::{EdgeModality, RelationKind, SnapshotId, SymbolId, Visibility};
use codekb_store::Store;

use crate::effects::EffectKind;
use crate::error::LogicError;

/// Seeded, norm-id, deduplicated relation slices for one snapshot (plan
/// Phase 8).
///
/// Every pair is `(subject, object)` in the same direction as the base
/// relation it was extracted from (docs/semantic-model.md section 5), with
/// both endpoints translated to norm ids. `tests` and `public_api` are
/// single norm ids rather than pairs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogicInputs {
    /// `inherits`: derived type -> base type.
    pub inherits: Vec<(u32, u32)>,
    /// `implements`: type/impl -> trait.
    pub implements: Vec<(u32, u32)>,
    /// `contains`: container -> member.
    pub contains: Vec<(u32, u32)>,
    /// Exact (`Must`) call edges: caller -> target.
    pub exact_calls: Vec<(u32, u32)>,
    /// Candidate (`May`) call edges: caller -> target.
    pub possible_calls: Vec<(u32, u32)>,
    /// `overrides`: overriding method -> overridden method.
    pub overrides: Vec<(u32, u32)>,
    /// `uses`: using symbol -> used symbol -- the union of
    /// `RelationKind::References` and `RelationKind::Constructs`, subject as
    /// the user and object as the used symbol (the same direction those two
    /// relations are already stored in, docs/semantic-model.md 5.1/5.3).
    ///
    /// This union mirrors `codekb-query`'s own `QueryService::find_references`
    /// contract exactly (its `references_by_object` index folds `constructs`
    /// into `references` the same way, for the same reason: "who uses this
    /// type" should surface its constructor call sites too), so the two
    /// surfaces can never disagree about what "uses" means -- deliberately
    /// duplicated here rather than shared, since `codekb-query` depends on
    /// `codekb-logic`, not the other way around (no intra-doc link: that
    /// dependency direction means this crate cannot name that item).
    /// Fixes plan/codekb.md item 32: a struct has no incoming call edges, so
    /// change-impact analysis over calls alone always under-reports the
    /// blast radius of changing a type -- see [`crate::impact::change_impact`]
    /// for how this field is wired into that analysis as a `Must` reverse
    /// dependency.
    pub uses: Vec<(u32, u32)>,
    /// Norm ids of symbols declared as tests (`declares_test` objects).
    ///
    /// Populated from `RelationKind::DeclaresTest`'s object endpoint;
    /// `codekb-ra-worker` emits these for every `#[test]`/`#[tokio::test]`-
    /// style attributed function (plan/codekb.md dogfooding item 14; every
    /// Rust context evaluates `cfg(test)` as enabled, so a test function's
    /// containing `#[cfg(test)] mod` is indexed like any other module).
    /// Consumed by `affected_test` (in [`crate::change_impact`]) and by
    /// [`crate::test_reaches_symbol`]. C++ extraction does not populate this
    /// yet (docs/semantic-model.md section 5.5: gtest recognition remains
    /// future work), so this is empty for a C++-only snapshot.
    pub tests: Vec<u32>,
    /// Norm ids whose canonical symbol has [`Visibility::Public`].
    pub public_api: Vec<u32>,
    /// Norm ids of the *direct* (base-fact) subjects of each Phase 13a
    /// effect relation kind (docs/semantic-model.md section 5.7), keyed by
    /// [`EffectKind`] rather than [`RelationKind`] so
    /// [`crate::effect_reachability`] never has to re-derive which
    /// relation kinds count as effects. Sorted and deduplicated per key;
    /// a key with no emitted facts is simply absent (not an empty `Vec`).
    pub effect_sources: BTreeMap<EffectKind, Vec<u32>>,
}

/// Extracts [`LogicInputs`] for `snapshot` from `store` and `graph`.
///
/// Calls are read from `graph` -- a caller-provided [`CallGraph`] for the
/// same `snapshot` (the same norm-id translation `codekb-graph` already
/// performs and tests) -- split into `exact_calls`/`possible_calls` by edge
/// modality. Taking the graph as a parameter, instead of loading it here,
/// lets the caller share one instance between graph-traversal queries and
/// logic queries and route it through the per-snapshot disk cache
/// (`codekb_graph::load_call_graph_cached`; plan/codekb.md item 19 --
/// previously this function rebuilt the graph, uncached, on every call).
/// Every other relation is read via
/// [`codekb_store::Store::all_relations`] and translated through the norm
/// map directly. `uses` is populated from the same pass: every
/// `RelationKind::References` or `RelationKind::Constructs` relation
/// contributes its `(subject, object)` pair, translated through the norm map
/// exactly like every other relation here (see [`LogicInputs::uses`]'s own
/// doc comment for why the two kinds are unioned). `public_api`
/// cross-references [`codekb_store::Store::norm_symbols`]' canonical symbol
/// against [`codekb_store::Store::all_symbols`]' visibility. `effect_sources`
/// groups every relation whose kind is one of [`EffectKind::ALL`]'s eight
/// relation kinds by [`EffectKind::from_relation_kind`], collecting each
/// relation's subject.
///
/// # Errors
///
/// Returns [`LogicError::Store`] on any store failure,
/// [`LogicError::UnmappedSymbol`] if a relation endpoint has no norm-id
/// mapping, and [`LogicError::MissingCanonicalSymbol`] if a norm symbol's
/// canonical symbol id has no matching row -- all of which indicate
/// normalization has not (yet, or successfully) completed for `snapshot`.
pub fn load_inputs(
    store: &Store,
    snapshot: SnapshotId,
    graph: &CallGraph,
) -> Result<LogicInputs, LogicError> {
    let symbol_to_norm = store.all_norm_symbol_map(snapshot)?;
    let norm_of = build_norm_lookup(&symbol_to_norm);

    let mut inherits = BTreeSet::new();
    let mut implements = BTreeSet::new();
    let mut contains = BTreeSet::new();
    let mut overrides = BTreeSet::new();
    let mut tests = BTreeSet::new();
    let mut uses = BTreeSet::new();
    let mut effect_sources: BTreeMap<EffectKind, BTreeSet<u32>> = BTreeMap::new();

    for relation in store.all_relations(snapshot)? {
        if let Some(effect) = EffectKind::from_relation_kind(relation.kind) {
            effect_sources
                .entry(effect)
                .or_default()
                .insert(norm_of(relation.subject)?);
            continue;
        }
        match relation.kind {
            RelationKind::Inherits => {
                inherits.insert((norm_of(relation.subject)?, norm_of(relation.object)?));
            }
            RelationKind::Implements => {
                implements.insert((norm_of(relation.subject)?, norm_of(relation.object)?));
            }
            RelationKind::Contains => {
                contains.insert((norm_of(relation.subject)?, norm_of(relation.object)?));
            }
            RelationKind::Overrides => {
                overrides.insert((norm_of(relation.subject)?, norm_of(relation.object)?));
            }
            RelationKind::DeclaresTest => {
                tests.insert(norm_of(relation.object)?);
            }
            RelationKind::References | RelationKind::Constructs => {
                uses.insert((norm_of(relation.subject)?, norm_of(relation.object)?));
            }
            _ => {}
        }
    }

    let mut exact_calls = BTreeSet::new();
    let mut possible_calls = BTreeSet::new();
    for node in graph.nodes() {
        for edge in callees_of(graph, node, true) {
            match edge.modality {
                EdgeModality::Must => {
                    exact_calls.insert((edge.caller, edge.target));
                }
                EdgeModality::May => {
                    possible_calls.insert((edge.caller, edge.target));
                }
            }
        }
    }

    let visibility_by_symbol: HashMap<SymbolId, Visibility> = store
        .all_symbols(snapshot)?
        .into_iter()
        .map(|symbol| (symbol.id, symbol.visibility))
        .collect();
    let mut public_api = BTreeSet::new();
    for norm in store.norm_symbols(snapshot)? {
        let visibility = visibility_by_symbol.get(&norm.canonical_symbol_id).ok_or(
            LogicError::MissingCanonicalSymbol {
                norm_id: norm.id,
                symbol: norm.canonical_symbol_id,
            },
        )?;
        if *visibility == Visibility::Public {
            public_api.insert(norm.id);
        }
    }

    Ok(LogicInputs {
        inherits: inherits.into_iter().collect(),
        implements: implements.into_iter().collect(),
        contains: contains.into_iter().collect(),
        exact_calls: exact_calls.into_iter().collect(),
        possible_calls: possible_calls.into_iter().collect(),
        overrides: overrides.into_iter().collect(),
        uses: uses.into_iter().collect(),
        tests: tests.into_iter().collect(),
        public_api: public_api.into_iter().collect(),
        effect_sources: effect_sources
            .into_iter()
            .map(|(effect, sources)| (effect, sources.into_iter().collect()))
            .collect(),
    })
}

/// Builds a lookup closure over `symbol_to_norm`, without a second store
/// round trip.
fn build_norm_lookup(
    symbol_to_norm: &[(SymbolId, u32)],
) -> impl Fn(SymbolId) -> Result<u32, LogicError> + '_ {
    let map: HashMap<SymbolId, u32> = symbol_to_norm.iter().copied().collect();
    move |symbol: SymbolId| {
        map.get(&symbol)
            .copied()
            .ok_or(LogicError::UnmappedSymbol { symbol })
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::build_norm_lookup;
    use codekb_schema::SymbolId;

    #[test]
    fn norm_lookup_resolves_and_reports_missing() {
        let map = vec![(SymbolId(0), 10u32), (SymbolId(1), 11u32)];
        let lookup = build_norm_lookup(&map);
        assert_eq!(lookup(SymbolId(0)).unwrap(), 10);
        assert_eq!(lookup(SymbolId(1)).unwrap(), 11);
        assert!(lookup(SymbolId(2)).is_err());
    }
}
