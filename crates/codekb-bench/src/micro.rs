//! The micro bench tier: wall-clock timing for one representative operation
//! from every layer of the pipeline (`codekb-store` through `codekb-query`),
//! against synthetic corpora ([`crate::synthetic`]) rather than the C++
//! fixture matrix the `full` (`codekb-bench` with no subcommand, or
//! `codekb-bench full`) tier drives real `codekb`/`codekb-clang-driver`
//! subprocesses over.
//!
//! # Sizing and iteration counts (why these numbers)
//!
//! [`DEFAULT_SYMBOLS`]/[`DEFAULT_CALLS_PER_SYMBOL`] target the "~50k
//! symbols" scale `plan/codekb.md`'s Phase 15 bench work calls for, sized
//! down to keep the whole suite's wall-clock budget under ~60s in a release
//! build (see this crate's docs for the verification numbers this was tuned
//! against). Two iteration counts apply:
//!
//! * [`READ_ITERATIONS`] (5) for every metric that only *reads* an
//!   already-built snapshot ([`validate`](codekb_validate::validate_snapshot),
//!   [`load_call_graph`](codekb_graph::load_call_graph), path/reachability/
//!   SCC search, [`QueryService`] construction and its queries): these never
//!   mutate the store, so one big synthetic snapshot -- and, where possible,
//!   one already-loaded [`codekb_graph::CallGraph`]/[`QueryService`] -- is
//!   built ONCE and reused across every iteration and across every metric
//!   that reads it.
//! * [`WRITE_ITERATIONS`] (3) for `store_ingest`, `normalize`, and
//!   `shard_reuse`: all three mutate state that cannot be repeated
//!   (`ingest_batch` rejects a second batch of colliding fact ids;
//!   `normalize_snapshot` writes the norm tables exactly once per snapshot;
//!   `reuse_session` needs a fresh destination snapshot each time so its
//!   ids never collide with a previous iteration's copy). `store_ingest`/
//!   `normalize` each need a fresh temp *store* per iteration and are the
//!   dominant cost of this tier; `shard_reuse` only needs a fresh
//!   *destination snapshot* inside the read tier's already-open store (see
//!   `bench_shard_reuse`'s doc comment), so it stays cheap despite the same
//!   iteration count.
//!
//! `logic_impact`/`logic_effects` are the one pair of metrics that never
//! touch a `Store` at all: they build a
//! [`codekb_logic::LogicInputs`] directly from [`synthetic_edges`], which
//! lets them run at a larger, independently-tunable edge count
//! (~100k) than pushing the same volume through SQLite would allow inside
//! this tier's time budget.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use codekb_graph::{
    EdgeFilters, PathQuery, find_paths, load_call_graph, reachable_within, tarjan_scc,
};
use codekb_logic::{EffectKind, LogicInputs, change_impact, effect_reachability};
use codekb_query::{QueryLimits, QueryService};
use codekb_schema::{BuildContextId, FactsGroup, Language, SnapshotId, SnapshotState};
use codekb_store::{IngestStats, Store};
use serde::Serialize;

use crate::error::BenchError;
use crate::synthetic::{
    SyntheticCorpus, build_synthetic_snapshot, generate_fact_batch, synthetic_edges,
};
use crate::timing::{TimedOperation, Timing, min_and_median};

/// Symbol count of the store-backed synthetic corpus (`store_ingest`,
/// `normalize`, `validate`, `graph_*`, `query_*`).
const DEFAULT_SYMBOLS: usize = 20_000;
/// Call sites generated per symbol (so this corpus has ~40k call sites).
const DEFAULT_CALLS_PER_SYMBOL: usize = 2;
/// Fixed seed for the store-backed corpus: every `micro` run measures the
/// exact same synthetic repository.
const DEFAULT_SEED: u64 = 42;

/// Node/edge counts for the pure, store-free `logic_impact`/`logic_effects`
/// corpus (see the module docs for why these bypass the store entirely).
const LOGIC_NODES: u32 = 20_000;
const LOGIC_EDGES: usize = 100_000;
const LOGIC_IMPACT_SEED: u64 = 1_001;
const LOGIC_EFFECTS_SEED: u64 = 1_002;

/// Iterations for a metric that only reads an already-built snapshot.
const READ_ITERATIONS: usize = 5;
/// Iterations for a metric that needs a fresh store per sample
/// (`store_ingest`, `normalize`; see the module docs).
const WRITE_ITERATIONS: usize = 3;

/// The full micro tier's result: one [`TimedOperation`] per metric, plus
/// `store_ingest`'s derived facts-per-second figure.
#[derive(Debug, Clone, Serialize)]
pub struct MicroReport {
    /// One entry per metric, in the order the metrics were run.
    pub operations: Vec<TimedOperation>,
    /// Facts ingested per second, derived from `store_ingest`'s median
    /// wall-clock time and the synthetic corpus's total fact count. `None`
    /// only if `store_ingest`'s median rounded to zero duration (never
    /// expected at this corpus's scale).
    pub store_ingest_facts_per_sec: Option<f64>,
}

impl MicroReport {
    /// This report's metrics as `name -> median microseconds`, the shape
    /// [`crate::baseline::compare`]/[`crate::baseline::BaselineFile`]
    /// consume.
    ///
    /// # Errors
    ///
    /// Returns [`BenchError::Internal`] if any metric's median duration
    /// overflows `u64` microseconds (not expected at any scale this crate
    /// runs).
    pub fn median_micros(&self) -> Result<BTreeMap<String, u64>, BenchError> {
        self.operations
            .iter()
            .map(|op| {
                let micros = u64::try_from(op.timing.median.as_micros()).map_err(|_| {
                    BenchError::Internal(format!(
                        "{}'s median duration overflowed u64 microseconds",
                        op.name
                    ))
                })?;
                Ok((op.name.to_owned(), micros))
            })
            .collect()
    }
}

/// Runs every micro metric once and returns the assembled [`MicroReport`].
/// See the module docs for corpus sizing and iteration-count rationale.
///
/// # Errors
///
/// Propagates any [`BenchError`] from `codekb-store`/`codekb-normalize`/
/// `codekb-validate`/`codekb-graph`/`codekb-logic`/`codekb-query`, or
/// [`BenchError::Internal`] if the synthetic corpus itself fails validation
/// (a bug in `crate::synthetic`, not in the pipeline under test).
pub fn run_micro_bench() -> Result<MicroReport, BenchError> {
    let mut operations = Vec::new();

    let (ingest_timing, fact_count) = bench_store_ingest()?;
    let store_ingest_facts_per_sec = facts_per_sec(fact_count, ingest_timing.median)?;
    operations.push(TimedOperation {
        name: "store_ingest",
        timing: ingest_timing,
    });
    operations.push(bench_block_hash()?);
    operations.push(bench_normalize()?);

    // One big store-backed snapshot, built once and reused for every
    // read-only metric below (see the module docs). Wrapped in an `Arc`
    // (rather than left a plain `Store`) only because `QueryService::open`
    // now takes one -- everything else here still just borrows it as
    // `&Store` (`Arc<Store>` derefs).
    let (store, _path) = new_temp_store("read")?;
    let store = Arc::new(store);
    let corpus = build_synthetic_snapshot(
        &store,
        DEFAULT_SYMBOLS,
        DEFAULT_CALLS_PER_SYMBOL,
        DEFAULT_SEED,
    )?;

    operations.push(bench_validate(&store, corpus.snapshot)?);
    operations.push(bench_graph_load(&store, corpus.snapshot)?);

    let graph = load_call_graph(&store, corpus.snapshot)?;
    operations.push(bench_graph_paths(&graph, &corpus)?);
    operations.push(bench_graph_reach(&graph, &corpus)?);
    operations.push(bench_graph_scc(&graph)?);

    operations.push(bench_query_open(&store, corpus.snapshot)?);
    let service = QueryService::open(Arc::clone(&store), corpus.snapshot)?;
    operations.push(bench_query_search(&service, &corpus)?);
    operations.push(bench_query_callers(&service, &corpus)?);
    operations.push(bench_query_impact(&service, &corpus)?);

    operations.push(bench_shard_reuse(&store, &corpus)?);

    operations.push(bench_logic_impact()?);
    operations.push(bench_logic_effects()?);

    Ok(MicroReport {
        operations,
        store_ingest_facts_per_sec,
    })
}

/// Runs `f` [`READ_ITERATIONS`] times, returning the min/median [`Timing`].
/// Propagates the first error `f` returns.
fn timed_read<F>(mut f: F) -> Result<Timing, BenchError>
where
    F: FnMut() -> Result<(), BenchError>,
{
    let mut durations = Vec::with_capacity(READ_ITERATIONS);
    for _ in 0..READ_ITERATIONS {
        let start = Instant::now();
        f()?;
        durations.push(start.elapsed());
    }
    min_and_median(durations)
}

/// Opens a fresh temp `Store` at a fixed, tag-named path (removing any
/// stale file from a previous run first).
fn new_temp_store(tag: &str) -> Result<(Store, std::path::PathBuf), BenchError> {
    let path = std::env::temp_dir().join(format!(
        "codekb-bench-micro-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path)?;
    Ok((store, path))
}

/// Sums an [`IngestStats`]'s fields into one total fact count.
fn total_facts(stats: IngestStats) -> Result<usize, BenchError> {
    stats
        .files
        .checked_add(stats.types)
        .and_then(|total| total.checked_add(stats.symbols))
        .and_then(|total| total.checked_add(stats.relations))
        .and_then(|total| total.checked_add(stats.call_sites))
        .and_then(|total| total.checked_add(stats.call_targets))
        .and_then(|total| total.checked_add(stats.evidence))
        .ok_or_else(|| BenchError::Internal("synthetic corpus fact count overflowed".to_owned()))
}

/// `fact_count / median.as_secs_f64()`, or `None` if `median` rounded to a
/// zero duration (never expected at this corpus's scale).
fn facts_per_sec(fact_count: usize, median: Duration) -> Result<Option<f64>, BenchError> {
    if median.is_zero() {
        return Ok(None);
    }
    let count = u32::try_from(fact_count).map_err(|_| {
        BenchError::Internal(format!("fact count {fact_count} does not fit in a u32"))
    })?;
    // `f64::from(u32)` is exact (unlike `u64 -> f64`): every `u32` value is
    // representable in `f64` without loss, so no cast is needed here.
    let count_f = f64::from(count);
    Ok(Some(count_f / median.as_secs_f64()))
}

/// `store_ingest`: times `Store::ingest_batch` alone, against a fresh temp
/// store per iteration (see the module docs for why). Returns the
/// min/median [`Timing`] and the batch's total fact count (for
/// [`facts_per_sec`]).
fn bench_store_ingest() -> Result<(Timing, usize), BenchError> {
    let mut durations = Vec::with_capacity(WRITE_ITERATIONS);
    let mut fact_count = 0usize;
    for index in 0..WRITE_ITERATIONS {
        let (store, _path) = new_temp_store(&format!("ingest-{index}"))?;
        let snapshot = store.create_snapshot(1, "codekb-bench-micro")?;
        store.advance_snapshot(snapshot, SnapshotState::Extracting)?;
        let build_context =
            store.intern_build_context(snapshot, Language::Rust, "codekb-bench-micro", "{}")?;
        let (batch, _ids) = generate_fact_batch(
            DEFAULT_SYMBOLS,
            DEFAULT_CALLS_PER_SYMBOL,
            DEFAULT_SEED,
            build_context,
        )?;

        let start = Instant::now();
        let stats = store.ingest_batch(snapshot, &batch, "codekb-bench-synthetic", Some(1))?;
        durations.push(start.elapsed());
        fact_count = total_facts(stats)?;
    }
    Ok((min_and_median(durations)?, fact_count))
}

/// `block_hash`: times `codekb_extract_cxx::canonical_group_content_hash`
/// alone -- the per-received-group canonicalize+re-encode+sha256 step every
/// C++ driver reader thread pays, MAIN and BLOCK groups alike
/// (plan/codekb.md item 0's "ingest canonical-re-encode+sha256 CPU"
/// follow-up) -- over one BLOCK-shaped group carrying the same synthetic
/// batch `store_ingest` ingests, so the two metrics stay comparable per
/// fact. The regression gate for any optimization of that step.
fn bench_block_hash() -> Result<TimedOperation, BenchError> {
    let (batch, _ids) = generate_fact_batch(
        DEFAULT_SYMBOLS,
        DEFAULT_CALLS_PER_SYMBOL,
        DEFAULT_SEED,
        BuildContextId(7),
    )?;
    let group = FactsGroup {
        anchor_path: Some("include/synthetic/block.hpp".to_owned()),
        batch,
    };
    let timing = timed_read(|| {
        let hash = codekb_extract_cxx::canonical_group_content_hash(&group)
            .map_err(|err| BenchError::Internal(format!("block hash failed: {err}")))?;
        if hash.len() != 64 {
            return Err(BenchError::Internal(format!(
                "block hash has unexpected length {}",
                hash.len()
            )));
        }
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "block_hash",
        timing,
    })
}

/// `normalize`: times `normalize_snapshot` alone, against a fresh temp
/// store (already ingested, advanced to `Normalizing`) per iteration.
fn bench_normalize() -> Result<TimedOperation, BenchError> {
    let mut durations = Vec::with_capacity(WRITE_ITERATIONS);
    for index in 0..WRITE_ITERATIONS {
        let (store, _path) = new_temp_store(&format!("normalize-{index}"))?;
        let snapshot = store.create_snapshot(1, "codekb-bench-micro")?;
        store.advance_snapshot(snapshot, SnapshotState::Extracting)?;
        let build_context =
            store.intern_build_context(snapshot, Language::Rust, "codekb-bench-micro", "{}")?;
        let (batch, _ids) = generate_fact_batch(
            DEFAULT_SYMBOLS,
            DEFAULT_CALLS_PER_SYMBOL,
            DEFAULT_SEED,
            build_context,
        )?;
        store.ingest_batch(snapshot, &batch, "codekb-bench-synthetic", Some(1))?;
        store.advance_snapshot(snapshot, SnapshotState::Normalizing)?;

        let start = Instant::now();
        codekb_normalize::normalize_snapshot(&store, snapshot)?;
        durations.push(start.elapsed());
    }
    Ok(TimedOperation {
        name: "normalize",
        timing: min_and_median(durations)?,
    })
}

/// `shard_reuse`: times `Store::reuse_session` alone, copying the synthetic
/// corpus's one shard into a fresh destination snapshot (created inside
/// `store`, the same connection `corpus.snapshot` already lives in --
/// `reuse_session` requires both snapshots on one connection) each
/// iteration. Like `store_ingest`/`normalize`, this mutates state that
/// cannot be repeated (a destination snapshot cannot be copied into twice
/// without colliding), so it needs its own destination snapshot per
/// iteration -- but unlike those two, it does not need a fresh *store*:
/// creating a new snapshot inside the already-open `store` is cheap, and
/// reusing `corpus` (rather than re-generating a batch) is exactly the
/// point of measuring the copy path in isolation.
///
/// Measures `reuse_session` (not the lower-level `copy_shard`, which now
/// needs a caller-threaded offset) as of `plan/codekb.md`'s O-3
/// shard-sharing redesign, commit 1: `reuse_session` is what
/// `codekb-cli`'s incremental update path actually calls, so this is the
/// path whose performance matters.
fn bench_shard_reuse(
    store: &Store,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let from_context = store
        .build_contexts(corpus.snapshot)?
        .into_iter()
        .next()
        .map(|(id, _language, _identity_hash)| id)
        .ok_or_else(|| {
            BenchError::Internal("synthetic corpus has no build context to copy".to_owned())
        })?;

    let mut durations = Vec::with_capacity(WRITE_ITERATIONS);
    for index in 0..WRITE_ITERATIONS {
        let dest = store.create_snapshot(1, "codekb-bench-micro")?;
        store.advance_snapshot(dest, SnapshotState::Extracting)?;
        let to_context = store.intern_build_context(
            dest,
            Language::Rust,
            &format!("shard-reuse-{index}"),
            "{}",
        )?;

        let start = Instant::now();
        store.reuse_session(corpus.snapshot, from_context, dest, to_context)?;
        durations.push(start.elapsed());
    }
    Ok(TimedOperation {
        name: "shard_reuse",
        timing: min_and_median(durations)?,
    })
}

fn bench_validate(store: &Store, snapshot: SnapshotId) -> Result<TimedOperation, BenchError> {
    let timing = timed_read(|| {
        let report = codekb_validate::validate_snapshot(store, snapshot)?;
        if !report.violations.is_empty() {
            return Err(BenchError::Internal(
                "synthetic corpus failed validation on a read-only re-check".to_owned(),
            ));
        }
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "validate",
        timing,
    })
}

fn bench_graph_load(store: &Store, snapshot: SnapshotId) -> Result<TimedOperation, BenchError> {
    let timing = timed_read(|| {
        let _graph = load_call_graph(store, snapshot)?;
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "graph_load",
        timing,
    })
}

fn bench_graph_paths(
    graph: &codekb_graph::CallGraph,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let query = PathQuery {
        from: corpus.hub,
        to: corpus.chain_end,
        build_contexts: None,
        include_candidates: true,
        require_candidate_completeness: None,
        max_depth: QueryLimits::default().max_depth,
        max_paths: QueryLimits::default().max_paths,
        deadline: None,
    };
    let timing = timed_read(|| {
        let _result = find_paths(graph, &query);
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "graph_paths",
        timing,
    })
}

fn bench_graph_reach(
    graph: &codekb_graph::CallGraph,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let filters = EdgeFilters {
        build_contexts: None,
        include_candidates: true,
        require_candidate_completeness: None,
    };
    let timing = timed_read(|| {
        let _reached = reachable_within(
            graph,
            corpus.hub,
            QueryLimits::default().max_depth,
            &filters,
        );
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "graph_reach",
        timing,
    })
}

fn bench_graph_scc(graph: &codekb_graph::CallGraph) -> Result<TimedOperation, BenchError> {
    let timing = timed_read(|| {
        let _sccs = tarjan_scc(graph);
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "graph_scc",
        timing,
    })
}

fn bench_query_open(
    store: &Arc<Store>,
    snapshot: SnapshotId,
) -> Result<TimedOperation, BenchError> {
    let timing = timed_read(|| {
        let _service = QueryService::open(Arc::clone(store), snapshot)?;
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "query_open",
        timing,
    })
}

fn bench_query_search(
    service: &QueryService,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let limits = QueryLimits::default();
    let timing = timed_read(|| {
        let _response = service.search_symbols(corpus.search_pattern, &limits)?;
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "query_search",
        timing,
    })
}

fn bench_query_callers(
    service: &QueryService,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let limits = QueryLimits::default();
    let timing = timed_read(|| {
        let _response = service.find_callers(corpus.hub, true, &limits)?;
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "query_callers",
        timing,
    })
}

fn bench_query_impact(
    service: &QueryService,
    corpus: &SyntheticCorpus,
) -> Result<TimedOperation, BenchError> {
    let limits = QueryLimits::default();
    let timing = timed_read(|| {
        let _response = service.change_impact(&[corpus.hub], &limits)?;
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "query_impact",
        timing,
    })
}

/// A `(caller, callee)` edge list, as [`synthetic_edges`] produces.
type EdgeList = Vec<(u32, u32)>;

/// Splits `edges` by index parity into `(exact, possible)` -- the same
/// exact/candidate mix [`crate::synthetic::generate_fact_batch`] uses for
/// the store-backed corpus.
fn split_exact_and_possible(edges: EdgeList) -> Result<(EdgeList, EdgeList), BenchError> {
    let mut exact = Vec::with_capacity(edges.len());
    let mut possible = Vec::new();
    for (index, edge) in edges.into_iter().enumerate() {
        let parity = index.checked_rem(2).ok_or_else(|| {
            BenchError::Internal("zero modulus splitting synthetic edges".to_owned())
        })?;
        if parity == 0 {
            exact.push(edge);
        } else {
            possible.push(edge);
        }
    }
    Ok((exact, possible))
}

fn bench_logic_impact() -> Result<TimedOperation, BenchError> {
    let edges = synthetic_edges(LOGIC_NODES, LOGIC_EDGES, LOGIC_IMPACT_SEED)?;
    let (exact_calls, possible_calls) = split_exact_and_possible(edges)?;
    let inputs = LogicInputs {
        exact_calls,
        possible_calls,
        ..LogicInputs::default()
    };
    let timing = timed_read(|| {
        let _result = change_impact(&inputs, &[0]);
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "logic_impact",
        timing,
    })
}

fn bench_logic_effects() -> Result<TimedOperation, BenchError> {
    let edges = synthetic_edges(LOGIC_NODES, LOGIC_EDGES, LOGIC_EFFECTS_SEED)?;
    let (exact_calls, possible_calls) = split_exact_and_possible(edges)?;
    let mut effect_sources = BTreeMap::new();
    effect_sources.insert(EffectKind::Panics, vec![0u32]);
    let inputs = LogicInputs {
        exact_calls,
        possible_calls,
        effect_sources,
        ..LogicInputs::default()
    };
    let timing = timed_read(|| {
        let _result = effect_reachability(&inputs, EffectKind::Panics);
        Ok(())
    })?;
    Ok(TimedOperation {
        name: "logic_effects",
        timing,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use codekb_query::QueryService;

    use super::*;
    use crate::synthetic::build_synthetic_snapshot;

    /// One tiny end-to-end pass through the pipeline this whole module
    /// benches -- small enough to run as a unit test on every `cargo test`,
    /// so the wiring between `codekb-store`/`codekb-normalize`/
    /// `codekb-validate`/`codekb-graph`/`codekb-logic`/`codekb-query` can't
    /// silently rot between full `cargo run -p codekb-bench -- micro`
    /// invocations. The 50k-symbol scale only runs via the binary.
    #[test]
    fn one_tiny_metric_runs_end_to_end() {
        let (store, _path) = new_temp_store("smoke").unwrap();
        let corpus = build_synthetic_snapshot(&store, 20, 1, 7).unwrap();

        // graph_load + graph_paths (a real query with a hit).
        let graph = load_call_graph(&store, corpus.snapshot).unwrap();
        let query = PathQuery {
            from: corpus.hub,
            to: corpus.chain_end,
            build_contexts: None,
            include_candidates: true,
            require_candidate_completeness: None,
            max_depth: 12,
            max_paths: 10,
            deadline: None,
        };
        let result = find_paths(&graph, &query);
        assert!(
            !result.paths.is_empty(),
            "the deterministic hub -> chain_mid -> chain_end call chain must yield a path"
        );

        // query_callers: caller_a/caller_b must both show up.
        let service = QueryService::open(Arc::new(store), corpus.snapshot).unwrap();
        let limits = QueryLimits::default();
        let callers = service.find_callers(corpus.hub, true, &limits).unwrap();
        let caller_norms: Vec<u32> = callers
            .results
            .iter()
            .map(|call_ref| call_ref.from.norm_id)
            .collect();
        assert!(caller_norms.contains(&corpus.caller_a));
        assert!(caller_norms.contains(&corpus.caller_b));
    }

    /// One `logic_impact`-shaped pass at a tiny scale, independent of the
    /// store (mirrors [`bench_logic_impact`] but small enough to assert on
    /// directly).
    #[test]
    fn logic_impact_smoke() {
        let edges = synthetic_edges(50, 100, 3).unwrap();
        let (exact_calls, possible_calls) = split_exact_and_possible(edges).unwrap();
        let inputs = LogicInputs {
            exact_calls,
            possible_calls,
            ..LogicInputs::default()
        };
        let result = change_impact(&inputs, &[0]);
        // `0` is always trivially, definitely affected by its own change.
        assert!(result.definitely.contains(&(0, 0)));
    }
}
