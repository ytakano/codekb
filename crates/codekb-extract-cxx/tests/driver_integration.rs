//! Integration test: builds the real `codekb-clang-driver` (if it is not
//! already built or pinned via `$CODEKB_CLANG_DRIVER`) and runs it through
//! [`run_driver`] against two of the shared `fixtures/cxx` projects, over
//! its real stdout/stderr pipes and real process lifecycle.
//!
//! This complements `tests/wire_conformance.rs`, which proves the wire
//! contract with hand-assembled bytes and never spawns a process; this
//! test proves the actual driver binary and `run_driver`'s process
//! management agree with that contract end-to-end.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::Path;
use std::sync::{Arc, Once};

use codekb_extract_cxx::{
    DRIVER_ENV_VAR, DriverConfig, ExtractCxxError, KnownBlocks, locate_driver,
    probe_extractor_version, run_driver,
};
use codekb_fixtures::{Fixture, FixtureLanguage};
use codekb_schema::{
    BuildContextId, CallSiteFact, CandidateCompleteness, DiagnosticSeverity, DispatchKind,
    EdgeModality, FactBatch, Language, PROTOCOL_VERSION, RelationKind, Resolution,
    ResolutionFailure, SCHEMA_VERSION, SymbolFact, SymbolId, SymbolKind, TypeFact, TypeId,
};

static BUILD_ONCE: Once = Once::new();

/// Invokes `tools/build-clang-driver.sh`, panicking if it fails. Called
/// through [`BUILD_ONCE`] so concurrently running tests share one build
/// rather than racing to build it multiple times.
fn build_driver(repo_root: &Path) {
    let script = repo_root.join("tools").join("build-clang-driver.sh");
    let status = std::process::Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
    assert!(
        status.success(),
        "{} exited with {status}",
        script.display()
    );
}

/// Resolves a [`DriverConfig`] for the real `codekb-clang-driver`,
/// building it first if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_config() -> DriverConfig {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && locate_driver(Some(&repo_root)).is_none() {
        BUILD_ONCE.call_once(|| build_driver(&repo_root));
    }
    let binary = locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found at the default build location after \
             running tools/build-clang-driver.sh, and {DRIVER_ENV_VAR} is unset"
        )
    });
    DriverConfig::new(binary)
}

/// Loads fixture `name` under `fixtures/cxx/` and its parsed
/// `expected/facts.toml`, via the shared `codekb-fixtures` harness (the same
/// one the eventual golden-fixture test suite, plan Phase 6, will use).
fn find_cxx_fixture(name: &str) -> Fixture {
    let repo_root = codekb_fixtures::repo_root();
    codekb_fixtures::discover(&repo_root)
        .expect("fixtures/ discoverable and every expected/facts.toml parses")
        .into_iter()
        .find(|fixture| fixture.language == FixtureLanguage::Cxx && fixture.name == name)
        .unwrap_or_else(|| panic!("no fixtures/cxx/{name} fixture found"))
}

/// Looks up the [`SymbolFact`] with dense id `id` in `batch`, panicking if
/// `id` is not present -- every `SymbolId` a batch's own call
/// sites/targets/relations reference must resolve within that same batch.
fn symbol_by_id(batch: &FactBatch, id: SymbolId) -> &SymbolFact {
    batch
        .symbols
        .iter()
        .find(|symbol| symbol.id == id)
        .unwrap_or_else(|| panic!("symbol {id:?} not found among the batch's own symbols"))
}

/// Resolves `type_id` through `batch`'s own type table (task 1's type
/// table: `CallSiteFact::receiver_type` is a `TypeId`, not a `SymbolId`,
/// distinct from the symbol table `symbol_by_id` resolves), panicking if
/// `type_id` is not present.
fn type_by_id(batch: &FactBatch, type_id: TypeId) -> &TypeFact {
    batch
        .types
        .iter()
        .find(|type_fact| type_fact.id == type_id)
        .unwrap_or_else(|| panic!("type {type_id:?} not found among the batch's own types"))
}

/// Finds the single call site in `batch` whose caller resolves to
/// `caller_path` and for which `matches` returns true, panicking if zero or
/// more than one such call site exists. Several fixtures below have more
/// than one call site sharing a caller (e.g. `dynamic_loading`'s
/// `app::use_dlopen` also calls `dlopen`/`dlsym` directly), so `matches`
/// disambiguates by dispatch/resolution rather than caller alone.
fn find_call_site<'a>(
    batch: &'a FactBatch,
    caller_path: &str,
    matches: impl Fn(&CallSiteFact) -> bool,
) -> &'a CallSiteFact {
    let candidates: Vec<&CallSiteFact> = batch
        .call_sites
        .iter()
        .filter(|site| {
            symbol_by_id(batch, site.caller).qualified_name == caller_path && matches(site)
        })
        .collect();
    assert_eq!(
        candidates.len(),
        1,
        "expected exactly one matching call site from `{caller_path}`, got {candidates:#?}"
    );
    candidates[0]
}

/// A fresh, never-populated registry: nothing in this file exercises
/// per-header-dedup interning, so this is the neutral choice for every
/// `run_driver` call.
fn no_known_blocks() -> Arc<KnownBlocks> {
    Arc::new(KnownBlocks::default())
}

/// Runs the driver against fixture `name`'s main file, asserting the
/// session succeeded and produced exactly one non-empty `Facts` batch.
/// Returns that batch.
fn run_driver_expect_one_batch(name: &str, main_file_relative: &str) -> (Fixture, FactBatch) {
    let config = driver_config();
    let fixture = find_cxx_fixture(name);
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join(main_file_relative);

    let mut extraction = run_driver(
        &config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect("run_driver completes a protocol session for a clean fixture");

    assert_eq!(extraction.header.language, Language::Cxx);
    assert_eq!(extraction.header.protocol_version, PROTOCOL_VERSION);
    assert_eq!(extraction.header.schema_version, SCHEMA_VERSION);
    assert!(
        !extraction.summary.failed,
        "{name}.cpp is valid C++ and must not be reported failed: {:?}",
        extraction.summary
    );
    assert_eq!(
        extraction.groups.len(),
        1,
        "expected exactly one FactsGroup for {name}, got {:?}",
        extraction.groups
    );
    let batch = extraction
        .groups
        .remove(0)
        .batch
        .expect("a fresh, empty known_blocks never drops the sole group's batch");
    (fixture, batch)
}

/// plan/codekb.md's live extractor-version staleness fix:
/// `--print-extractor-version` (via [`probe_extractor_version`]) must report
/// exactly the same version this driver stamps on every extraction
/// session's own protocol header ([`codekb_schema::ExtractorOutputHeader::extractor_version`]),
/// so `codekb update`'s decide-time comparison against a previously
/// recorded run and the header's own field can never silently drift apart.
/// Asserted against whatever the real driver binary reports right now --
/// never a hardcoded literal -- so a future version bump does not break
/// this test.
#[test]
fn print_extractor_version_matches_the_extraction_session_header() {
    let repo_root = codekb_fixtures::repo_root();
    let probed = probe_extractor_version(Some(&repo_root))
        .expect("the real driver must report a version via --print-extractor-version");
    assert!(!probed.is_empty());

    // `run_driver_expect_one_batch` discards the header, so this calls
    // `run_driver` directly instead, to keep the header in hand for the
    // comparison below.
    let config = driver_config();
    let fixture = find_cxx_fixture("member_calls");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join("src/member_calls.cpp");
    let extraction = run_driver(
        &config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect("run_driver completes a protocol session for a clean fixture");

    assert_eq!(
        extraction.header.extractor_version, probed,
        "--print-extractor-version must match the version stamped on a real extraction \
         session's own header"
    );
}

#[test]
fn member_calls_fixture_extracts_cleanly() {
    let (fixture, batch) = run_driver_expect_one_batch("member_calls", "src/member_calls.cpp");

    // The files table must declare the fixture's own source file (task 2).
    assert!(
        batch
            .files
            .iter()
            .any(|file| Path::new(&file.relative_path).ends_with("member_calls.cpp")),
        "expected the files table to include member_calls.cpp, got {:?}",
        batch.files
    );

    // Every `[[symbol]]` the fixture's expected/facts.toml asserts must be
    // present among the extracted symbols' qualified names, with a
    // definition when `has_definition = true` is asserted.
    for expected in &fixture.expected.symbols {
        let matches: Vec<&SymbolFact> = batch
            .symbols
            .iter()
            .filter(|symbol| symbol.qualified_name == expected.path)
            .collect();
        assert!(
            !matches.is_empty(),
            "expected symbol `{}` not found; extracted qualified names: {:?}",
            expected.path,
            batch
                .symbols
                .iter()
                .map(|symbol| &symbol.qualified_name)
                .collect::<Vec<_>>()
        );
        if expected.has_definition == Some(true) {
            assert!(
                matches.iter().any(|symbol| symbol.definition.is_some()),
                "expected symbol `{}` to have a definition",
                expected.path
            );
        }
    }

    // Every exact `[[call]]` must have a matching call site: a caller
    // resolving to the expected qualified name, with a must-target for
    // every expected target symbol.
    for expected_call in &fixture.expected.calls {
        assert_eq!(
            expected_call.resolution, "exact",
            "this driver only ever emits Resolution::Exact call sites this task"
        );
        assert_eq!(expected_call.dispatch, "direct");

        let site = batch
            .call_sites
            .iter()
            .find(|site| symbol_by_id(&batch, site.caller).qualified_name == expected_call.caller)
            .unwrap_or_else(|| {
                panic!(
                    "no call site found whose caller is `{}`; callers seen: {:?}",
                    expected_call.caller,
                    batch
                        .call_sites
                        .iter()
                        .map(|site| &symbol_by_id(&batch, site.caller).qualified_name)
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(site.dispatch, DispatchKind::Direct);
        assert_eq!(site.resolution, Resolution::Exact);

        for expected_target in &expected_call.targets {
            assert_eq!(expected_target.modality, "must");
            let has_target = batch.call_targets.iter().any(|target| {
                target.call_site == site.id
                    && symbol_by_id(&batch, target.target).qualified_name == expected_target.symbol
                    && target.modality == EdgeModality::Must
            });
            assert!(
                has_target,
                "expected a must-target `{}` for the call site from `{}`",
                expected_target.symbol, expected_call.caller
            );
        }
    }
}

/// Overload disambiguation (docs/semantic-model.md section 4.3): two
/// overloads of `app::f` share one `semantic_path`
/// (`fixtures/cxx/overload_resolution/expected/facts.toml`'s
/// `"app::f(int)"`/`"app::f(double)"` paths encode a signature suffix this
/// driver's `semantic_path` deliberately omits -- disambiguation lives in
/// `signature_fingerprint` instead, see facts.hpp/extractor.cpp). Full
/// reconciliation of the suffixed expected paths against extracted facts is
/// the Phase 6 golden-fixture harness's job (task 18); this test only
/// checks the structural properties this driver is actually responsible
/// for: two distinct fingerprints, and a call resolving to one of them.
#[test]
fn overload_resolution_fixture_disambiguates_by_fingerprint() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("overload_resolution", "src/overload_resolution.cpp");

    let overloads: Vec<&SymbolFact> = batch
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == "app::f")
        .collect();
    assert_eq!(
        overloads.len(),
        2,
        "expected exactly two `app::f` overloads, got {overloads:#?}"
    );
    assert_ne!(
        overloads[0].stable_key.signature_fingerprint,
        overloads[1].stable_key.signature_fingerprint,
        "the two overloads must have distinct signature fingerprints"
    );

    let call_sites: Vec<_> = batch
        .call_sites
        .iter()
        .filter(|site| symbol_by_id(&batch, site.caller).qualified_name == "app::call_site")
        .collect();
    assert_eq!(
        call_sites.len(),
        1,
        "expected exactly one call site from app::call_site, got {call_sites:#?}"
    );
    let site = call_sites[0];
    assert_eq!(site.dispatch, DispatchKind::Direct);
    assert_eq!(site.resolution, Resolution::Exact);

    let targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .collect();
    assert_eq!(
        targets.len(),
        1,
        "expected exactly one must-target for the resolved overload call"
    );
    assert_eq!(targets[0].modality, EdgeModality::Must);

    let target_symbol = symbol_by_id(&batch, targets[0].target);
    assert!(
        target_symbol.display_name.contains('f'),
        "resolved target's display name should be `f`, got {:?}",
        target_symbol.display_name
    );
    assert!(
        overloads
            .iter()
            .any(|overload| overload.id == target_symbol.id),
        "the resolved call target must be one of the two `app::f` overloads"
    );
}

#[test]
fn parse_failure_fixture_reports_a_failed_summary_and_an_error_diagnostic() {
    let config = driver_config();
    let fixture = codekb_fixtures::repo_root().join("fixtures/cxx/parse_failure");
    let compile_commands = fixture.join("compile_commands.json");
    let main_file = fixture.join("src/broken.cpp");

    let extraction = run_driver(
        &config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect(
        "run_driver is Ok even when the translation unit fails to parse: \
             that failure is data on Done.failed, not a process error",
    );

    assert!(
        extraction.summary.failed,
        "broken.cpp does not parse and must be reported failed"
    );
    assert!(
        extraction
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error),
        "expected at least one error-severity diagnostic, got {:?}",
        extraction.diagnostics
    );
}

/// Dispatch semantics (docs/semantic-model.md sections 3, 6): a virtual
/// call through a non-final receiver becomes a `CandidateSet` complete
/// within this build context, listing the declared method plus every
/// override visible in the TU; a virtual call through a receiver whose
/// static type is `final` devirtualizes to a single exact `must` target.
/// `fixtures/cxx/virtual_override/expected/facts.toml` asserts both shapes
/// from the same fixture.
#[test]
fn virtual_override_fixture_produces_candidate_set_and_devirtualized_exact_call() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("virtual_override", "src/virtual_override.cpp");

    let candidate_site = find_call_site(&batch, "app::invoke", |site| {
        site.dispatch == DispatchKind::CxxVirtual && !site.resolution.is_exact()
    });
    assert_eq!(
        candidate_site.resolution,
        Resolution::CandidateSet(CandidateCompleteness::CompleteWithinBuildContext),
        "a virtual call through a non-final receiver must be a candidate set complete \
         within this build context"
    );
    let declared_target = candidate_site
        .declared_target
        .unwrap_or_else(|| panic!("expected a declared_target on {candidate_site:?}"));
    assert_eq!(
        symbol_by_id(&batch, declared_target).qualified_name,
        "app::Base::run"
    );
    let receiver_type = candidate_site
        .receiver_type
        .unwrap_or_else(|| panic!("expected a receiver_type on {candidate_site:?}"));
    assert_eq!(type_by_id(&batch, receiver_type).name, "app::Base");

    let expected_may_targets = [
        "app::Base::run",
        "app::DerivedA::run",
        "app::DerivedB::run",
        "app::FinalDerived::run",
    ];
    for expected in expected_may_targets {
        let has_target = batch.call_targets.iter().any(|target| {
            target.call_site == candidate_site.id
                && symbol_by_id(&batch, target.target).qualified_name == expected
                && target.modality == EdgeModality::May
        });
        assert!(
            has_target,
            "expected a may-target `{expected}` on the app::invoke candidate set, targets: {:?}",
            batch
                .call_targets
                .iter()
                .filter(|target| target.call_site == candidate_site.id)
                .map(|target| (
                    symbol_by_id(&batch, target.target).qualified_name.as_str(),
                    target.modality
                ))
                .collect::<Vec<_>>()
        );
    }
    let candidate_target_count = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == candidate_site.id)
        .count();
    assert_eq!(
        candidate_target_count, 4,
        "expected exactly the 4 may-targets above, no more"
    );

    let exact_site = find_call_site(&batch, "app::invoke_final", |site| {
        site.dispatch == DispatchKind::CxxVirtual
    });
    assert_eq!(exact_site.resolution, Resolution::Exact);
    let exact_receiver_type = exact_site
        .receiver_type
        .unwrap_or_else(|| panic!("expected a receiver_type on {exact_site:?}"));
    assert_eq!(
        type_by_id(&batch, exact_receiver_type).name,
        "app::FinalDerived"
    );
    let exact_targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == exact_site.id)
        .collect();
    assert_eq!(
        exact_targets.len(),
        1,
        "a devirtualized exact call must have exactly one target"
    );
    assert_eq!(exact_targets[0].modality, EdgeModality::Must);
    assert_eq!(
        symbol_by_id(&batch, exact_targets[0].target).qualified_name,
        "app::FinalDerived::run"
    );
}

/// Dispatch semantics: a call through a function-pointer *parameter* has no
/// local initializer to resolve, so it stays `Unresolved` with reason
/// `unknown_function_pointer_target` and carries no call targets
/// (`fixtures/cxx/function_pointers`).
#[test]
fn function_pointers_fixture_reports_unresolved_function_pointer_target() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("function_pointers", "src/function_pointers.cpp");

    let site = find_call_site(&batch, "app::call_through", |site| {
        site.dispatch == DispatchKind::FunctionPointer
    });
    assert_eq!(
        site.resolution,
        Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget)
    );
    assert!(site.declared_target.is_none());
    assert!(site.receiver_type.is_none());
    assert!(
        !batch
            .call_targets
            .iter()
            .any(|target| target.call_site == site.id),
        "an unresolved call site must carry no call targets"
    );
}

/// Dispatch semantics: a function-pointer value sourced from `dlsym`
/// (through a `reinterpret_cast`, per the local-init heuristic) is
/// `Unresolved` with the more specific `unsupported_dynamic_loading`
/// reason, not the generic `unknown_function_pointer_target`
/// (`fixtures/cxx/dynamic_loading`).
#[test]
fn dynamic_loading_fixture_reports_unsupported_dynamic_loading() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("dynamic_loading", "src/dynamic_loading.cpp");

    let site = find_call_site(&batch, "app::use_dlopen", |site| {
        site.resolution.is_unresolved()
    });
    assert_eq!(site.dispatch, DispatchKind::FunctionPointer);
    assert_eq!(
        site.resolution,
        Resolution::Unresolved(ResolutionFailure::UnsupportedDynamicLoading)
    );
}

/// Macro provenance (docs/semantic-model.md section 6, `MacroGenerated`): a
/// call site whose syntax exists only inside a macro expansion reports
/// `DispatchKind::MacroGenerated` regardless of what dispatch it would
/// otherwise have had, while its underlying resolution is unaffected
/// (`fixtures/cxx/macros`: the expansion resolves exactly, to `app::add`).
#[test]
fn macros_fixture_emits_macro_generated_exact_call() {
    let (_fixture, batch) = run_driver_expect_one_batch("macros", "src/macros.cpp");

    let site = find_call_site(&batch, "app::use_macro", |site| {
        site.dispatch == DispatchKind::MacroGenerated
    });
    assert_eq!(site.resolution, Resolution::Exact);
    let targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .collect();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].modality, EdgeModality::Must);
    assert_eq!(
        symbol_by_id(&batch, targets[0].target).qualified_name,
        "app::add"
    );

    assert!(
        batch
            .symbols
            .iter()
            .any(|symbol| symbol.qualified_name == "CALL_ADD" && symbol.kind == SymbolKind::Macro),
        "expected a Macro-kind symbol for CALL_ADD, got {:?}",
        batch
            .symbols
            .iter()
            .map(|symbol| (&symbol.qualified_name, symbol.kind))
            .collect::<Vec<_>>()
    );
}

/// Templates (docs/semantic-model.md section 5.2): an explicit full
/// specialization `specializes` its primary template, and a call resolved
/// against the specialization is exact
/// (`fixtures/cxx/explicit_specialization`).
#[test]
fn explicit_specialization_fixture_emits_specializes_and_exact_call() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("explicit_specialization", "src/explicit_specialization.cpp");

    let has_specializes = batch.relations.iter().any(|relation| {
        relation.kind == RelationKind::Specializes
            && symbol_by_id(&batch, relation.subject).qualified_name == "app::Describe<int>"
            && symbol_by_id(&batch, relation.object).qualified_name == "app::Describe"
    });
    assert!(
        has_specializes,
        "expected a specializes edge from app::Describe<int> to app::Describe, relations: {:?}",
        batch
            .relations
            .iter()
            .map(|relation| (
                symbol_by_id(&batch, relation.subject)
                    .qualified_name
                    .as_str(),
                relation.kind,
                symbol_by_id(&batch, relation.object)
                    .qualified_name
                    .as_str(),
            ))
            .collect::<Vec<_>>()
    );

    let site = find_call_site(&batch, "app::use_describe", |site| {
        site.resolution.is_exact()
    });
    assert_eq!(site.dispatch, DispatchKind::Direct);
    let targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .collect();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].modality, EdgeModality::Must);
    assert_eq!(
        symbol_by_id(&batch, targets[0].target).qualified_name,
        "app::Describe<int>::value"
    );
}

/// Dispatch semantics: a call through a pointer-to-member-function becomes
/// a `CandidateSet` whose completeness is `Unknown` (member-pointer value
/// flow is not tracked), listing every same-signature method of the
/// pointer's class (`fixtures/cxx/member_pointers`).
#[test]
fn member_pointers_fixture_produces_unknown_candidate_set() {
    let (_fixture, batch) =
        run_driver_expect_one_batch("member_pointers", "src/member_pointers.cpp");

    let site = find_call_site(&batch, "app::call_member", |site| {
        site.dispatch == DispatchKind::CxxMemberPointer
    });
    assert_eq!(
        site.resolution,
        Resolution::CandidateSet(CandidateCompleteness::Unknown)
    );
    let receiver_type = site
        .receiver_type
        .unwrap_or_else(|| panic!("expected a receiver_type on {site:?}"));
    assert_eq!(type_by_id(&batch, receiver_type).name, "app::Widget");

    let expected_may_targets = ["app::Widget::value", "app::Widget::other"];
    for expected in expected_may_targets {
        let has_target = batch.call_targets.iter().any(|target| {
            target.call_site == site.id
                && symbol_by_id(&batch, target.target).qualified_name == expected
                && target.modality == EdgeModality::May
        });
        assert!(
            has_target,
            "expected a may-target `{expected}` on the member-pointer call site"
        );
    }
    let target_count = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .count();
    assert_eq!(
        target_count, 2,
        "expected exactly the 2 may-targets above, no more"
    );
}

/// Type-position `references` (plan/codekb.md item 33): the positive cases
/// (parameter/return/local-variable/nested-template-argument/field/alias/
/// global-variable/qualified-name types) are asserted through the generic
/// checker against `fixtures/cxx/type_position_references/expected/facts.toml`
/// (`codekb-fixtures`'s own golden-suite test, `crates/codekb-fixtures/tests/
/// matrix.rs` registers the fixture). The two negatives below cannot be
/// expressed by that subset-matching checker (it only fails on absence, not
/// presence) and are asserted here instead, against the same fixture's
/// source.
#[test]
fn type_position_references_fixture_drops_self_type_and_base_specifier_mentions() {
    let (_fixture, batch) = run_driver_expect_one_batch(
        "type_position_references",
        "src/type_position_references.cpp",
    );

    // Self-type drop: `Container::self`'s own return type re-mentions
    // `Container` -- must not also become a `references` self-edge
    // alongside the `contains` edge from `Container` to `self` that already
    // exists.
    assert!(
        !batch.relations.iter().any(|relation| {
            relation.kind == RelationKind::References
                && symbol_by_id(&batch, relation.subject).qualified_name == "app::Container"
                && symbol_by_id(&batch, relation.object).qualified_name == "app::Container"
        }),
        "app::Container must not carry a self-referencing `references` relation"
    );

    // Base-class specifier: `inherits` only, never `references`, even
    // though `Derived`'s own type-context frame is active while its base
    // specifier list is traversed.
    assert!(
        !batch.relations.iter().any(|relation| {
            relation.kind == RelationKind::References
                && symbol_by_id(&batch, relation.subject).qualified_name == "app::Derived"
                && symbol_by_id(&batch, relation.object).qualified_name == "app::Base"
        }),
        "app::Derived's base-class specifier must not also carry a `references` relation \
         to app::Base (only `inherits`)"
    );
}

/// Resource limits (plan/codekb.md Phase 15 security requirement:
/// "Extractor CPU, memory, and time limits"): [`DriverConfig::new`]'s
/// default limits are generous enough that they never break a normal
/// extraction, and an absurdly tiny `RLIMIT_AS` reliably prevents the
/// driver from running at all. Under a 1-byte address-space limit, the
/// forked child's own `execve` cannot even map the new program image, so it
/// dies (empirically, on Linux, to `SIGSEGV` while the dynamic linker tries
/// to run) before ever writing a protocol header -- `run_driver` observes a
/// truncated/empty stdout stream plus a non-zero, signal-terminated exit
/// status, which decodes as [`ExtractCxxError::DriverExit`] rather than
/// [`ExtractCxxError::Spawn`]: `setrlimit` itself succeeds in the child (so
/// `Command::spawn` returns `Ok`), and it is only the subsequent `execve`
/// that fails.
#[test]
fn default_resource_limits_do_not_break_normal_extraction_but_a_tiny_memory_limit_fails() {
    let fixture = find_cxx_fixture("member_calls");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join("src/member_calls.cpp");

    let generous_config = driver_config();
    assert!(
        generous_config.memory_limit_bytes.is_some(),
        "DriverConfig::new must set a default memory limit"
    );
    assert!(
        generous_config.cpu_time_limit_secs.is_some(),
        "DriverConfig::new must set a default CPU time limit"
    );
    let extraction = run_driver(
        &generous_config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    );
    assert!(
        extraction.is_ok(),
        "the default resource limits must not break a normal extraction: {extraction:?}"
    );

    let tiny_limit_config = DriverConfig {
        memory_limit_bytes: Some(1),
        ..generous_config
    };
    let err = run_driver(
        &tiny_limit_config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        None,
        None,
        &no_known_blocks(),
    )
    .expect_err("a 1-byte RLIMIT_AS must prevent the driver from running to completion");
    match err {
        ExtractCxxError::DriverExit { status, .. } => {
            assert!(
                !status.success(),
                "the driver must not exit successfully under a 1-byte memory limit"
            );
        }
        other => panic!("expected DriverExit under a 1-byte memory limit, got {other:?}"),
    }
}

/// Runs the driver against `external_header_filter`'s `repo/src/main.cpp`
/// with `--repo-root` scoped to its `repo/` subtree, exactly as
/// `external_header_filter_emits_external_facts_on_demand_only` and
/// `external_header_filter_widget_type_reference_gets_no_stub` both need.
/// Factored out so splitting those assertions across two `#[test]`s (kept
/// under clippy's `too_many_lines`) does not require duplicating the
/// driver-invocation boilerplate.
fn run_external_header_filter() -> FactBatch {
    let config = driver_config();
    let fixture = find_cxx_fixture("external_header_filter");
    let compile_commands = fixture.dir.join("compile_commands.json");
    let main_file = fixture.dir.join("repo/src/main.cpp");
    let repo_root = fixture.dir.join("repo");

    let mut extraction = run_driver(
        &config,
        &compile_commands,
        &main_file,
        BuildContextId(0),
        Some(&repo_root),
        None,
        &no_known_blocks(),
    )
    .expect("run_driver completes a protocol session for external_header_filter");
    assert!(
        !extraction.summary.failed,
        "external_header_filter must parse cleanly: {:?}",
        extraction.diagnostics
    );
    assert_eq!(extraction.groups.len(), 1);
    extraction
        .groups
        .remove(0)
        .batch
        .expect("a fresh, empty known_blocks never drops the sole group's batch")
}

/// `--repo-root` (plan/codekb.md item 24, docs/semantic-model.md section
/// 9.1 -- the C++ "external-header volume bound", mirroring
/// codekb-ra-worker's sysroot bound): `fixtures/cxx/external_header_filter`
/// includes a header outside its `repo/` subtree (a sibling directory, via
/// `-Iexternal`). `expected/facts.toml` already asserts the positive half
/// through the generic checker (`ext::compute` exists with
/// `has_definition = false`, and the call from `app::run` resolves to it
/// exactly); this test asserts the two negative halves no expected-facts
/// assertion can express:
///
/// 1. No relation is ever emitted whose own subject is declared *inside*
///    the external header, since a relation located outside repo-root must
///    be dropped entirely, not stubbed.
/// 2. `ext::unused` -- declared in the external header but never referenced
///    from `repo/src/main.cpp` -- does not appear in the extracted facts at
///    all. Emission must be on demand only: an external declaration the
///    traversal merely *visits* while walking the header's AST must not get
///    a stub just from being visited, only from being *referenced* by
///    in-repo code (a call target, `declared_target`, an override/
///    inherits/specializes endpoint reached from an in-repo subject, or a
///    receiver/type reference). `ext::compute` proves the on-demand
///    positive case; `ext::unused` proves the eager-traversal negative case
///    the real-scale Autoware measurement caught (plan/codekb.md item 24:
///    ~1.5M of 1.53M session symbols were external stubs created this way,
///    re-emitting the same ~51.6k distinct declarations ~29x per
///    translation unit, while only ~5k relations/call targets ever
///    referenced one).
#[test]
fn external_header_filter_emits_external_facts_on_demand_only() {
    let batch = run_external_header_filter();

    // File-table paths must be REPO-ROOT relative (or absolute for
    // external files), even though the compile directory is the fixture
    // root, one level ABOVE the repo root. Relativizing against the
    // compile directory instead produced paths like "repo/src/main.cpp"
    // that the incremental updater joined against the repo root, found
    // nothing to hash, and re-extracted forever -- the defect that kept
    // 2,297 of Autoware's 2,592 shards from ever reusing (plan item 24;
    // colcon compiles from build/<pkg>/, so every generated rosidl header
    // was recorded compile-directory-relative).
    assert!(
        batch
            .files
            .iter()
            .any(|file| file.relative_path == "src/main.cpp"),
        "the in-repo main file must be recorded repo-root-relative, got: {:?}",
        batch
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>()
    );

    // The external function is a stub: no definition span, even though
    // it *is* defined (inline) in `external_lib.hpp`.
    let stub = batch
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "ext::compute")
        .expect("ext::compute must still be interned as a stub symbol");
    assert!(
        stub.definition.is_none(),
        "ext::compute is outside --repo-root and must have no definition span"
    );

    // `ext::unused` is declared in the same external header but never named
    // by `repo/src/main.cpp`: it must be completely absent, not merely
    // stub-shaped. `VisitNamedDecl` visits it exactly like `ext::compute`
    // while walking the header's AST -- the only thing distinguishing them
    // is that something in-repo *references* `ext::compute` (the call
    // site), which is what must decide whether a stub is created at all.
    assert!(
        !batch
            .symbols
            .iter()
            .any(|symbol| symbol.qualified_name == "ext::unused"),
        "ext::unused is never referenced from repo code and must not be emitted at all \
         (on-demand-only emission for external declarations), but was found: {:?}",
        batch
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "ext::unused")
    );

    // No relation's subject may be a symbol declared inside the external
    // header: `ensure_symbol` never emits a `contains`/`overrides`/
    // `specializes`/`instantiates` edge for an external decl, so the only
    // way one could appear here is a regression in that gating.
    for relation in &batch.relations {
        let subject = symbol_by_id(&batch, relation.subject);
        assert!(
            subject.qualified_name != "ext" && !subject.qualified_name.starts_with("ext::"),
            "relation {:?} has a subject (`{}`) declared in the external header -- \
             relations located outside --repo-root must be dropped entirely",
            relation.kind,
            subject.qualified_name
        );
    }

    // The call site itself is fully recorded: its own location is in-repo
    // (main.cpp); only its target is the external stub.
    let site = find_call_site(&batch, "app::run", |site| {
        site.dispatch == DispatchKind::Direct
    });
    assert_eq!(site.resolution, Resolution::Exact);
    let targets: Vec<_> = batch
        .call_targets
        .iter()
        .filter(|target| target.call_site == site.id)
        .collect();
    assert_eq!(
        targets.len(),
        1,
        "an exact call site must have exactly one target"
    );
    assert_eq!(
        symbol_by_id(&batch, targets[0].target).qualified_name,
        "ext::compute"
    );
    assert_eq!(targets[0].modality, EdgeModality::Must);
}

/// `app::use_widget`'s parameter type `ext::Widget` is a plan/codekb.md item
/// 33 type-position mention of an external type: unlike `ext::compute` (an
/// on-demand call-target stub, asserted in
/// `external_header_filter_emits_external_facts_on_demand_only`), this must
/// produce NO stub at all -- external-ness is decided before `ensure_symbol`
/// ever runs for a type-position mention specifically
/// (`SemanticVisitor::handle_type_position_reference`), since STL/ROS/Boost/
/// Eigen-shaped type mentions are far more numerous than call targets (see
/// `external_lib.hpp`'s doc comment on `Widget`).
#[test]
fn external_header_filter_widget_type_reference_gets_no_stub() {
    let batch = run_external_header_filter();

    assert!(
        !batch
            .symbols
            .iter()
            .any(|symbol| symbol.qualified_name == "ext::Widget"),
        "ext::Widget is only ever mentioned in type position and must not be emitted at all, \
         but was found: {:?}",
        batch
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "ext::Widget")
    );
    assert!(
        !batch.relations.iter().any(|relation| {
            relation.kind == RelationKind::References
                && symbol_by_id(&batch, relation.subject).qualified_name == "app::use_widget"
        }),
        "app::use_widget must not carry a references relation to the external ext::Widget"
    );
}
