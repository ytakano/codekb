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
#include <string>
#include <string_view>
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
// `Impl`, `Crate`, `Package`, ...) or the kinds task 17 covers (`Macro`,
// `TemplateParameter`), so this enum is intentionally a strict subset rather
// than a full mirror.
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
  File,
};

// The wire (snake_case) name of `kind`, matching
// `codekb_schema::enums::SymbolKind`'s serde representation.
std::string_view symbol_kind_name(SymbolKind kind);

// Mirrors `codekb_schema::enums::Visibility`.
enum class Visibility { Public, Crate, Restricted, Private };

std::string_view visibility_name(Visibility visibility);

// Mirrors the subset of `codekb_schema::enums::RelationKind` this driver
// emits this task (`declares`/`defines` are deliberately not emitted; see
// extractor.cpp's module doc comment).
enum class RelationKind { Contains, Inherits, References, Includes };

std::string_view relation_kind_name(RelationKind kind);

// Mirrors the subset of `codekb_schema::enums::DispatchKind` this driver
// emits. Every call site this task produces resolves `Resolution::Exact`
// with `EdgeModality::Must` (virtual and function-pointer calls are skipped
// entirely, see extractor.cpp), so unlike the Rust `CallSiteFact` this type
// has no `resolution` field: `protocol.cpp` writes the literal wire string
// `"exact"` for every call site it encodes.
enum class DispatchKind { Direct, Constructor, Operator };

std::string_view dispatch_kind_name(DispatchKind kind);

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

// Mirrors `codekb_schema::facts::SymbolFact`. `language` and
// `package_or_crate` are always `"cxx"` / `"."` for this driver, so unlike
// the Rust struct they are not stored per-instance; `protocol.cpp` writes
// the constants directly.
struct SymbolFact {
  uint32_t id = 0;
  StableSymbolKey stable_key;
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

// Mirrors `codekb_schema::facts::CallSiteFact`, minus `resolution` (always
// `Exact`; see `DispatchKind`'s doc comment) and `declared_target`/
// `receiver_type` (always `None` this task: `declared_target` is for
// dynamic-dispatch call sites, which this task skips entirely, and no type
// table is built yet to populate `receiver_type`).
struct CallSiteFact {
  uint32_t id = 0;
  uint32_t caller = 0;
  SourceSpan span;
  DispatchKind dispatch = DispatchKind::Direct;
  uint32_t build_context = 0;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::CallTargetFact`, minus `modality` (always
// `Must`: every call site this driver emits resolves `Exact`, and
// `Must` iff `Exact` per docs/semantic-model.md section 5.3).
struct CallTargetFact {
  uint32_t call_site = 0;
  uint32_t target = 0;
  uint64_t evidence = 0;
};

// Mirrors `codekb_schema::facts::Evidence`, minus `expansion_span` (always
// `None`: this driver does not yet track macro-expansion provenance),
// `origin` (always `Clang`) and `semantic_authority` (always
// `CompilerResolved`).
struct Evidence {
  uint64_t id = 0;
  std::optional<SourceSpan> source_span;
  std::string extractor_version;
  uint32_t build_context = 0;
};

// Mirrors `codekb_schema::protocol::FileFact`.
struct FileFact {
  uint32_t id = 0;
  std::string relative_path;
};

// Mirrors `codekb_schema::protocol::FactBatch`.
struct FactBatch {
  std::vector<FileFact> files;
  std::vector<SymbolFact> symbols;
  std::vector<RelationFact> relations;
  std::vector<CallSiteFact> call_sites;
  std::vector<CallTargetFact> call_targets;
  std::vector<Evidence> evidence;

  // The count `Done.facts_sent` reports: every base fact this batch carries,
  // deliberately excluding `files`, which is metadata about the batch (a
  // file table for spans to reference) rather than a fact in its own right
  // -- mirroring `codekb_schema::protocol`'s own sample batch, where a batch
  // with 1 symbol + 1 relation + 1 call site + 1 call target + 1 evidence
  // record (and an empty file table) reports `facts_sent: 5`.
  size_t total_facts() const {
    return symbols.size() + relations.size() + call_sites.size() + call_targets.size() +
           evidence.size();
  }

  bool empty() const { return total_facts() == 0; }
};

// Counts of call sites this driver recognized but deliberately did not
// extract, because doing so is out of this task's scope (task 17 covers
// virtual dispatch and templates; function-pointer targets are a distinct,
// later formalization). `main.cpp` reports these as `Diagnostic` notes so
// the coverage loss is visible on every run rather than silently absent.
struct ExtractionStats {
  uint64_t skipped_virtual_calls = 0;
  uint64_t skipped_function_pointer_calls = 0;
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
  FactBuilder(uint32_t build_context, std::string extractor_version,
              std::string compile_directory);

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
  // file's path made relative to the compile command's working directory
  // this builder was constructed with, when the file lies under it, or the
  // absolute path otherwise (e.g. a system header).
  uint32_t intern_file(clang::SourceManager &source_manager, clang::FileID fid);

  // Returns the `relative_path` recorded for `file_id` by `intern_file`, or
  // `std::nullopt` if `file_id` was never interned by this builder.
  std::optional<std::string> file_relative_path(uint32_t file_id) const;

  // Returns the `SymbolId` of the `File`-kind symbol for `file_id`
  // (interning one on first use). Used for `includes` relations, which
  // relate two files rather than two declarations, so it does not go
  // through the canonical-decl map at all.
  uint32_t intern_file_symbol(uint32_t file_id, const std::string &relative_path);

  // Appends a new `Evidence` record (`origin = clang`,
  // `semantic_authority = compiler_resolved`, `expansion_span = None`) and
  // returns its id.
  uint64_t add_evidence(std::optional<SourceSpan> source_span);

  void add_relation(RelationKind kind, uint32_t subject, uint32_t object, uint64_t evidence);

  // Appends a new `CallSiteFact` (`resolution = exact` implicitly; see
  // `DispatchKind`'s doc comment) and returns its id.
  uint32_t add_call_site(uint32_t caller, SourceSpan span, DispatchKind dispatch,
                          uint64_t evidence);

  // Appends a new `CallTargetFact` (`modality = must` implicitly).
  void add_call_target(uint32_t call_site, uint32_t target, uint64_t evidence);

  // Computes the wire `SourceSpan` for `range`: `start_*` from the spelling
  // location of `range`'s begin, `end_*` from
  // `Lexer::getLocForEndOfToken` applied to the spelling location of
  // `range`'s end, so the end position is exclusive per the wire contract.
  // Returns `std::nullopt` if any location involved is invalid.
  std::optional<SourceSpan> make_span(clang::SourceManager &source_manager,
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

private:
  uint32_t build_context_;
  std::string extractor_version_;
  std::string compile_directory_;
  uint32_t schema_version_;

  uint32_t next_file_id_ = 0;
  // `clang::FileID` has no `std::hash` specialization (only the
  // `llvm::DenseMapInfo` LLVM's own containers use), hence `DenseMap` here
  // rather than `std::unordered_map`.
  llvm::DenseMap<clang::FileID, uint32_t> file_ids_;
  std::unordered_map<uint32_t, uint32_t> file_symbol_ids_;

  uint32_t next_symbol_id_ = 0;
  llvm::DenseMap<const clang::Decl *, uint32_t> symbol_ids_;

  uint32_t next_call_site_id_ = 0;
  uint64_t next_evidence_id_ = 0;

  FactBatch batch_;
};

} // namespace codekb
