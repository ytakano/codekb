//! Phase 5 semantic normalization (plan/codekb.md Phase 5: "Semantic
//! Normalization and Unified Graph"): snapshot-wide symbol identity via
//! stable keys, authority-based precedence, and file-table reconciliation.
//!
//! [`normalize_snapshot`] is the entry point `codekb-cli`'s `update`
//! pipeline calls once a snapshot reaches the `Normalizing` lifecycle
//! state. It reads every session-local symbol `codekb-store` holds for the
//! snapshot, groups them by [`codekb_schema::StableSymbolKey`] (the
//! cross-snapshot, cross-build-context identity docs/semantic-model.md
//! section 4.3 defines), picks one session symbol per group as the
//! canonical representative by [`codekb_schema::SemanticAuthority`]
//! precedence (section 8), assigns dense norm ids in a deterministic order,
//! reconciles the extractor-local file table against the snapshot's
//! discovery-time file table, and writes the result into `codekb-store`'s
//! `norm_*` tables.
//!
//! # This is an identity overlay, not a fact rewrite
//!
//! docs/semantic-model.md section 3.1 is explicit that facts from different
//! build contexts merge only through *explicit* cross-context queries;
//! normalization must not collapse per-context facts to make that merging
//! implicit. Accordingly, [`normalize_snapshot`] never deletes or rewrites a
//! `symbols`/`relations`/`call_sites` row: the `norm_symbols`/`norm_files`
//! tables it writes sit alongside those per-context facts and let a query
//! join across build contexts by stable identity when it explicitly asks
//! to (a session symbol's norm id is derived from `norm_symbols` rather
//! than read from a separate materialized map -- `codekb-store`'s `norm.rs`
//! module docs). "Authority-based fact precedence"
//! (plan Phase 5's implement list) is applied only to choose one session
//! symbol as a stable-key group's canonical representative and to record
//! that lower-authority duplicates existed
//! (`corroborated_by_lower_authority`); physically dropping a superseded
//! lower-authority duplicate *relation* is deferred until the query layer
//! proves it needs that (YAGNI) -- nothing here deletes a relation or call
//! site.

mod error;
mod normalize;

#[cfg(test)]
mod tests;

pub use error::NormalizeError;
pub use normalize::{NormalizeStats, NormalizeTimings, normalize_snapshot};
