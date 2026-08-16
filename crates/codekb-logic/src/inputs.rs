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
use codekb_store::{ShardGroup, ShardRegistration, Store, SymbolNormResolver};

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
///
/// Every other relation is read via a per-DISTINCT-PHYSICAL-SHARD scan
/// (plan/codekb.md item 43 Stage 6c), not [`codekb_store::Store::all_relations`]'s
/// per-*registration* one: `inherits`/`implements`/`contains`/`overrides`/
/// `tests`/`uses`/`effect_sources` are all norm-id-keyed sets, and a physical
/// relation row's endpoints resolve to the SAME norm ids under every
/// registration that shares its shard (the shared bytes carry the same
/// `stable_key_id`s), so scanning each distinct shard once yields exactly the
/// set a once-per-registration scan would have produced -- see
/// [`SymbolNormResolver`]'s own doc comment for the resolver this relies on.
/// `uses` is populated from the same pass: every `RelationKind::References`
/// or `RelationKind::Constructs` relation contributes its `(subject, object)`
/// pair, translated through the norm map exactly like every other relation
/// here (see [`LogicInputs::uses`]'s own doc comment for why the two kinds
/// are unioned). `public_api` cross-references
/// [`codekb_store::Store::norm_symbols`]' canonical symbol against a batch
/// [`codekb_store::Store::symbols_by_id`] lookup of just those canonical ids
/// -- not [`codekb_store::Store::all_symbols`]'s full per-session scan, since
/// only the (far smaller) set of canonical representatives is ever consulted.
/// `effect_sources` groups every relation whose kind is one of
/// [`EffectKind::ALL`]'s eight relation kinds by
/// [`EffectKind::from_relation_kind`], collecting each relation's subject.
///
/// # Errors
///
/// Returns [`LogicError::Store`] on any store failure,
/// [`LogicError::UnmappedSymbol`] if a relation endpoint has no norm-id
/// mapping, [`LogicError::MissingCanonicalSymbol`] if a norm symbol's
/// canonical symbol id has no matching row (both indicating normalization
/// has not, yet or successfully, completed for `snapshot`),
/// [`LogicError::IdOverflow`] if a virtual id computed from a shard offset
/// does not fit its storage width, and [`LogicError::Inconsistent`] if a
/// shard group has no registrations.
pub fn load_inputs(
    store: &Store,
    snapshot: SnapshotId,
    graph: &CallGraph,
) -> Result<LogicInputs, LogicError> {
    let groups = store.distinct_shard_groups(snapshot)?;
    let stable_key_to_norm = store.stable_key_norm_map(snapshot)?;
    let resolver = store.build_symbol_norm_resolver(&groups, &stable_key_to_norm)?;

    let mut inherits = BTreeSet::new();
    let mut implements = BTreeSet::new();
    let mut contains = BTreeSet::new();
    let mut overrides = BTreeSet::new();
    let mut tests = BTreeSet::new();
    let mut uses = BTreeSet::new();
    let mut effect_sources: BTreeMap<EffectKind, BTreeSet<u32>> = BTreeMap::new();

    for group in &groups {
        let first = first_registration(group)?;
        for relation in store.shard_relations(group.shard_id, first.build_context_id)? {
            let resolve = |local: SymbolId| resolve_norm(&resolver, first.symbol_offset, local);
            if let Some(effect) = EffectKind::from_relation_kind(relation.kind) {
                effect_sources
                    .entry(effect)
                    .or_default()
                    .insert(resolve(relation.subject)?);
                continue;
            }
            match relation.kind {
                RelationKind::Inherits => {
                    inherits.insert((resolve(relation.subject)?, resolve(relation.object)?));
                }
                RelationKind::Implements => {
                    implements.insert((resolve(relation.subject)?, resolve(relation.object)?));
                }
                RelationKind::Contains => {
                    contains.insert((resolve(relation.subject)?, resolve(relation.object)?));
                }
                RelationKind::Overrides => {
                    overrides.insert((resolve(relation.subject)?, resolve(relation.object)?));
                }
                RelationKind::DeclaresTest => {
                    tests.insert(resolve(relation.object)?);
                }
                RelationKind::References | RelationKind::Constructs => {
                    uses.insert((resolve(relation.subject)?, resolve(relation.object)?));
                }
                _ => {}
            }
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

    let norm_symbols = store.norm_symbols(snapshot)?;
    let canonical_ids: Vec<SymbolId> = norm_symbols
        .iter()
        .map(|norm| norm.canonical_symbol_id)
        .collect();
    let visibility_by_symbol: HashMap<SymbolId, Visibility> = store
        .symbols_by_id(snapshot, &canonical_ids)?
        .into_iter()
        .map(|symbol| (symbol.id, symbol.visibility))
        .collect();
    let mut public_api = BTreeSet::new();
    for norm in &norm_symbols {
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

/// The first registration a [`ShardGroup`] holds, or
/// [`LogicError::Inconsistent`] if `group.registrations` is empty --
/// [`codekb_store::Store::distinct_shard_groups`]'s own contract guarantees
/// every group it returns has at least one registration (a group is only
/// ever created alongside its first registration), so an empty group here is
/// an internal invariant violation, not something this snapshot's own fact
/// content could cause.
fn first_registration(group: &ShardGroup) -> Result<&ShardRegistration, LogicError> {
    group.registrations.first().ok_or_else(|| {
        LogicError::Inconsistent(format!(
            "shard group {} (physical shard id) has no registrations",
            group.shard_id
        ))
    })
}

/// Translates a physical (shard-local) symbol id to a virtual symbol id by
/// adding `symbol_offset` -- always a shard GROUP's *first* registration's
/// own offset, never any other registration's, since every registration of
/// one physical shard shares the exact same underlying row and therefore the
/// exact same norm id once [`SymbolNormResolver::resolve`] resolves whichever
/// virtual id this produces: anchoring on the lowest offset is an arbitrary
/// but consistent choice, not a semantic one (mirrors
/// `codekb-normalize`'s own `to_virtual_symbol`, duplicated here since Phase
/// 5/7/8 crates each build their own copy of this arithmetic rather than
/// share one across the pipeline's layering boundary).
fn to_virtual_symbol(symbol_offset: i64, local: SymbolId) -> Result<SymbolId, LogicError> {
    let virtual_id = symbol_offset
        .checked_add(i64::from(local.0))
        .ok_or(LogicError::IdOverflow)?;
    let virtual_id = u32::try_from(virtual_id).map_err(|_| LogicError::IdOverflow)?;
    Ok(SymbolId(virtual_id))
}

/// Resolves a physical (shard-local) symbol id to its norm id, via
/// [`to_virtual_symbol`] and `resolver`.
///
/// # Errors
///
/// Returns [`LogicError::IdOverflow`] if the virtual id computed from
/// `symbol_offset` does not fit its storage width, and
/// [`LogicError::UnmappedSymbol`] if the resulting virtual id has no norm-id
/// mapping.
fn resolve_norm(
    resolver: &SymbolNormResolver,
    symbol_offset: i64,
    local: SymbolId,
) -> Result<u32, LogicError> {
    let virtual_id = to_virtual_symbol(symbol_offset, local)?;
    resolver
        .resolve(virtual_id)
        .ok_or(LogicError::UnmappedSymbol { symbol: virtual_id })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::to_virtual_symbol;
    use codekb_schema::SymbolId;

    #[test]
    fn to_virtual_symbol_adds_the_offset() {
        assert_eq!(to_virtual_symbol(4, SymbolId(2)).unwrap(), SymbolId(6));
        assert_eq!(to_virtual_symbol(0, SymbolId(0)).unwrap(), SymbolId(0));
    }

    #[test]
    fn to_virtual_symbol_reports_overflow() {
        assert!(to_virtual_symbol(i64::from(u32::MAX), SymbolId(1)).is_err());
    }
}
