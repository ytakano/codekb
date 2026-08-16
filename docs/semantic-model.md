# codekb Semantic Model

This document is the normative definition of every semantic concept codekb stores,
derives, or reports. Extractors, the normalizer, the validator, the inference rules,
and the query surface must agree with this document; when code and this document
disagree, one of them has a bug that must be fixed before the discrepancy ships.

Companion documents: `plan/codekb.md` (roadmap and architecture),
`fixtures/` (executable examples with expected facts).

## 1. Foundational principles

1. **Compiler authority.** A fact is stored with the strongest authority that actually
   produced it. Syntax-derived guesses are never labeled compiler-resolved.
2. **Build-context isolation.** Every base fact belongs to exactly one build context.
   Facts from different contexts merge only through explicit cross-context queries.
3. **Explicit uncertainty.** Resolution state, candidate completeness, and edge
   modality are stored, never inferred by consumers. Unknown information stays
   visible as records with reasons.
4. **Evidence.** Every base fact carries evidence (span, context, extractor,
   authority). Every derived result is traceable to base facts.
5. **Monotone uncertainty.** A derived result is never stronger than its weakest
   input.
6. **Determinism.** Fixed repository state + build context + extractor version +
   configuration produce byte-identical normalized facts.

## 2. Build contexts

A build context is the identity of one compiler invocation environment. Facts are
comparable only within one build context.

### 2.1 C++ build-context identity

A C++ build context is one translation unit under one compile command. Identity
fields (all participate in the context hash):

| Field | Source |
|---|---|
| main source file | compile_commands.json entry |
| compiler executable and version | resolved from the command |
| working directory | compile_commands.json |
| target triple | command flags or compiler default |
| language standard | `-std=` or compiler default |
| include search paths (ordered) | `-I`, `-isystem`, `-iquote`, sysroot |
| preprocessor definitions (ordered) | `-D`, `-U` |
| sysroot | `--sysroot` or default |
| module settings | `-fmodules*` flags |
| compile-command hash | hash of the normalized full command |

Flag normalization (GCC-only flag translation/removal, driver-mode resolution,
builtin include injection) happens **before** hashing, so the context identity is the
normalized command that Clang actually runs.

### 2.2 Rust build-context identity

A Rust build context is one crate instance: one crate compiled with one
configuration. Identity fields:

| Field | Source |
|---|---|
| package id and target (lib/bin/test/example) | cargo metadata |
| toolchain (rustc version, channel) | rustc -vV |
| target triple | build configuration |
| enabled features (sorted set) | resolved feature graph |
| active cfg values | rustc --print cfg + crate-level cfg |
| dependency graph fingerprint | Cargo.lock subset reachable from the crate |
| proc-macro configuration | whether expansion ran, proc-macro crate versions |
| build-script output fingerprint | hash of OUT_DIR-relevant env/output, when run |

The same source file included in two crate instances (e.g. a `#[path]` include, or a
crate built once as a dependency and once as a test target) produces separate facts
in separate contexts.

### 2.3 Default build-context selection

When the user does not configure contexts explicitly:

* **C++**: the single configuration in `compile_commands.json`. If the database mixes
  configurations (same file compiled multiple ways), extraction indexes each entry as
  its own context but `codekb init` requires the user to designate one default
  context set for queries.
* **Rust**: default features, host target triple, the checked-in `Cargo.lock`, and
  the `lib` target of each workspace member, plus `bin` targets of the top-level
  package — or, in a virtual workspace (no root package), `bin` targets of every
  workspace member, since otherwise bin-only members would never be indexed.

Every additional feature set, target triple, or C++ configuration is an explicit
opt-in and produces its own contexts. Queries default to the default context set.
For Rust, `[[rust.contexts]]` in `config.toml` is that opt-in mechanism: each entry
names one feature/target configuration to index, and a non-empty list replaces
(does not add to) the implicit default.

A `[[rust.contexts]]` entry's `packages` field additionally selects which Cargo
packages that context builds, like `cargo build -p`. Cargo resolves an entire
workspace as one feature-unification unit unless a build is scoped to a package
selection, so two workspace members with mutually exclusive feature requirements
(e.g. two architecture-specific members of an embedded-kernel workspace) end up
built with the *union* of both members' features on a dependency they share —
`packages` defeats that on the discovery side by restricting which packages/
targets become contexts to the selected packages' closure
(`codekb_build_rust::context::discover_contexts`) — this restriction is fully
effective. Empty (the default) means whole-workspace unification is this
context's truth, unchanged from a repository with no `packages` configured at
all.

`codekb-ra-worker`'s `--select` flag *attempts* the same correction one layer
deeper, inside rust-analyzer's own crate graph, for a shared dependency that a
non-selected workspace member also reaches (the awkernel case: a package
outside the selection still contributes its feature requirements to a
dependency the selection *does* reach). **This currently does not work**
against the pinned `ra_ap_project_model` 0.0.345: the `cfg_overrides` diff
computed to disable the excess `feature="..."` atom is applied before that
atom is (re-)inserted from cargo's own unified resolution, so it never
survives crate-graph construction — see `codekb-ra-worker::resolve`'s module
doc comment ("Known limitation") for the exact call sites, and
`codekb-ra-worker/tests/selection_overrides.rs` for the hermetic regression
test that pins this actual (not intended) behavior. The worker degrades
safely rather than silently: a survived atom surfaces as a `Warning`
diagnostic on the affected extractor run rather than a silently wrong fact
set.

Every default Rust context additionally evaluates `cfg(test)` as enabled
(`codekb-ra-worker::workspace::load_workspace`'s `CargoConfig::set_test`,
applied unconditionally to every locally-owned crate instance it loads —
workspace members and path dependencies, never a sysroot or crates.io
dependency). This is a deliberate parity choice with rust-analyzer's own IDE
view of a crate, not a separate "test context": `#[cfg(test)] mod tests {
... }` and its `#[test]`/`#[tokio::test]`-style attributed functions are
indexed like any other code in the same context, rather than requiring a
second, doubled-cost extraction pass. `declares_test` relations (module →
test symbol, section 5.5) are emitted for every such attributed function.
This has an inverse blind spot, symmetric with the one it fixes: code gated
on `#[cfg(not(test))]` is invisible to the indexed context, exactly as
`#[cfg(test)]` code used to be before this policy. C++ test detection
(recognizing gtest's `TEST*` macro family, per section 5.5's documented but
not yet implemented `declares_test` contract for C++) remains extraction-side
future work — no C++ extractor emits `declares_test` today.

`cfg(test)` parity above only covers unit tests embedded in a `lib`/`bin`
target's own source (`#[cfg(test)] mod tests { ... }`); it says nothing about
a *separate Cargo target*: `discover_contexts` never turns a `test`, `bench`,
`example`, or `custom-build` target (`Cargo.toml`-declared or autodiscovered
under `tests/`/`benches/`/`examples/`) into a build context at all, so a
function that exists only inside `crates/*/tests/*.rs` is structurally
invisible to every query — not merely unindexed, but absent from the coverage
denominator too, giving no signal that a whole class of call sites is out of
scope (`plan/codekb.md` item 29's motivating incident: a caller/impact query
against `crates/*/tests/*.rs` call sites reported full coverage with no hint
that integration tests were never in scope). To keep "unknowns stay visible"
(section 1) true for this exclusion, `codekb-build-rust::context::
discover_contexts` counts every excluded local workspace-member target by
kind (`DiscoveredContexts::excluded_targets`; never counting a target scoped
out solely by a `[[rust.contexts]]` `packages` selection, which is
user-chosen scope, not a blind spot), `codekb update` persists those counts
per snapshot (`codekb_store::Store::record_excluded_target_kinds`), and every
query's coverage block surfaces them back (section 7's
`excluded_target_kinds`) — so a caller/impact answer against Rust code names
the excluded classes instead of leaving them silently absent. C++ discovery
has no analogous per-kind exclusion today, so `excluded_target_kinds` is
always empty for a C++-only snapshot.

## 3. Resolution, completeness, and modality

### 3.1 Resolution

Every reference or call site is in exactly one state:

```rust
pub enum Resolution {
    Exact,
    CandidateSet(CandidateCompleteness),
    Unresolved(ResolutionFailure),
}
```

* **Exact** — the extractor resolved a single target in the selected build context.
  Contract: the target is what the compiler itself would bind. Overload resolution,
  template argument deduction, method probing, and trait selection are already done.
* **CandidateSet** — several targets are semantically possible (dynamic dispatch,
  incomplete devirtualization). The payload classifies how complete the set is.
  An empty candidate set is valid: it records a dynamic-dispatch site whose visible
  candidate set is empty. With an open completeness class (`RepositoryLocal`,
  `Partial`, `Unknown`) this means candidates may exist outside the analyzed scope;
  consumers must not conflate an empty `CandidateSet` with `Unresolved`, which
  carries an explicit failure reason.
* **Unresolved** — no supported target set could be produced. The payload records
  why. An unresolved site produces **no** target edges; it appears in unresolved
  frontiers instead.

### 3.2 Candidate completeness

```rust
pub enum CandidateCompleteness {
    CompleteWithinBuildContext,
    CompleteWithinRepository,
    RepositoryLocal,
    Partial,
    Unknown,
}
```

* `CompleteWithinBuildContext` — every target visible to this compilation is listed;
  nothing outside the context can be a target (e.g. final classes, sealed
  hierarchies within one TU).
* `CompleteWithinRepository` — every target that exists anywhere in the indexed
  repository is listed; external code could still add targets only if the program
  loads it dynamically.
* `RepositoryLocal` — the set lists repository-local targets but the hierarchy is
  open (public non-final base class, public trait): external crates or libraries can
  add implementations the index cannot see.
* `Partial` — extraction failed for at least one context that could contribute
  targets; the set is known to possibly miss repository-local targets.
* `Unknown` — no completeness statement can be made.

A candidate set's completeness as extracted is scoped to its own build context: a
single translation unit or crate instance cannot know whether some *other*,
unindexed or failed context would have contributed another override. Reconciling
that across the whole snapshot is a merge-time concern, layered on top of the base
facts as a **derived overlay** rather than folded back into `call_sites`/
`call_targets` themselves (section 3.1's "facts from different contexts merge only
through explicit cross-context queries" applies here too: normalization never
deletes or rewrites a base fact).

`codekb-normalize`'s widening pass (plan section 8, Phase 5) computes two overlay
tables from the snapshot's own facts, written once per `normalize_snapshot` run and
read by `codekb-graph`'s call graph loader and `codekb-query`'s empty-candidate
reporting in preference to the base value:

* **Widened targets** — for every `candidate_set` call site with a
  `declared_target`, every norm symbol reachable from the declared target through
  the snapshot-wide `overrides` chain (transitive, any depth — C++ virtual override
  chains and Rust impl-method → trait-method-declaration edges are both `overrides`
  facts already) that the call site's own `call_target` rows did not already name
  becomes a widened target. A call site with zero targets before widening but at
  least one widened target is no longer an empty candidate set (section 3.1). This
  is intentionally coarse: it closes the `overrides` chain globally, not filtered by
  which build context contributed which override, so it can occasionally surface a
  target a more precise per-context analysis (CHA/RTA, final-class narrowing) would
  have excluded — documented here rather than treated as a defect, since a
  false-possible `May` edge is the conservative direction to err in.
* **Effective completeness** — if the snapshot has at least one `Failed`/`TimedOut`
  extractor run, *every* `candidate_set` call site whose base completeness is not
  already `Partial` degrades to `Partial`: a failed context could have contributed
  an override anywhere, and this rule does not attempt to prove it couldn't have
  affected any particular call site. Finer per-file/per-context attribution (a
  failed context degrading only the call sites it could plausibly have affected)
  is future work. A call site whose effective completeness would equal its base
  value records nothing — absence means "inherit the base completeness", not
  "degradation never ran".

The validator enforces both directions of this contract: `widened_targets_reference_valid_norm_symbols`
checks that every widened-target row names a real call site and norm symbol, and
`effective_completeness_never_stronger` checks that an effective value is never a
*stronger* completeness than the base value it overlays (an overlay may only ever
weaken what the base extraction found, never invent certainty it didn't have).

### 3.3 Resolution failure reasons

```rust
pub enum ResolutionFailure {
    MissingBuildContext,
    ParseFailure,
    TypeInferenceFailure,
    UnresolvedMacroExpansion,
    UnknownFunctionPointerTarget,
    UnsupportedDynamicLoading,
    IncompleteDependencySource,
    ExtractorFailure,
    Other(String),
}
```

| Reason | Meaning | Typical producer |
|---|---|---|
| `MissingBuildContext` | no compile command / crate instance covers the site, or required build-script output is unavailable | build discovery |
| `ParseFailure` | the TU or crate failed to parse; facts for the failed region are absent | extractor |
| `TypeInferenceFailure` | receiver/expression type could not be computed | rust-analyzer, Clang in error recovery |
| `UnresolvedMacroExpansion` | macro or proc-macro expansion unavailable (including "not permitted to run") | both extractors |
| `UnknownFunctionPointerTarget` | value-dependent indirect call; points-to analysis is out of scope | both extractors |
| `UnsupportedDynamicLoading` | dlopen/`libloading`-style loading; targets unknowable statically | both extractors |
| `IncompleteDependencySource` | the target lives in a dependency whose source is not indexed | normalizer |
| `ExtractorFailure` | extractor crash/timeout/protocol error for this shard | coordinator |
| `Other` | anything else; the string must name the concrete cause | any |

Every **source-derivable** category above must be exercised by at least one
fixture: `MissingBuildContext`, `ParseFailure`, `TypeInferenceFailure`,
`UnresolvedMacroExpansion`, `UnknownFunctionPointerTarget`, and
`UnsupportedDynamicLoading`. The operational categories (`ExtractorFailure`,
`Other`) and `IncompleteDependencySource` are exercised by extractor protocol
tests and differential tests instead of source fixtures.

### 3.4 Edge modality

```rust
pub enum EdgeModality { Must, May }
```

`Must` — the relation holds on every execution that reaches the site, per compiler
semantics. `May` — the relation possibly holds. Modality is orthogonal to
resolution: an `Exact` call target is `Must`; each member of a candidate set is
`May`. A derived path containing any `May` edge is a `May` path.

## 4. Symbols

### 4.1 Symbol kinds

| Kind | C++ | Rust |
|---|---|---|
| `Namespace` / `Module` | namespace | `mod` |
| `Struct`, `Class`, `Union`, `Enum` | class/struct/union/enum | struct/union/enum |
| `EnumVariant` | enumerator | enum variant |
| `TypeAlias` | typedef/using | `type` |
| `Trait` | — | trait |
| `Concept` | concept | — |
| `Function` | free function | free function |
| `Method` | member function | inherent/trait method |
| `Constructor`, `Destructor` | ctor/dtor | — |
| `Operator` | operator overload | operator trait impl method |
| `Field` | data member | field |
| `Variable` | global/static/local | static/const/local |
| `Macro` | object/function macro | declarative/proc macro |
| `TemplateParameter` / `GenericParameter` | template param | generic param |
| `Impl` | — | `impl` block (anonymous symbol) |
| `Crate` / `Package` | — / target | crate |
| `File` | header/source | source file |

Extractors may emit finer-grained language-specific kinds only through the
extension tables (plan section 7.7); the core kind above is mandatory.

### 4.2 Snapshot-local identity

Dense IDs (`SymbolId`, `FileId`, …) are interned per snapshot and never leave the
process except paired with their `SnapshotId`. External interfaces use
`(snapshot id, dense id)` or stable keys.

### 4.3 Stable symbol keys (cross-snapshot identity)

```rust
pub struct StableSymbolKey {
    pub schema_version: u32,
    pub language: Language,
    pub package_or_crate: String,
    pub semantic_path: String,
    pub kind: SymbolKind,
    pub signature_fingerprint: u128,
}
```

* `semantic_path` is the canonical qualified path (C++: fully qualified name after
  canonicalization of the declaration context, with template arguments in canonical
  spelling; Rust: crate-rooted path using the *defining* module, not re-export
  paths).
* `signature_fingerprint` hashes the canonical signature (parameter types, return
  type, const/ref qualifiers, ABI) so overloads get distinct keys.
* The stable key deliberately excludes the build context: the same symbol seen from
  two contexts shares one key. Context-dependent facts stay separate because facts,
  not keys, carry the context.
* `language` on the stable key names a **unification family**, not a fact's precise
  source language: it is `Rust` for Rust facts, and `Cxx` for BOTH C and C++ facts
  (`Language::C` never appears here — see section 9.2). This is the same "facts, not
  keys, carry the context" principle applied to language specifically: a header
  shared by a `.c` and a `.cpp` translation unit declares the same symbol, and
  splitting the stable key by C vs. C++ would fracture "callers of `foo`" into two
  disjoint answers in a mixed C/C++ repository. Every fact still carries its own
  exact `Language` (`SymbolFact::language` can be `C`); only the cross-snapshot
  identity groups C and C++ into one c-family bucket.

Cross-snapshot matching quality:

```rust
pub enum SymbolMatchQuality {
    ExactStableKey,      // identical stable key
    SemanticFingerprint, // same path+kind, signature changed
    SourceAnchor,        // matched by file + span overlap
    Heuristic,           // name-similarity or move detection
    Unmatched,
}
```

Every cross-snapshot answer (diffs, `impact --diff`) reports the match quality of
each matched symbol.

## 5. Relations

Notation: `relation(From -> To)` — the fact is stored with `From` as subject. Every
relation lists: direction, modality range, and its semantic contract. "CR" =
compiler-resolved authority required for `Must`.

### 5.1 Structural relations

| Relation | Direction | Contract |
|---|---|---|
| `contains` | container → member | lexical/semantic ownership: namespace→type, module→item, type→member, file→top-level item. Acyclic. |
| `declares` | declaring file/scope → symbol | a declaration (not necessarily definition) of the symbol appears here. |
| `defines` | defining file/scope → symbol | the definition appears here. A symbol has ≤1 definition per build context (C++ ODR; Rust single definition). Multiple *facts* may exist across contexts. |
| `references` | referencing symbol/file → referenced symbol | any resolved use not covered by a more specific relation. CR. Both extractors emit type-position uses (plan/codekb.md item 33), but their exact covered positions and exclusions differ, stated explicitly here since a query consumer cannot otherwise tell which language produced a given fact without reading both extractors' source: **Rust** (`codekb-ra-worker`'s `body.rs`) covers a function's own parameter/return types and a body's let-statement type ascriptions, turbofish generic arguments, and UFCS/`dyn Trait` bound paths, naming an ADT, trait, or type alias; excludes primitives, generic parameters, `impl Trait`, associated types, a typedef's own right-hand side, and the method's own enclosing ADT ("self-ADT drop": a method re-mentioning its own type, e.g. via `&self`-shaped parameters, would otherwise dominate volume for a fact `contains` already implies). **C++** (`codekb-clang-driver`'s `extractor.cpp`, `SemanticVisitor::handle_type_position_reference`) covers a function's own parameter/return types and body type mentions (local variable ascriptions, `sizeof`/cast/`new`/`typeid` operands, a nested template argument such as `std::vector<Widget>`'s `Widget`, a qualified name's own nested-name-specifier component), a FIELD's own type (subject = the containing record, since a field has no enclosing function), a type alias's own right-hand side (subject = the alias itself -- INCLUDED, the opposite of Rust's exclusion, since `using SharedPtr = std::shared_ptr<Widget>;` is a common idiom and dropping it would silently disconnect `Widget`'s impact graph from every `SharedPtr` consumer), and a namespace-scope variable's own type; excludes primitives/`auto`/`decltype`/template parameters, a base-class specifier's own type (already `inherits`), template default arguments, implicit template instantiations, alias templates (a recall gap, not a deliberate exclusion), and the enclosing class's own self-mention (the same "self-type drop" as Rust, scoped to a method's own frame). A class template specialization resolves to the SPECIALIZATION decl (e.g. `app::Box<Widget>`), not the primary template, consistent with how this driver already treats specializations elsewhere (`geom::add<int>` as its own call target) -- the primary template stays reachable transitively via the specialization's own `specializes`/`instantiates` edge. `Foo f;` inside a Rust/C++ body accordingly emits BOTH `constructs` (5.3) and `references` in C++ where Rust's body walk emits only `constructs`; harmless (the query surface unions both anyway) but noted since this row's own contract ("not covered by a more specific relation") would otherwise read as forbidding the overlap. The query surface's `find_references` additionally folds in `constructs`, since "who uses this type" should surface its constructor call sites too, without weakening either relation's own base-fact contract. The same union also feeds change-impact analysis as a `Must` reverse dependency (5.8). |
| `imports` | importer → imported symbol/module | C++ `using` declarations/directives, Rust `use`. |
| `includes` | includer file → included file | C++ preprocessor include, after header resolution in this context. |
| `reexports` | re-exporting module → symbol | Rust `pub use`. Stores both the semantic target and the new source-facing path. |
| `depends_on` | package/target → package/target | build-graph dependency (Cargo dependency, link dependency). |

### 5.2 Type relations

| Relation | Direction | Contract |
|---|---|---|
| `has_type` | expression/symbol → type | the compiler-computed type in this context, after inference. |
| `inherits` | derived → base | C++ base-class edge (direct only; transitivity is derived). Records virtual/access when known. |
| `implements` | impl/type → trait | Rust `impl Trait for Type` (direct). Blanket impls store the impl symbol; instantiation per concrete type is derived, not base. |
| `overrides` | overriding method → overridden method | C++ virtual override against the *canonical* base declaration; Rust trait-impl method → trait method declaration. |
| `specializes` | specialization → primary template | C++ explicit/partial specialization. |
| `instantiates` | instantiation → template/generic | C++ implicit instantiation, Rust monomorphized use *when the extractor observes it*; absence of `instantiates` is not proof of non-use. |
| `satisfies_bound` | type → trait/concept bound | recorded where the compiler proved the bound at a use site. |

### 5.3 Execution relations

| Relation | Direction | Contract |
|---|---|---|
| `call_site` | caller symbol → call-site record | one record per syntactic call expression, with dispatch kind, resolution, declared target, receiver type. |
| `call_target` | call-site → target symbol | one edge per possible target. `Must` iff resolution is `Exact`. |
| `constructs` | constructing symbol → type | object construction (C++ ctor call incl. implicit; Rust struct literal / `T::new` is a normal call, this relation covers literal construction). |
| `destroys` | symbol → type | C++ destructor invocation points the compiler can attribute (end of scope, delete). Best-effort; absence is not proof. |
| `awaits` | awaiting fn → awaited expression type/symbol | Rust `.await`. |
| `spawns` | spawner → spawned callable | recognized thread/task spawn through the standard APIs listed in the extension tables. `May`. |

#### 5.3.1 Merge-time candidate-set widening overlay

Not a `RelationKind` — a derived overlay on top of `call_target`, computed and
stored separately (see section 3.2's full contract):

| Table | Direction | Contract |
|---|---|---|
| `widened_call_targets` | candidate-set call-site → target norm symbol | present only for a target the call site's own `call_target` rows did not name, reachable through the declared target's snapshot-wide `overrides` chain. Always `May`; provenance `cross_context` in every row written today (the column is `TEXT`, reserved for a future widening source). Rendered as a `CallEdge`/`CallRef` with `provenance: cross_context`, citing the *owning call site's* own evidence (there is no per-target fact to cite for a target the call site's own context never observed). |
| `effective_completeness` | candidate-set call-site → completeness | present only when the call site's effective completeness (section 3.2's snapshot-wide degradation rule) differs from its base `Resolution::CandidateSet` completeness. Read in preference to the base value by every consumer that reports a candidate set's completeness. |

### 5.4 Boundary relations

| Relation | Direction | Contract |
|---|---|---|
| `exports_symbol` | crate/TU → symbol | symbol visible outside the compilation unit (Rust `pub` reachable from crate root; C++ external linkage). |
| `imports_symbol` | crate/TU → external symbol stub | use of a symbol whose definition is outside the indexed repository. |
| `crosses_ffi_boundary` | caller → callee stub/symbol | call through `extern` ABI in either direction. Cross-language association is by exact ABI symbol name; mismatches stay unassociated with a diagnostic. |

### 5.5 Test relations

| Relation | Direction | Contract |
|---|---|---|
| `declares_test` | file/module → test symbol | `#[test]`/`#[tokio::test]`-style attributes; C++ tests recognized via the framework list in extension tables (gtest `TEST*` macros). |
| `references_test_target` | test symbol → tested symbol | derived from resolved references inside the test body. `May` (a reference does not prove intent). |
| `test_gated` | crate symbol → test-gated item | Rust only (`codekb-ra-worker`). Emitted for every associated item (method, const, type alias) of an `impl` block that only exists in a build with `cfg(test)` enabled -- the impl itself, or a lexically containing module, carries a `#[cfg(...)]` attribute that cannot be satisfied unless `test` is. Every Rust build context this worker indexes evaluates `cfg(test)` as enabled (section 2's note on `set_test`), so such an item is a real symbol in the snapshot with its own facts; `test_gated` exists to let candidate-set construction (same-crate trait-object dispatch in the worker itself, and cross-context `overrides`-closure widening in `codekb-normalize`) exclude it from a call site reachable from non-test code, since it can never be constructed there (plan/codekb.md item 28: an untracked `#[cfg(test)]` test-double `impl` was otherwise offered as a `May` candidate to production call sites, producing false `possibly`-effect results). A cross-context widening candidate is excluded only when *every* session symbol normalizing to it carries `test_gated` -- a norm symbol unifying a real production impl in one crate with a test-double impl in another still survives. **Limitation**: a dyn call made from *inside* test code loses visibility into test-double candidates too, since the exclusion is call-site-blind, not caller-sensitive -- an accepted trade-off; caller-sensitive candidate filtering (only excluding test-gated candidates from a call site that is not itself test-reachable) is future work. Distinct from `declares_test`: a `#[test]`-attributed free function gets `declares_test`, never `test_gated` (the two relations are never emitted for the same kind of item), and a `test_gated` impl method that carries no `#[test]` attribute itself never gets `declares_test`. |

### 5.6 Relation absence vs. incomplete analysis

A consumer can always distinguish "the relation does not hold" from "we could not
analyze": every query answer carries coverage metadata (section 7) and the
unresolved frontier for the traversed region. The absence of an edge is meaningful
**only** when the coverage metadata shows the contributing contexts were indexed
and the frontier is empty for the relevant sites.

### 5.7 Effect relations (Phase 13 subset)

Plan section 8's Phase 13 defines a larger `data`/`effects`/`boundaries` base-fact
vocabulary; Phase 13a implements extraction for the relations below only, each
with its extraction method and semantic limits recorded per the phase's
acceptance criteria. The remaining Phase 13 kinds are schema-reserved (see the
note after the table) -- their absence from a snapshot is not evidence the
corresponding effect does not occur.

| Relation | Direction | Contract | Extraction method | Limits |
|---|---|---|---|---|
| `throws` | throwing function → thrown type (or self) | C++ only (`codekb-clang-driver`). The function's body contains the throw site; no control-flow reachability analysis. | Presence of a `CXXThrowExpr` in the function body. | A rethrow (`throw;`) still counts, via the self-edge fallback (no operand to name a type from). Exception propagation through a callee is not traced -- that is Phase 13b's transitively-derived relation, not this base fact. |
| `allocates` | allocating function → allocated type (or self) | C++ only. | Presence of a `CXXNewExpr` in the function body. | When the allocated type is not a class type (e.g. `new int(42)`), the self-edge fallback applies; whether the allocation is ever freed is not tracked. |
| `contains_unsafe_operation` | function → itself (self-edge) | Rust only (`codekb-ra-worker`). | An `unsafe fn` declaration, or an `unsafe { ... }` block anywhere in the function's body. | Purely syntactic: it does not classify *which* operation inside the unsafe scope is actually unsafe, nor whether that operation is sound. |
| `spawns` | spawning function → spawned closure, or the `spawn` callee stub | Rust only. `May` (the spawned closure is not proven to run to completion, or at all). | A call resolved to `std::thread::spawn`/`core::thread::spawn` specifically, by canonical (re-export-following) path, not call-site text. | Only `std::thread::spawn` is recognized; other runtime spawners (tokio, rayon, ...) are project-specific policy, deliberately kept out of this core rule pack. When the spawned argument is not a closure literal written directly at the call site, the edge targets the `spawn` function's own stub symbol instead of a concrete callable. |
| `panics` | panicking function → itself, or the panicking method's stub symbol | Rust only. `May`. | A macro call whose literal name is `panic!`/`unreachable!`/`todo!`/`unimplemented!` ("macro path match", not full macro resolution), or a method call resolved to `Option`/`Result::{unwrap,expect}`. | Index-out-of-bounds and arithmetic-overflow panics have no macro/method call at their site at all and are not detected this way. A user `macro_rules!` that shadows one of the four macro names would also match, since the match is by name, not resolution. |
| `accesses_global_state` | accessing function → global/static symbol | Both extractors. | C++: a `DeclRefExpr` to a variable with static storage duration declared at namespace scope. Rust: a path expression resolved to a `hir::Static`. | C++ excludes `const`/`constexpr` globals (immutable) and function-local statics/class-scope static data members (not namespace scope). Rust does not distinguish a mutable or interior-mutable static from a plain one -- every `static` counts, read or write alike. |

**Reserved** (defined in `codekb_schema::RelationKind`, no extractor emits them
yet): `reads`, `writes`, `borrows`, `moves`, `blocks`, `locks`, `performs_io`,
`calls_external_symbol`.

### 5.8 Derived change-impact reverse dependencies

`codekb-logic`'s change-impact analysis (`query impact`/`query explain`) traverses
more than the call graph backward from a changed symbol: it also treats every
`references`/`constructs` fact naming the changed symbol as its object as a `Must`
reverse dependency, exactly like an exact call. This closes a structural gap a
call-only traversal cannot avoid: a type, trait, or type alias has no incoming call
edges at all, so walking calls alone always under-reports the blast radius of
changing one (`plan/codekb.md` item 32 -- the motivating incident: adding a field to
a type broke a struct-literal construction site that `query impact` reported no
knowledge of). Because a resolved `references`/`constructs` fact is
compiler-exact, the edge is `Must`, not `May`; ordinary `Must`/`May` transitivity
(section 3.4) then carries impact onward from the using function through its own
callers with no additional rule. `query explain` renders a step justified this way
with `reason` set to `"references"` or `"constructs"` (whichever relation kind
backs it; `"constructs"` when a pair has both, being the more specific fact) and
`source` naming that relation's own evidence, the same way a call-mediated step
names its call site's evidence.

## 6. Dispatch kinds and their resolution contracts

| DispatchKind | Expected resolution | Notes |
|---|---|---|
| `Direct` | Exact | free functions, static member functions, non-virtual methods, C++ overloads after resolution |
| `CxxVirtual` | Exact (devirtualized) or CandidateSet | declared target = static method; candidates = overrides in scope |
| `CxxMemberPointer` | CandidateSet or Unresolved | |
| `FunctionPointer` | Unresolved(`UnknownFunctionPointerTarget`) unless locally constant-propagated to Exact | |
| `RustInherentMethod` | Exact | |
| `RustTraitStatic` | Exact | statically dispatched trait call, resolved to the selected impl |
| `RustTraitObject` | CandidateSet | candidates = impls of the trait visible in the repository; completeness per section 3.2 |
| `Closure` | Exact when the closure is locally known, else CandidateSet/Unresolved | |
| `Constructor` / `Destructor` | Exact | includes C++ implicit calls |
| `Operator` | Exact | after overload resolution / operator-trait selection |
| `MacroGenerated` | any | the call exists only post-expansion; provenance keeps both spans |
| `ForeignFunction` | Exact to a stub | target may be an external-symbol stub |
| `Unknown` | Unresolved | extractor could not classify |

## 7. Query completeness metadata

Every query response includes:

```json
{
  "snapshot_id": 42,
  "snapshot_hash": "…",
  "semantic_coverage": {
    "requested_contexts": 2,
    "indexed_contexts": 2,
    "failed_contexts": 0,
    "excluded_target_kinds": [
      { "kind": "test", "count": 12 },
      { "kind": "bench", "count": 1 }
    ]
  },
  "results": [],
  "unresolved_frontier": [],
  "empty_candidates": [],
  "truncated": false,
  "diagnostics": []
}
```

* `semantic_coverage` counts build contexts the query *needed* vs. those actually
  indexed and those that failed extraction.
* `semantic_coverage.excluded_target_kinds` (`plan/codekb.md` item 29) names local
  workspace-member Cargo targets structurally excluded from Rust build-context
  discovery by their target kind (`test`/`bench`/`example`/`custom-build`; section
  2.3), so full `requested_contexts == indexed_contexts` coverage never reads as
  "nothing is missing" when an entire target class — most notably code under
  `tests/` — was never in scope to begin with. Omitted (rather than present and
  empty) when nothing was excluded, keeping a snapshot with nothing to report
  identical to one predating this field.
* `unresolved_frontier` lists the unresolved sites the traversal touched, each with
  file, line, and `ResolutionFailure` reason.
* `empty_candidates` lists candidate-set call sites the traversal touched whose
  visible candidate set is empty (section 3.1's empty-set case), each with file,
  line, caller, dispatch, and completeness. Populated by the same traversal
  queries as `unresolved_frontier` (`callers`, `callees`, `paths`) under the same
  attachment rule, and **never** merged into `unresolved_frontier`: an empty
  candidate set is a legitimate answer, not a resolution failure.
* `truncated` is true when any bound (result count, depth, paths, time, bytes) cut
  the answer.
* A response with full coverage, empty frontier, and `truncated: false` is a
  complete answer; anything else is explicitly partial.

## 8. Evidence

Every base fact stores: source span, build context, extractor identity + version,
semantic authority, resolution state, and macro-expansion provenance when the fact
exists only post-expansion (spelling span + expansion span).

```rust
pub enum SemanticAuthority {
    CompilerResolved, // Clang AST, rust-analyzer HIR
    SemanticIndexer,  // SCIP import
    Derived,          // Ascent / graph engine output
    Observed,         // runtime traces (post-MVP)
    SyntaxFallback,   // syntax-only guess; never merged into higher-authority relations
}
```

Precedence for duplicate facts about the same subject in the same context:
`CompilerResolved > SemanticIndexer > SyntaxFallback`. `Derived` and `Observed`
never replace base facts. Losing facts are dropped deterministically, and the
surviving fact's evidence records that corroborating lower-authority facts existed.

## 9. Supported and unsupported constructs (MVP)

### 9.1 C++

Supported: namespaces, classes, inheritance (incl. multiple), virtual dispatch,
overload resolution, ADL, function/class templates with explicit specialization and
observed implicit instantiations, member/function pointers (as uncertainty),
constructors/destructors/operators, object/function macros with provenance,
conditional compilation *per build context*, generated headers present at index
time.

Unsupported (recorded as unresolved/absent, never guessed): value-dependent
function-pointer targets, dynamic loading, cross-DSO virtual completeness,
template metaprogramming results not instantiated in any indexed context, modules
(C++20 `import`) in MVP.

External-header volume bound (plan/codekb.md item 24): `codekb-clang-driver`
accepts an optional `--repo-root`. When given, full facts (definitions,
relations, call sites) are emitted only for entities whose primary location
resolves under it. An entity located outside it (e.g. a `/usr` or vendored
`/opt/...` header on a real-scale target) is recorded **only when referenced
from indexed (in-repo) code** -- a call target, a `declared_target`, an
override/inherits/specializes endpoint reached from an in-repo subject, or a
receiver/type reference -- and then only as a declaration-only stub: same
stable key/fingerprint the full symbol would have, so cross-translation-unit
unification still works, but no definition span and no `contains`/
`overrides`/`specializes`/`instantiates` edge of its own. Critically, this is
on-demand, not eager: an external declaration the extractor's traversal
merely *visits* while walking an included header's AST -- the overwhelming
majority of them, in a header of any size -- produces no fact at all unless
something in-repo actually names it; ordinary declaration-order traversal
skips an external declaration outright rather than stubbing it preemptively.

One category of "receiver/type reference" is a deliberate EXCEPTION to the
on-demand-stub rule above rather than an instance of it: a plan/codekb.md
item 33 type-POSITION `references` mention (a parameter/return/field/local
type, a nested template argument, ...) that resolves to an external
declaration gets no stub at all, not even a declaration-only one --
external-ness is decided before the type-reference path's own
`ensure_symbol` call ever runs, the same volume bound applied one step
earlier than usual. A call target, override endpoint, or receiver type
still gets the on-demand stub described above; the difference is volume:
those are comparatively rare per translation unit, while an STL/ROS/Boost/
Eigen-shaped type (`std::string`, `std::shared_ptr<T>`, a ROS message base
class, ...) can appear as a parameter/return/field type in a large fraction
of a codebase's own functions, so the same on-demand stub that is a sound,
bounded tradeoff for calls would not be for type-position mentions
specifically (see `crates/codekb-clang-driver/src/extractor.cpp`'s
`SemanticVisitor::handle_type_position_reference`).
A relation or call site whose *own* location is external is dropped entirely
rather than stubbed (e.g. a call inside an external header's inline function
body). This mirrors `codekb-ra-worker`'s sysroot bound (a Rust ADT/trait
defined in `core`/`alloc`/`std` is skipped as the same kind of volume bound)
and exists for the same reason: without the on-demand restriction, a project
whose translation units each `#include` the same large external headers
re-emits every one of that header's declarations, in full, once per
translation unit, regardless of whether the repository ever uses them.
Omitting `--repo-root` preserves this driver's original, narrower boundary:
only actual system headers (`-isystem`/angle-bracket system search paths) get
stub treatment.

### 9.2 C

C is first-class, not a degraded mode of the C++ driver: `codekb-clang-driver`
already parses C translation units (proven at scale on ~700 rosidl-generated
`.c` translation units), and the language a C symbol's facts carry is set from
Clang's own parsed `LangOptions` (`!LangOptions::CPlusPlus`), never guessed
from a `.c`/`.h` file extension or a compile command's driver-mode string —
the driver-mode detection in `codekb-build-cxx::DriverMode` (`cc`/`gcc`/
`-x c`/`--driver-mode=gcc`) only chooses which compiler flags to run; what the
compiler *actually* parsed is the sole authority for a fact's language.

Supported: plain functions and direct calls, structs/unions/enums/typedefs
(a plain C `RecordDecl`/`EnumDecl`, not a C++ `CXXRecordDecl`, still produces a
`Struct`/`Union`/`Enum`-family [`SymbolKind::Class`/`Union`/`Enum`] symbol, its
own `Contains` edges to its fields/enumerators, and type-position
`References` edges per section 5.1/5.3 and item 33's hooks — a C mirror of
the C++ discussion above), file-scoped `static` functions (TU-local, plain
direct calls from within the same translation unit), and `extern`
declarations whose definition lives in a different translation unit
(ordinary cross-translation-unit unification, section 4.3 — no different
from two C++ translation units sharing a declaration).

Unsupported (recorded as unresolved, never guessed): function pointers as a
dynamic-dispatch mechanism. C's only such mechanism is a plain function
pointer, typically stored in a struct field and assigned one of several
concrete functions at runtime (an "ops-struct" or vtable-by-hand pattern).
The driver's function-pointer resolution heuristic
(`SemanticVisitor::resolve_pointer_callee`) only inspects a callee that is
itself a reference to a local variable with a single, syntactically visible
initializer; a call through a struct field (`ops->read(x)`) is a `MemberExpr`
callee, which that heuristic does not attempt to trace, so it is recorded as
`Unresolved(UnknownFunctionPointerTarget)` rather than a candidate set (see
`fixtures/cxx/c_function_pointers`). This is a documented limitation, not a
soundness gap: an absent candidate set here is visible as an unresolved call
site, never silently omitted.

**Fact language vs. stable-key language.** Every [`SymbolFact`] (and other
fact-level record) carries its own precise `Language`: `Cxx`, `Rust`, or `C`.
A [`StableSymbolKey`], by contrast, never carries `C` — its `language` field
stays `Cxx` for facts extracted from *either* a C or a C++ translation unit.
This is deliberate: a header shared by a `.c` and a `.cpp` translation unit
(the standard `#ifdef __cplusplus extern "C" { ... }` idiom) declares the same
symbol, and per section 4.3 ("facts, not keys, carry the context") those two
extraction sessions must unify into one cross-snapshot identity — splitting
the stable key by C vs. C++ would fracture "callers of `foo`" into two
disjoint answers in a mixed C/C++ repository, which is not a distinction any
consumer of codekb's query surface should have to reason about. So
`StableSymbolKey::language` names a *unification family* (c-family vs. Rust)
rather than a precise source language, while every fact still carries its own
exact one. `fixtures/cxx/c_basics` pins this directly: a `.c` translation
unit defining `shared_add` and a `.cpp` translation unit only declaring it
(via the shared, `extern "C"`-guarded header) produce `SymbolFact`s with
byte-identical `StableSymbolKey`s and differing `language` fields
(`crates/codekb-extract-cxx/tests/c_language.rs` asserts this at the driver
level; the golden-fixture checker asserts the presence of both language
variants but cannot itself assert key equality).

### 9.3 Rust

Supported: modules, visibility, re-exports, inherent impls, trait impls (incl.
blanket impls as impl-level facts), generic bounds, associated items, static trait
dispatch, trait objects (candidate sets), closures, function pointers (as
uncertainty), declarative macros, proc macros *when expansion is permitted*, async
fns, cfg/features per context, extern ABI boundaries, unsafe blocks (flagged).

Unsupported in MVP: monomorphization enumeration across unindexed feature
combinations, proc-macro expansion without permission to execute (degrades to
`UnresolvedMacroExpansion`), specialization (unstable), `dlopen`-style plugin
resolution.

## 10. Fixture obligations

Every feature listed in plan Phase 0's fixture matrices has a fixture project under
`fixtures/{cxx,rust}/<feature>/` with an `expected/facts.toml` capturing the
expected symbols, relations, resolutions, completeness values, and unresolved
reasons. Expected files are **assertions about the feature under test**, not
exhaustive fact dumps: they list the facts an extractor must produce for the
fixture to pass, and extra facts are not failures. The file format is defined and
parsed by the `codekb-fixtures` crate. Every source-derivable `ResolutionFailure`
variant (section 3.3) and every `CandidateCompleteness` variant appears in at
least one expected file; supplementary fixtures beyond the plan matrices (e.g.
`dynamic_loading`, `parse_failure`, `missing_build_context`) exist for the failure
modes the feature matrices do not naturally cover. Fixture projects are standalone
builds, excluded from the workspace; deliberately broken fixtures document their
brokenness in their expected file's `note`.

## 11. Measured quality thresholds (plan Phase 6 gates)

The release-gate sentence "exact-call precision reaches the threshold
established in Phase 0" (plan/codekb.md Phase 6) is bound to these numbers,
measured by `codekb-bench eval` (plan remaining-work item 1):

| metric | gate | measured against |
|---|---|---|
| `label_exact_precision` | >= 0.98 | `eval/labels/<repo>.toml`, hand-verified ground truth |
| `label_exact_recall` | >= 0.95 | same |
| `label_candidate_coverage` | >= 0.90 | same |
| differential `exact_precision` | >= 0.98 | rust-analyzer's own `incoming_calls` (`codekb-ra-worker --oracle`), same pinned release |
| differential `exact_recall` | >= 0.95 | same |

`label_may_precision` is reported but not gated: merge-time widening may
legitimately offer candidates a labeler did not enumerate. Ground truth is
scoped to indexed build contexts — integration-test targets (`tests/*.rs`
binaries) are not build contexts, so calls from them are absent from labels
by design. The differential gate is meaningful only where the oracle's
workspace load matches the indexed configuration; on feature/target-switched
repositories (BSP kernels) the oracle's default load diverges by
construction, so the labeled gate carries the claim there (measured 2026-08-10:
codekb self-repo differential 1.000/0.985 with the one recall miss being an
out-of-scope integration-test caller; labeled 1.000/1.000/1.000 over 6 cases,
41 must edges; awkernel differential 0.922/0.855 with every mismatch triaged
to configuration-scope divergence, none to resolution defects).
