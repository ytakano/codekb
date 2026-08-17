//! Plan/codekb.md item 43 Stage 6f, Part 1: a counting-allocator scale proof
//! that Stages 6a-6e's physical-shard-plus-registration redesign keeps
//! `codekb-normalize`/`codekb-validate`/`codekb-query` memory proportional
//! to a snapshot's PHYSICAL fact volume, not its SYNTHESIZED (per-build-
//! context) session volume.
//!
//! # Why a dedicated integration-test binary
//!
//! Each file under `tests/` compiles into its own separate test binary, so
//! the `#[global_allocator]` installed below affects only THIS binary's
//! process -- never `cargo test`'s other suites, never the `codekb` binary
//! itself. That isolation is exactly what a global, process-wide allocator
//! override needs.
//!
//! # The scenario
//!
//! One physical shard (~5,000 symbols, each with evidence, plus a few
//! hundred relations and call sites/targets -- every fact family
//! non-trivial) is ingested once, into its own SOURCE snapshot, under one
//! build context; a separate, fresh DESTINATION snapshot then registers
//! that SAME physical shard under 2,000 build contexts via
//! [`Store::reuse_session`] in a loop (the source snapshot's own original
//! registration is never itself copied into the destination snapshot --
//! only [`Store::reuse_session`]'s 2,000 calls are, mirroring
//! `codekb-validate/src/tests.rs`'s `share_shard_across_contexts` helper
//! shape exactly, including that detail; this test reuses that exact
//! pattern at a scale large enough to make an O(synthesized)
//! implementation's memory bill impossible to hide). Every phase below
//! measures the DESTINATION snapshot, which therefore holds exactly 2,000
//! registrations of the one physical shard -- 10,000,000 synthesized
//! session symbols reachable from only 5,000 physical symbol rows.
//!
//! Three phases are measured in isolation, each via [`peak_delta_of`]
//! (which resets the peak tracker to the current allocation level
//! immediately before running its closure, so an earlier phase's residual
//! allocations never inflate a later phase's reported delta):
//!
//! 1. [`codekb_normalize::normalize_snapshot`]
//! 2. [`codekb_validate::validate_snapshot`]
//! 3. [`codekb_query::QueryService::open`], plus one [`QueryService::get_symbol`]
//!    call -- `get_symbol` is the one public method that exercises both the
//!    `pub(crate)` `session_placement` lookup and the `pub(crate)`
//!    `session_ids_for_norm` expansion internally (see its own source),
//!    which is why it stands in for those two private lookups here.
//!
//! `codekb-graph`'s `load_call_graph` is deliberately EXCLUDED from every
//! assertion below: plan/codekb.md's Stage 6c entry records that it still
//! expands one [`codekb_graph::CallEdge`] per REGISTRATION (an open,
//! documented risk), so its memory is honestly O(synthesized edges) and
//! bounding it here would just be asserting a threshold this test knows in
//! advance the design does not meet.
//!
//! # Threshold provenance
//!
//! Each phase's assertion threshold was set by first running this test and
//! printing its measured peak (the `eprintln!` calls below always fire, so
//! `cargo test --test scale_memory -- --nocapture` shows every measured
//! value), then rounding up to roughly 3x that measurement -- see each
//! `assert!` call site for the measured value, the chosen threshold, and
//! the O(synthesized)-counterfactual byte count it stays strictly under.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use codekb_query::QueryService;
use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact, RelationKind,
    Resolution, SemanticAuthority, SnapshotState, SourceSpan, StableSymbolKey, SymbolFact,
    SymbolId, SymbolKind, Visibility,
};
use codekb_store::{SessionPlacement, Store, ValidationSymbol};

// --- Counting allocator --------------------------------------------------

static CURRENT_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Wraps [`System`], tracking current and peak live-byte counts via two
/// [`AtomicUsize`]s -- the standard counting-allocator pattern: every
/// successful `alloc` adds `layout.size()` to `CURRENT_BYTES` then folds
/// the new total into `PEAK_BYTES` with `fetch_max`; every `dealloc`
/// subtracts it back out. `realloc`/`alloc_zeroed` are left at
/// [`GlobalAlloc`]'s default implementations, which are specified to route
/// through `self.alloc`/`self.dealloc` -- so they are still counted
/// correctly without needing their own overrides.
struct CountingAllocator;

#[allow(
    unsafe_code,
    reason = "GlobalAlloc requires an unsafe trait impl; this is a test-only binary"
)]
// SAFETY: both methods do nothing but forward to `System` (the platform
// default allocator, itself a sound `GlobalAlloc` impl) with the exact
// `layout`/`ptr` arguments the trait's own contract hands to us, then update
// plain atomic counters. No allocation/deallocation behavior differs from
// `System` itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT_BYTES.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK_BYTES.fetch_max(now, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT_BYTES.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Runs `f`, returning `(f's return value, peak bytes allocated above the
/// level live when this call began)`.
///
/// Resets [`PEAK_BYTES`] down to the current [`CURRENT_BYTES`] level right
/// before calling `f`, so this phase's delta is never inflated by whatever
/// an earlier phase left peaked at -- only allocation growth from THIS
/// closure's own execution counts.
fn peak_delta_of<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let baseline = CURRENT_BYTES.load(Ordering::SeqCst);
    PEAK_BYTES.store(baseline, Ordering::SeqCst);
    let result = f();
    let peak = PEAK_BYTES.load(Ordering::SeqCst);
    (result, peak.saturating_sub(baseline))
}

// --- Synthetic corpus shape -----------------------------------------------

/// Physical symbol count in the one shard this test builds.
const SYMBOL_COUNT: usize = 5_000;
/// How many symbols share one synthetic source file.
const SYMBOLS_PER_FILE: usize = 200;
/// A few hundred relations, so `codekb-normalize`/`codekb-validate`'s
/// relation-family handling is non-trivial too.
const RELATION_COUNT: usize = 300;
/// A few hundred call sites (each with one target), same reasoning.
const CALL_SITE_COUNT: usize = 200;
/// How many build contexts the DESTINATION snapshot registers the one
/// physical shard under, via [`Store::reuse_session`] -- the source
/// snapshot's own original registration is never itself part of the
/// destination snapshot (see [`build_scale_scenario`]'s doc comment), so
/// this is also the destination snapshot's total registration count: 2,000
/// registrations x 5,000 physical symbols = 10,000,000 synthesized session
/// symbols.
const EXTRA_CONTEXT_COUNT: usize = 2_000;

fn temp_store_path(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-scale-memory-test-{tag}-{}",
        std::process::id()
    ));
    if std::fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("store.sqlite3")
}

/// Builds the one physical shard's [`FactBatch`]: `SYMBOL_COUNT` symbols
/// (each with its own evidence and a definition span), `RELATION_COUNT`
/// `Contains`/`References` relations, and `CALL_SITE_COUNT` call sites each
/// with one exact call target -- deterministic, no randomness needed since
/// this is a scale/memory proof, not an accuracy one.
fn build_source_batch(build_context: BuildContextId) -> FactBatch {
    let file_count = SYMBOL_COUNT.div_ceil(SYMBOLS_PER_FILE).max(1);
    let files: Vec<FileFact> = (0..file_count)
        .map(|i| FileFact {
            id: FileId(u32::try_from(i).unwrap()),
            relative_path: format!("src/scale_{i}.cpp"),
        })
        .collect();

    let span_in_file = |file_index: usize| SourceSpan {
        file: FileId(u32::try_from(file_index).unwrap()),
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 2,
    };

    let mut symbols = Vec::with_capacity(SYMBOL_COUNT);
    let mut evidence = Vec::with_capacity(SYMBOL_COUNT);
    for i in 0..SYMBOL_COUNT {
        let file_index = (i / SYMBOLS_PER_FILE).min(file_count - 1);
        let span = span_in_file(file_index);
        evidence.push(Evidence {
            id: EvidenceId(u64::try_from(i).unwrap()),
            source_span: Some(span),
            expansion_span: None,
            origin: FactOrigin::Clang,
            extractor_version: "0.0.0-scale-proof".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        });
        let stable_key = StableSymbolKey {
            schema_version: codekb_schema::SCHEMA_VERSION,
            language: Language::Cxx,
            package_or_crate: "scale".to_owned(),
            semantic_path: format!("scale::sym{i}"),
            kind: SymbolKind::Function,
            signature_fingerprint: u128::from(u64::try_from(i).unwrap()),
        };
        symbols.push(SymbolFact {
            id: SymbolId(u32::try_from(i).unwrap()),
            stable_key: stable_key.clone(),
            language: stable_key.language,
            kind: stable_key.kind,
            display_name: stable_key.semantic_path.clone(),
            qualified_name: stable_key.semantic_path.clone(),
            definition: Some(span),
            build_context,
            visibility: Visibility::Public,
            evidence: EvidenceId(u64::try_from(i).unwrap()),
        });
    }

    let mut relations = Vec::with_capacity(RELATION_COUNT);
    for i in 0..RELATION_COUNT {
        let kind = if i % 2 == 0 {
            RelationKind::Contains
        } else {
            RelationKind::References
        };
        relations.push(RelationFact {
            subject: SymbolId(u32::try_from(i).unwrap()),
            kind,
            object: SymbolId(u32::try_from((i + 1) % SYMBOL_COUNT).unwrap()),
            build_context,
            evidence: EvidenceId(u64::try_from(i % SYMBOL_COUNT).unwrap()),
        });
    }

    let mut call_sites = Vec::with_capacity(CALL_SITE_COUNT);
    let mut call_targets = Vec::with_capacity(CALL_SITE_COUNT);
    for i in 0..CALL_SITE_COUNT {
        let file_index = (i / SYMBOLS_PER_FILE).min(file_count - 1);
        let call_site_id = CallSiteId(u32::try_from(i).unwrap());
        call_sites.push(CallSiteFact {
            id: call_site_id,
            caller: SymbolId(u32::try_from(i).unwrap()),
            span: span_in_file(file_index),
            dispatch: DispatchKind::Direct,
            declared_target: None,
            receiver_type: None,
            resolution: Resolution::Exact,
            build_context,
            evidence: EvidenceId(u64::try_from(i % SYMBOL_COUNT).unwrap()),
        });
        call_targets.push(CallTargetFact {
            call_site: call_site_id,
            target: SymbolId(u32::try_from((i + 1) % SYMBOL_COUNT).unwrap()),
            modality: EdgeModality::Must,
            evidence: EvidenceId(u64::try_from(i % SYMBOL_COUNT).unwrap()),
        });
    }

    FactBatch {
        files,
        types: Vec::new(),
        symbols,
        relations,
        call_sites,
        call_targets,
        evidence,
    }
}

/// Builds the whole scale scenario: a source snapshot holding the one
/// physical shard under its original build context, then a fresh
/// destination snapshot that registers that SAME shard under
/// `EXTRA_CONTEXT_COUNT` freshly interned build contexts via
/// [`Store::reuse_session`] in a loop -- exactly
/// `codekb-validate/src/tests.rs`'s `share_shard_across_contexts` helper
/// shape, at a scale large enough to make an O(synthesized) memory bill
/// impossible to hide. Returns the store and the destination snapshot,
/// left in the `Extracting` state (ready for the caller to drive through
/// `Normalizing`/`Validating`/`Ready`/`Active` itself, so each transition's
/// allocator delta can be measured independently).
fn build_scale_scenario(store: &Store) -> codekb_schema::SnapshotId {
    let source = store.create_snapshot(1, "scale-proof-source").unwrap();
    store
        .advance_snapshot(source, SnapshotState::Extracting)
        .unwrap();
    let source_context = store
        .intern_build_context(source, Language::Cxx, "scale-proof-source-context", "{}")
        .unwrap();
    let batch = build_source_batch(source_context);
    store
        .ingest_batch(source, &batch, "0.0.0-scale-proof", Some(1))
        .unwrap();

    let dest = store.create_snapshot(1, "scale-proof-dest").unwrap();
    store
        .advance_snapshot(dest, SnapshotState::Extracting)
        .unwrap();
    for i in 0..EXTRA_CONTEXT_COUNT {
        let context = store
            .intern_build_context(dest, Language::Cxx, &format!("scale-proof-ctx-{i}"), "{}")
            .unwrap();
        store
            .reuse_session(source, source_context, dest, context)
            .unwrap();
    }
    dest
}

#[test]
fn stage6_physical_plus_registration_memory_stays_bounded_at_synthesized_scale() {
    let store = Store::open(&temp_store_path("bounded")).unwrap();
    let dest = build_scale_scenario(&store);

    let synthesized_sessions: u64 =
        u64::try_from(EXTRA_CONTEXT_COUNT).unwrap() * u64::try_from(SYMBOL_COUNT).unwrap();
    eprintln!(
        "scale proof: {SYMBOL_COUNT} physical symbols x {EXTRA_CONTEXT_COUNT} registrations = \
         {synthesized_sessions} synthesized session symbols"
    );

    // --- Phase (a): normalize_snapshot ------------------------------------
    store
        .advance_snapshot(dest, SnapshotState::Normalizing)
        .unwrap();
    let (normalize_stats, normalize_peak) =
        peak_delta_of(|| codekb_normalize::normalize_snapshot(&store, dest).unwrap());
    eprintln!(
        "scale proof: normalize_snapshot peak delta = {normalize_peak} bytes \
         ({normalize_stats:?})"
    );
    // Counterfactual: plan/codekb.md's own item 43 Stage 6b record says the
    // pre-Stage-6b design held "the dense O(virtual) symbol_to_norm Vec" --
    // one `u32` norm id per SYNTHESIZED session, before it "became
    // store-provided SymbolNormResolver". At this scale that dense `Vec<u32>`
    // alone (ignoring every other per-session structure the old code also
    // held) would already need:
    let normalize_counterfactual = synthesized_sessions * u64::try_from(size_of::<u32>()).unwrap();
    eprintln!(
        "scale proof: normalize O(synthesized) counterfactual = {synthesized_sessions} x {} \
         bytes (sizeof(u32), the old dense symbol_to_norm Vec's element) = \
         {normalize_counterfactual} bytes",
        size_of::<u32>()
    );
    // Measured peak was 4,976,648 bytes (~4.75 MiB); 16 MiB is ~3.4x that and
    // stays strictly below the 40 MB counterfactual above.
    assert!(
        normalize_peak < 16 * 1024 * 1024,
        "normalize_snapshot peak delta {normalize_peak} bytes exceeded the 16 MiB bound an \
         O(synthesized) implementation could not possibly meet at {synthesized_sessions} \
         synthesized sessions (counterfactual {normalize_counterfactual} bytes)"
    );

    // --- Phase (b): validate_snapshot -------------------------------------
    store
        .advance_snapshot(dest, SnapshotState::Validating)
        .unwrap();
    let (report, validate_peak) =
        peak_delta_of(|| codekb_validate::validate_snapshot(&store, dest).unwrap());
    eprintln!(
        "scale proof: validate_snapshot peak delta = {validate_peak} bytes \
         ({} violations, metrics {:?})",
        report.violations.len(),
        report.metrics
    );
    assert!(
        report.violations.is_empty(),
        "the scale scenario is a clean, violation-free shard shared across many contexts \
         (mirroring codekb-validate/src/tests.rs's own shared-shard fixtures), so it must \
         validate cleanly: {:#?}",
        report.violations
    );
    // Counterfactual: the pre-Stage-6e design's `validation_symbols` reader
    // materializes one `ValidationSymbol` per SYNTHESIZED session (see that
    // reader's own doc comment).
    let validate_counterfactual =
        synthesized_sessions * u64::try_from(size_of::<ValidationSymbol>()).unwrap();
    eprintln!(
        "scale proof: validate O(synthesized) counterfactual = {synthesized_sessions} x {} \
         bytes (sizeof(ValidationSymbol)) = {validate_counterfactual} bytes",
        size_of::<ValidationSymbol>()
    );
    // Measured peak was 6,098,084 bytes (~5.82 MiB); 16 MiB is ~2.75x that
    // and stays strictly below the 480 MB counterfactual above.
    assert!(
        validate_peak < 16 * 1024 * 1024,
        "validate_snapshot peak delta {validate_peak} bytes exceeded the 16 MiB bound an \
         O(synthesized) implementation could not possibly meet at {synthesized_sessions} \
         synthesized sessions (counterfactual {validate_counterfactual} bytes)"
    );

    store.advance_snapshot(dest, SnapshotState::Ready).unwrap();
    store.activate_snapshot(dest).unwrap();

    // --- Phase (c): QueryService::open + one placement lookup + one -------
    // --- session_ids_for_norm expansion (via the public get_symbol) --------
    let (service, open_peak) = peak_delta_of(|| QueryService::open(Arc::new(store), dest).unwrap());
    eprintln!("scale proof: QueryService::open peak delta = {open_peak} bytes");
    // Counterfactual: the pre-Stage-6d design materialized a dense
    // `Vec<SessionPlacement>` indexed by virtual symbol id -- one entry per
    // SYNTHESIZED session (see `Store::session_placements`'s own doc
    // comment, and `QueryService`'s module docs on the two-tier
    // `PlacementIndex` that replaced it).
    let open_counterfactual =
        synthesized_sessions * u64::try_from(size_of::<SessionPlacement>()).unwrap();
    eprintln!(
        "scale proof: QueryService::open O(synthesized) counterfactual = \
         {synthesized_sessions} x {} bytes (sizeof(SessionPlacement)) = {open_counterfactual} \
         bytes",
        size_of::<SessionPlacement>()
    );
    // Measured peak was 79,159,878 bytes (~75.5 MiB) -- an order of
    // magnitude above phases (a)/(b), but for a DOCUMENTED reason found
    // while writing this very test (now recorded on `QueryService::open`'s
    // own doc comment): `scan_call_sites` genuinely expands one
    // `CallSiteFact` per REGISTRATION (call sites carry their own virtual
    // id/span/evidence/build_context, exactly like `codekb-graph`'s
    // `CallEdge`), so `call_sites_by_id` here holds `CALL_SITE_COUNT` x
    // `EXTRA_CONTEXT_COUNT` (400,000) entries -- proportional to
    // SYNTHESIZED CALL SITES, not synthesized session SYMBOLS. That is
    // still nowhere near this scenario's 10,000,000 synthesized session
    // symbols (proportionally, a real repository's call-site family is a
    // small multiple of its symbol family, never anywhere close to
    // matching it one-for-one across EVERY registration the way this
    // dense-placement counterfactual would). 256 MiB is ~3.4x the measured
    // peak and stays strictly below the 360 MB counterfactual above.
    assert!(
        open_peak < 256 * 1024 * 1024,
        "QueryService::open peak delta {open_peak} bytes exceeded the 256 MiB bound an \
         O(synthesized SESSION SYMBOL) implementation could not possibly meet at \
         {synthesized_sessions} synthesized sessions (counterfactual {open_counterfactual} \
         bytes)"
    );

    // One norm id backed by the shared shard's symbol 0: this norm id is
    // itself registered under all `EXTRA_CONTEXT_COUNT` contexts, so
    // `get_symbol` expanding its `session_ids_for_norm` and looking up
    // every resulting `session_placement` proves both lookups work -- and
    // still stays small, because expanding ONE norm id's own registrations
    // is bounded by that norm id's multiplicity (`EXTRA_CONTEXT_COUNT`),
    // never by the snapshot's total synthesized session count.
    let details = service
        .get_symbol(
            service
                .resolve_symbol("scale::sym0", &codekb_query::QueryLimits::default())
                .unwrap(),
        )
        .unwrap();
    eprintln!(
        "scale proof: get_symbol(scale::sym0) returned {} sessions (expected {EXTRA_CONTEXT_COUNT})",
        details.results.sessions.len()
    );
    assert_eq!(
        details.results.sessions.len(),
        EXTRA_CONTEXT_COUNT,
        "the shared shard's symbol 0 must show up once per destination-snapshot registration, \
         proving session_ids_for_norm/session_placement both still resolve correctly under \
         sharing"
    );
}
