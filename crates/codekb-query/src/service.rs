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
    BuildContextId, CallSiteFact, CallSiteId, CandidateCompleteness, FileId, RelationKind,
    Resolution, SnapshotId, SourceSpan, SymbolId, Visibility,
};
use codekb_store::{ExtractorRunStatus, NormSymbol, Store};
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
    /// Every session symbol's norm id, indexed by its virtual [`SymbolId`]
    /// (dense, `0..session_placements.len()` -- see
    /// [`QueryService::session_placement`]'s doc comment for the verified
    /// precondition this relies on). A plain `Vec<u32>` rather than a
    /// `HashMap<SymbolId, u32>` cuts this from ~24 bytes/entry to 4.
    pub(crate) symbol_to_norm: Vec<u32>,
    pub(crate) norm_to_sessions: HashMap<u32, Vec<SymbolId>>,
    /// Every session symbol's placement, indexed by its virtual
    /// [`SymbolId`] the same way [`QueryService::symbol_to_norm`] is (see
    /// [`QueryService::session_placement`]). Replaces a
    /// `HashMap<SymbolId, SymbolFact>` that held one full [`SymbolFact`]
    /// (name strings, stable key, ...) per session symbol: an exhaustive
    /// audit of every reader of a session symbol in this workspace (this
    /// module's own [`QueryService::symbol_ref`],
    /// [`crate::get_symbol`], and [`crate::explain`]'s
    /// `use_edge_evidence`, plus `codekb-bench` and `codekb-context`) found
    /// only `build_context`/`visibility`/`definition` ever read --
    /// `display_name`/`qualified_name`/the stable key never are, since
    /// every name-bearing query surface gets names from the much smaller
    /// `norm_symbols` table instead. [`SessionPlacement`] projects exactly
    /// those three (all `Copy`, ~32 bytes) instead of a full `SymbolFact`.
    pub(crate) session_placements: Vec<SessionPlacement>,
    pub(crate) call_sites_by_id: HashMap<CallSiteId, CallSiteFact>,
    unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
    empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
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
/// crate (see `QueryService::session_placements`'s doc comment for the
/// audit that justifies dropping the rest).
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
    /// # Errors
    ///
    /// Returns [`QueryError::Store`] on any store failure,
    /// [`QueryError::UnmappedSymbol`] if a relation or call site references
    /// a session symbol with no norm-id mapping -- `codekb-validate`
    /// guarantees a validated snapshot has none, so this indicates
    /// normalization has not (yet, or successfully) run for `snapshot` --
    /// and [`QueryError::Internal`] if `snapshot`'s session-symbol virtual
    /// ids are not exactly dense (`0..count`, no gaps or duplicates): every
    /// real snapshot satisfies this (`snapshot_shards` offsets are running
    /// sums, and a zero-count shard never advances one), but this crate
    /// indexes session symbols by virtual id as a plain `Vec` rather than a
    /// `HashMap` (see `QueryService::session_placements`), so a corrupt or
    /// unexpected snapshot must be rejected here rather than silently
    /// misindexed.
    pub fn open(store: Arc<Store>, snapshot: SnapshotId) -> Result<Self, QueryError> {
        let norm_symbols = store.norm_symbols(snapshot)?;
        let mut norm_by_id = HashMap::with_capacity(norm_symbols.len());
        for (index, norm) in norm_symbols.iter().enumerate() {
            norm_by_id.insert(norm.id, index);
        }

        let session_placements = dense_session_placements(&store, snapshot)?;

        let symbol_norm_pairs = store.all_norm_symbol_map(snapshot)?;
        let (symbol_to_norm, norm_to_sessions) =
            dense_symbol_to_norm(symbol_norm_pairs, session_placements.len())?;
        let norm_of =
            |symbol: SymbolId| -> Result<u32, QueryError> { norm_of_in(&symbol_to_norm, symbol) };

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
            scan_call_sites(&store, snapshot, &widened_sites, norm_of)?;

        let fact_files: HashMap<FileId, String> = store
            .fact_files(snapshot)?
            .into_iter()
            .map(|file| (file.id, file.relative_path))
            .collect();

        let mut references_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
        let mut implements_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
        let mut overriders_by_object: HashMap<u32, BTreeSet<u32>> = HashMap::new();
        let mut overridden_by_subject: HashMap<u32, BTreeSet<u32>> = HashMap::new();
        for relation in store.all_relations(snapshot)? {
            match relation.kind {
                RelationKind::References | RelationKind::Constructs => {
                    let subject = norm_of(relation.subject)?;
                    let object = norm_of(relation.object)?;
                    references_by_object
                        .entry(object)
                        .or_default()
                        .insert(subject);
                }
                RelationKind::Implements => {
                    let subject = norm_of(relation.subject)?;
                    let object = norm_of(relation.object)?;
                    implements_by_object
                        .entry(object)
                        .or_default()
                        .insert(subject);
                }
                RelationKind::Overrides => {
                    let subject = norm_of(relation.subject)?;
                    let object = norm_of(relation.object)?;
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

        let coverage = compute_coverage(&store, snapshot)?;

        Ok(Self {
            store,
            snapshot,
            coverage,
            norm_symbols,
            norm_by_id,
            symbol_to_norm,
            norm_to_sessions,
            session_placements,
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

    /// Looks up `symbol`'s [`SessionPlacement`] by its virtual id.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnmappedSymbol`] if `symbol`'s virtual id is
    /// out of range for this snapshot's dense session-symbol id space
    /// established by [`QueryService::open`].
    pub(crate) fn session_placement(
        &self,
        symbol: SymbolId,
    ) -> Result<&SessionPlacement, QueryError> {
        let index = usize::try_from(symbol.0).map_err(|_| QueryError::UnmappedSymbol { symbol })?;
        self.session_placements
            .get(index)
            .ok_or(QueryError::UnmappedSymbol { symbol })
    }

    /// Looks up `symbol`'s norm id.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnmappedSymbol`] if `symbol`'s virtual id is
    /// out of range for this snapshot's dense session-symbol id space.
    pub(crate) fn norm_of(&self, symbol: SymbolId) -> Result<u32, QueryError> {
        norm_of_in(&self.symbol_to_norm, symbol)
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

/// Reads `snapshot`'s [`codekb_store::SessionPlacement`]s and verifies/
/// projects them via [`verify_dense_session_placements`].
///
/// # Errors
///
/// Returns [`QueryError::Store`] on any store failure; see
/// [`verify_dense_session_placements`] for the rest.
fn dense_session_placements(
    store: &Store,
    snapshot: SnapshotId,
) -> Result<Vec<SessionPlacement>, QueryError> {
    verify_dense_session_placements(store.session_placements(snapshot)?)
}

/// Verifies that `raw` (ordered by virtual id, exactly as
/// [`codekb_store::Store::session_placements`] returns it) satisfies the
/// precondition that makes indexing session symbols by a plain `Vec` sound:
/// virtual ids are dense (`0..raw.len()`, no gaps or duplicates) -- true for
/// every real snapshot (`snapshot_shards` offsets are running sums that a
/// zero-count shard never advances), but checked here rather than assumed,
/// since a bare `Vec` would otherwise silently misindex a corrupt or
/// unexpected snapshot instead of failing loudly. Split out from
/// [`dense_session_placements`] (which only adds the store read) so this
/// precondition check has a unit test that needs no real database.
///
/// # Errors
///
/// Returns [`QueryError::Internal`] if a placement's id is out of order with
/// respect to its position (which catches an out-of-range, duplicated, or
/// missing id in one check: any of the three breaks the expected
/// `0, 1, 2, ...` sequence).
pub(crate) fn verify_dense_session_placements(
    raw: Vec<codekb_store::SessionPlacement>,
) -> Result<Vec<SessionPlacement>, QueryError> {
    let mut placements = Vec::with_capacity(raw.len());
    for placement in raw {
        let expected = u32::try_from(placements.len()).map_err(|_| {
            QueryError::Internal(
                "snapshot has more session symbols than fit a u32 virtual id space".to_owned(),
            )
        })?;
        if placement.id.0 != expected {
            return Err(QueryError::Internal(format!(
                "session symbol virtual ids are not dense: expected id {expected} at position \
                 {}, found {:?}",
                placements.len(),
                placement.id
            )));
        }
        placements.push(SessionPlacement {
            build_context: placement.build_context,
            visibility: placement.visibility,
            definition: placement.definition,
        });
    }
    Ok(placements)
}

/// [`dense_symbol_to_norm`]'s return value: the dense `symbol_to_norm` table
/// plus the norm-id-to-session-symbols map every relation/call-site lookup
/// needs.
type DenseSymbolToNorm = (Vec<u32>, HashMap<u32, Vec<SymbolId>>);

/// Projects `symbol_norm_pairs` (raw `(SymbolId, norm_id)` pairs from
/// [`codekb_store::Store::all_norm_symbol_map`]) into a `Vec<u32>` indexed by
/// virtual [`SymbolId`] (`session_symbol_count` long -- the same dense id
/// space [`dense_session_placements`] verified), plus the norm-id-to-session-
/// symbols map every relation/call-site lookup needs.
///
/// # Errors
///
/// Returns [`QueryError::UnmappedSymbol`] if a pair's symbol id is out of
/// `session_symbol_count`'s range, and [`QueryError::Internal`] if two pairs
/// name the same symbol, or if some symbol in range never receives a
/// mapping -- `codekb-validate`'s `norm_map_complete` rule guarantees a
/// validated snapshot has neither, so either indicates `snapshot` was
/// queried before normalization ran to completion.
pub(crate) fn dense_symbol_to_norm(
    symbol_norm_pairs: Vec<(SymbolId, u32)>,
    session_symbol_count: usize,
) -> Result<DenseSymbolToNorm, QueryError> {
    let mut slots: Vec<Option<u32>> = vec![None; session_symbol_count];
    let mut norm_to_sessions: HashMap<u32, Vec<SymbolId>> = HashMap::new();
    for (symbol, norm_id) in symbol_norm_pairs {
        let index = usize::try_from(symbol.0).map_err(|_| QueryError::UnmappedSymbol { symbol })?;
        let slot = slots
            .get_mut(index)
            .ok_or(QueryError::UnmappedSymbol { symbol })?;
        if slot.replace(norm_id).is_some() {
            return Err(QueryError::Internal(format!(
                "duplicate norm-id mapping for symbol {symbol:?}"
            )));
        }
        // `all_norm_symbol_map` orders by `symbol_id`, so each group is
        // already built in ascending order.
        norm_to_sessions.entry(norm_id).or_default().push(symbol);
    }
    let symbol_to_norm = slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.ok_or_else(|| {
                QueryError::Internal(format!(
                    "session symbol at virtual id {index} has no norm-id mapping"
                ))
            })
        })
        .collect::<Result<Vec<u32>, QueryError>>()?;
    Ok((symbol_to_norm, norm_to_sessions))
}

/// Looks up `symbol`'s norm id in a dense `symbol_to_norm` table (see
/// [`dense_symbol_to_norm`]): shared by [`QueryService::open`]'s own
/// `norm_of` closure (built before `Self` exists) and
/// [`QueryService::norm_of`].
///
/// # Errors
///
/// Returns [`QueryError::UnmappedSymbol`] if `symbol`'s virtual id is out of
/// `symbol_to_norm`'s range.
fn norm_of_in(symbol_to_norm: &[u32], symbol: SymbolId) -> Result<u32, QueryError> {
    let index = usize::try_from(symbol.0).map_err(|_| QueryError::UnmappedSymbol { symbol })?;
    symbol_to_norm
        .get(index)
        .copied()
        .ok_or(QueryError::UnmappedSymbol { symbol })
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

/// Scans `snapshot`'s call sites once, building [`CallSiteIndexes`]:
/// resolution `Unresolved` sites go to the unresolved index, and
/// `CandidateSet` sites with no matching `call_target` row *and* no
/// `widened_call_targets` row (a legitimate empty candidate set,
/// docs/semantic-model.md section 3.1 -- a call site the merge-time
/// widening overlay backfilled with a cross-context target is, by
/// construction, no longer empty, exactly like
/// [`codekb_graph::load_call_graph`] resolves it) go to the empty-candidate
/// index. `widened_sites` is the set of call sites with at least one
/// `widened_call_targets` row. `norm_of` resolves a call site's caller
/// [`SymbolId`] to its norm id.
///
/// # Errors
///
/// Returns [`QueryError::Store`] on any store failure, and propagates
/// `norm_of`'s error if a call site's caller has no norm-id mapping.
fn scan_call_sites(
    store: &Store,
    snapshot: SnapshotId,
    widened_sites: &HashSet<CallSiteId>,
    norm_of: impl Fn(SymbolId) -> Result<u32, QueryError>,
) -> Result<CallSiteIndexes, QueryError> {
    let sites_with_targets: HashSet<CallSiteId> = store
        .all_call_targets(snapshot)?
        .into_iter()
        .map(|target| target.call_site)
        .collect();

    let mut call_sites_by_id: HashMap<CallSiteId, CallSiteFact> = HashMap::new();
    let mut unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();
    let mut empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();
    for site in store.all_call_sites(snapshot)? {
        match &site.resolution {
            Resolution::Unresolved(_) => {
                let caller_norm = norm_of(site.caller)?;
                unresolved_by_caller_norm
                    .entry(caller_norm)
                    .or_default()
                    .push(site.id);
            }
            Resolution::CandidateSet(_)
                if !sites_with_targets.contains(&site.id) && !widened_sites.contains(&site.id) =>
            {
                let caller_norm = norm_of(site.caller)?;
                empty_candidates_by_caller_norm
                    .entry(caller_norm)
                    .or_default()
                    .push(site.id);
            }
            Resolution::CandidateSet(_) | Resolution::Exact => {}
        }
        call_sites_by_id.insert(site.id, site);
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
