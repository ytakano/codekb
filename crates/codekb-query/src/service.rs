//! [`QueryService`]: construction and the shared rendering/index helpers
//! every query in this crate is built from.
//!
//! Everything eagerly loaded at [`QueryService::open`] is a plain table
//! scan of one snapshot -- the same kind of full-snapshot read
//! `codekb-logic`'s [`codekb_logic::load_inputs`] already performs for
//! relations and symbols -- so it stays cheap relative to a repository's
//! actual semantic fact volume. The two structures that scale with the
//! *derived* call graph and Ascent evaluation ([`codekb_graph::CallGraph`]
//! and [`codekb_logic::LogicInputs`]) are built lazily instead, at most once
//! per `QueryService`, the first time a query actually needs them.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use codekb_graph::{CallEdge, CallGraph, load_call_graph_cached};
use codekb_logic::{LogicInputs, load_inputs};
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CandidateCompleteness, EvidenceId, FileId,
    RelationKind, Resolution, SnapshotId, SourceSpan, SymbolId, TypeId, Visibility,
};
use codekb_store::{
    ExtractorRunStatus, NormSymbol, ShardGroup, ShardRegistration, Store, SymbolNormResolver,
};
use once_cell::sync::OnceCell;

use crate::calls::CallRef;
use crate::error::QueryError;
use crate::response::{Coverage, EmptyCandidateSite, ExcludedTargetKind, FrontierSite, Response};
use crate::symbol::{SourceLocation, SymbolRef, resolution_failure_text};

/// The typed semantic query service (plan/codekb.md Phase 10).
///
/// Owns a shared handle to the [`Store`] (an [`Arc`], so it can be cheaply
/// cloned and shared across threads -- `Store` is `Send + Sync` because its
/// only field is a `Mutex` around a `rusqlite::Connection`, which is itself
/// `Send`) and answers every query against one fixed snapshot. Construction
/// ([`QueryService::open`]) eagerly reads the snapshot's norm symbols,
/// session symbols, call sites, fact files, and the subset of relations
/// this crate's queries need; the call graph and Ascent logic inputs are
/// built lazily on first use (see the module docs).
pub struct QueryService {
    pub(crate) store: Arc<Store>,
    pub(crate) snapshot: SnapshotId,
    pub(crate) coverage: Coverage,
    pub(crate) norm_symbols: Vec<NormSymbol>,
    norm_by_id: HashMap<u32, usize>,
    /// Resolves a session symbol's virtual id to its norm id in `O(log
    /// registrations)` time and `O(physical symbols + registrations)`
    /// memory (plan/codekb.md item 43 Stage 6d), replacing a dense `Vec<u32>`
    /// this crate used to index by virtual symbol id -- see
    /// [`SymbolNormResolver`]'s own doc comment.
    resolver: SymbolNormResolver,
    /// Two-tier replacement for a dense `Vec<SessionPlacement>` indexed by
    /// virtual [`SymbolId`] -- see [`PlacementIndex`]'s own doc comment.
    /// Replaces a `HashMap<SymbolId, SymbolFact>` that held one full
    /// `SymbolFact` (name strings, stable key, ...) per session symbol: an
    /// exhaustive audit of every reader of a session symbol in this
    /// workspace (this module's own [`QueryService::symbol_ref`],
    /// [`crate::get_symbol`], and [`crate::explain`]'s
    /// `use_edge_evidence`, plus `codekb-bench` and `codekb-context`) found
    /// only `build_context`/`visibility`/`definition` ever read --
    /// `display_name`/`qualified_name`/the stable key never are, since
    /// every name-bearing query surface gets names from the much smaller
    /// `norm_symbols` table instead. [`SessionPlacement`] projects exactly
    /// those three (all `Copy`, ~32 bytes) instead of a full `SymbolFact`.
    placements: PlacementIndex,
    /// Every norm id's PHYSICAL session symbols, as `(shard slot, local
    /// symbol id)` pairs -- `O(physical symbols)`, not `O(synthesized
    /// sessions)` (plan/codekb.md item 43 Stage 6d). Replaces a dense
    /// `norm_to_sessions: HashMap<u32, Vec<SymbolId>>` that was built
    /// eagerly for every norm id at [`QueryService::open`] time;
    /// [`QueryService::session_ids_for_norm`] expands one norm id's entry
    /// into its full list of virtual ids only when a query actually asks
    /// for it.
    norm_sessions: HashMap<u32, Vec<(usize, SymbolId)>>,
    pub(crate) call_sites_by_id: HashMap<CallSiteId, CallSiteFact>,
    pub(crate) unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
    pub(crate) empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
    /// The merge-time candidate-set widening overlay's effective
    /// completeness, keyed by call site (docs/semantic-model.md section
    /// 3.2): present only for a call site whose effective completeness
    /// differs from its base `Resolution::CandidateSet` completeness.
    /// [`QueryService::render_empty_candidates`] consults this so an
    /// empty-candidate site's reported completeness matches what
    /// [`codekb_graph::load_call_graph`] resolves for the same call site's
    /// graph edges.
    effective_completeness: HashMap<CallSiteId, CandidateCompleteness>,
    fact_files: HashMap<FileId, String>,
    /// Every direct "use" of a norm symbol, keyed by that symbol's norm id:
    /// the union of `references` and `constructs` relations naming it as
    /// their object (docs/semantic-model.md 5.1's "references" contract,
    /// widened by dogfooding item 15 -- see [`QueryService::find_references`]'s
    /// own doc comment for why `constructs` belongs here too).
    pub(crate) references_by_object: HashMap<u32, BTreeSet<u32>>,
    pub(crate) implements_by_object: HashMap<u32, BTreeSet<u32>>,
    pub(crate) overriders_by_object: HashMap<u32, BTreeSet<u32>>,
    pub(crate) overridden_by_subject: HashMap<u32, BTreeSet<u32>>,
    graph: OnceCell<CallGraph>,
    logic_inputs: OnceCell<LogicInputs>,
    /// Directory [`QueryService::graph`] passes to
    /// [`codekb_graph::load_call_graph_cached`] as its per-snapshot
    /// on-disk `CallGraph` cache (plan/codekb.md item 18, Phase C-1).
    /// `None` (the default -- set via [`QueryService::with_graph_cache_dir`])
    /// disables the cache, matching [`codekb_graph::load_call_graph`]'s
    /// behavior exactly.
    graph_cache_dir: Option<PathBuf>,
}

/// One session symbol's placement: the subset of a
/// [`codekb_schema::SymbolFact`] actually read by any query surface in this
/// crate (see `QueryService::placements`'s doc comment for the audit that
/// justifies dropping the rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionPlacement {
    /// Build context this session symbol was extracted in.
    pub(crate) build_context: BuildContextId,
    /// Visibility recorded for this session symbol.
    pub(crate) visibility: Visibility,
    /// Definition site recorded for this session symbol, when it has one.
    pub(crate) definition: Option<SourceSpan>,
}

impl QueryService {
    /// Opens a query service over `snapshot` in `store`.
    ///
    /// Every structure built here SCANS `snapshot`'s DISTINCT physical
    /// shards at most once each (plan/codekb.md item 43 Stage 6d), not once
    /// per build-context registration: a header BLOCK shard shared by many
    /// registrations in one snapshot is read from `store` in time and
    /// memory proportional to its own physical size plus its registration
    /// count, never to the (potentially far larger) number of synthesized
    /// sessions those registrations imply. See this module's private
    /// `PlacementIndex`, `physical_norm_sessions`, `scan_relations`, and
    /// `scan_call_sites` for the four per-shard scans this performs.
    ///
    /// One family is a deliberate, documented exception to "proportional to
    /// physical size plus registration count": call sites carry genuinely
    /// per-registration data (their own virtual `id`/span/evidence/
    /// `build_context`, exactly like `codekb-graph`'s `CallEdge` --
    /// `scan_call_sites`'s own doc comment), so `call_sites_by_id` and the
    /// unresolved/empty-candidate side indexes it builds hold one entry per
    /// REGISTRATION of a physical call site, not one per physical call
    /// site -- i.e. proportional to physical call sites TIMES registration
    /// count (item 35's record measured 1,028,492 such entries on the
    /// Autoware index; plan/codekb.md item 43 Stage 6f's scale test
    /// measures the same shape at synthetic scale). Symbols and relations
    /// do not share this cost: a relation's or a session placement's
    /// virtual identity is either irrelevant (relations resolve straight to
    /// registration-invariant norm ids) or reconstructed lazily at lookup
    /// time from a physical row plus the queried registration
    /// (`PlacementIndex`), never materialized per registration up front.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Store`] on any store failure,
    /// [`QueryError::UnmappedSymbol`] if a relation or call site references
    /// a session symbol with no norm-id mapping -- `codekb-validate`
    /// guarantees a validated snapshot has none, so this indicates
    /// normalization has not (yet, or successfully) run for `snapshot` --
    /// and [`QueryError::Internal`] on an internal consistency failure (a
    /// shard group with no registrations, or a virtual id computed from a
    /// shard offset that does not fit its storage width): every real
    /// snapshot satisfies both, so either indicates snapshot corruption
    /// rather than a normal runtime condition.
    pub fn open(store: Arc<Store>, snapshot: SnapshotId) -> Result<Self, QueryError> {
        let norm_symbols = store.norm_symbols(snapshot)?;
        let mut norm_by_id = HashMap::with_capacity(norm_symbols.len());
        for (index, norm) in norm_symbols.iter().enumerate() {
            norm_by_id.insert(norm.id, index);
        }

        let groups = store.distinct_shard_groups(snapshot)?;
        let stable_key_to_norm = store.stable_key_norm_map(snapshot)?;
        let resolver = store.build_symbol_norm_resolver(&groups, &stable_key_to_norm)?;
        let placements = PlacementIndex::build(&store, &groups)?;
        let norm_sessions = physical_norm_sessions(&store, &groups, &stable_key_to_norm)?;

        let widened_sites: HashSet<CallSiteId> = store
            .all_widened_call_targets(snapshot)?
            .into_iter()
            .map(|(call_site, _, _)| call_site)
            .collect();
        let effective_completeness: HashMap<CallSiteId, CandidateCompleteness> = store
            .all_effective_completeness(snapshot)?
            .into_iter()
            .collect();

        let (call_sites_by_id, unresolved_by_caller_norm, empty_candidates_by_caller_norm) =
            scan_call_sites(&store, &groups, &resolver, &widened_sites)?;

        let fact_files: HashMap<FileId, String> = store
            .fact_files(snapshot)?
            .into_iter()
            .map(|file| (file.id, file.relative_path))
            .collect();

        let (
            references_by_object,
            implements_by_object,
            overriders_by_object,
            overridden_by_subject,
        ) = scan_relations(&store, &groups, &resolver)?;

        let coverage = compute_coverage(&store, snapshot)?;

        Ok(Self {
            store,
            snapshot,
            coverage,
            norm_symbols,
            norm_by_id,
            resolver,
            placements,
            norm_sessions,
            call_sites_by_id,
            unresolved_by_caller_norm,
            empty_candidates_by_caller_norm,
            effective_completeness,
            fact_files,
            references_by_object,
            implements_by_object,
            overriders_by_object,
            overridden_by_subject,
            graph: OnceCell::new(),
            logic_inputs: OnceCell::new(),
            graph_cache_dir: None,
        })
    }

    /// Enables the on-disk `CallGraph` cache under `dir` for this service's
    /// lazily-built `QueryService::graph` (plan/codekb.md item 18, Phase
    /// C-1). A builder-style method rather than a `QueryService::open`
    /// parameter so existing callers that do not care about the cache are
    /// unaffected.
    ///
    /// Must be called before the first call that touches the graph (any
    /// call/path/reachability query); [`OnceCell`] means a graph already
    /// built without a cache directory is not retroactively cached.
    #[must_use]
    pub fn with_graph_cache_dir(mut self, dir: PathBuf) -> Self {
        self.graph_cache_dir = Some(dir);
        self
    }

    /// Looks up a [`NormSymbol`] by its norm id.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot.
    pub(crate) fn norm(&self, norm_id: u32) -> Result<&NormSymbol, QueryError> {
        let index = self
            .norm_by_id
            .get(&norm_id)
            .copied()
            .ok_or(QueryError::UnknownNormId(norm_id))?;
        self.norm_symbols
            .get(index)
            .ok_or(QueryError::UnknownNormId(norm_id))
    }

    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist in
    /// this snapshot.
    pub(crate) fn ensure_norm_id(&self, norm_id: u32) -> Result<(), QueryError> {
        self.norm(norm_id).map(|_| ())
    }

    /// Looks up `symbol`'s [`SessionPlacement`] by its virtual id, via
    /// [`PlacementIndex::get`].
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnmappedSymbol`] if `symbol`'s virtual id names
    /// no registration in this snapshot, or its physical row is missing.
    pub(crate) fn session_placement(
        &self,
        symbol: SymbolId,
    ) -> Result<SessionPlacement, QueryError> {
        self.placements.get(symbol)
    }

    /// Looks up `symbol`'s norm id, via [`SymbolNormResolver::resolve`].
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnmappedSymbol`] if `symbol` names no
    /// registration this snapshot's resolver was built from, or its
    /// physical row's stable key has no norm-id mapping.
    pub(crate) fn norm_of(&self, symbol: SymbolId) -> Result<u32, QueryError> {
        self.resolver
            .resolve(symbol)
            .ok_or(QueryError::UnmappedSymbol { symbol })
    }

    /// Every session symbol's virtual id backing `norm_id`, ascending by
    /// virtual id -- replaces the old dense `norm_to_sessions` map's
    /// per-norm-id `Vec<SymbolId>` with an on-demand expansion of the (much
    /// smaller) physical `(shard slot, local id)` map built at
    /// [`QueryService::open`] (plan/codekb.md item 43 Stage 6d): a norm id
    /// backed by a header-BLOCK symbol shared across many registrations can
    /// still produce a large result here, but nothing is synthesized for
    /// every OTHER norm id in the snapshot to answer this one lookup.
    /// Ascending-virtual-id order reproduces the old map's own order exactly
    /// (`all_norm_symbol_map`'s registration-then-local-id iteration is
    /// itself ascending by virtual id -- see that method's doc comment), so
    /// every consumer that relied on the old order (`explain.rs`'s
    /// `use_edge_evidence`, `get_symbol`'s per-context sort) is unaffected.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if a virtual id computed from a
    /// shard offset does not fit its storage width.
    pub(crate) fn session_ids_for_norm(&self, norm_id: u32) -> Result<Vec<SymbolId>, QueryError> {
        let mut ids = Vec::new();
        for &(slot, local) in self.norm_sessions.get(&norm_id).into_iter().flatten() {
            ids.extend(self.placements.expand(slot, local)?);
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Renders `file` as its repository-relative path, or the
    /// `"file#N"` fallback (OBJECTIVE D) when `file` has no entry in this
    /// snapshot's fact file table.
    pub(crate) fn file_path(&self, file: FileId) -> String {
        self.fact_files
            .get(&file)
            .cloned()
            .unwrap_or_else(|| format!("file#{}", file.0))
    }

    pub(crate) fn source_location(&self, span: SourceSpan) -> SourceLocation {
        SourceLocation {
            file: self.file_path(span.file),
            line: span.start_line,
        }
    }

    /// Renders `norm_id`'s canonical representative as a [`SymbolRef`].
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `norm_id` does not exist,
    /// and [`QueryError::MissingCanonicalSymbol`] if its canonical session
    /// symbol has no matching row (snapshot corruption or incomplete
    /// ingestion; never a normal runtime condition).
    pub(crate) fn symbol_ref(&self, norm_id: u32) -> Result<SymbolRef, QueryError> {
        let norm = self.norm(norm_id)?;
        let canonical = self
            .session_placement(norm.canonical_symbol_id)
            .map_err(|_| QueryError::MissingCanonicalSymbol {
                norm_id,
                symbol: norm.canonical_symbol_id,
            })?;
        Ok(SymbolRef {
            norm_id,
            qualified_name: norm.qualified_name.clone(),
            kind: norm.kind,
            language: norm.stable_key.language,
            definition: canonical.definition.map(|span| self.source_location(span)),
        })
    }

    /// Renders one call-graph edge as a [`CallRef`].
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if `edge.call_site` has no entry in
    /// this snapshot's call-site index -- every edge
    /// [`codekb_graph::load_call_graph`] produces comes from a call target
    /// whose owning call site was ingested in the same batch, so this
    /// indicates a bug in this crate rather than a normal runtime
    /// condition.
    pub(crate) fn call_ref(&self, edge: &CallEdge) -> Result<CallRef, QueryError> {
        let call_site = self
            .call_sites_by_id
            .get(&edge.call_site)
            .ok_or_else(|| QueryError::missing_call_site(edge.call_site))?;
        Ok(CallRef {
            from: self.symbol_ref(edge.caller)?,
            to: self.symbol_ref(edge.target)?,
            modality: edge.modality,
            dispatch: call_site.dispatch,
            completeness: edge.completeness,
            provenance: edge.provenance,
            call_site: self.source_location(call_site.span),
            build_context: edge.build_context.0,
        })
    }

    /// Renders one [`codekb_graph::Path`] as a [`crate::calls::Path`].
    pub(crate) fn render_path(
        &self,
        path: &codekb_graph::Path,
    ) -> Result<crate::calls::Path, QueryError> {
        let edges = path
            .edges
            .iter()
            .map(|edge| self.call_ref(edge))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(crate::calls::Path {
            edges,
            modality: path.modality,
        })
    }

    /// The snapshot's call graph, built on first use and cached for the
    /// lifetime of this service.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Graph`] if loading fails.
    pub(crate) fn graph(&self) -> Result<&CallGraph, QueryError> {
        self.graph
            .get_or_try_init(|| {
                load_call_graph_cached(&self.store, self.snapshot, self.graph_cache_dir.as_deref())
            })
            .map_err(QueryError::from)
    }

    /// The snapshot's Ascent logic inputs, built on first use and cached
    /// for the lifetime of this service. Built from [`QueryService::graph`]
    /// -- the same (possibly disk-cached) call graph the traversal queries
    /// use -- so logic queries neither rebuild the graph a second time nor
    /// bypass the per-snapshot graph cache (plan/codekb.md item 19).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Graph`] if the underlying call graph fails to
    /// load, and [`QueryError::Logic`] if extracting the inputs fails.
    pub(crate) fn logic_inputs(&self) -> Result<&LogicInputs, QueryError> {
        let graph = self.graph()?;
        self.logic_inputs
            .get_or_try_init(|| load_inputs(&self.store, self.snapshot, graph))
            .map_err(QueryError::from)
    }

    /// Wraps `results` in this service's [`Response`] envelope, with an
    /// empty [`Response::empty_candidates`] -- every query except
    /// [`QueryService::find_callers`], [`QueryService::find_callees`], and
    /// [`QueryService::find_paths`] answers from an index lookup or a
    /// derived-relation check rather than a graph traversal, so there are
    /// none to report (see [`QueryService::wrap_with_empty_candidates`] for
    /// the three that do traverse the graph).
    pub(crate) fn wrap<T>(
        &self,
        results: T,
        unresolved_frontier: Vec<FrontierSite>,
        truncated: bool,
        diagnostics: Vec<String>,
    ) -> Response<T> {
        self.wrap_with_empty_candidates(
            results,
            unresolved_frontier,
            Vec::new(),
            truncated,
            diagnostics,
        )
    }

    /// Wraps `results` in this service's [`Response`] envelope, including
    /// empty-candidate sites attached to the traversed region.
    pub(crate) fn wrap_with_empty_candidates<T>(
        &self,
        results: T,
        unresolved_frontier: Vec<FrontierSite>,
        empty_candidates: Vec<EmptyCandidateSite>,
        truncated: bool,
        diagnostics: Vec<String>,
    ) -> Response<T> {
        Response {
            snapshot_id: self.snapshot.0,
            semantic_coverage: self.coverage.clone(),
            results,
            unresolved_frontier,
            empty_candidates,
            truncated,
            diagnostics,
        }
    }

    /// Truncates `items` to `limits.max_results`, reporting whether
    /// anything was cut.
    pub(crate) fn cap<T>(items: Vec<T>, limits: &crate::limits::QueryLimits) -> (Vec<T>, bool) {
        let truncated = items.len() > limits.max_results;
        let mut items = items;
        items.truncate(limits.max_results);
        (items, truncated)
    }

    /// Renders a set of call-site ids known to be unresolved into
    /// [`FrontierSite`]s, sorted by call site id.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if a call site id has no entry in
    /// this snapshot's call-site index, or is not actually unresolved
    /// (both would indicate a bug in this crate's callers, which only ever
    /// pass call sites drawn from `codekb-graph`'s unresolved frontier or
    /// this service's own unresolved index).
    pub(crate) fn render_frontier(
        &self,
        ids: impl Iterator<Item = CallSiteId>,
    ) -> Result<Vec<FrontierSite>, QueryError> {
        let mut sites = Vec::new();
        for id in ids {
            let fact = self
                .call_sites_by_id
                .get(&id)
                .ok_or_else(|| QueryError::missing_call_site(id))?;
            let reason = match &fact.resolution {
                Resolution::Unresolved(reason) => resolution_failure_text(reason),
                Resolution::Exact | Resolution::CandidateSet(_) => {
                    return Err(QueryError::Internal(format!(
                        "call site {id:?} in the unresolved frontier is not unresolved"
                    )));
                }
            };
            let caller_norm = self.norm_of(fact.caller)?;
            let caller = self.symbol_ref(caller_norm)?.qualified_name;
            sites.push(FrontierSite {
                file: self.file_path(fact.span.file),
                line: fact.span.start_line,
                reason,
                caller,
            });
        }
        Ok(sites)
    }

    /// The unresolved frontier for a caller/callee neighborhood query
    /// (OBJECTIVE D): unresolved call sites attached to any of `nodes`
    /// (the queried node plus every returned neighbor).
    ///
    /// # Errors
    ///
    /// See [`QueryService::render_frontier`].
    pub(crate) fn frontier_for_nodes(
        &self,
        nodes: impl Iterator<Item = u32>,
    ) -> Result<Vec<FrontierSite>, QueryError> {
        let mut ids: BTreeSet<CallSiteId> = BTreeSet::new();
        for node in nodes {
            if let Some(sites) = self.unresolved_by_caller_norm.get(&node) {
                ids.extend(sites.iter().copied());
            }
        }
        self.render_frontier(ids.into_iter())
    }

    /// The unresolved frontier for a [`codekb_graph::find_paths`] result.
    ///
    /// # Errors
    ///
    /// See [`QueryService::render_frontier`].
    pub(crate) fn frontier_from_graph_sites(
        &self,
        sites: &[codekb_graph::UnresolvedSite],
    ) -> Result<Vec<FrontierSite>, QueryError> {
        let ids: BTreeSet<CallSiteId> = sites.iter().map(|site| site.call_site).collect();
        self.render_frontier(ids.into_iter())
    }

    /// Renders a set of call-site ids known to be empty candidate sets into
    /// [`EmptyCandidateSite`]s, sorted by call site id (mirrors
    /// [`QueryService::render_frontier`], but reads `dispatch` from the call
    /// site and reports its *effective* completeness -- `effective_completeness`
    /// when the call site has one, otherwise the base
    /// [`codekb_schema::Resolution::CandidateSet`] completeness -- exactly
    /// the same resolution [`codekb_graph::load_call_graph`] applies to the
    /// same call site's graph edges).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if a call site id has no entry in
    /// this snapshot's call-site index, or is not actually a `CandidateSet`
    /// resolution (both would indicate a bug in this crate's callers, which
    /// only ever pass call sites drawn from `codekb-graph`'s empty-candidate
    /// side table or this service's own index of it).
    pub(crate) fn render_empty_candidates(
        &self,
        ids: impl Iterator<Item = CallSiteId>,
    ) -> Result<Vec<EmptyCandidateSite>, QueryError> {
        let mut sites = Vec::new();
        for id in ids {
            let fact = self
                .call_sites_by_id
                .get(&id)
                .ok_or_else(|| QueryError::missing_call_site(id))?;
            let base_completeness = match fact.resolution {
                Resolution::CandidateSet(completeness) => completeness,
                Resolution::Exact | Resolution::Unresolved(_) => {
                    return Err(QueryError::Internal(format!(
                        "call site {id:?} in the empty-candidate set is not a candidate set"
                    )));
                }
            };
            let completeness = self
                .effective_completeness
                .get(&id)
                .copied()
                .unwrap_or(base_completeness);
            let caller_norm = self.norm_of(fact.caller)?;
            let caller = self.symbol_ref(caller_norm)?.qualified_name;
            sites.push(EmptyCandidateSite {
                file: self.file_path(fact.span.file),
                line: fact.span.start_line,
                caller,
                dispatch: fact.dispatch,
                completeness,
            });
        }
        Ok(sites)
    }

    /// The empty-candidate sites for a caller/callee neighborhood query
    /// (OBJECTIVE D, mirrors [`QueryService::frontier_for_nodes`]): empty
    /// candidate-set call sites attached to any of `nodes` (the queried
    /// node plus every returned neighbor).
    ///
    /// # Errors
    ///
    /// See [`QueryService::render_empty_candidates`].
    pub(crate) fn empty_candidates_for_nodes(
        &self,
        nodes: impl Iterator<Item = u32>,
    ) -> Result<Vec<EmptyCandidateSite>, QueryError> {
        let mut ids: BTreeSet<CallSiteId> = BTreeSet::new();
        for node in nodes {
            if let Some(sites) = self.empty_candidates_by_caller_norm.get(&node) {
                ids.extend(sites.iter().copied());
            }
        }
        self.render_empty_candidates(ids.into_iter())
    }

    /// The empty-candidate sites for a [`codekb_graph::find_paths`] result.
    ///
    /// # Errors
    ///
    /// See [`QueryService::render_empty_candidates`].
    pub(crate) fn empty_candidates_from_graph_sites(
        &self,
        sites: &[codekb_graph::EmptyCandidateSite],
    ) -> Result<Vec<EmptyCandidateSite>, QueryError> {
        let ids: BTreeSet<CallSiteId> = sites.iter().map(|site| site.call_site).collect();
        self.render_empty_candidates(ids.into_iter())
    }
}

/// One physical shard's session placement, with a LOCAL definition file id
/// and no `build_context` field at all (plan/codekb.md item 43 Stage 6d):
/// the real build context can only ever come from whichever registration a
/// [`PlacementIndex::get`] lookup resolves to, so this type structurally
/// cannot carry the placeholder `build_context` [`Store::shard_placements`]
/// stamps onto its raw rows (that parameter exists only to satisfy the
/// store's per-shard call signature -- see [`Store::shard_symbols`]'s doc
/// comment -- and is discarded immediately when a
/// [`codekb_store::SessionPlacement`] row is converted into this type by
/// [`PlacementIndex::build`]). This closes the "reused placeholder context"
/// misuse risk by construction: there is no field left to misuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalPlacement {
    visibility: Visibility,
    /// LOCAL file id; still needs a registration's own `fact_file_offset`.
    definition: Option<SourceSpan>,
}

/// Two-tier replacement for a dense `Vec<SessionPlacement>` indexed by
/// virtual symbol id (plan/codekb.md item 43 Stage 6d): (i) every
/// registration in the snapshot, paired with the physical shard slot its
/// rows live in, sorted ascending by `symbol_offset` (mirrors
/// [`SymbolNormResolver`]'s own `registrations` field and binary-search
/// strategy -- see [`ShardRegistration`]'s doc comment for why any one
/// family's offset order works for every family); (ii) each distinct
/// physical shard's session placements, read via [`Store::shard_placements`]
/// exactly once regardless of how many build contexts registered it,
/// local-id indexed.
///
/// [`PlacementIndex::get`] returns exactly what the old dense
/// `Vec<SessionPlacement>` returned for every virtual id -- proven by
/// `crate::tests::shared_shard`'s equivalence test against the old
/// [`Store::session_placements`] oracle.
///
/// The tie-break here is machine-checked in `specs/spin/registration_offsets.pml`
/// (see specs/spin/README.md); update and re-run that model when changing it.
struct PlacementIndex {
    /// (registration, shard slot), globally sorted ascending by
    /// `symbol_offset`. Ties on `symbol_offset` are broken, during
    /// [`PlacementIndex::build`], by each row's own shard's symbol count
    /// ascending, so the at-most-one row that actually covers a tied offset
    /// sorts last -- see [`PlacementIndex::build`]'s doc comment.
    registrations: Vec<(ShardRegistration, usize)>,
    /// Each shard's own registrations, in the same (ascending-offset) order
    /// as [`ShardGroup::registrations`] -- used by [`PlacementIndex::expand`]
    /// to enumerate every virtual id backing one physical (shard slot, local
    /// id) pair.
    shard_registrations: Vec<Vec<ShardRegistration>>,
    /// Each shard's local placements, indexed by local id (`None` at a gap
    /// -- only reachable via `Store::ingest_batch_unchecked`, test fixtures
    /// only, mirrors [`SymbolNormResolver`]'s own local vectors).
    shards: Vec<Vec<Option<PhysicalPlacement>>>,
}

impl PlacementIndex {
    /// Reads each of `groups`' distinct physical shards' placements exactly
    /// once (via [`Store::shard_placements`]), regardless of how many build
    /// contexts registered it.
    ///
    /// # The offset-tie hazard
    ///
    /// Registrations can TIE on `symbol_offset`: a registration whose own
    /// shard contributes zero symbols leaves the running symbol offset
    /// unchanged, so the NEXT registration (any shard) starts at that same
    /// value -- the same shape `codekb_store::reuse`'s private
    /// `next_registration_offsets` documents for registration WRITES.
    /// Within a run of registrations sharing one offset, at most ONE can
    /// have a nonzero symbol count (a nonzero count is what ends the run),
    /// and that row is the sole registration actually covering ids at that
    /// offset; every other tied row covers an empty range. `registrations`
    /// must put that one nonzero row LAST among a tied group, so
    /// [`PlacementIndex::get`]'s `partition_point` (which always picks the
    /// last candidate with `offset <= id`) lands on it -- sorting by
    /// `symbol_offset` alone is not enough, because `groups` is flattened
    /// group-major (every registration of one physical shard together, in
    /// the order that shard's group first appears -- see [`ShardGroup`]'s
    /// doc comment), not chronological registration order: a shard sharing
    /// an offset with a LATER-appearing group's zero-count registration can
    /// end up flattened before it even though it was registered after, and
    /// a plain stable sort on offset alone then leaves the zero-count row
    /// last. Including each row's own shard's symbol count (`local.len()`,
    /// already computed below) as a secondary, ascending sort key fixes
    /// this unconditionally: the zero-count rows (there can be several)
    /// always sort before the at-most-one nonzero-count row, regardless of
    /// flattening order.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Store`] on any store failure, and
    /// [`QueryError::Internal`] if a shard group has no registrations, or a
    /// local id/count does not fit its storage width.
    fn build(store: &Store, groups: &[ShardGroup]) -> Result<Self, QueryError> {
        let mut shards = Vec::with_capacity(groups.len());
        let mut shard_registrations = Vec::with_capacity(groups.len());
        // Scored by `(symbol_offset, symbol_count)` ascending while
        // building, then the count is dropped -- see this method's doc
        // comment for why the count tie-break is needed.
        let mut scored: Vec<(ShardRegistration, i64, usize)> = Vec::new();
        for (slot, group) in groups.iter().enumerate() {
            let first = first_registration(group)?;
            let raw = store.shard_placements(group.shard_id, first.build_context_id)?;
            let mut local: Vec<Option<PhysicalPlacement>> = Vec::new();
            for placement in raw {
                let index = usize::try_from(placement.id.0).map_err(|_| {
                    QueryError::Internal(format!(
                        "shard {}: session placement local id {:?} does not fit a usize",
                        group.shard_id, placement.id
                    ))
                })?;
                if local.len() <= index {
                    let new_len = index.checked_add(1).ok_or_else(|| {
                        QueryError::Internal(format!(
                            "shard {}: session placement local id overflow",
                            group.shard_id
                        ))
                    })?;
                    local.resize(new_len, None);
                }
                if let Some(slot_ref) = local.get_mut(index) {
                    *slot_ref = Some(PhysicalPlacement {
                        visibility: placement.visibility,
                        definition: placement.definition,
                    });
                }
            }
            let count = i64::try_from(local.len()).map_err(|_| {
                QueryError::Internal(format!(
                    "shard {}: session placement count does not fit an i64",
                    group.shard_id
                ))
            })?;
            shards.push(local);
            shard_registrations.push(group.registrations.clone());
            for registration in &group.registrations {
                scored.push((*registration, count, slot));
            }
        }
        scored.sort_by_key(|(registration, count, _)| (registration.symbol_offset, *count));
        let registrations = scored
            .into_iter()
            .map(|(registration, _, slot)| (registration, slot))
            .collect();
        Ok(Self {
            registrations,
            shard_registrations,
            shards,
        })
    }

    /// Looks up `symbol`'s [`SessionPlacement`]: binary-searches
    /// `registrations` for the registration owning `symbol`'s virtual id
    /// (exactly like [`SymbolNormResolver::resolve`]), then looks up that
    /// registration's shard's physical row at the resulting local id, and
    /// stamps the registration's own `build_context`/`fact_file_offset` onto
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnmappedSymbol`] if `symbol`'s virtual id names
    /// no registration, or its physical row is missing.
    fn get(&self, symbol: SymbolId) -> Result<SessionPlacement, QueryError> {
        let virtual_id = i64::from(symbol.0);
        let candidate = self
            .registrations
            .partition_point(|(registration, _)| registration.symbol_offset <= virtual_id);
        let index = candidate
            .checked_sub(1)
            .ok_or(QueryError::UnmappedSymbol { symbol })?;
        let &(registration, slot) = self
            .registrations
            .get(index)
            .ok_or(QueryError::UnmappedSymbol { symbol })?;
        let local = virtual_id
            .checked_sub(registration.symbol_offset)
            .ok_or(QueryError::UnmappedSymbol { symbol })?;
        let local_index =
            usize::try_from(local).map_err(|_| QueryError::UnmappedSymbol { symbol })?;
        let physical = self
            .shards
            .get(slot)
            .and_then(|shard| shard.get(local_index))
            .and_then(Option::as_ref)
            .ok_or(QueryError::UnmappedSymbol { symbol })?;
        let definition = physical
            .definition
            .map(|span| to_virtual_span(span, registration.fact_file_offset))
            .transpose()?;
        Ok(SessionPlacement {
            build_context: registration.build_context_id,
            visibility: physical.visibility,
            definition,
        })
    }

    /// Every virtual [`SymbolId`] for the physical symbol at `(slot,
    /// local)`, one per registration of that shard.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if `slot` is unknown, or a virtual id
    /// overflows.
    fn expand(&self, slot: usize, local: SymbolId) -> Result<Vec<SymbolId>, QueryError> {
        let registrations = self.shard_registrations.get(slot).ok_or_else(|| {
            QueryError::Internal(format!("placement index: unknown shard slot {slot}"))
        })?;
        registrations
            .iter()
            .map(|registration| to_virtual_symbol(registration.symbol_offset, local))
            .collect()
    }
}

/// Every norm id's PHYSICAL session symbols, as `(shard slot, local symbol
/// id)` pairs -- `O(physical symbols)` total, built from one
/// [`Store::shard_symbol_stable_keys`] read per distinct shard (the same
/// physical read [`Store::build_symbol_norm_resolver`] uses), translating
/// each row's `stable_key_id` through `stable_key_to_norm` exactly like that
/// resolver does. Feeds [`QueryService::session_ids_for_norm`]'s lazy,
/// per-query expansion into virtual ids (plan/codekb.md item 43 Stage 6d).
///
/// # Errors
///
/// Returns [`QueryError::Store`] on any store failure, and
/// [`QueryError::Internal`] if a stored id does not fit its storage width.
fn physical_norm_sessions(
    store: &Store,
    groups: &[ShardGroup],
    stable_key_to_norm: &HashMap<u32, u32>,
) -> Result<HashMap<u32, Vec<(usize, SymbolId)>>, QueryError> {
    let mut map: HashMap<u32, Vec<(usize, SymbolId)>> = HashMap::new();
    for (slot, group) in groups.iter().enumerate() {
        for (local_id, stable_key_id) in store.shard_symbol_stable_keys(group.shard_id)? {
            let stable_key_id = u32::try_from(stable_key_id).map_err(|_| {
                QueryError::Internal(format!(
                    "shard {}: stable key id {stable_key_id} does not fit a u32",
                    group.shard_id
                ))
            })?;
            let Some(&norm_id) = stable_key_to_norm.get(&stable_key_id) else {
                continue;
            };
            let local = u32::try_from(local_id).map_err(|_| {
                QueryError::Internal(format!(
                    "shard {}: local symbol id {local_id} does not fit a u32",
                    group.shard_id
                ))
            })?;
            map.entry(norm_id)
                .or_default()
                .push((slot, SymbolId(local)));
        }
    }
    Ok(map)
}

/// The four norm-id-keyed relation indexes [`QueryService::open`] builds:
/// `references_by_object`, `implements_by_object`, `overriders_by_object`,
/// `overridden_by_subject`.
type RelationIndexes = (
    HashMap<u32, BTreeSet<u32>>,
    HashMap<u32, BTreeSet<u32>>,
    HashMap<u32, BTreeSet<u32>>,
    HashMap<u32, BTreeSet<u32>>,
);

/// Scans `groups`' relations once per DISTINCT physical shard (plan/codekb.md
/// item 43 Stage 6d, mirrors `codekb-logic`'s own `load_inputs`, Stage 6c):
/// every index built here is a set of norm-id pairs, which is
/// registration-invariant (a physical relation row's endpoints resolve to
/// the SAME norm ids under every registration that shares its shard), so a
/// once-per-shard scan reproduces exactly what the old once-per-registration
/// [`Store::all_relations`] scan produced.
///
/// # Errors
///
/// Returns [`QueryError::Store`] on any store failure, [`QueryError::Internal`]
/// if a shard group has no registrations or a virtual id overflows, and
/// [`QueryError::UnmappedSymbol`] if a relation endpoint has no norm-id
/// mapping.
fn scan_relations(
    store: &Store,
    groups: &[ShardGroup],
    resolver: &SymbolNormResolver,
) -> Result<RelationIndexes, QueryError> {
    let mut references_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut implements_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut overriders_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut overridden_by_subject: HashMap<u32, BTreeSet<u32>> = HashMap::new();

    for group in groups {
        let first = first_registration(group)?;
        for relation in store.shard_relations(group.shard_id, first.build_context_id)? {
            let resolve = |local: SymbolId| resolve_norm(resolver, first.symbol_offset, local);
            match relation.kind {
                RelationKind::References | RelationKind::Constructs => {
                    let subject = resolve(relation.subject)?;
                    let object = resolve(relation.object)?;
                    references_by_object
                        .entry(object)
                        .or_default()
                        .insert(subject);
                }
                RelationKind::Implements => {
                    let subject = resolve(relation.subject)?;
                    let object = resolve(relation.object)?;
                    implements_by_object
                        .entry(object)
                        .or_default()
                        .insert(subject);
                }
                RelationKind::Overrides => {
                    let subject = resolve(relation.subject)?;
                    let object = resolve(relation.object)?;
                    overriders_by_object
                        .entry(object)
                        .or_default()
                        .insert(subject);
                    overridden_by_subject
                        .entry(subject)
                        .or_default()
                        .insert(object);
                }
                _ => {}
            }
        }
    }

    Ok((
        references_by_object,
        implements_by_object,
        overriders_by_object,
        overridden_by_subject,
    ))
}

/// The first registration a [`ShardGroup`] holds, or
/// [`QueryError::Internal`] if `group.registrations` is empty --
/// [`Store::distinct_shard_groups`]'s own contract guarantees every group it
/// returns has at least one registration (a group is only ever created
/// alongside its first registration), so an empty group here is an internal
/// invariant violation, not something this snapshot's own fact content could
/// cause (mirrors `codekb-graph`/`codekb-logic`'s own `first_registration`).
fn first_registration(group: &ShardGroup) -> Result<&ShardRegistration, QueryError> {
    group.registrations.first().ok_or_else(|| {
        QueryError::Internal(format!(
            "shard group {} (physical shard id) has no registrations",
            group.shard_id
        ))
    })
}

/// Translates a shard-local symbol id to a virtual id by adding
/// `symbol_offset` (mirrors `codekb-graph`/`codekb-logic`'s own
/// `to_virtual_symbol`; duplicated here for the same reason they duplicate it
/// from each other -- each Phase 5/7/8/10 crate builds its own copy of this
/// arithmetic rather than share one across the pipeline's layering boundary).
fn to_virtual_symbol(symbol_offset: i64, local: SymbolId) -> Result<SymbolId, QueryError> {
    let virtual_id = symbol_offset
        .checked_add(i64::from(local.0))
        .ok_or_else(|| QueryError::Internal("symbol id overflow".to_owned()))?;
    let virtual_id = u32::try_from(virtual_id)
        .map_err(|_| QueryError::Internal("symbol id overflow".to_owned()))?;
    Ok(SymbolId(virtual_id))
}

/// Translates a shard-local call-site id to a virtual id by adding a
/// registration's own `call_site_offset` -- genuinely per-registration,
/// unlike [`to_virtual_symbol`] (mirrors `codekb-graph`'s own
/// `to_virtual_call_site`).
fn to_virtual_call_site(
    call_site_offset: i64,
    local: CallSiteId,
) -> Result<CallSiteId, QueryError> {
    let virtual_id = call_site_offset
        .checked_add(i64::from(local.0))
        .ok_or_else(|| QueryError::Internal("call site id overflow".to_owned()))?;
    let virtual_id = u32::try_from(virtual_id)
        .map_err(|_| QueryError::Internal("call site id overflow".to_owned()))?;
    Ok(CallSiteId(virtual_id))
}

/// Translates a shard-local evidence id to a virtual id by adding a
/// registration's own `evidence_offset` -- genuinely per-registration, like
/// [`to_virtual_call_site`] (mirrors `codekb-graph`'s own
/// `to_virtual_evidence`).
fn to_virtual_evidence(evidence_offset: i64, local: EvidenceId) -> Result<EvidenceId, QueryError> {
    let local_id = i64::try_from(local.0)
        .map_err(|_| QueryError::Internal("evidence id overflow".to_owned()))?;
    let virtual_id = evidence_offset
        .checked_add(local_id)
        .ok_or_else(|| QueryError::Internal("evidence id overflow".to_owned()))?;
    let virtual_id = u64::try_from(virtual_id)
        .map_err(|_| QueryError::Internal("evidence id overflow".to_owned()))?;
    Ok(EvidenceId(virtual_id))
}

/// Translates a shard-local type id to a virtual id by adding a
/// registration's own `fact_type_offset` -- genuinely per-registration, like
/// [`to_virtual_call_site`].
fn to_virtual_type(fact_type_offset: i64, local: TypeId) -> Result<TypeId, QueryError> {
    let virtual_id = fact_type_offset
        .checked_add(i64::from(local.0))
        .ok_or_else(|| QueryError::Internal("type id overflow".to_owned()))?;
    let virtual_id = u32::try_from(virtual_id)
        .map_err(|_| QueryError::Internal("type id overflow".to_owned()))?;
    Ok(TypeId(virtual_id))
}

/// Translates a shard-local source span's file id to a virtual one by adding
/// a registration's own `fact_file_offset` -- genuinely per-registration,
/// like [`to_virtual_call_site`] (mirrors `codekb-graph`'s own
/// `to_virtual_span`).
fn to_virtual_span(span: SourceSpan, fact_file_offset: i64) -> Result<SourceSpan, QueryError> {
    let virtual_file = fact_file_offset
        .checked_add(i64::from(span.file.0))
        .ok_or_else(|| QueryError::Internal("fact file id overflow".to_owned()))?;
    let virtual_file = u32::try_from(virtual_file)
        .map_err(|_| QueryError::Internal("fact file id overflow".to_owned()))?;
    Ok(SourceSpan {
        file: FileId(virtual_file),
        ..span
    })
}

/// Resolves a shard-local symbol id to its norm id, via [`to_virtual_symbol`]
/// and `resolver` (mirrors `codekb-logic`'s own `resolve_norm`).
///
/// # Errors
///
/// Returns [`QueryError::Internal`] if the virtual id computed from
/// `symbol_offset` overflows, and [`QueryError::UnmappedSymbol`] if the
/// resulting virtual id has no norm-id mapping.
fn resolve_norm(
    resolver: &SymbolNormResolver,
    symbol_offset: i64,
    local: SymbolId,
) -> Result<u32, QueryError> {
    let virtual_id = to_virtual_symbol(symbol_offset, local)?;
    resolver
        .resolve(virtual_id)
        .ok_or(QueryError::UnmappedSymbol { symbol: virtual_id })
}

/// Translates a shard-local [`CallSiteFact`] to `registration`'s virtual-id
/// space: `id` (call-site family), `caller`/`declared_target` (symbol
/// family), `span`'s file (fact-file family), `receiver_type` (fact-type
/// family), and `evidence` (evidence family). `resolution` carries no id of
/// its own, so it is copied verbatim (mirrors `codekb-store`'s own private
/// `offset_call_site_fact`, duplicated here since that helper takes the
/// store's private `ShardEntry` rather than the public [`ShardRegistration`]
/// this crate reads).
///
/// # Errors
///
/// Returns [`QueryError::Internal`] if a virtual id computed from
/// `registration`'s offsets overflows.
fn offset_call_site_fact(
    local: &CallSiteFact,
    registration: &ShardRegistration,
) -> Result<CallSiteFact, QueryError> {
    let declared_target = local
        .declared_target
        .map(|id| to_virtual_symbol(registration.symbol_offset, id))
        .transpose()?;
    let receiver_type = local
        .receiver_type
        .map(|id| to_virtual_type(registration.fact_type_offset, id))
        .transpose()?;
    Ok(CallSiteFact {
        id: to_virtual_call_site(registration.call_site_offset, local.id)?,
        caller: to_virtual_symbol(registration.symbol_offset, local.caller)?,
        span: to_virtual_span(local.span, registration.fact_file_offset)?,
        declared_target,
        receiver_type,
        evidence: to_virtual_evidence(registration.evidence_offset, local.evidence)?,
        build_context: registration.build_context_id,
        ..local.clone()
    })
}

/// The three call-site-keyed structures [`QueryService::open`] builds in one
/// pass over `snapshot`'s call sites: the call-site-by-id index, and the
/// unresolved / empty-candidate side indexes (both keyed by caller norm id)
/// that [`QueryService::frontier_for_nodes`]/
/// [`QueryService::empty_candidates_for_nodes`] read from.
type CallSiteIndexes = (
    HashMap<CallSiteId, CallSiteFact>,
    HashMap<u32, Vec<CallSiteId>>,
    HashMap<u32, Vec<CallSiteId>>,
);

/// Scans `groups`' call sites once per DISTINCT physical shard (plan/codekb.md
/// item 43 Stage 6d, mirrors `codekb-graph`'s own `load_shard_group`):
/// whether a physical call site "has a base target" is a shard-local
/// physical fact ([`Store::shard_call_targets`] carries no build context and
/// is read once per shard), so it is decided once per physical call site and
/// reused for every one of its registrations. Each physical call site still
/// expands into one [`CallSiteFact`] per registration (own virtual
/// `id`/`caller`/`span`/`evidence`/`build_context` -- genuinely
/// per-registration data, unlike a relation), filed into the
/// unresolved/empty-candidate side indexes keyed by that registration's
/// caller norm id and this registration's own virtual call-site id.
/// `widened_sites` is virtual-id-keyed already: Part 3's merge-time widening
/// overlay materializes one row per registration at normalization time, so
/// it is not itself a per-shard read (see `codekb-graph`'s own
/// `WidenedBySite` doc comment). It gates BOTH side indexes below: a
/// `CandidateSet` site with a widened target is no longer an empty candidate
/// set, and (Stage FP-2) an `Unresolved` site with a widened
/// `function_pointer_binding` target is no longer part of the unresolved
/// frontier.
///
/// # Errors
///
/// Returns [`QueryError::Store`] on any store failure, [`QueryError::Internal`]
/// if a shard group has no registrations or a virtual id overflows, and
/// [`QueryError::UnmappedSymbol`] if a call site's caller has no norm-id
/// mapping.
fn scan_call_sites(
    store: &Store,
    groups: &[ShardGroup],
    resolver: &SymbolNormResolver,
    widened_sites: &HashSet<CallSiteId>,
) -> Result<CallSiteIndexes, QueryError> {
    let mut call_sites_by_id: HashMap<CallSiteId, CallSiteFact> = HashMap::new();
    let mut unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();
    let mut empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();

    for group in groups {
        let first = first_registration(group)?;
        let call_sites = store.shard_call_sites(group.shard_id, first.build_context_id)?;
        let call_targets = store.shard_call_targets(group.shard_id)?;
        let sites_with_targets: HashSet<CallSiteId> = call_targets
            .into_iter()
            .map(|target| target.call_site)
            .collect();

        for site in &call_sites {
            let caller_norm = resolve_norm(resolver, first.symbol_offset, site.caller)?;
            let has_local_target = sites_with_targets.contains(&site.id);

            for registration in &group.registrations {
                let virtual_id = to_virtual_call_site(registration.call_site_offset, site.id)?;
                match &site.resolution {
                    // Stage FP-2 (plan/codekb.md item 43): a base-Unresolved
                    // site that merge-time widening gave at least one
                    // `function_pointer_binding` candidate leaves the
                    // unresolved frontier -- it now carries the same
                    // epistemic status as a `CandidateSet(Incomplete)` site,
                    // mirroring the `CandidateSet` arm's own widened check
                    // below.
                    Resolution::Unresolved(_) if !widened_sites.contains(&virtual_id) => {
                        unresolved_by_caller_norm
                            .entry(caller_norm)
                            .or_default()
                            .push(virtual_id);
                    }
                    Resolution::CandidateSet(_)
                        if !has_local_target && !widened_sites.contains(&virtual_id) =>
                    {
                        empty_candidates_by_caller_norm
                            .entry(caller_norm)
                            .or_default()
                            .push(virtual_id);
                    }
                    Resolution::Unresolved(_) | Resolution::CandidateSet(_) | Resolution::Exact => {
                    }
                }
                let virtual_site = offset_call_site_fact(site, registration)?;
                call_sites_by_id.insert(virtual_id, virtual_site);
            }
        }
    }

    Ok((
        call_sites_by_id,
        unresolved_by_caller_norm,
        empty_candidates_by_caller_norm,
    ))
}

/// Computes [`Coverage`] for `snapshot` the same way `codekb status
/// --semantic` does: a build context counts as indexed when at least one
/// extractor run against it succeeded, and as failed when it has runs and
/// none succeeded. `excluded_target_kinds` is read back verbatim from
/// [`Store::excluded_target_kinds`] -- whatever `codekb update` recorded
/// there for this snapshot (`plan/codekb.md` item 29) -- already sorted by
/// kind name.
fn compute_coverage(store: &Store, snapshot: SnapshotId) -> Result<Coverage, QueryError> {
    let contexts = store.build_contexts(snapshot)?;
    let mut indexed = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for run in store.extractor_runs(snapshot)? {
        if let Some(context) = run.build_context {
            match run.status {
                ExtractorRunStatus::Succeeded => {
                    indexed.insert(context);
                }
                ExtractorRunStatus::Failed | ExtractorRunStatus::TimedOut => {
                    failed.insert(context);
                }
            }
        }
    }
    let failed_only = failed.difference(&indexed).count();
    let excluded_target_kinds = store
        .excluded_target_kinds(snapshot)?
        .into_iter()
        .map(|(kind, count)| ExcludedTargetKind { kind, count })
        .collect();
    Ok(Coverage {
        requested_contexts: contexts.len(),
        indexed_contexts: indexed.len(),
        failed_contexts: failed_only,
        excluded_target_kinds,
    })
}
