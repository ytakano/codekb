//! Guards for the dense-virtual-id precondition [`crate::service`]'s
//! `Vec`-indexed session-symbol tables rely on (plan's memory-reduction
//! Stage 1): a snapshot whose session-symbol virtual ids are not exactly
//! `0..count` must surface a [`crate::QueryError`], never panic or silently
//! misindex. Exercised directly against the pure verification functions
//! (`crate::service::verify_dense_session_placements`,
//! `crate::service::dense_symbol_to_norm`) rather than through a real
//! database, since the precondition they check is itself about the shape of
//! already-read data -- no store, ingest, or normalization pipeline is
//! needed to fabricate a non-dense input.

use codekb_schema::{BuildContextId, SymbolId, Visibility};
use codekb_store::SessionPlacement as RawPlacement;

use crate::service::{dense_symbol_to_norm, verify_dense_session_placements};

fn placement(id: u32, build_context: u32) -> RawPlacement {
    RawPlacement {
        id: SymbolId(id),
        build_context: BuildContextId(build_context),
        visibility: Visibility::Public,
        definition: None,
    }
}

#[test]
fn verify_dense_session_placements_accepts_a_dense_sequence() {
    let raw = vec![placement(0, 0), placement(1, 0), placement(2, 1)];
    let placements = verify_dense_session_placements(raw).expect("dense sequence must be valid");
    assert_eq!(placements.len(), 3);
}

#[test]
fn verify_dense_session_placements_rejects_a_gap() {
    // id 1 is missing: 0, 2, 3 instead of 0, 1, 2.
    let raw = vec![placement(0, 0), placement(2, 0), placement(3, 0)];
    let result = verify_dense_session_placements(raw);
    assert!(
        result.is_err(),
        "a gap in the virtual id sequence must be rejected, not silently misindexed"
    );
}

#[test]
fn verify_dense_session_placements_rejects_a_duplicate_id() {
    // id 0 appears twice instead of advancing to 1.
    let raw = vec![placement(0, 0), placement(0, 0)];
    let result = verify_dense_session_placements(raw);
    assert!(result.is_err(), "a duplicated virtual id must be rejected");
}

#[test]
fn verify_dense_session_placements_rejects_an_out_of_range_first_id() {
    // The very first id is not 0.
    let raw = vec![placement(5, 0)];
    let result = verify_dense_session_placements(raw);
    assert!(
        result.is_err(),
        "an out-of-range starting id must be rejected"
    );
}

#[test]
fn verify_dense_session_placements_accepts_an_empty_snapshot() {
    let placements = verify_dense_session_placements(Vec::new()).expect("empty snapshot is dense");
    assert!(placements.is_empty());
}

#[test]
fn dense_symbol_to_norm_accepts_a_complete_mapping() {
    let pairs = vec![(SymbolId(0), 10), (SymbolId(1), 10), (SymbolId(2), 11)];
    let (symbol_to_norm, norm_to_sessions) =
        dense_symbol_to_norm(pairs, 3).expect("complete mapping must be valid");
    assert_eq!(symbol_to_norm, vec![10, 10, 11]);
    assert_eq!(norm_to_sessions.get(&10).map(Vec::len), Some(2));
}

#[test]
fn dense_symbol_to_norm_rejects_a_missing_mapping() {
    // Only symbols 0 and 2 are mapped; symbol 1 (within the declared
    // session_symbol_count of 3) never receives a norm id.
    let pairs = vec![(SymbolId(0), 10), (SymbolId(2), 11)];
    let result = dense_symbol_to_norm(pairs, 3);
    assert!(
        result.is_err(),
        "a session symbol with no norm-id mapping must be rejected, not left as a silent default"
    );
}

#[test]
fn dense_symbol_to_norm_rejects_a_duplicate_mapping() {
    let pairs = vec![(SymbolId(0), 10), (SymbolId(0), 11)];
    let result = dense_symbol_to_norm(pairs, 1);
    assert!(
        result.is_err(),
        "two norm-id mappings for the same symbol must be rejected"
    );
}

#[test]
fn dense_symbol_to_norm_rejects_an_out_of_range_symbol() {
    let pairs = vec![(SymbolId(5), 10)];
    let result = dense_symbol_to_norm(pairs, 1);
    assert!(
        result.is_err(),
        "a symbol id outside the declared dense range must be rejected"
    );
}
