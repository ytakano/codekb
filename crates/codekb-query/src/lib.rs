//! Typed semantic query service and explanation engine (plan/codekb.md
//! "Phase 9: Explanation and Provenance Engine" and "Phase 10: CLI and MCP
//! Query Interface").
//!
//! [`QueryService`] is the one place the CLI and the MCP server both go
//! through to answer a semantic query (Phase 10 acceptance criterion: "CLI
//! and MCP use the same query service"). It never exposes raw SQL or raw
//! Ascent programs: every method returns a typed [`Response`] wrapping a
//! query-specific result type, with every symbol rendered as a
//! [`SymbolRef`] and every bound ([`QueryLimits`]) explicit and documented.
//!
//! # Completeness is always explicit
//!
//! Every [`Response`] carries [`Coverage`] (which build contexts were
//! actually indexed), an [`Response::unresolved_frontier`] of unresolved
//! call sites the query touched, an [`Response::empty_candidates`] of
//! candidate-set call sites the query touched with zero visible candidates
//! (a legitimate answer, not a failure -- docs/semantic-model.md section
//! 3.1 -- and never merged into the unresolved frontier), and a
//! [`Response::truncated`] flag -- a response with full coverage, an empty
//! frontier, and `truncated: false` is a complete answer; anything else
//! says exactly what is missing (docs/semantic-model.md section 7).
//!
//! # The explanation engine
//!
//! [`QueryService::explain_impact`] is Phase 9's explanation engine: it
//! reconstructs a [`Derivation`] -- a chain of [`DerivationStep`]s, each
//! backed by a real call-target fact (or an `overrides` relation, when the
//! step is override-mediated) -- for one `(root, affected)` change-impact
//! pair. A pair [`codekb_logic::change_impact`] does not derive gets an
//! explicit [`QueryError::NotDerivable`], never a fabricated explanation.

mod calls;
mod effects;
mod error;
mod explain;
mod get_symbol;
mod impact;
mod limits;
mod neighbors;
mod paths;
mod references;
mod relations;
mod resolve;
mod response;
mod search;
mod service;
mod symbol;

#[cfg(test)]
mod tests;

pub use calls::{CallRef, Path};
pub use effects::EffectReport;
pub use error::QueryError;
pub use explain::{Derivation, DerivationStep, MAX_DERIVATION_STEPS};
pub use impact::{ImpactPair, ImpactResponse};
pub use limits::QueryLimits;
pub use relations::Overrides;
pub use resolve::ResolveError;
pub use response::{Coverage, EmptyCandidateSite, ExcludedTargetKind, FrontierSite, Response};
pub use service::QueryService;
pub use symbol::{SessionSymbol, SourceLocation, SymbolDetails, SymbolRef};
