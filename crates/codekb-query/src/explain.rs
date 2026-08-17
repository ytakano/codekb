//! [`Derivation`]/[`DerivationStep`]: the Phase 9 explanation engine's
//! output shape (plan/codekb.md "Phase 9: Explanation and Provenance
//! Engine", matching the plan's example response verbatim in structure).
//!
//! Unlike the rest of this crate's rendered types, several fields here are
//! plain `String`s rather than the corresponding `codekb-schema` enum: the
//! plan's example response spells `relation`, `modality`, and `reason` as
//! bare JSON strings matching specific documented vocabularies (the two
//! Ascent relation names, `"must"`/`"may"`, a dispatch-kind tag), not the
//! wire encoding of any one Rust enum, so this module reproduces that
//! vocabulary directly instead of routing through a schema type whose
//! `Serialize` impl happens to agree with it today.

use std::collections::HashMap;

use codekb_graph::{CallEdge, CallGraph};
use codekb_logic::LogicInputs;
use codekb_schema::{BuildContextId, EdgeModality, RelationKind, SourceSpan, SymbolId};
use serde::Serialize;

use crate::error::QueryError;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::{SymbolRef, candidate_completeness_text, dispatch_kind_text};

/// Maximum number of [`DerivationStep`]s [`crate::QueryService::explain_impact`]
/// renders (OBJECTIVE C.8: "cap steps at 256 with a diagnostic").
///
/// A witness chain can never exceed the call graph's node count (each node
/// appears at most once, per [`codekb_logic::witness_chain`]'s BFS
/// construction), so this is a defense-in-depth bound for pathologically
/// large snapshots, not a bound expected to trigger in ordinary use.
pub const MAX_DERIVATION_STEPS: usize = 256;

/// `(source, reason, candidate_completeness, build_context)` -- the four
/// fields of a [`DerivationStep`] that differ between the direct-call,
/// override-mediated, and use-mediated cases
/// [`QueryService::render_derivation_step`] chooses between; the other three
/// fields (`relation`, `from`, `to`) are the same across all three.
type StepFields = (Option<String>, Option<String>, Option<String>, Option<u32>);

/// One derived change-impact result, explained (plan Phase 9 example
/// response).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Derivation {
    /// `"definitely_affected"` or `"possibly_affected"`.
    pub relation: String,
    /// The changed root symbol.
    pub root: SymbolRef,
    /// The affected symbol being explained.
    pub result: SymbolRef,
    /// `"must"` or `"may"`, folded over every step (matches the pair's
    /// `relation`: `definitely_affected` pairs always fold to `"must"`,
    /// `possibly_affected` pairs to `"may"`).
    pub modality: String,
    /// The witness chain from `root` to `result`, in order. Empty for the
    /// trivial reflexive `(root, root)` pair, which needs no steps to
    /// justify.
    pub steps: Vec<DerivationStep>,
}

/// One step of a [`Derivation`]'s witness chain: a single reverse-dependency
/// edge (docs/semantic-model.md section 3.4) from `from` to `to`, and the
/// base fact that justifies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DerivationStep {
    /// `"exact_reverse_dependency"` (the edge is `Must`) or
    /// `"possible_reverse_dependency"` (the edge is `May`, whether direct
    /// or override-mediated).
    pub relation: String,
    /// The step's source node (closer to the derivation's root).
    pub from: SymbolRef,
    /// The step's destination node (closer to the derivation's result).
    pub to: SymbolRef,
    /// `"file:line"` of the call site justifying this step, when one was
    /// found.
    pub source: Option<String>,
    /// For a `May` step: the dispatch kind of the justifying call site
    /// (`snake_case`, for example `"cxx_virtual"`), or the literal
    /// `"overrides"` when this step has no direct call edge from `to` to
    /// `from` and is instead mediated by an `overrides` relation (`to`
    /// calls a method that overrides `from`) -- this is how an
    /// override-mediated step "says so via relation kind" (OBJECTIVE
    /// C.8). `None` for a `Must` step backed by a direct exact call: an
    /// exact call has no ambiguity to explain. `Some("references")` or
    /// `Some("constructs")` for a `Must` step backed instead by a resolved
    /// use (plan/codekb.md item 32: `to` references or constructs `from`,
    /// with no call edge between them at all), naming whichever relation
    /// kind actually justifies the step -- `"constructs"` when both exist
    /// for the same pair, since it is the more specific fact.
    pub reason: Option<String>,
    /// Candidate-set completeness of the justifying call site
    /// (`snake_case`), when it is a `May` edge with a direct candidate
    /// set. `None` for a `Must` step or an override-mediated step (whose
    /// justifying call edge may itself be `Must`).
    pub candidate_completeness: Option<String>,
    /// Build context of the justifying call site.
    pub build_context: Option<u32>,
}

impl QueryService {
    /// Explains why `affected` is (definitely or possibly) affected by a
    /// change to `root` (plan/codekb.md "Phase 9: Explanation and
    /// Provenance Engine").
    ///
    /// Reconstructs [`codekb_logic::witness_chain`]'s predecessor chain
    /// from `root` to `affected` and, for each step, locates the base call
    /// fact that justifies it: a direct call edge when `to` calls `from`
    /// directly, or -- when the step exists only because `to` calls a
    /// method that overrides `from` -- the call edge to that overriding
    /// method, with [`DerivationStep::reason`] set to `"overrides"` to say
    /// so.
    ///
    /// Bounded to at most [`MAX_DERIVATION_STEPS`] steps; if the full chain
    /// is longer, [`Response::truncated`] is set and
    /// [`Response::diagnostics`] records how many steps were omitted
    /// (OBJECTIVE C.8).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownNormId`] if `root` or `affected` does
    /// not exist in this snapshot, [`QueryError::NotDerivable`] if
    /// `(root, affected)` is not a pair [`codekb_logic::change_impact`]
    /// derives for `root` -- the plan's "explicit explanation limitation"
    /// rather than a best-effort guess -- and [`QueryError::Internal`] if a
    /// witness-chain step has no supporting call-target, override, or use
    /// (`references`/`constructs`, plan/codekb.md item 32) evidence (would
    /// indicate a mismatch between `codekb-logic`'s derivation and this
    /// snapshot's facts, never a normal runtime condition).
    pub fn explain_impact(
        &self,
        root: u32,
        affected: u32,
    ) -> Result<Response<Derivation>, QueryError> {
        self.ensure_norm_id(root)?;
        self.ensure_norm_id(affected)?;
        let inputs = self.logic_inputs()?;
        let result = codekb_logic::change_impact(inputs, &[root]);

        let (relation, modality) = if result.definitely.contains(&(root, affected)) {
            ("definitely_affected", "must")
        } else if result.possibly.contains(&(root, affected)) {
            ("possibly_affected", "may")
        } else {
            return Err(QueryError::NotDerivable { root, affected });
        };

        let chain = codekb_logic::witness_chain(inputs, root, affected);
        let mut diagnostics = Vec::new();
        let truncated = chain.len() > MAX_DERIVATION_STEPS;
        if truncated {
            diagnostics.push(format!(
                "witness chain has {} steps; showing only the first {MAX_DERIVATION_STEPS} \
                 (plan/codekb.md Phase 9 bounded-size requirement)",
                chain.len()
            ));
        }

        let graph = self.graph()?;
        let mut steps = Vec::with_capacity(chain.len().min(MAX_DERIVATION_STEPS));
        for &(from_norm, to_norm, step_modality) in chain.iter().take(MAX_DERIVATION_STEPS) {
            steps.push(self.render_derivation_step(
                graph,
                inputs,
                from_norm,
                to_norm,
                step_modality,
            )?);
        }

        let derivation = Derivation {
            relation: relation.to_owned(),
            root: self.symbol_ref(root)?,
            result: self.symbol_ref(affected)?,
            modality: modality.to_owned(),
            steps,
        };
        Ok(self.wrap(derivation, Vec::new(), truncated, diagnostics))
    }

    /// Renders one witness-chain step, locating the base fact that
    /// justifies the `from -> to` reverse-dependency edge (see
    /// [`QueryService::explain_impact`]'s docs for the
    /// direct-call-vs-override-vs-use distinction).
    fn render_derivation_step(
        &self,
        graph: &CallGraph,
        inputs: &LogicInputs,
        from_norm: u32,
        to_norm: u32,
        modality: EdgeModality,
    ) -> Result<DerivationStep, QueryError> {
        let relation = match modality {
            EdgeModality::Must => "exact_reverse_dependency",
            EdgeModality::May => "possible_reverse_dependency",
        };

        let to_callees = codekb_graph::callees_of(graph, to_norm, true);

        let (source, reason, candidate_completeness, build_context) =
            if let Some(fields) = self.direct_call_step(&to_callees, from_norm, modality)? {
                fields
            } else if modality == EdgeModality::May {
                self.override_mediated_step(&to_callees, inputs, from_norm)?
                    .ok_or_else(|| {
                        QueryError::Internal(format!(
                            "no supporting call-target or override evidence found for \
                             derivation step {from_norm}->{to_norm}"
                        ))
                    })?
            } else if let Some((reason_text, use_build_context, span)) =
                self.use_edge_evidence(to_norm, from_norm)?
            {
                // Use-mediated case (plan/codekb.md item 32): `to` references
                // or constructs `from` directly, with no call edge between
                // them at all -- a struct or trait has no incoming call
                // edges, so this is the only way such a step can ever be
                // explained.
                let source = Some(format!("{}:{}", self.file_path(span.file), span.start_line));
                (source, Some(reason_text), None, Some(use_build_context.0))
            } else {
                return Err(QueryError::Internal(format!(
                    "no supporting call-target or use evidence found for derivation step \
                     {from_norm}->{to_norm}"
                )));
            };

        Ok(DerivationStep {
            relation: relation.to_owned(),
            from: self.symbol_ref(from_norm)?,
            to: self.symbol_ref(to_norm)?,
            source,
            reason,
            candidate_completeness,
            build_context,
        })
    }

    /// Direct case: `to` calls `from` itself, with the same `modality` the
    /// chain step carries. `Ok(None)` when no such edge exists (the caller
    /// then tries the override-mediated or use-mediated case).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if the matching edge's call site has
    /// no entry in this snapshot's call-site index (would indicate a bug in
    /// this crate, never a normal runtime condition).
    fn direct_call_step(
        &self,
        to_callees: &[&CallEdge],
        from_norm: u32,
        modality: EdgeModality,
    ) -> Result<Option<StepFields>, QueryError> {
        let Some(edge) = to_callees
            .iter()
            .find(|edge| edge.target == from_norm && edge.modality == modality)
            .copied()
        else {
            return Ok(None);
        };
        let call_site = self
            .call_sites_by_id
            .get(&edge.call_site)
            .ok_or_else(|| QueryError::missing_call_site(edge.call_site))?;
        let source = Some(format!(
            "{}:{}",
            self.file_path(call_site.span.file),
            call_site.span.start_line
        ));
        let (reason, candidate_completeness) = match modality {
            EdgeModality::Must => (None, None),
            EdgeModality::May => (
                Some(dispatch_kind_text(call_site.dispatch)),
                edge.completeness.map(candidate_completeness_text),
            ),
        };
        Ok(Some((
            source,
            reason,
            candidate_completeness,
            Some(edge.build_context.0),
        )))
    }

    /// Override-mediated case: `from` is a base method with no direct edge
    /// from `to`; finds a method overriding `from` that `to` does call, and
    /// uses that call's evidence instead. `Ok(None)` when no override
    /// mediates (the caller then reports [`QueryError::Internal`]).
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Internal`] if the mediating edge's call site
    /// has no entry in this snapshot's call-site index.
    fn override_mediated_step(
        &self,
        to_callees: &[&CallEdge],
        inputs: &LogicInputs,
        from_norm: u32,
    ) -> Result<Option<StepFields>, QueryError> {
        let mut overriding_candidates: Vec<u32> = inputs
            .overrides
            .iter()
            .filter(|&&(_, base)| base == from_norm)
            .map(|&(overriding, _)| overriding)
            .collect();
        overriding_candidates.sort_unstable();
        overriding_candidates.dedup();

        let mediating = overriding_candidates.into_iter().find_map(|overriding| {
            to_callees
                .iter()
                .find(|edge| edge.target == overriding)
                .copied()
        });

        let Some(edge) = mediating else {
            return Ok(None);
        };
        let call_site = self
            .call_sites_by_id
            .get(&edge.call_site)
            .ok_or_else(|| QueryError::missing_call_site(edge.call_site))?;
        let source = Some(format!(
            "{}:{}",
            self.file_path(call_site.span.file),
            call_site.span.start_line
        ));
        let candidate_completeness = edge.completeness.map(candidate_completeness_text);
        Ok(Some((
            source,
            Some("overrides".to_owned()),
            candidate_completeness,
            Some(edge.build_context.0),
        )))
    }

    /// Looks up the `references`/`constructs` relation backing a
    /// use-mediated derivation step from `target_norm` (the used/changed
    /// symbol) to `user_norm` (the using symbol) (plan/codekb.md item 32) --
    /// the same direction [`LogicInputs::uses`] stores (`(user, used)`,
    /// docs/semantic-model.md 5.1/5.3).
    ///
    /// A relation is always stored local to one shard/build context (see
    /// `codekb-store`'s "Fact IDs are shard-local" docs), so a `(user, used)`
    /// pair drawn from two *different* build contexts can never have one:
    /// this indexes the target norm id's session symbols by build context and
    /// probes only the one target session symbol that shares each user
    /// session symbol's context. That keeps the work linear in the number of
    /// session symbols rather than quadratic -- which matters at real scale,
    /// where a header-declared C++ symbol can appear in thousands of build
    /// contexts (Autoware indexes 2,592), turning the naive all-pairs probe
    /// into millions of store round trips that the shard check would only
    /// reject after the fact.
    ///
    /// Prefers `constructs` over `references` when a pair has both (the more
    /// specific fact), and skips a matching relation whose evidence carries
    /// no source span rather than reporting one that would render as `None`
    /// (evidence is mandatory in this codebase, so a missing span here means
    /// "keep looking", not "found, but blank").
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::Store`] on any store failure.
    fn use_edge_evidence(
        &self,
        user_norm: u32,
        target_norm: u32,
    ) -> Result<Option<(String, BuildContextId, SourceSpan)>, QueryError> {
        let user_symbols = self.session_ids_for_norm(user_norm)?;
        if user_symbols.is_empty() {
            return Ok(None);
        }
        let target_symbols = self.session_ids_for_norm(target_norm)?;
        if target_symbols.is_empty() {
            return Ok(None);
        }

        let mut target_by_context: HashMap<BuildContextId, SymbolId> = HashMap::new();
        for &target_symbol in &target_symbols {
            if let Ok(placement) = self.session_placement(target_symbol) {
                target_by_context
                    .entry(placement.build_context)
                    .or_insert(target_symbol);
            }
        }

        let mut best: Option<(String, BuildContextId, SourceSpan)> = None;
        for &user_symbol in &user_symbols {
            let Ok(user_placement) = self.session_placement(user_symbol) else {
                continue;
            };
            let Some(&target_symbol) = target_by_context.get(&user_placement.build_context) else {
                continue;
            };
            for (kind, build_context, span) in
                self.store
                    .relations_between(self.snapshot, user_symbol, target_symbol)?
            {
                let Some(span) = span else { continue };
                match kind {
                    RelationKind::Constructs => {
                        return Ok(Some(("constructs".to_owned(), build_context, span)));
                    }
                    RelationKind::References if best.is_none() => {
                        best = Some(("references".to_owned(), build_context, span));
                    }
                    _ => {}
                }
            }
        }
        Ok(best)
    }
}
