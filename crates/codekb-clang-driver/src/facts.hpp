#pragma once

// The C++-side mirror of codekb_schema's semantic fact wire schema
// (crates/codekb-schema/src/{facts.rs,protocol.rs}; docs/semantic-model.md).
// `FactBatch` and its element types below have exactly the fields the Rust
// structs of the same name have, in the same shape, so `protocol.cpp` can
// encode them field-for-field per the "Wire encoding for foreign emitters"
// contract. `FactBuilder` is the stateful accumulator described in the task:
// it owns the dense u32 id counters and the canonical-decl -> SymbolId map,
// and is the only place that allocates ids or appends to the batch, so the
// AST-walking code in extractor.cpp never has to reason about id uniqueness
// itself.

#include <clang/Basic/SourceLocation.h>

#include <llvm/ADT/DenseMap.h>

#include <cstddef>
#include <cstdint>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <tuple>
#include <unordered_map>
#include <vector>

namespace clang {
class Decl;
class SourceManager;
class LangOptions;
} // namespace clang

namespace codekb {

// Mirrors the subset of `codekb_schema::enums::SymbolKind` this driver ever
// emits. C++ has no use for the Rust-only kinds (`Trait`, `GenericParameter`,
// `Impl`, `Crate`, `Package`, ...) or `TemplateParameter` (not modeled by
// this driver), so this enum is intentionally a strict subset rather than a
// full mirror. `Macro` is included: object/function macros are emitted with
// provenance (docs/semantic-model.md section 6, `MacroGenerated`).
enum class SymbolKind {
  Namespace,
  Class,
  Union,
  Enum,
  EnumVariant,
  TypeAlias,
  Function,
  Method,
  Constructor,
  Destructor,
  Operator,
  Field,
  Variable,
  Macro,
  File,
};

// The wire (snake_case) name of `kind`, matching
// `codekb_schema::enums::SymbolKind`'s serde representation.
std::string_view symbol_kind_name(SymbolKind kind);

// Mirrors the subset of `codekb_schema::enums::Language` this driver ever
// produces (never `Rust`). Unlike `StableSymbolKey::language` below --
// always the `"cxx"` c-family constant `protocol.cpp`'s `write_stable_key`
// writes directly, deliberately never varying (see that function's
// comment and `codekb_schema::enums::Language`'s doc comment: C and C++
// facts must unify into one cross-snapshot identity) -- `SymbolFact`'s own
// `language` field is precise per-instance data: a fact extracted from a C
// translation unit is tagged `C`, a C++ one `Cxx`. Set once per driver
// invocation by `FactBuilder::set_language`, from Clang's parsed
// `LangOptions` (`SemanticFrontendAction::BeginSourceFileAction`), never
// from the source file's extension.
enum class Language { Cxx, C };

std::string_view language_name(Language language);

// Mirrors `codekb_schema::enums::Visibility`.
enum class Visibility { Public, Crate, Restricted, Private };

std::string_view visibility_name(Visibility visibility);

// Mirrors the subset of `codekb_schema::enums::RelationKind` this driver
// emits (`declares`/`defines` are deliberately not emitted; see
// extractor.cpp's module doc comment). `Throws`/`Allocates`/
// `AccessesGlobalState` are Phase 13a's effect-relation additions; the rest
// of that phase's vocabulary (`reads`, `writes`, `spawns`, `panics`, ...) is
// schema-reserved and not emitted by this driver (codekb_schema's
// `RelationKind` doc comment has the full emitted/reserved accounting).
enum class RelationKind {
  Contains,
  Inherits,
  References,
  Includes,
  Overrides,
  Specializes,
  Instantiates,
  Constructs,
  Destroys,
  Throws,
  Allocates,
  AccessesGlobalState,
  // plan/codekb.md item 43 Stage FP-1: subject = a function-pointer-typed
  // struct/union field symbol, object = a concrete function bound into it
  // (designated/positional initializer or explicit assignment). Mirrors
  // `codekb_schema::enums::RelationKind::BindsFunctionPointer`.
  BindsFunctionPointer,
};

std::string_view relation_kind_name(RelationKind kind);

// Mirrors the subset of `codekb_schema::enums::DispatchKind` this driver
// emits.
enum class DispatchKind {
  Direct,
  Constructor,
  Destructor,
  Operator,
  CxxVirtual,
  CxxMemberPointer,
  FunctionPointer,
  MacroGenerated,
};

std::string_view dispatch_kind_name(DispatchKind kind);

// Mirrors `codekb_schema::enums::EdgeModality`.
enum class EdgeModality { Must, May };

std::string_view edge_modality_name(EdgeModality modality);

// Mirrors the subset of `codekb_schema::enums::CandidateCompleteness` this
// driver ever emits on its own: `CompleteWithinBuildContext` for a virtual
// candidate set (the hierarchy visible to this one compilation) and
// `Unknown` for a member-pointer candidate set (value flow is not tracked).
// `CompleteWithinRepository`/`RepositoryLocal`/`Partial` are cross-context
// judgments the normalizer/coordinator makes when merging build contexts,
// never this single-TU driver (see `docs/semantic-model.md` section 3.2 and
// the comment on `SemanticVisitor::handle_virtual_call` in extractor.cpp).
enum class CandidateCompleteness { CompleteWithinBuildContext, Unknown };

std::string_view candidate_completeness_name(CandidateCompleteness completeness);

// Mirrors the subset of `codekb_schema::enums::ResolutionFailure` this
// driver ever emits: an indirect call through a value this driver cannot
// trace to a single declaration, or one traced to a `dlsym` lookup
// specifically (a distinct, more specific reason per
// docs/semantic-model.md section 3.3). `Other` and the remaining fixed
// reasons are other extractors'/the coordinator's territory.
enum class ResolutionFailure { UnknownFunctionPointerTarget, UnsupportedDynamicLoading };

std::string_view resolution_failure_name(ResolutionFailure failure);

// The three-way shape of `codekb_schema::enums::Resolution`, restricted to
// the payload combinations this driver ever produces (see
// `CandidateCompleteness`/`ResolutionFailure` above).
enum class ResolutionKind { Exact, CandidateSet, Unresolved };

// Mirrors `codekb_schema::enums::Resolution`. `completeness` is meaningful
// only when `kind == CandidateSet`; `failure` only when
// `kind == Unresolved` -- mirroring the Rust enum's payload-carrying
// variants without a tagged union, since every field here is small and
// trivially copyable.
struct Resolution {
  ResolutionKind kind = ResolutionKind::Exact;
  CandidateCompleteness completeness = CandidateCompleteness::Unknown;
  ResolutionFailure failure = ResolutionFailure::UnknownFunctionPointerTarget;

  static Resolution exact() { return Resolution{}; }

  static Resolution candidate_set(CandidateCompleteness value) {
    Resolution result;
    result.kind = ResolutionKind::CandidateSet;
    result.completeness = value;
    return result;
  }

  static Resolution unresolved(ResolutionFailure value) {
    Resolution result;
    result.kind = ResolutionKind::Unresolved;
    result.failure = value;
    return result;
  }
};

// Mirrors `codekb_schema::facts::SourceSpan`. Lines/columns are 1-based; the
// end position is exclusive.
struct SourceSpan {
  uint32_t file = 0;
  uint32_t start_line = 0;
  uint32_t start_col = 0;
  uint32_t end_line = 0;
  uint32_t end_col = 0;
};

// Mirrors `codekb_schema::facts::StableSymbolKey`. `signature_fingerprint` is
// already the 32-character lowercase hex string the wire format uses (see
// `md5_hex`), not a raw `u128`, since this driver never needs the numeric
// value.
struct StableSymbolKey {
  uint32_t schema_version = 0;
  std::string semantic_path;
  SymbolKind kind = SymbolKind::Function;
  std::string signature_fingerprint;
};

// Mirrors `codekb_schema::facts::SymbolFact`. `package_or_crate` is always
// `"."` for this driver, so unlike the Rust struct it is not stored
// per-instance; `protocol.cpp` writes that constant directly. `language`,
// unlike `package_or_crate`, IS stored per-instance: a C and a C++
// translation unit can coexist in one repository (a header included by
// both), so each `SymbolFact` needs its own precise language even though
// `stable_key` never varies by it (see the `Language` enum's doc comment
// above).
struct SymbolFact {
  uint32_t id = 0;
  StableSymbolKey stable_key;
  Language language = Language::Cxx;
  SymbolKind kind = SymbolKind::Function;
  std::string display_name;
  std::string qualified_name;
  std::optional<SourceSpan> definition;
  uint32_t build_context = 0;
  Visibility visibility = Visibility::Public;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::RelationFact`.
struct RelationFact {
  uint32_t subject = 0;
  RelationKind kind = RelationKind::Contains;
  uint32_t object = 0;
  uint32_t build_context = 0;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::CallSiteFact`.
struct CallSiteFact {
  uint32_t id = 0;
  uint32_t caller = 0;
  SourceSpan span;
  DispatchKind dispatch = DispatchKind::Direct;
  std::optional<uint32_t> declared_target;
  std::optional<uint32_t> receiver_type;
  Resolution resolution = Resolution::exact();
  uint32_t build_context = 0;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::CallTargetFact`.
struct CallTargetFact {
  uint32_t call_site = 0;
  uint32_t target = 0;
  EdgeModality modality = EdgeModality::Must;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::Evidence`, minus `origin` (always `Clang`)
// and `semantic_authority` (always `CompilerResolved`).
struct Evidence {
  uint64_t id = 0;
  std::optional<SourceSpan> source_span;
  std::optional<SourceSpan> expansion_span;
  std::string extractor_version;
  uint32_t build_context = 0;
};

// Mirrors `codekb_schema::protocol::FileFact`.
struct FileFact {
  uint32_t id = 0;
  std::string relative_path;
};

// Mirrors `codekb_schema::protocol::TypeFact`. `symbol` links the type to
// its declaring record's `SymbolId` when that record is itself an emitted
// symbol (always true for the record types this driver interns, since
// `FactBuilder::intern_type` is only ever called with a record decl that
// `ensure_symbol` has already classified).
struct TypeFact {
  uint32_t id = 0;
  std::string name;
  std::optional<uint32_t> symbol;
};

// Mirrors `codekb_schema::protocol::FactBatch`.
struct FactBatch {
  std::vector<FileFact> files;
  std::vector<TypeFact> types;
  std::vector<SymbolFact> symbols;
  std::vector<RelationFact> relations;
  std::vector<CallSiteFact> call_sites;
  std::vector<CallTargetFact> call_targets;
  std::vector<Evidence> evidence;

  // The count `Done.facts_sent` reports: every base fact this batch carries,
  // deliberately excluding `files` and `types`, which are metadata about
  // the batch (session-local tables for spans/call sites to reference)
  // rather than facts in their own right -- mirroring
  // `codekb_schema::protocol`'s own sample batch, where a batch with 1
  // symbol + 1 relation + 1 call site + 1 call target + 1 evidence record
  // (and empty file/type tables) reports `facts_sent: 5`.
  size_t total_facts() const {
    return symbols.size() + relations.size() + call_sites.size() + call_targets.size() +
           evidence.size();
  }

  bool empty() const { return total_facts() == 0; }
};

// Computes the 32-character lowercase hex MD5 digest of `data`, the exact
// wire form `codekb_schema::facts::StableSymbolKey::signature_fingerprint`
// requires (see `crates/codekb-schema/src/facts.rs`'s `hex128` module).
//
// MD5 is used here purely as a fingerprint -- a short, stable identifier
// derived from a Unified Symbol Resolution (USR) string that lets two
// overloads sharing one `semantic_path` get distinct `StableSymbolKey`s --
// not as a cryptographic hash; USR (`clang::index::generateUSRForDecl`) is
// the actual compiler-assigned identity being fingerprinted.
std::string md5_hex(std::string_view data);

// The stateful accumulator described in this task: owns the dense u32/u64
// id counters, the canonical-decl -> `SymbolId` map, and the file table, and
// is the only place that appends to the `FactBatch` it builds. Every method
// that allocates an id is idempotent with respect to `find_symbol`/
// `intern_file`'s caches, so callers (extractor.cpp) can freely re-request
// the same decl or file without checking first.
class FactBuilder {
public:
  // `repo_root`, when given, must already be an absolute, dot-normalized
  // path (as `main.cpp`'s `resolve_path` produces for `--repo-root`) --
  // this class never resolves or normalizes it itself. `std::nullopt`
  // preserves this driver's original behavior: only actual system headers
  // are treated as out of scope (see `is_external`).
  FactBuilder(uint32_t build_context, std::string extractor_version,
              std::string compile_directory, std::optional<std::string> repo_root = std::nullopt);

  // Returns the `SymbolId` already interned for `canonical_decl`, if any.
  // `canonical_decl` must already be `Decl::getCanonicalDecl()`'s result;
  // this class never canonicalizes on the caller's behalf, since only the
  // AST-walking code in extractor.cpp knows how to get from an arbitrary
  // `Decl*` to its canonical form.
  std::optional<uint32_t> find_symbol(const clang::Decl *canonical_decl) const;

  // Reserves a new `SymbolId` for `canonical_decl` and records the mapping
  // immediately, before the corresponding `SymbolFact` is built, so a
  // caller computing that fact's fields (which may recurse into
  // `find_symbol`/`reserve_symbol_id` for a containing symbol) can never
  // observe `canonical_decl` as unreserved partway through. Must be called
  // at most once per `canonical_decl`; callers must check `find_symbol`
  // first.
  uint32_t reserve_symbol_id(const clang::Decl *canonical_decl);

  // Appends `fact` to the batch. Must be called exactly once per id
  // returned by `reserve_symbol_id`, with `fact.id` equal to that id.
  void push_symbol(SymbolFact fact);

  // Interns `fid` (a `SourceManager`-local file) into the batch's file
  // table on first use, returning its wire `FileId`. `relative_path` is the
  // file's path made relative to the repository root (when this builder was
  // constructed with one) or the compile command's working directory
  // otherwise, when the file lies under that base, or the absolute path
  // otherwise (e.g. a system header). When a repository root is set, the
  // file's path is symlink-resolved first (`resolve_real_path`), so a
  // colcon `--symlink-install` header reached via `install/` records the
  // same repo-relative path as the same physical file reached directly
  // from `src/`.
  uint32_t intern_file(clang::SourceManager &source_manager, clang::FileID fid);

  // Returns the `relative_path` recorded for `file_id` by `intern_file`, or
  // `std::nullopt` if `file_id` was never interned by this builder.
  std::optional<std::string> file_relative_path(uint32_t file_id) const;

  // Whether `loc` is out of this driver's authority to emit full facts
  // for: a system header (this driver's original, unconditional scope
  // boundary), or -- only when this builder was constructed with a
  // `repo_root` -- any other location whose file does not resolve under
  // it (the C++ "external-header volume bound", docs/semantic-model.md
  // section 9.1 and plan/codekb.md item 24: full facts only for entities
  // under `--repo-root`, mirroring codekb-ra-worker's sysroot bound).
  //
  // When `repo_root_` is set, repository containment is authoritative and
  // `isInSystemHeader` is not consulted at all: `--repo-root` is an
  // explicit statement from the caller about what the repository is, and
  // a build system can flip `isInSystemHeader` with a single `-isystem`
  // flag on a path that is still under that declared root (colcon/ROS
  // does exactly this for every downstream package's dependency include
  // dirs -- plan item 34). Without `repo_root_`, `isInSystemHeader` is the
  // sole test, unchanged from this driver's original, pre-`--repo-root`
  // behavior. Both the file whose containment is being judged and
  // `repo_root_` itself are symlink-resolved (`resolve_real_path`/
  // `resolved_repo_root`) before the comparison, so a colcon
  // `--symlink-install` tree's `install/` header and its `src/` original
  // are recognized as the same, in-repo file.
  //
  // `extractor.cpp` calls this at exactly two kinds of site, and the
  // distinction between them is load-bearing (a real-scale Autoware
  // measurement caught a version that blurred it: eagerly stubbing every
  // external declaration merely *visited*, not just the ones referenced,
  // produced ~1.5M stubs for ~51.6k distinct declarations):
  //
  //   1. Ordinary declaration-order traversal (`VisitNamedDecl`,
  //      `VisitCXXRecordDecl`, `caller_symbol_for`'s own subject) calls
  //      this on the decl *being visited*, and skips it entirely -- no
  //      symbol, no evidence, nothing -- when external. This is what
  //      makes emission on-demand: a declaration inside an included
  //      external header that nothing in the repository ever names never
  //      produces a fact at all.
  //   2. `ensure_symbol` itself calls this on the decl it was asked to
  //      intern, which happens either from case 1 (already filtered to
  //      in-repo) or from a *reference* site (a call target,
  //      `declared_target`, an override/inherits/specializes endpoint
  //      reached from an in-repo subject, or a receiver/type reference).
  //      There, an external decl still gets a declaration-only stub (no
  //      definition span, no `contains`/`overrides`/`specializes`/
  //      `instantiates` edge of its own) -- reached, and thus recorded,
  //      only because in-repo code names it.
  //
  // `caller_symbol_for` returning `std::nullopt` for an external decl is
  // also what drops relations and call sites whose own location is
  // external: every fact-emitting `Visit*` gates on `current_caller()`.
  //
  // An invalid `loc`, or one backed by no file entry (a scratch/built-in
  // buffer), is treated as in-scope -- the same as this driver's behavior
  // before `repo_root` existed, since `isInSystemHeader` alone never
  // excluded those either.
  bool is_external(clang::SourceManager &source_manager, clang::SourceLocation loc) const;

  // Returns the `SymbolId` of the `File`-kind symbol for `file_id`
  // (interning one on first use). Used for `includes` relations, which
  // relate two files rather than two declarations, so it does not go
  // through the canonical-decl map at all.
  uint32_t intern_file_symbol(uint32_t file_id, const std::string &relative_path);

  // Interns `canonical_decl` (a record decl already canonicalized by the
  // caller, matching `find_symbol`/`reserve_symbol_id`'s convention) into
  // the batch's type table on first use, returning its wire `TypeId`.
  // `name`/`symbol` are only consulted on first use; a later call with the
  // same `canonical_decl` returns the cached id regardless of what `name`/
  // `symbol` it is passed, since a given record decl always has one name
  // and one (possibly absent) backing symbol within a session.
  uint32_t intern_type(const clang::Decl *canonical_decl, std::string name,
                       std::optional<uint32_t> symbol);

  // Appends a new `Evidence` record (`origin = clang`,
  // `semantic_authority = compiler_resolved`) and returns its id.
  // `expansion_span` is populated only for a fact that exists solely inside
  // a macro expansion, alongside the spelling-location-based `source_span`
  // (docs/semantic-model.md section 8).
  uint64_t add_evidence(std::optional<SourceSpan> source_span,
                        std::optional<SourceSpan> expansion_span = std::nullopt);

  void add_relation(RelationKind kind, uint32_t subject, uint32_t object, uint64_t evidence);

  // Whether `add_relation(kind, subject, object, ...)` would be a no-op
  // (the edge is already present) if called right now, without mutating any
  // state. `add_relation` itself already dedups on `(kind, subject, object)`
  // via `emitted_relations_`, but it does so only AFTER its caller has built
  // an `Evidence` record for the attempt -- fine for the low-frequency paths
  // that predate this method (inherits/overrides/...: a duplicate there is
  // rare), but the type-position-reference traversal (extractor.cpp's
  // `handle_type_position_reference`) makes "the same edge visited more
  // than once in one translation unit" the NORMAL case (e.g. two
  // parameters of one function sharing a type, or a field and a local
  // variable elsewhere in the same class both naming it), so building,
  // then orphaning, an `Evidence` record for every dropped duplicate would
  // measurably inflate the evidence table. A caller on that path checks
  // this FIRST and skips `add_evidence` entirely when it is already true.
  bool relation_recorded(RelationKind kind, uint32_t subject, uint32_t object) const;

  // Appends a new `CallSiteFact` and returns its id.
  uint32_t add_call_site(uint32_t caller, SourceSpan span, DispatchKind dispatch,
                          std::optional<uint32_t> declared_target,
                          std::optional<uint32_t> receiver_type, Resolution resolution,
                          uint64_t evidence);

  // Appends a new `CallTargetFact`.
  void add_call_target(uint32_t call_site, uint32_t target, EdgeModality modality,
                        uint64_t evidence);

  // Appends a new `Macro`-kind `SymbolFact` for a preprocessor macro named
  // `name` (macros have no C++ scoping, so `semantic_path` is the bare
  // macro name) and returns its id. Unlike `reserve_symbol_id`/
  // `push_symbol`, this does not go through the canonical-decl map -- a
  // macro is not a `clang::Decl` -- so `extractor.cpp`'s `PPCallbacks`
  // handler is responsible for not calling this twice for the same macro
  // name within a session.
  uint32_t intern_macro_symbol(const std::string &name,
                               std::optional<SourceSpan> definition_span);

  // Computes the wire `SourceSpan` for `range` using the *spelling*
  // location of each endpoint: `start_*` from the spelling location of
  // `range`'s begin, `end_*` from `Lexer::getLocForEndOfToken` applied to
  // the spelling location of `range`'s end, so the end position is
  // exclusive per the wire contract. For code outside any macro expansion,
  // spelling and expansion locations coincide. Returns `std::nullopt` if
  // any location involved is invalid.
  std::optional<SourceSpan> make_span(clang::SourceManager &source_manager,
                                       const clang::LangOptions &lang_opts,
                                       clang::SourceRange range);

  // As `make_span`, but using the *expansion* location of each endpoint --
  // where macro-expanded code actually runs, rather than where its tokens
  // are spelled in a macro definition. `CallSiteFact::span` always uses
  // this (docs/semantic-model.md section 6, `MacroGenerated`: "the call
  // exists only post-expansion"); `Evidence::source_span` always uses
  // `make_span` instead, with `Evidence::expansion_span` set alongside it
  // from this method exactly when the fact's location is inside a macro
  // expansion.
  std::optional<SourceSpan> make_expansion_span(clang::SourceManager &source_manager,
                                                const clang::LangOptions &lang_opts,
                                                clang::SourceRange range);

  size_t total_facts() const { return batch_.total_facts(); }
  bool empty() const { return batch_.empty(); }

  // Moves the accumulated batch out of this builder. After this call the
  // builder's batch is empty again; its id counters and interning maps are
  // unaffected, so it must not be used to build a second, independent
  // batch (this driver only ever calls this once, right before emitting
  // `Done`).
  FactBatch take_batch();

  uint32_t build_context() const { return build_context_; }
  const std::string &extractor_version() const { return extractor_version_; }

  // The `codekb_schema::SCHEMA_VERSION` this driver was built against
  // (`codekb::kSchemaVersion` in protocol.hpp), exposed here so
  // extractor.cpp can fill in `StableSymbolKey::schema_version` without
  // needing its own copy of the constant.
  uint32_t schema_version() const { return schema_version_; }

  // The language every `SymbolFact` this builder pushes from now on gets
  // tagged with; see `set_language`.
  Language language() const { return language_; }

  // Sets the language this whole translation unit's facts carry. Called
  // exactly once per session, from
  // `SemanticFrontendAction::BeginSourceFileAction`, as soon as Clang's
  // `LangOptions` are available (before any AST traversal or preprocessor
  // callback runs) -- `!LangOptions::CPlusPlus` is the sole, authoritative
  // test; a driver invocation is always exactly one translation unit (see
  // `main.cpp::run`), so one call covers the whole batch. Defaults to
  // `Language::Cxx` (this builder's original, only behavior) until set, so
  // a caller that never calls this (none in production; only a test
  // constructing a `FactBuilder` directly without going through the real
  // frontend action) keeps the previous behavior.
  void set_language(Language language) { language_ = language; }

  // Records `file_id` (already interned via `intern_file`) as this
  // session's translation unit main file, for the per-header-dedup plan's
  // Stage 2 grouping pass (`grouping.hpp`'s `group_facts`): a fact whose
  // anchor file is the main file belongs to the MAIN group, matching
  // `codekb_schema::protocol::FactsGroup::anchor_path`'s `None` case.
  // Called exactly once per session, from
  // `SemanticFrontendAction::BeginSourceFileAction`, right after this
  // builder interns `SourceManager::getMainFileID()` -- before that call
  // there is nothing to record, so this has no "unset" sentinel behavior to
  // document beyond `main_file_id()` returning `std::nullopt` until then.
  void set_main_file_id(uint32_t file_id) { main_file_id_ = file_id; }

  // The file id `set_main_file_id` recorded, or `std::nullopt` if it was
  // never called (a test constructing `FactBuilder` directly, mirroring
  // `language()`'s own "no production caller skips this" doc comment).
  std::optional<uint32_t> main_file_id() const { return main_file_id_; }

private:
  uint32_t build_context_;
  std::string extractor_version_;
  std::string compile_directory_;
  std::optional<std::string> repo_root_;
  uint32_t schema_version_;
  Language language_ = Language::Cxx;
  std::optional<uint32_t> main_file_id_;

  uint32_t next_file_id_ = 0;
  // `clang::FileID` has no `std::hash` specialization (only the
  // `llvm::DenseMapInfo` LLVM's own containers use), hence `DenseMap` here
  // rather than `std::unordered_map`.
  llvm::DenseMap<clang::FileID, uint32_t> file_ids_;
  std::unordered_map<uint32_t, uint32_t> file_symbol_ids_;

  uint32_t next_symbol_id_ = 0;
  llvm::DenseMap<const clang::Decl *, uint32_t> symbol_ids_;

  uint32_t next_type_id_ = 0;
  llvm::DenseMap<const clang::Decl *, uint32_t> type_ids_;

  uint32_t next_call_site_id_ = 0;
  uint64_t next_evidence_id_ = 0;

  // Relation edges already emitted, keyed by (kind, subject, object).
  // The store's relations table has exactly this primary key (per snapshot
  // and build context), so emitting the same edge twice — e.g. two uses of
  // the same member inside one function body — would be rejected at
  // ingestion. First evidence wins; duplicates are dropped here.
  std::set<std::tuple<int, uint32_t, uint32_t>> emitted_relations_;

  // Computes the wire `SourceSpan` for `range`, resolving each endpoint via
  // `resolve_loc` (either `SourceManager::getSpellingLoc` or
  // `getExpansionLoc`, chosen by `make_span`/`make_expansion_span`). Shared
  // implementation so the two only differ in that one choice.
  std::optional<SourceSpan>
  make_span_impl(clang::SourceManager &source_manager, const clang::LangOptions &lang_opts,
                 clang::SourceRange range,
                 clang::SourceLocation (clang::SourceManager::*resolve_loc)(clang::SourceLocation)
                     const);

  // Resolves `lexical_absolute` (the dot-normalized absolute path backing
  // `file_id`) to its real, symlink-free form via `llvm::sys::fs::real_path`,
  // memoized per `FileID` in `real_path_cache_` -- shared by `is_external`'s
  // containment test and `intern_file`'s repo-relative-path computation, both
  // on the same hot path `is_external` itself is. A resolution failure
  // (broken symlink, permission error, or a path with no real filesystem
  // entry) falls back to `lexical_absolute` unresolved; this must never fail
  // extraction. `const` (the cache is `mutable`) so both the `const`
  // `is_external` and the non-`const` `intern_file` can share it.
  std::string resolve_real_path(clang::FileID file_id, const std::string &lexical_absolute) const;

  // The symlink-resolved form of `repo_root_`, computed once and cached in
  // `resolved_repo_root_`. Resolving the root the same way as every file
  // path (`resolve_real_path`) keeps containment comparisons
  // symlink-consistent: an unresolved root compared against a resolved file
  // path would spuriously fail containment whenever the repository root
  // itself is reached through a symlink. Precondition: `repo_root_.has_value()`
  // (both call sites check this first).
  const std::string &resolved_repo_root() const;

  FactBatch batch_;

  // Per-`FileID` memoized result of `resolve_real_path`. `mutable` because
  // `is_external` -- a logically read-only query -- populates it too.
  mutable llvm::DenseMap<clang::FileID, std::string> real_path_cache_;

  // Memoized result of `resolved_repo_root`. `mutable` for the same reason
  // as `real_path_cache_`.
  mutable std::optional<std::string> resolved_repo_root_;
};

} // namespace codekb
