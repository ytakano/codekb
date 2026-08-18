//! Plan/codekb.md item 43 Stage 6d equivalence proof: [`QueryService::open`]
//! must reproduce, over a shared physical shard (one physical shard
//! registered under TWO build contexts in one snapshot, via
//! [`Store::reuse_session`] -- mirroring `codekb-store`'s own Stage 6a
//! fixture and `codekb-normalize`/`codekb-logic`/`codekb-graph`'s Stage
//! 6b/6c equivalence tests), exactly what a once-per-registration scan would
//! have produced. Every oracle here is computed straight from the
//! pre-Stage-6d bulk readers ([`Store::session_placements`],
//! [`Store::all_norm_symbol_map`], [`Store::all_relations`],
//! [`Store::all_call_sites`]/[`Store::all_call_targets`], all still
//! byte-identical -- Stage 6a's own contract), so these tests would fail if
//! the per-distinct-shard rewrite ever diverged from that reference
//! behavior.
//!
//! Scenario: `Impl` implements `IFace`; `Derived::method` overrides
//! `Base::method`; `User` references `Used`. `Caller` exactly calls
//! `Derived::method` (`CS0`); `Helper` has one unresolved function-pointer
//! call (`CS1`), one genuinely empty candidate-set call (`CS2`, zero
//! targets), and one candidate-set call with a real target (`CS3`, not
//! empty). The one physical shard is registered under two build contexts in
//! `dest`, so every session symbol and every call site's contribution
//! appears twice -- once per registration, each citing that registration's
//! own virtual ids and build context.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use codekb_normalize::normalize_snapshot;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, CandidateCompleteness, DispatchKind,
    EdgeModality, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, Resolution, ResolutionFailure, SemanticAuthority, SnapshotId,
    SnapshotState, SourceSpan, StableSymbolKey, SymbolFact, SymbolId, SymbolKind, Visibility,
};
use codekb_store::Store;

use crate::QueryService;

fn temp_store(tag: &str) -> (Store, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "codekb-query-shared-shard-{tag}-{}.sqlite3",
        std::process::id()
    ));
    if std::fs::remove_file(&path).is_err() {
        // first run: nothing to clean up
    }
    let store = Store::open(&path).expect("open store");
    (store, path)
}

fn span(file: FileId, line: u32) -> SourceSpan {
    SourceSpan {
        file,
        start_line: line,
        start_col: 1,
        end_line: line,
        end_col: 2,
    }
}

fn key(path: &str, kind: SymbolKind, fingerprint: u128) -> StableSymbolKey {
    StableSymbolKey {
        schema_version: 1,
        language: Language::Cxx,
        package_or_crate: "app".to_owned(),
        semantic_path: path.to_owned(),
        kind,
        signature_fingerprint: fingerprint,
    }
}

fn symbol(
    id: u32,
    stable_key: &StableSymbolKey,
    visibility: Visibility,
    def_line: u32,
    build_context: BuildContextId,
) -> SymbolFact {
    SymbolFact {
        id: SymbolId(id),
        stable_key: stable_key.clone(),
        language: stable_key.language,
        kind: stable_key.kind,
        display_name: stable_key.semantic_path.clone(),
        qualified_name: stable_key.semantic_path.clone(),
        definition: Some(span(FileId(0), def_line)),
        build_context,
        visibility,
        evidence: EvidenceId(u64::from(id)),
    }
}

fn relation(
    subject: u32,
    kind: RelationKind,
    object: u32,
    evidence_id: u64,
    build_context: BuildContextId,
) -> RelationFact {
    RelationFact {
        subject: SymbolId(subject),
        kind,
        object: SymbolId(object),
        build_context,
        evidence: EvidenceId(evidence_id),
    }
}

fn evidence(id: u64, build_context: BuildContextId) -> Evidence {
    Evidence {
        id: EvidenceId(id),
        source_span: Some(span(FileId(0), 1)),
        expansion_span: None,
        origin: FactOrigin::Clang,
        extractor_version: "1.0.0".to_owned(),
        build_context,
        semantic_authority: SemanticAuthority::CompilerResolved,
    }
}

const IFACE: u32 = 0;
const IMPL: u32 = 1;
const BASE_METHOD: u32 = 2;
const DERIVED_METHOD: u32 = 3;
const CALLER: u32 = 4;
const HELPER: u32 = 5;
const USER: u32 = 6;
const USED: u32 = 7;
const CS_EXACT: CallSiteId = CallSiteId(0);
const CS_UNRESOLVED: CallSiteId = CallSiteId(1);
const CS_EMPTY_CANDIDATE: CallSiteId = CallSiteId(2);
const CS_CANDIDATE_WITH_TARGET: CallSiteId = CallSiteId(3);

/// Builds `dest`: one physical shard (ingested into a throwaway `source`
/// snapshot, exactly as `codekb-graph`/`codekb-logic`'s own shared-shard
/// fixtures do) registered under two build contexts, normalized.
#[allow(
    clippy::too_many_lines,
    reason = "test code: one fixture covering every QueryService::open-built index"
)]
fn build_shared_shard_snapshot(store: &Store) -> SnapshotId {
    let source = store.create_snapshot(1, "test").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-shared-source", "{}")
        .expect("intern source context");

    let iface_key = key("app::IFace", SymbolKind::Trait, 1);
    let impl_key = key("app::Impl", SymbolKind::Class, 2);
    let base_method_key = key("app::Base::method", SymbolKind::Method, 3);
    let derived_method_key = key("app::Derived::method", SymbolKind::Method, 4);
    let caller_key = key("app::Caller", SymbolKind::Function, 5);
    let helper_key = key("app::Helper", SymbolKind::Function, 6);
    let user_key = key("app::User", SymbolKind::Function, 7);
    let used_target_key = key("app::Used", SymbolKind::Function, 8);

    let batch = FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/app.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![
            symbol(IFACE, &iface_key, Visibility::Public, 1, source_context),
            symbol(IMPL, &impl_key, Visibility::Public, 2, source_context),
            symbol(
                BASE_METHOD,
                &base_method_key,
                Visibility::Public,
                3,
                source_context,
            ),
            symbol(
                DERIVED_METHOD,
                &derived_method_key,
                Visibility::Public,
                4,
                source_context,
            ),
            symbol(CALLER, &caller_key, Visibility::Public, 5, source_context),
            symbol(HELPER, &helper_key, Visibility::Private, 6, source_context),
            symbol(USER, &user_key, Visibility::Public, 7, source_context),
            symbol(
                USED,
                &used_target_key,
                Visibility::Public,
                8,
                source_context,
            ),
        ],
        relations: vec![
            relation(IMPL, RelationKind::Implements, IFACE, 8, source_context),
            relation(
                DERIVED_METHOD,
                RelationKind::Overrides,
                BASE_METHOD,
                9,
                source_context,
            ),
            relation(USER, RelationKind::References, USED, 10, source_context),
        ],
        call_sites: vec![
            CallSiteFact {
                id: CS_EXACT,
                caller: SymbolId(CALLER),
                span: span(FileId(0), 20),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: source_context,
                evidence: EvidenceId(11),
            },
            CallSiteFact {
                id: CS_UNRESOLVED,
                caller: SymbolId(HELPER),
                span: span(FileId(0), 21),
                dispatch: DispatchKind::FunctionPointer,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
                build_context: source_context,
                evidence: EvidenceId(12),
            },
            CallSiteFact {
                id: CS_EMPTY_CANDIDATE,
                caller: SymbolId(HELPER),
                span: span(FileId(0), 22),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(IFACE)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(CandidateCompleteness::RepositoryLocal),
                build_context: source_context,
                evidence: EvidenceId(13),
            },
            CallSiteFact {
                id: CS_CANDIDATE_WITH_TARGET,
                caller: SymbolId(HELPER),
                span: span(FileId(0), 23),
                dispatch: DispatchKind::CxxVirtual,
                declared_target: Some(SymbolId(BASE_METHOD)),
                receiver_type: None,
                resolution: Resolution::CandidateSet(
                    CandidateCompleteness::CompleteWithinRepository,
                ),
                build_context: source_context,
                evidence: EvidenceId(14),
            },
        ],
        call_targets: vec![
            CallTargetFact {
                call_site: CS_EXACT,
                target: SymbolId(DERIVED_METHOD),
                modality: EdgeModality::Must,
                evidence: EvidenceId(15),
            },
            CallTargetFact {
                call_site: CS_CANDIDATE_WITH_TARGET,
                target: SymbolId(BASE_METHOD),
                modality: EdgeModality::May,
                evidence: EvidenceId(16),
            },
        ],
        evidence: (0..=16).map(|id| evidence(id, source_context)).collect(),
    };
    store
        .ingest_batch(source, &batch, "1.0.0", Some(1))
        .expect("ingest shared shard into source");

    let dest = store.create_snapshot(1, "test").expect("create dest");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let context_a = store
        .intern_build_context(dest, Language::Cxx, "hash-shared-a", "{}")
        .expect("intern context a");
    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-shared-b", "{}")
        .expect("intern context b");
    store
        .reuse_session(source, source_context, dest, context_a)
        .expect("reuse into context a");
    store
        .reuse_session(source, source_context, dest, context_b)
        .expect("reuse into context b, same physical shard as context a");

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(store, dest).expect("normalize snapshot");
    dest
}

#[test]
fn shared_shard_session_placement_matches_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("placement");
    let dest = build_shared_shard_snapshot(&store);

    let oracle = store.session_placements(dest).expect("session_placements");
    assert_eq!(
        oracle.len(),
        16,
        "8 physical symbols x 2 registrations must appear"
    );

    let service = QueryService::open(std::sync::Arc::new(store), dest).expect("open");
    for expected in &oracle {
        let got = service
            .session_placement(expected.id)
            .unwrap_or_else(|err| panic!("session_placement({:?}) failed: {err}", expected.id));
        assert_eq!(got.build_context, expected.build_context);
        assert_eq!(got.visibility, expected.visibility);
        assert_eq!(got.definition, expected.definition);
    }
}

#[test]
fn shared_shard_session_ids_for_norm_matches_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("norm-sessions");
    let dest = build_shared_shard_snapshot(&store);

    // Oracle: `all_norm_symbol_map`'s own output is already ordered
    // ascending by virtual symbol id (its own doc comment), so grouping it
    // by norm id in encounter order reproduces the pre-Stage-6d dense
    // `norm_to_sessions` map exactly.
    let mut expected: HashMap<u32, Vec<SymbolId>> = HashMap::new();
    for (symbol_id, norm_id) in store
        .all_norm_symbol_map(dest)
        .expect("all_norm_symbol_map")
    {
        expected.entry(norm_id).or_default().push(symbol_id);
    }

    let norm_symbols = store.norm_symbols(dest).expect("norm_symbols");
    let service = QueryService::open(std::sync::Arc::new(store), dest).expect("open");
    for norm in &norm_symbols {
        let got = service
            .session_ids_for_norm(norm.id)
            .unwrap_or_else(|err| panic!("session_ids_for_norm({}) failed: {err}", norm.id));
        let want = expected.get(&norm.id).cloned().unwrap_or_default();
        assert_eq!(got, want, "norm id {} session ids must match", norm.id);
        assert_eq!(
            got.len(),
            2,
            "every symbol in this fixture is on the shared shard, so each norm id \
             must back exactly 2 (one per registration) sessions"
        );
    }
}

#[test]
fn shared_shard_relation_indexes_match_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("relations");
    let dest = build_shared_shard_snapshot(&store);

    let symbol_to_norm: HashMap<SymbolId, u32> = store
        .all_norm_symbol_map(dest)
        .expect("all_norm_symbol_map")
        .into_iter()
        .collect();
    let norm_of = |id: SymbolId| {
        *symbol_to_norm
            .get(&id)
            .unwrap_or_else(|| panic!("{id:?} must be mapped"))
    };

    let mut expected_references: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut expected_implements: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut expected_overriders: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    let mut expected_overridden: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    for relation in store.all_relations(dest).expect("all_relations") {
        match relation.kind {
            RelationKind::References | RelationKind::Constructs => {
                expected_references
                    .entry(norm_of(relation.object))
                    .or_default()
                    .insert(norm_of(relation.subject));
            }
            RelationKind::Implements => {
                expected_implements
                    .entry(norm_of(relation.object))
                    .or_default()
                    .insert(norm_of(relation.subject));
            }
            RelationKind::Overrides => {
                expected_overriders
                    .entry(norm_of(relation.object))
                    .or_default()
                    .insert(norm_of(relation.subject));
                expected_overridden
                    .entry(norm_of(relation.subject))
                    .or_default()
                    .insert(norm_of(relation.object));
            }
            _ => {}
        }
    }
    // Sanity check the fixture actually exercises every kind: with 2
    // registrations of the same physical shard, each set still collapses to
    // ONE norm-id pair (registration-invariant), never two.
    assert_eq!(
        expected_implements
            .values()
            .map(BTreeSet::len)
            .sum::<usize>(),
        1
    );
    assert_eq!(
        expected_overriders
            .values()
            .map(BTreeSet::len)
            .sum::<usize>(),
        1
    );
    assert_eq!(
        expected_references
            .values()
            .map(BTreeSet::len)
            .sum::<usize>(),
        1
    );

    let service = QueryService::open(std::sync::Arc::new(store), dest).expect("open");
    assert_eq!(service.references_by_object, expected_references);
    assert_eq!(service.implements_by_object, expected_implements);
    assert_eq!(service.overriders_by_object, expected_overriders);
    assert_eq!(service.overridden_by_subject, expected_overridden);
}

/// The pre-Stage-6d `scan_call_sites` algorithm, spelled out directly
/// against the O(synthesized-session) bulk readers Stage 6a guarantees stay
/// byte-identical.
struct OracleCallSites {
    call_sites_by_id: HashMap<CallSiteId, CallSiteFact>,
    unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
    empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>>,
}

fn oracle_scan_call_sites(store: &Store, snapshot: SnapshotId) -> OracleCallSites {
    let symbol_to_norm: HashMap<SymbolId, u32> = store
        .all_norm_symbol_map(snapshot)
        .expect("all_norm_symbol_map")
        .into_iter()
        .collect();
    let norm_of = |id: SymbolId| {
        *symbol_to_norm
            .get(&id)
            .unwrap_or_else(|| panic!("{id:?} must be mapped"))
    };

    let widened_sites: std::collections::HashSet<CallSiteId> = store
        .all_widened_call_targets(snapshot)
        .expect("all_widened_call_targets")
        .into_iter()
        .map(|(call_site, _, _)| call_site)
        .collect();
    let sites_with_targets: std::collections::HashSet<CallSiteId> = store
        .all_call_targets(snapshot)
        .expect("all_call_targets")
        .into_iter()
        .map(|target| target.call_site)
        .collect();

    let mut call_sites_by_id: HashMap<CallSiteId, CallSiteFact> = HashMap::new();
    let mut unresolved_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();
    let mut empty_candidates_by_caller_norm: HashMap<u32, Vec<CallSiteId>> = HashMap::new();
    for site in store.all_call_sites(snapshot).expect("all_call_sites") {
        match &site.resolution {
            Resolution::Unresolved(_) => {
                unresolved_by_caller_norm
                    .entry(norm_of(site.caller))
                    .or_default()
                    .push(site.id);
            }
            Resolution::CandidateSet(_)
                if !sites_with_targets.contains(&site.id) && !widened_sites.contains(&site.id) =>
            {
                empty_candidates_by_caller_norm
                    .entry(norm_of(site.caller))
                    .or_default()
                    .push(site.id);
            }
            Resolution::CandidateSet(_) | Resolution::Exact => {}
        }
        call_sites_by_id.insert(site.id, site);
    }

    OracleCallSites {
        call_sites_by_id,
        unresolved_by_caller_norm,
        empty_candidates_by_caller_norm,
    }
}

#[test]
fn shared_shard_call_site_indexes_match_a_once_per_registration_oracle() {
    let (store, _path) = temp_store("call-sites");
    let dest = build_shared_shard_snapshot(&store);

    let oracle = oracle_scan_call_sites(&store, dest);
    assert_eq!(
        oracle.call_sites_by_id.len(),
        8,
        "4 physical call sites x 2 registrations must appear"
    );

    let service = QueryService::open(std::sync::Arc::new(store), dest).expect("open");
    assert_eq!(service.call_sites_by_id, oracle.call_sites_by_id);

    let as_sets = |map: &HashMap<u32, Vec<CallSiteId>>| -> HashMap<u32, BTreeSet<CallSiteId>> {
        map.iter()
            .map(|(&k, v)| (k, v.iter().copied().collect()))
            .collect()
    };
    assert_eq!(
        as_sets(&service.unresolved_by_caller_norm),
        as_sets(&oracle.unresolved_by_caller_norm)
    );
    assert_eq!(
        as_sets(&service.empty_candidates_by_caller_norm),
        as_sets(&oracle.empty_candidates_by_caller_norm)
    );
}

// --- `PlacementIndex`'s offset-tie hazard: the same root cause
// `codekb-store::SymbolNormResolver` and `codekb-validate::CallSiteResolver`
// had (see those types' own doc comments), reproduced here directly
// against `QueryService::session_placement`. Unlike this file's other
// shared-shard fixtures (one physical shard, two registrations, no ties),
// this one interleaves a SECOND, zero-symbol physical shard between shard
// A's two registrations so its own registration's `symbol_offset` ties
// with shard A's second one.

/// Shard A: a single symbol (`app::solo`), defined at `def_line`, under
/// `build_context` -- nonzero symbol count, always.
fn solo_symbol_batch(build_context: BuildContextId, def_line: u32) -> FactBatch {
    let solo_key = key("app::solo", SymbolKind::Function, 100);
    FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/solo.cpp".to_owned(),
        }],
        types: Vec::new(),
        symbols: vec![symbol(
            0,
            &solo_key,
            Visibility::Public,
            def_line,
            build_context,
        )],
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![evidence(0, build_context)],
    }
}

/// Shard B: zero symbols, one evidence row (and the file it points at) --
/// see `codekb-store::tests::symbol_free_batch`'s twin for why a batch
/// needs at least one symbol/relation/call-site/evidence row (the only four
/// families carrying a `build_context` field) to be grouped into a shard at
/// all.
fn symbol_free_batch(build_context: BuildContextId) -> FactBatch {
    FactBatch {
        files: vec![FileFact {
            id: FileId(0),
            relative_path: "src/header.h".to_owned(),
        }],
        types: Vec::new(),
        symbols: Vec::new(),
        relations: Vec::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: vec![evidence(0, build_context)],
    }
}

/// Builds the offset-tie shape [`crate::service::PlacementIndex`]'s doc
/// comment describes:
///
/// 1. A "source" snapshot ingests shard A ([`solo_symbol_batch`]).
/// 2. `dest` [`Store::reuse_session`]s shard A in as its FIRST registration
///    (`context_a1`) -- shard A's group's first appearance, so
///    `distinct_shard_groups` places it at group index `0`.
/// 3. `dest` freshly ingests shard B ([`symbol_free_batch`]: zero symbols)
///    under `context_b` -- shard B's only registration, and its group's
///    first appearance, landing at group index `1` (strictly after shard
///    A's).
/// 4. `dest` [`Store::reuse_session`]s shard A in a SECOND time
///    (`context_a2`). Shard A's fixed, nonzero symbol count means step 2
///    already advanced the running symbol offset past shard B's zero
///    contribution in step 3, so this second registration's `symbol_offset`
///    lands exactly on the value shard B's registration also recorded --
///    the tie.
fn build_offset_tie_snapshot(store: &Store) -> SnapshotId {
    let source = store.create_snapshot(1, "test").expect("create source");
    let source_context = store
        .intern_build_context(source, Language::Cxx, "hash-a-source", "{}")
        .expect("intern source context");
    store
        .ingest_batch(
            source,
            &solo_symbol_batch(source_context, 1),
            "1.0.0",
            Some(1),
        )
        .expect("ingest shard A into source");

    let dest = store.create_snapshot(1, "test").expect("create dest");
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .expect("creating -> extracting");
    let context_a1 = store
        .intern_build_context(dest, Language::Cxx, "hash-a1", "{}")
        .expect("intern context a1");
    store
        .reuse_session(source, source_context, dest, context_a1)
        .expect("reuse shard A into dest as its first registration");

    let context_b = store
        .intern_build_context(dest, Language::Cxx, "hash-b", "{}")
        .expect("intern context b");
    store
        .ingest_batch(dest, &symbol_free_batch(context_b), "1.0.0", Some(1))
        .expect("ingest shard B (zero symbols)");

    let context_a2 = store
        .intern_build_context(dest, Language::Cxx, "hash-a2", "{}")
        .expect("intern context a2");
    store
        .reuse_session(source, source_context, dest, context_a2)
        .expect("reuse shard A into dest a second time, tying shard B's symbol_offset");

    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .expect("extracting -> normalizing");
    normalize_snapshot(store, dest).expect("normalize snapshot");
    dest
}

/// Confirms [`build_offset_tie_snapshot`] actually built the tie shape its
/// own doc comment claims -- see
/// `codekb-store::tests::symbol_offset_tie_fixture_actually_ties`'s twin
/// for why this is checked independently of the `PlacementIndex` check
/// below.
#[test]
fn offset_tie_fixture_actually_ties() {
    let (store, _path) = temp_store("placement-tie-shape");
    let dest = build_offset_tie_snapshot(&store);
    let groups = store
        .distinct_shard_groups(dest)
        .expect("distinct shard groups");
    assert_eq!(
        groups.len(),
        2,
        "shard A and shard B must be two distinct physical shards"
    );
    let covering_group = groups.first().expect("shard A's group");
    let tied_group = groups.get(1).expect("shard B's group");
    assert_eq!(
        covering_group.registrations.len(),
        2,
        "shard A registered twice"
    );
    assert_eq!(tied_group.registrations.len(), 1, "shard B registered once");
    let a_second = covering_group
        .registrations
        .get(1)
        .expect("shard A's second registration");
    let b_first = tied_group
        .registrations
        .first()
        .expect("shard B's only registration");
    assert_eq!(
        a_second.symbol_offset, b_first.symbol_offset,
        "shard A's second registration must tie shard B's only registration on symbol_offset"
    );
}

/// [`crate::service::PlacementIndex`], built by [`QueryService::open`] over
/// [`build_offset_tie_snapshot`]'s tied shards, must resolve EVERY virtual
/// symbol id's [`crate::QueryService::session_placement`] to exactly what
/// the pre-Stage-6d [`Store::session_placements`] oracle reports -- an
/// exhaustive sweep, matching this file's other oracle-equivalence tests.
/// Before the fix, shard A's second registration's id resolved into shard
/// B's (symbol-less) local placement table and failed with
/// `QueryError::UnmappedSymbol` instead.
#[test]
fn placement_index_resolves_session_placement_across_a_symbol_offset_tie() {
    let (store, _path) = temp_store("placement-offset-tie");
    let dest = build_offset_tie_snapshot(&store);

    let oracle = store.session_placements(dest).expect("session_placements");
    assert_eq!(
        oracle.len(),
        2,
        "shard A's one symbol from each of its two registrations"
    );

    let service = QueryService::open(std::sync::Arc::new(store), dest).expect("open");
    for expected in &oracle {
        let got = service
            .session_placement(expected.id)
            .unwrap_or_else(|err| panic!("session_placement({:?}) failed: {err}", expected.id));
        assert_eq!(got.build_context, expected.build_context);
        assert_eq!(got.visibility, expected.visibility);
        assert_eq!(got.definition, expected.definition);
    }
}
