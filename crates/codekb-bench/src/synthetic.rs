//! Deterministic synthetic corpora for the micro bench tier ([`crate::micro`]).
//!
//! Two generators, both driven by a tiny linear congruential generator
//! ([`Lcg`], mirroring `codekb-logic/src/tests/lcg.rs`'s generator --
//! duplicated rather than shared, since that module is `#[cfg(test)]`-only
//! in its own crate):
//!
//! * [`build_synthetic_snapshot`] drives the real `codekb-store` pipeline
//!   (ingest -> normalize -> validate -> activate) over a corpus shaped like
//!   a real repository: symbols, `contains`/`references` relations, exact
//!   and candidate call sites with targets, evidence, and files/types
//!   tables. Every metric that needs a real snapshot uses this.
//! * [`synthetic_edges`] is a pure, store-free `(caller, callee)` edge
//!   generator. [`build_synthetic_snapshot`] uses it internally to shape its
//!   bulk call structure, and the logic-inference micro metrics
//!   ([`crate::micro`]) call it directly to build a
//!   [`codekb_logic::LogicInputs`] at a scale (~100k edges) that would be far
//!   too slow to push through SQLite for a *micro* benchmark.
//!
//! Every id and shape here is a pure function of `seed`: two calls with the
//! same parameters produce bit-identical output (see this module's tests).

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact, RelationKind,
    Resolution, SemanticAuthority, SnapshotId, SnapshotState, SourceSpan, StableSymbolKey,
    SymbolFact, SymbolId, SymbolKind, TypeFact, TypeId, Visibility,
};
use codekb_store::{ExtractorRunStatus, Store};

use crate::error::BenchError;

/// How many symbols share one synthetic source file.
const SYMBOLS_PER_FILE: usize = 200;
/// How many symbols share one synthetic declared type.
const SYMBOLS_PER_TYPE: usize = 50;
/// Substring every synthetic symbol's qualified name contains -- the pattern
/// [`crate::micro`]'s `query_search` metric searches for.
const SEARCH_PATTERN: &str = "synth::";

/// A tiny 64-bit LCG (Knuth's MMIX constants) for deterministic synthetic
/// corpora. Not suitable for anything but generating bench fixtures.
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Advances the generator. `wrapping_mul`/`wrapping_add` are the LCG
    /// algorithm's documented modular-arithmetic step, not a silently
    /// swallowed overflow (Gate 4's wrapping exception).
    fn next_u64(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.state
    }

    /// A pseudo-random value in `0..bound`.
    ///
    /// # Errors
    ///
    /// Returns [`BenchError::Internal`] if `bound` is zero, or if the
    /// reduced value cannot fit in a `u32` -- a value reduced modulo a `u32`
    /// bound always fits, but every caller in this module propagates the
    /// fallible conversion rather than unwrapping it, per this crate's
    /// hardening rules.
    fn next_below(&mut self, bound: u32) -> Result<u32, BenchError> {
        let bound_u64 = u64::from(bound);
        let value = self.next_u64().checked_rem(bound_u64).ok_or_else(|| {
            BenchError::Internal("synthetic: next_below called with a zero bound".to_owned())
        })?;
        u32::try_from(value).map_err(|_| {
            BenchError::Internal(
                "synthetic: value reduced modulo a u32 bound did not fit in a u32".to_owned(),
            )
        })
    }
}

/// A pure, store-free `(caller, callee)` edge list over the node space
/// `0..n_nodes`, deterministic for a fixed `seed`.
///
/// # Errors
///
/// Returns [`BenchError::Internal`] if `n_nodes` does not fit a `u32` bound
/// internally (never expected: callers pass a `u32` node count already).
///
/// Returns `Ok(Vec::new())` without consuming the generator when `n_nodes`
/// is zero (there is no node to name as an endpoint).
pub fn synthetic_edges(
    n_nodes: u32,
    n_edges: usize,
    seed: u64,
) -> Result<Vec<(u32, u32)>, BenchError> {
    if n_nodes == 0 {
        return Ok(Vec::new());
    }
    let mut rng = Lcg::new(seed);
    let mut edges = Vec::with_capacity(n_edges);
    for _ in 0..n_edges {
        let from = rng.next_below(n_nodes)?;
        let to = rng.next_below(n_nodes)?;
        edges.push((from, to));
    }
    Ok(edges)
}

/// A synthetic snapshot built by [`build_synthetic_snapshot`], plus the norm
/// ids of its deliberately-placed "hot" nodes -- so the read-only metrics in
/// [`crate::micro`] never have to guess which pseudo-randomly-connected node
/// has interesting call structure.
#[derive(Debug, Clone)]
pub struct SyntheticCorpus {
    /// The snapshot's id, `Active` by the time this is returned.
    pub snapshot: SnapshotId,
    /// Called by [`Self::caller_a`] and [`Self::caller_b`]; itself calls
    /// [`Self::chain_mid`]. Seed node for `query_callers`/`graph_reach`/
    /// `query_impact`/`graph_paths`'s `from`.
    pub hub: u32,
    /// A direct, exact caller of [`Self::hub`].
    pub caller_a: u32,
    /// A second direct, exact caller of [`Self::hub`].
    pub caller_b: u32,
    /// The midpoint of the deterministic `hub -> chain_mid -> chain_end`
    /// two-hop call chain.
    pub chain_mid: u32,
    /// The end of the deterministic call chain -- `graph_paths`'s `to`.
    pub chain_end: u32,
    /// Substring every synthetic symbol's qualified name contains --
    /// `query_search`'s pattern.
    pub search_pattern: &'static str,
}

/// The session-local ids [`generate_fact_batch`] deliberately assigns fixed
/// roles to, before normalization renumbers them into norm ids.
///
/// `pub(crate)` (rather than private) so [`crate::micro`]'s `store_ingest`
/// metric can call [`generate_fact_batch`] directly to build a batch to
/// ingest without paying for the rest of [`build_synthetic_snapshot`]'s
/// pipeline.
pub(crate) struct SyntheticIds {
    pub(crate) hub: SymbolId,
    pub(crate) caller_a: SymbolId,
    pub(crate) caller_b: SymbolId,
    pub(crate) chain_mid: SymbolId,
    pub(crate) chain_end: SymbolId,
}

/// Builds a synthetic corpus of `symbols` symbols (each with roughly
/// `calls_per_symbol` outgoing call sites) inside a fresh snapshot in
/// `store`, then drives it through the full pipeline -- ingest, normalize,
/// validate, activate -- the same lifecycle `codekb update` runs a real
/// snapshot through.
///
/// Deterministic for a fixed `(symbols, calls_per_symbol, seed)`: see this
/// module's tests.
///
/// # Errors
///
/// Returns [`BenchError::Internal`] if `symbols` is too small to hold the
/// five fixed hub/chain nodes, if any generated count overflows, or if the
/// generated corpus fails validation (a bug in this generator, not in the
/// pipeline under test). Otherwise propagates any [`BenchError`] the
/// underlying `codekb-store`/`codekb-normalize`/`codekb-validate` call
/// returns.
pub fn build_synthetic_snapshot(
    store: &Store,
    symbols: usize,
    calls_per_symbol: usize,
    seed: u64,
) -> Result<SyntheticCorpus, BenchError> {
    let snapshot = store.create_snapshot(1, "codekb-bench-synthetic")?;
    store.advance_snapshot(snapshot, SnapshotState::Extracting)?;
    let build_context =
        store.intern_build_context(snapshot, Language::Rust, "codekb-bench-synthetic", "{}")?;

    let (batch, ids) = generate_fact_batch(symbols, calls_per_symbol, seed, build_context)?;
    store.ingest_batch(snapshot, &batch, "codekb-bench-synthetic", Some(1))?;
    store.record_extractor_run(
        snapshot,
        Some(build_context),
        "codekb-bench-synthetic",
        "0.0.0",
        None,
        ExtractorRunStatus::Succeeded,
        None,
    )?;

    store.advance_snapshot(snapshot, SnapshotState::Normalizing)?;
    codekb_normalize::normalize_snapshot(store, snapshot)?;

    store.advance_snapshot(snapshot, SnapshotState::Validating)?;
    let report = codekb_validate::validate_snapshot(store, snapshot)?;
    if !report.violations.is_empty() {
        return Err(BenchError::Internal(format!(
            "synthetic corpus failed its own validation (generator bug): {:?}",
            report.violations
        )));
    }

    store.advance_snapshot(snapshot, SnapshotState::Ready)?;
    store.activate_snapshot(snapshot)?;

    let norm_of = |symbol: SymbolId| -> Result<u32, BenchError> {
        store.norm_id_of(snapshot, symbol)?.ok_or_else(|| {
            BenchError::Internal(format!(
                "synthetic symbol {symbol:?} has no norm id after normalization"
            ))
        })
    };

    Ok(SyntheticCorpus {
        snapshot,
        hub: norm_of(ids.hub)?,
        caller_a: norm_of(ids.caller_a)?,
        caller_b: norm_of(ids.caller_b)?,
        chain_mid: norm_of(ids.chain_mid)?,
        chain_end: norm_of(ids.chain_end)?,
        search_pattern: SEARCH_PATTERN,
    })
}

/// `total.checked_div(per)`, floored at `1` (every shape this module
/// generates needs at least one file/type even for a tiny `total`).
fn div_at_least_one(total: usize, per: usize) -> Result<usize, BenchError> {
    let divided = total.checked_div(per).ok_or_else(|| {
        BenchError::Internal("synthetic: division by zero computing corpus shape".to_owned())
    })?;
    Ok(divided.max(1))
}

/// The file index (`0..file_count`) symbol `i` belongs to.
fn symbol_file_index(i: usize, file_count: usize) -> Result<usize, BenchError> {
    let raw = i.checked_div(SYMBOLS_PER_FILE).ok_or_else(|| {
        BenchError::Internal("synthetic: division by zero computing a file index".to_owned())
    })?;
    let max_index = file_count.checked_sub(1).ok_or_else(|| {
        BenchError::Internal("synthetic: file_count underflow computing a file index".to_owned())
    })?;
    Ok(raw.min(max_index))
}

fn u32_from_usize(value: usize) -> Result<u32, BenchError> {
    u32::try_from(value)
        .map_err(|_| BenchError::Internal(format!("synthetic: {value} does not fit in a u32")))
}

/// Builds the [`FactBatch`] and fixed-role [`SyntheticIds`] for
/// [`build_synthetic_snapshot`]. Pure (no I/O, no `Store` access beyond the
/// already-interned `build_context` value it is handed): deterministic for a
/// fixed `(symbols, calls_per_symbol, seed, build_context)`.
#[expect(
    clippy::too_many_lines,
    reason = "one deterministic corpus builder covering files/types/symbols/relations/calls/evidence"
)]
pub(crate) fn generate_fact_batch(
    symbols: usize,
    calls_per_symbol: usize,
    seed: u64,
    build_context: BuildContextId,
) -> Result<(FactBatch, SyntheticIds), BenchError> {
    const HUB: usize = 0;
    const CALLER_A: usize = 1;
    const CALLER_B: usize = 2;
    const CHAIN_MID: usize = 3;
    const CHAIN_END: usize = 4;

    if symbols <= CHAIN_END {
        return Err(BenchError::Internal(format!(
            "synthetic corpus needs at least 5 symbols for its fixed hub/chain nodes, got {symbols}"
        )));
    }

    let symbols_u32 = u32_from_usize(symbols)?;
    let file_count = div_at_least_one(symbols, SYMBOLS_PER_FILE)?;
    let type_count = div_at_least_one(symbols, SYMBOLS_PER_TYPE)?;

    let evidence_id = EvidenceId(0);
    let evidence = vec![Evidence {
        id: evidence_id,
        source_span: None,
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "0.0.0-synthetic".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }];

    let files = (0..file_count)
        .map(|i| -> Result<FileFact, BenchError> {
            Ok(FileFact {
                id: FileId(u32_from_usize(i)?),
                relative_path: format!("src/synth_{i}.rs"),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let types = (0..type_count)
        .map(|i| -> Result<TypeFact, BenchError> {
            Ok(TypeFact {
                id: TypeId(u32_from_usize(i)?),
                name: format!("SynthType{i}"),
                symbol: None,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let kinds = [
        SymbolKind::Function,
        SymbolKind::Method,
        SymbolKind::Class,
        SymbolKind::Struct,
    ];
    let mut symbol_facts = Vec::with_capacity(symbols);
    for i in 0..symbols {
        let file_index = symbol_file_index(i, file_count)?;
        let file_id = FileId(u32_from_usize(file_index)?);
        let kind_index = i
            .checked_rem(kinds.len())
            .ok_or_else(|| BenchError::Internal("synthetic: zero-length kind cycle".to_owned()))?;
        let kind = *kinds
            .get(kind_index)
            .ok_or_else(|| BenchError::Internal("synthetic: kind index out of range".to_owned()))?;
        let semantic_path = format!("{SEARCH_PATTERN}mod{file_index}::sym{i}");
        let fingerprint = u128::from(u64::try_from(i).map_err(|_| {
            BenchError::Internal(format!("synthetic: symbol index {i} does not fit in a u64"))
        })?);
        let stable_key = StableSymbolKey {
            schema_version: codekb_schema::SCHEMA_VERSION,
            language: Language::Rust,
            package_or_crate: "synth".to_owned(),
            semantic_path: semantic_path.clone(),
            kind,
            signature_fingerprint: fingerprint,
        };
        symbol_facts.push(SymbolFact {
            id: SymbolId(u32_from_usize(i)?),
            stable_key,
            language: Language::Rust,
            kind,
            display_name: semantic_path.clone(),
            qualified_name: semantic_path,
            definition: Some(SourceSpan {
                file: file_id,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            }),
            build_context,
            visibility: Visibility::Public,
            evidence: evidence_id,
        });
    }

    let mut relations = Vec::with_capacity(symbols);
    for i in 0..symbols {
        let file_index = symbol_file_index(i, file_count)?;
        let container = file_index.checked_mul(SYMBOLS_PER_FILE).ok_or_else(|| {
            BenchError::Internal("synthetic: container index overflow".to_owned())
        })?;
        if container != i {
            relations.push(RelationFact {
                subject: SymbolId(u32_from_usize(container)?),
                kind: RelationKind::Contains,
                object: SymbolId(u32_from_usize(i)?),
                build_context,
                evidence: evidence_id,
            });
        }
        let next = i
            .checked_add(1)
            .ok_or_else(|| {
                BenchError::Internal("synthetic: reference-chain index overflow".to_owned())
            })?
            .checked_rem(symbols_reduce(symbols)?)
            .ok_or_else(|| {
                BenchError::Internal("synthetic: reference-chain modulus was zero".to_owned())
            })?;
        relations.push(RelationFact {
            subject: SymbolId(u32_from_usize(i)?),
            kind: RelationKind::References,
            object: SymbolId(u32_from_usize(next)?),
            build_context,
            evidence: evidence_id,
        });
    }

    let mut call_sites = Vec::new();
    let mut call_targets = Vec::new();
    let mut next_call_site: u32 = 0;

    let mut push_call = |caller: usize, target: usize, exact: bool| -> Result<(), BenchError> {
        let file_index = symbol_file_index(caller, file_count)?;
        let file_id = FileId(u32_from_usize(file_index)?);
        let id = CallSiteId(next_call_site);
        next_call_site = next_call_site
            .checked_add(1)
            .ok_or_else(|| BenchError::Internal("synthetic: call site id overflow".to_owned()))?;
        let target_symbol = SymbolId(u32_from_usize(target)?);
        let (resolution, modality, declared_target, dispatch) = if exact {
            (
                Resolution::Exact,
                EdgeModality::Must,
                None,
                DispatchKind::Direct,
            )
        } else {
            (
                Resolution::CandidateSet(codekb_schema::CandidateCompleteness::Partial),
                EdgeModality::May,
                Some(target_symbol),
                DispatchKind::CxxVirtual,
            )
        };
        call_sites.push(CallSiteFact {
            id,
            caller: SymbolId(u32_from_usize(caller)?),
            span: SourceSpan {
                file: file_id,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            },
            dispatch,
            declared_target,
            receiver_type: None,
            resolution,
            build_context,
            evidence: evidence_id,
        });
        call_targets.push(CallTargetFact {
            call_site: id,
            target: target_symbol,
            modality,
            evidence: evidence_id,
        });
        Ok(())
    };

    // Deterministic, seed-independent guaranteed edges: `query_callers`,
    // `query_impact`, and `graph_paths` all need a node with real structure
    // to seed from, and relying on the random edges below to happen to hit
    // it would make those metrics flaky across seeds/sizes.
    push_call(CALLER_A, HUB, true)?;
    push_call(CALLER_B, HUB, true)?;
    push_call(HUB, CHAIN_MID, true)?;
    push_call(CHAIN_MID, CHAIN_END, true)?;

    let call_edge_count = symbols.checked_mul(calls_per_symbol).ok_or_else(|| {
        BenchError::Internal("synthetic: symbols * calls_per_symbol overflowed".to_owned())
    })?;
    let random_edges = synthetic_edges(symbols_u32, call_edge_count, seed)?;
    for (index, (caller, target)) in random_edges.into_iter().enumerate() {
        let exact = index.checked_rem(3).ok_or_else(|| {
            BenchError::Internal("synthetic: zero modulus choosing call resolution".to_owned())
        })? != 0;
        push_call(usize_from_u32(caller)?, usize_from_u32(target)?, exact)?;
    }

    let batch = FactBatch {
        files,
        types,
        symbols: symbol_facts,
        relations,
        call_sites,
        call_targets,
        evidence,
    };
    let ids = SyntheticIds {
        hub: SymbolId(u32_from_usize(HUB)?),
        caller_a: SymbolId(u32_from_usize(CALLER_A)?),
        caller_b: SymbolId(u32_from_usize(CALLER_B)?),
        chain_mid: SymbolId(u32_from_usize(CHAIN_MID)?),
        chain_end: SymbolId(u32_from_usize(CHAIN_END)?),
    };
    Ok((batch, ids))
}

fn usize_from_u32(value: u32) -> Result<usize, BenchError> {
    usize::try_from(value)
        .map_err(|_| BenchError::Internal(format!("synthetic: {value} does not fit in a usize")))
}

/// `symbols` as a nonzero `usize`, for use as a modulus.
///
/// # Errors
///
/// Returns [`BenchError::Internal`] if `symbols` is zero -- callers only
/// invoke this after `generate_fact_batch` has already rejected a `symbols`
/// too small to hold its fixed nodes, so zero cannot occur in practice.
fn symbols_reduce(symbols: usize) -> Result<usize, BenchError> {
    if symbols == 0 {
        return Err(BenchError::Internal(
            "synthetic: zero symbols cannot form a reference chain".to_owned(),
        ));
    }
    Ok(symbols)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    use super::*;

    #[test]
    fn synthetic_edges_are_deterministic_for_a_fixed_seed() {
        let a = synthetic_edges(100, 500, 42).unwrap();
        let b = synthetic_edges(100, 500, 42).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 500);
        for (from, to) in &a {
            assert!(*from < 100);
            assert!(*to < 100);
        }
    }

    #[test]
    fn synthetic_edges_differ_across_seeds() {
        let a = synthetic_edges(100, 500, 1).unwrap();
        let b = synthetic_edges(100, 500, 2).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn synthetic_edges_of_zero_nodes_is_empty() {
        assert_eq!(synthetic_edges(0, 10, 1).unwrap(), Vec::new());
    }

    fn hash_symbol_names(batch: &FactBatch) -> u64 {
        let mut hasher = DefaultHasher::new();
        for symbol in &batch.symbols {
            symbol.qualified_name.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Hashes the call-target structure ([`synthetic_edges`]'s pseudo-random
    /// output, unlike symbol names/relations, which are pure functions of
    /// index and don't vary with `seed`).
    fn hash_call_targets(batch: &FactBatch) -> u64 {
        let mut hasher = DefaultHasher::new();
        for target in &batch.call_targets {
            target.call_site.0.hash(&mut hasher);
            target.target.0.hash(&mut hasher);
        }
        hasher.finish()
    }

    #[test]
    fn generate_fact_batch_is_deterministic_for_a_fixed_seed() {
        let bc = BuildContextId(0);
        let (batch_a, ids_a) = generate_fact_batch(500, 2, 7, bc).unwrap();
        let (batch_b, ids_b) = generate_fact_batch(500, 2, 7, bc).unwrap();

        assert_eq!(batch_a.symbols.len(), batch_b.symbols.len());
        assert_eq!(batch_a.relations.len(), batch_b.relations.len());
        assert_eq!(batch_a.call_sites.len(), batch_b.call_sites.len());
        assert_eq!(batch_a.call_targets.len(), batch_b.call_targets.len());
        assert_eq!(hash_symbol_names(&batch_a), hash_symbol_names(&batch_b));
        assert_eq!(ids_a.hub, ids_b.hub);
        assert_eq!(ids_a.chain_end, ids_b.chain_end);
    }

    #[test]
    fn generate_fact_batch_differs_across_seeds() {
        // Symbol names/relations are pure functions of index and are the
        // same for every seed by design; only the pseudo-random call
        // structure depends on `seed`.
        let bc = BuildContextId(0);
        let (batch_a, _) = generate_fact_batch(500, 2, 1, bc).unwrap();
        let (batch_b, _) = generate_fact_batch(500, 2, 2, bc).unwrap();
        assert_eq!(hash_symbol_names(&batch_a), hash_symbol_names(&batch_b));
        assert_ne!(hash_call_targets(&batch_a), hash_call_targets(&batch_b));
    }

    #[test]
    fn generate_fact_batch_rejects_too_few_symbols() {
        let bc = BuildContextId(0);
        assert!(generate_fact_batch(1, 2, 0, bc).is_err());
    }

    #[test]
    fn guaranteed_hub_and_chain_edges_are_present() {
        let bc = BuildContextId(0);
        let (batch, ids) = generate_fact_batch(200, 1, 3, bc).unwrap();
        let has_must_call = |caller: SymbolId, target: SymbolId| {
            batch.call_sites.iter().any(|site| {
                site.caller == caller
                    && site.resolution == Resolution::Exact
                    && batch
                        .call_targets
                        .iter()
                        .any(|t| t.call_site == site.id && t.target == target)
            })
        };
        assert!(has_must_call(ids.caller_a, ids.hub));
        assert!(has_must_call(ids.caller_b, ids.hub));
        assert!(has_must_call(ids.hub, ids.chain_mid));
        assert!(has_must_call(ids.chain_mid, ids.chain_end));
    }
}
