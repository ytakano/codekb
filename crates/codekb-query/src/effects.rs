//! [`EffectReport`]: rendered [`codekb_logic::effect_reachability`] results,
//! plus [`QueryService::explain_effect`]'s effect-witness explanation
//! (plan/codekb.md Phase 13b: derived transitive effect reachability,
//! surfaced through the query/CLI/MCP layer with witnesses).

use codekb_graph::CallGraph;
use codekb_logic::EffectKind;
use codekb_schema::EdgeModality;
use serde::Serialize;

use crate::error::QueryError;
use crate::explain::{Derivation, DerivationStep, MAX_DERIVATION_STEPS};
use crate::limits::QueryLimits;
use crate::response::Response;
use crate::service::QueryService;
use crate::symbol::{SymbolRef, candidate_completeness_text, dispatch_kind_text};

/// Rendered, capped [`codekb_logic::EffectResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectReport {
    /// The effect name queried (`snake_case`, e.g. `"panics"`).
    pub effect: String,
    /// Symbols with a direct (base-fact) instance of this effect.
    pub direct: Vec<SymbolRef>,
    /// Symbols that definitely have this effect: `direct` itself, plus
    /// every symbol reaching a direct source via an all-`Must` call chain.
    pub definitely: Vec<SymbolRef>,
    /// Symbols that only possibly have this effect: reachable from a
    /// direct source only via a chain crossing at least one `May` call
    /// edge.
    pub possibly: Vec<SymbolRef>,
}

/// Parses `effect` as one of [`EffectKind::as_str`]'s eight documented
/// `snake_case` names.
///
/// # Errors
///
/// Returns [`QueryError::UnknownEffect`], listing every valid name, if
/// `effect` does not match one of them.
fn parse_effect(effect: &str) -> Result<EffectKind, QueryError> {
    EffectKind::parse(effect).ok_or_else(|| QueryError::UnknownEffect {
        name: effect.to_owned(),
        valid: EffectKind::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    })
}

impl QueryService<'_> {
    /// Parses `effect`, runs [`codekb_logic::effect_reachability`], and
    /// renders the result.
    ///
    /// Each of `direct`/`definitely`/`possibly` is capped independently at
    /// `limits.max_results`; [`Response::truncated`] is set if any of them
    /// is cut.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownEffect`] if `effect` does not name one
    /// of the eight documented effect kinds, and [`QueryError::Logic`] if
    /// extracting the snapshot's Ascent logic inputs fails.
    pub fn effects(
        &self,
        effect: &str,
        limits: &QueryLimits,
    ) -> Result<Response<EffectReport>, QueryError> {
        let kind = parse_effect(effect)?;
        let inputs = self.logic_inputs()?;
        let result = codekb_logic::effect_reachability(inputs, kind);

        let (direct_ids, direct_truncated) = Self::cap(result.direct, limits);
        let (definitely_ids, definitely_truncated) = Self::cap(result.definitely, limits);
        let (possibly_ids, possibly_truncated) = Self::cap(result.possibly, limits);

        let direct = direct_ids
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;
        let definitely = definitely_ids
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;
        let possibly = possibly_ids
            .into_iter()
            .map(|id| self.symbol_ref(id))
            .collect::<Result<Vec<_>, _>>()?;

        let truncated = direct_truncated || definitely_truncated || possibly_truncated;
        Ok(self.wrap(
            EffectReport {
                effect: kind.as_str().to_owned(),
                direct,
                definitely,
                possibly,
            },
            Vec::new(),
            truncated,
            Vec::new(),
        ))
    }

    /// Explains why `symbol` (definitely or possibly) has `effect`
    /// (plan/codekb.md Phase 13b, extending Phase 9's explanation engine to
    /// derived effects).
    ///
    /// Reconstructs [`codekb_logic::effect_witness`]'s chain from a direct
    /// source of `effect` down to `symbol`, and renders each step the same
    /// way [`QueryService::explain_impact`] does (locating the real call
    /// edge and its evidence) -- except every step's `relation` is the
    /// fixed string `"effect_reachability"` rather than
    /// `explain_impact`'s exact/possible reverse-dependency split, since an
    /// effect witness never has an override-mediated step to distinguish.
    /// [`Response::diagnostics`] additionally names the direct effect
    /// source the chain terminates at.
    ///
    /// Bounded to at most [`MAX_DERIVATION_STEPS`] steps, exactly like
    /// [`QueryService::explain_impact`].
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::UnknownEffect`] if `effect` does not name one
    /// of the eight documented effect kinds, [`QueryError::UnknownNormId`]
    /// if `symbol` does not exist in this snapshot,
    /// [`QueryError::EffectNotDerivable`] if `symbol` has no tier
    /// membership for `effect` -- the plan's "explicit explanation
    /// limitation" rather than a best-effort guess -- and
    /// [`QueryError::Internal`] if a witness-chain step has no supporting
    /// call-target evidence (would indicate a mismatch between
    /// `codekb-logic`'s derivation and this snapshot's facts, never a
    /// normal runtime condition).
    pub fn explain_effect(
        &self,
        effect: &str,
        symbol: u32,
    ) -> Result<Response<Derivation>, QueryError> {
        let kind = parse_effect(effect)?;
        self.ensure_norm_id(symbol)?;
        let inputs = self.logic_inputs()?;
        let result = codekb_logic::effect_reachability(inputs, kind);

        let (relation, modality) = if result.definitely.contains(&symbol) {
            ("definitely_has_effect", "must")
        } else if result.possibly.contains(&symbol) {
            ("possibly_has_effect", "may")
        } else {
            return Err(QueryError::EffectNotDerivable {
                effect: kind.as_str().to_owned(),
                symbol,
            });
        };

        let chain = codekb_logic::effect_witness(inputs, kind, symbol).ok_or_else(|| {
            QueryError::Internal(format!(
                "effect_reachability classified norm id {symbol} into the '{}' effect's \
                 {relation} tier, but effect_witness found no witness chain for it",
                kind.as_str()
            ))
        })?;

        let mut diagnostics = Vec::new();
        let truncated = chain.len() > MAX_DERIVATION_STEPS;
        if truncated {
            diagnostics.push(format!(
                "witness chain has {} steps; showing only the first {MAX_DERIVATION_STEPS} \
                 (plan/codekb.md Phase 9 bounded-size requirement)",
                chain.len()
            ));
        }

        let source_norm = chain.first().map_or(symbol, |&(from, _, _)| from);
        diagnostics.push(format!(
            "{} is a direct source of the '{}' effect",
            self.symbol_ref(source_norm)?.qualified_name,
            kind.as_str()
        ));

        let graph = self.graph()?;
        let mut steps = Vec::with_capacity(chain.len().min(MAX_DERIVATION_STEPS));
        for &(from_norm, to_norm, step_modality) in chain.iter().take(MAX_DERIVATION_STEPS) {
            steps.push(self.render_effect_step(graph, from_norm, to_norm, step_modality)?);
        }

        let derivation = Derivation {
            relation: relation.to_owned(),
            root: self.symbol_ref(source_norm)?,
            result: self.symbol_ref(symbol)?,
            modality: modality.to_owned(),
            steps,
        };
        Ok(self.wrap(derivation, Vec::new(), truncated, diagnostics))
    }

    /// Renders one [`codekb_logic::effect_witness`] chain step: `to` calls
    /// `from` directly, at `modality` (never override-mediated, since
    /// [`codekb_logic::effect_reachability`]'s graph has no `overrides`
    /// edges), mirroring [`QueryService::explain_impact`]'s direct-edge
    /// rendering exactly except for the fixed `"effect_reachability"`
    /// relation label.
    fn render_effect_step(
        &self,
        graph: &CallGraph,
        from_norm: u32,
        to_norm: u32,
        modality: EdgeModality,
    ) -> Result<DerivationStep, QueryError> {
        let to_callees = codekb_graph::callees_of(graph, to_norm, true);
        let edge = to_callees
            .iter()
            .find(|edge| edge.target == from_norm && edge.modality == modality)
            .copied()
            .ok_or_else(|| {
                QueryError::Internal(format!(
                    "no call edge found for effect derivation step {from_norm}->{to_norm}"
                ))
            })?;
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
        Ok(DerivationStep {
            relation: "effect_reachability".to_owned(),
            from: self.symbol_ref(from_norm)?,
            to: self.symbol_ref(to_norm)?,
            source,
            reason,
            candidate_completeness,
            build_context: Some(edge.build_context.0),
        })
    }
}
