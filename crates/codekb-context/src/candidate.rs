//! [`gather`]: collects every candidate source for a target (plan/codekb.md
//! Phase 12 "Candidate sources"), scores them, and deduplicates by norm id.
//!
//! Every source this module reads from is one of `codekb-query`'s public
//! `QueryService` methods -- `find_callers`/`find_callees` (with
//! `include_candidates: true`, so both `Must` and `May` edges come back in
//! one call), `find_overrides`, `find_implementations`, and
//! `find_references` -- plus each response's own `unresolved_frontier`
//! (docs/semantic-model.md section 5.6) for the target's caller/callee
//! neighborhood's unresolved call sites.
//!
//! # Candidate-source-to-role mapping
//!
//! * `find_callers(target, true, ..)`: `Must` edges -> [`Role::ExactCaller`],
//!   `May` edges -> [`Role::DispatchCandidate`] (the caller side of a
//!   virtual/dynamic dispatch that may reach `target`).
//! * `find_callees(target, true, ..)`: `Must` edges -> [`Role::ExactCallee`],
//!   `May` edges -> [`Role::DispatchCandidate`] (a candidate dispatch target
//!   `target` may call).
//! * `find_overrides(target, ..).overridden`: what `target` overrides ->
//!   [`Role::DeclaredInterface`] (the trait/base declaration).
//! * `find_overrides(target, ..).overriders` and
//!   `find_implementations(target, ..)`: both -> [`Role::Implementation`]
//!   (an override of `target`, or a type/impl implementing it).
//! * `find_references(target, ..)`: a direct referrer of `target` ->
//!   [`Role::RelatedSymbol`]. `codekb-query`'s public API exposes referrers
//!   of a symbol, not what a symbol itself references, so "referenced
//!   types" here means the former -- see the crate docs' "Related symbols"
//!   note.
//!
//! # Deduplication by norm id
//!
//! The same norm id can surface from more than one source (a caller that
//! also has a `references` relation to the target, say). Rather than treat
//! that as two separate candidates that would resolve to the same
//! definition span (and so collide as a "duplicate span" -- see
//! `crate::planner`), this module collapses every seed for one norm id into
//! a single candidate up front, keeping the highest-scoring role
//! ([`Role::prefer`] breaks a tie between equally-scored roles).

use std::collections::HashMap;

use codekb_query::{FrontierSite, QueryLimits, QueryService, SymbolRef};
use codekb_schema::EdgeModality;

use crate::error::ContextError;
use crate::purpose::ContextPurpose;
use crate::role::{self, Role};

/// One deduplicated, scored candidate.
pub(crate) struct Candidate {
    pub(crate) symbol: SymbolRef,
    pub(crate) role: Role,
    pub(crate) score: i64,
}

/// Every non-target candidate for `target`, deduplicated by norm id and
/// sorted by `(score desc, norm_id asc)` (plan/codekb.md Phase 12's
/// documented deterministic final order), plus the target's caller/callee
/// neighborhood's unresolved frontier, sorted by `(file, line, caller,
/// reason)` for the same reason.
pub(crate) struct Gathered {
    pub(crate) candidates: Vec<Candidate>,
    pub(crate) unresolved: Vec<FrontierSite>,
}

/// Gathers, scores, and deduplicates every candidate source for `target`
/// under `purpose` (this module's docs).
///
/// # Errors
///
/// Returns [`ContextError::Query`] if `target` does not exist in the
/// service's snapshot, or if any underlying query fails.
pub(crate) fn gather(
    service: &QueryService<'_>,
    target: u32,
    purpose: ContextPurpose,
) -> Result<Gathered, ContextError> {
    let limits = QueryLimits::default();
    // Named by direction (relative to `target`) rather than `callers`/
    // `callees`, which `clippy::similar_names` flags as too easily confused
    // for two bindings live in the same scope.
    let incoming = service.find_callers(target, true, &limits)?;
    let outgoing = service.find_callees(target, true, &limits)?;
    let overrides = service.find_overrides(target, &limits)?;
    let implementations = service.find_implementations(target, &limits)?;
    let references = service.find_references(target, &limits)?;

    let mut seeds: Vec<(SymbolRef, Role)> = Vec::new();
    for edge in incoming.results {
        let role = if edge.modality == EdgeModality::Must {
            Role::ExactCaller
        } else {
            Role::DispatchCandidate
        };
        seeds.push((edge.from, role));
    }
    for edge in outgoing.results {
        let role = if edge.modality == EdgeModality::Must {
            Role::ExactCallee
        } else {
            Role::DispatchCandidate
        };
        seeds.push((edge.to, role));
    }
    for symbol in overrides.results.overridden {
        seeds.push((symbol, Role::DeclaredInterface));
    }
    for symbol in overrides.results.overriders {
        seeds.push((symbol, Role::Implementation));
    }
    for symbol in implementations.results {
        seeds.push((symbol, Role::Implementation));
    }
    for symbol in references.results {
        seeds.push((symbol, Role::RelatedSymbol));
    }

    let mut best: HashMap<u32, (SymbolRef, Role, i64)> = HashMap::new();
    for (symbol, seed_role) in seeds {
        if symbol.norm_id == target {
            // Already represented by the always-present target-definition
            // candidate `crate::planner::plan_bundle` adds separately; a
            // symbol calling or referencing itself must not be double
            // counted as its own caller/callee/related symbol.
            continue;
        }
        let seed_score = role::score(purpose, seed_role);
        best.entry(symbol.norm_id)
            .and_modify(|existing| {
                let (_, existing_role, existing_score) = existing;
                if seed_score > *existing_score
                    || (seed_score == *existing_score && seed_role.prefer(*existing_role))
                {
                    *existing = (symbol.clone(), seed_role, seed_score);
                }
            })
            .or_insert((symbol, seed_role, seed_score));
    }

    let mut candidates: Vec<Candidate> = best
        .into_values()
        .map(|(symbol, role, score)| Candidate {
            symbol,
            role,
            score,
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.symbol.norm_id.cmp(&b.symbol.norm_id))
    });

    let mut unresolved = incoming.unresolved_frontier;
    for site in outgoing.unresolved_frontier {
        if !unresolved.contains(&site) {
            unresolved.push(site);
        }
    }
    unresolved.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.caller.cmp(&b.caller))
            .then_with(|| a.reason.cmp(&b.reason))
    });

    Ok(Gathered {
        candidates,
        unresolved,
    })
}
