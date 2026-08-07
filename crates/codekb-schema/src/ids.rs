//! Snapshot-local dense identifiers (plan section 7.1).
//!
//! Dense IDs are valid only inside the snapshot that produced them. They must
//! never cross the CLI or MCP boundary bare: external interfaces pair a dense ID
//! with the `SnapshotId` it was interned against, or use a `StableSymbolKey` for
//! identity that survives across snapshots.

use serde::{Deserialize, Serialize};

/// Identifies one snapshot of the semantic knowledge base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(pub u64);

/// Identifies one build context (a C++ translation unit under a compile command,
/// or a Rust crate instance) within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BuildContextId(pub u32);

/// Identifies one source file within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileId(pub u32);

/// Identifies one interned symbol within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SymbolId(pub u32);

/// Identifies one interned type within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TypeId(pub u32);

/// Identifies one call-site record within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallSiteId(pub u32);

/// Identifies one evidence record within a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceId(pub u64);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{BuildContextId, EvidenceId, SnapshotId, SymbolId};

    #[test]
    fn transparent_ids_roundtrip_as_bare_numbers() {
        let id = SymbolId(7);
        let json = serde_json::to_string(&id).expect("serialize");
        assert_eq!(json, "7");
        let back: SymbolId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, id);
    }

    #[test]
    fn u64_ids_roundtrip() {
        let snapshot = SnapshotId(u64::MAX);
        let json = serde_json::to_string(&snapshot).expect("serialize");
        let back: SnapshotId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, snapshot);

        let evidence = EvidenceId(42);
        let json = serde_json::to_string(&evidence).expect("serialize");
        let back: EvidenceId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, evidence);
    }

    #[test]
    fn ids_order_by_inner_value() {
        assert!(BuildContextId(1) < BuildContextId(2));
    }
}
