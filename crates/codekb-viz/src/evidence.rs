//! [`EvidenceIndex`]: per-snapshot lookups [`crate::neighborhood`] needs but
//! `codekb_query::CallRef` does not carry directly -- which call site backs
//! a rendered edge (for its evidence id), and which callers have at least
//! one unresolved call site.
//!
//! Built directly from [`codekb_store::Store`]'s public fact readers rather
//! than `codekb_query::QueryService` (whose equivalent indices are private
//! to that crate): every `codekb_query::CallRef` already carries everything
//! needed to look a call site back up unambiguously -- the caller's norm
//! id, the build context, and the call expression's `file:line` -- so this
//! module reconstructs the mapping itself instead of asking `codekb-query`
//! to expose new internals just for this crate's edge-evidence display.

use std::collections::{HashMap, HashSet};

use codekb_schema::{Resolution, SnapshotId, SymbolId};
use codekb_store::{Store, StoreError};

/// Key identifying one call site the same way `codekb_query::CallRef`
/// renders it: caller norm id, build context, and call-expression
/// `file:line`.
///
/// A single call expression is expected to produce at most one
/// `codekb_schema::CallSiteFact` per build context, so this key is expected
/// to be unique; if it is not (a pathological extractor emitting two call
/// sites at the exact same spelling location), [`EvidenceIndex::build`]
/// deterministically keeps the lowest evidence id.
type CallKey = (u32, u32, String, u32);

/// See the module docs.
pub(crate) struct EvidenceIndex {
    evidence_by_call: HashMap<CallKey, u64>,
    unresolved_callers: HashSet<u32>,
}

impl EvidenceIndex {
    /// Scans every call site recorded in `snapshot` once, building both the
    /// evidence-id lookup and the unresolved-caller set.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if any of the underlying `Store` reads fail.
    pub(crate) fn build(store: &Store, snapshot: SnapshotId) -> Result<Self, StoreError> {
        let norm_of: HashMap<SymbolId, u32> =
            store.all_norm_symbol_map(snapshot)?.into_iter().collect();
        let files: HashMap<_, _> = store
            .fact_files(snapshot)?
            .into_iter()
            .map(|file| (file.id, file.relative_path))
            .collect();

        let mut evidence_by_call: HashMap<CallKey, u64> = HashMap::new();
        let mut unresolved_callers: HashSet<u32> = HashSet::new();
        for site in store.all_call_sites(snapshot)? {
            let Some(&caller_norm) = norm_of.get(&site.caller) else {
                // A call site whose caller has no norm-id mapping cannot be
                // matched back to any rendered `SymbolRef`, so it cannot be
                // looked up by this index either; skip it rather than fail
                // the whole build (a validated snapshot never has one, but
                // this index must not assume validation ran).
                continue;
            };
            if matches!(site.resolution, Resolution::Unresolved(_)) {
                unresolved_callers.insert(caller_norm);
            }
            let file = files
                .get(&site.span.file)
                .cloned()
                .unwrap_or_else(|| format!("file#{}", site.span.file.0));
            let key = (
                caller_norm,
                site.build_context.0,
                file,
                site.span.start_line,
            );
            let evidence_id = site.evidence.0;
            evidence_by_call
                .entry(key)
                .and_modify(|existing| {
                    if evidence_id < *existing {
                        *existing = evidence_id;
                    }
                })
                .or_insert(evidence_id);
        }

        Ok(Self {
            evidence_by_call,
            unresolved_callers,
        })
    }

    /// The evidence id of the call site matching `caller_norm`,
    /// `build_context`, and `file:line`, if this snapshot has one.
    pub(crate) fn lookup(
        &self,
        caller_norm: u32,
        build_context: u32,
        file: &str,
        line: u32,
    ) -> Option<u64> {
        self.evidence_by_call
            .get(&(caller_norm, build_context, file.to_owned(), line))
            .copied()
    }

    /// Whether `norm_id` is the caller of at least one unresolved call site
    /// in this snapshot.
    pub(crate) fn contains_unresolved(&self, norm_id: u32) -> bool {
        self.unresolved_callers.contains(&norm_id)
    }
}
