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

use codekb_graph::CallGraph;
use codekb_logic::LogicInputs;
use codekb_schema::EdgeModality;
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
    /// C.8). Always `None` for a `Must` step: an exact call has no
    /// ambiguity to explain.
    pub reason: Option<String>,
    /// Candidate-set completeness of the justifying call site
    /// (`snake_case`), when it is a `May` edge with a direct candidate
    /// set. `None` for a `Must` step or an override-mediated step (whose
    /// justifying call edge may itself be `Must`).
    pub candidate_completeness: Option<String>,
    /// Build context of the justifying call site.
    pub build_context: Option<u32>,
}

impl QueryService<'_> {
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
    /// witness-chain step has no supporting call-target or override
    /// evidence (would indicate a mismatch between `codekb-logic`'s
    /// derivation and this snapshot's facts, never a normal runtime
    /// condition).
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

    /// Renders one witness-chain step, locating the base call fact that
    /// justifies the `from -> to` reverse-dependency edge (see
    /// [`QueryService::explain_impact`]'s docs for the direct-vs-override
    /// distinction).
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

        // Direct case: `to` calls `from` itself, with the same modality the
        // chain step carries.
        let direct = to_callees
            .iter()
            .find(|edge| edge.target == from_norm && edge.modality == modality)
            .copied();

        let (source, reason, candidate_completeness, build_context) = if let Some(edge) = direct {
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
            (
                source,
                reason,
                candidate_completeness,
                Some(edge.build_context.0),
            )
        } else if modality == EdgeModality::May {
            // Override-mediated case: `from` is a base method with no
            // direct edge from `to`; find a method overriding `from` that
            // `to` does call, and use that call's evidence instead.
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

            match mediating {
                Some(edge) => {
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
                    (
                        source,
                        Some("overrides".to_owned()),
                        candidate_completeness,
                        Some(edge.build_context.0),
                    )
                }
                None => {
                    return Err(QueryError::Internal(format!(
                        "no supporting call-target or override evidence found for \
                         derivation step {from_norm}->{to_norm}"
                    )));
                }
            }
        } else {
            return Err(QueryError::Internal(format!(
                "no supporting call-target evidence found for derivation step \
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
}
