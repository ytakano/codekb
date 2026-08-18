#include "facts.hpp"

#include "protocol.hpp"

#include <clang/Basic/SourceManager.h>
#include <clang/Lex/Lexer.h>

#include <llvm/ADT/SmallString.h>
#include <llvm/ADT/StringRef.h>
#include <llvm/Support/ErrorHandling.h>
#include <llvm/Support/FileSystem.h>
#include <llvm/Support/MD5.h>
#include <llvm/Support/Path.h>

#include <system_error>
#include <utility>

namespace codekb {

std::string_view symbol_kind_name(SymbolKind kind) {
  switch (kind) {
  case SymbolKind::Namespace:
    return "namespace";
  case SymbolKind::Class:
    return "class";
  case SymbolKind::Union:
    return "union";
  case SymbolKind::Enum:
    return "enum";
  case SymbolKind::EnumVariant:
    return "enum_variant";
  case SymbolKind::TypeAlias:
    return "type_alias";
  case SymbolKind::Function:
    return "function";
  case SymbolKind::Method:
    return "method";
  case SymbolKind::Constructor:
    return "constructor";
  case SymbolKind::Destructor:
    return "destructor";
  case SymbolKind::Operator:
    return "operator";
  case SymbolKind::Field:
    return "field";
  case SymbolKind::Variable:
    return "variable";
  case SymbolKind::Macro:
    return "macro";
  case SymbolKind::File:
    return "file";
  }
  return "function";
}

std::string_view language_name(Language language) {
  switch (language) {
  case Language::Cxx:
    return "cxx";
  case Language::C:
    return "c";
  }
  return "cxx";
}

std::string_view visibility_name(Visibility visibility) {
  switch (visibility) {
  case Visibility::Public:
    return "public";
  case Visibility::Crate:
    return "crate";
  case Visibility::Restricted:
    return "restricted";
  case Visibility::Private:
    return "private";
  }
  return "public";
}

std::string_view relation_kind_name(RelationKind kind) {
  switch (kind) {
  case RelationKind::Contains:
    return "contains";
  case RelationKind::Inherits:
    return "inherits";
  case RelationKind::References:
    return "references";
  case RelationKind::Includes:
    return "includes";
  case RelationKind::Overrides:
    return "overrides";
  case RelationKind::Specializes:
    return "specializes";
  case RelationKind::Instantiates:
    return "instantiates";
  case RelationKind::Constructs:
    return "constructs";
  case RelationKind::Destroys:
    return "destroys";
  case RelationKind::Throws:
    return "throws";
  case RelationKind::Allocates:
    return "allocates";
  case RelationKind::AccessesGlobalState:
    return "accesses_global_state";
  case RelationKind::BindsFunctionPointer:
    return "binds_function_pointer";
  }
  // Every `RelationKind` enumerator is handled above, so reaching this point
  // means `kind` holds a value outside the enum's declared range (a corrupt
  // or out-of-range value, e.g. from memory corruption or an enum grown on
  // one side without updating this switch) -- silently mapping it to
  // `"contains"` would misclassify the emitted fact rather than surface the
  // bug, a fact-integrity hazard. Fail loudly instead.
  llvm::report_fatal_error("relation_kind_name: RelationKind value has no known name");
}

std::string_view dispatch_kind_name(DispatchKind kind) {
  switch (kind) {
  case DispatchKind::Direct:
    return "direct";
  case DispatchKind::Constructor:
    return "constructor";
  case DispatchKind::Destructor:
    return "destructor";
  case DispatchKind::Operator:
    return "operator";
  case DispatchKind::CxxVirtual:
    return "cxx_virtual";
  case DispatchKind::CxxMemberPointer:
    return "cxx_member_pointer";
  case DispatchKind::FunctionPointer:
    return "function_pointer";
  case DispatchKind::MacroGenerated:
    return "macro_generated";
  }
  return "direct";
}

std::string_view edge_modality_name(EdgeModality modality) {
  switch (modality) {
  case EdgeModality::Must:
    return "must";
  case EdgeModality::May:
    return "may";
  }
  return "must";
}

std::string_view candidate_completeness_name(CandidateCompleteness completeness) {
  switch (completeness) {
  case CandidateCompleteness::CompleteWithinBuildContext:
    return "complete_within_build_context";
  case CandidateCompleteness::Unknown:
    return "unknown";
  }
  return "unknown";
}

std::string_view resolution_failure_name(ResolutionFailure failure) {
  switch (failure) {
  case ResolutionFailure::UnknownFunctionPointerTarget:
    return "unknown_function_pointer_target";
  case ResolutionFailure::UnsupportedDynamicLoading:
    return "unsupported_dynamic_loading";
  }
  return "unknown_function_pointer_target";
}

std::string md5_hex(std::string_view data) {
  llvm::MD5 md5;
  md5.update(llvm::StringRef(data.data(), data.size()));
  llvm::MD5::MD5Result result;
  md5.final(result);
  // `digest()` renders lower-case hex (llvm/lib/Support/MD5.cpp:
  // `toHex(*this, /*LowerCase*/ true, Str)`), matching the wire contract's
  // 32-character lowercase hex string exactly. Two `.str()` calls:
  // `SmallString::str()` to a `StringRef`, then `StringRef::str()` to a
  // `std::string`.
  return result.digest().str().str();
}

namespace {

// Resolves `path` (as recorded by a `FileEntryRef`, which may be relative to
// however it was found on an include search path) to an absolute path,
// using `compile_directory` as the base for a relative one, then strips
// `.`/`..` components -- the same normalization `main.cpp`'s own
// `resolve_path` applies to CLI-supplied paths, kept as a separate, smaller
// copy here because this one additionally needs to report a
// compile-directory-relative path below, which `main.cpp`'s helper has no
// reason to do.
std::string to_absolute(llvm::StringRef compile_directory, llvm::StringRef path) {
  llvm::SmallString<256> result;
  if (llvm::sys::path::is_absolute(path)) {
    result = path;
  } else {
    result = compile_directory;
    llvm::sys::path::append(result, path);
  }
  llvm::sys::path::remove_dots(result, /*remove_dot_dot=*/true);
  return std::string(result.str());
}

// Makes absolute path `absolute` relative to `relativize_base` when it lies
// under it, else returns `absolute` unchanged. Split out of
// `relative_or_absolute` so `FactBuilder::intern_file` can insert a
// symlink-resolution step (`FactBuilder::resolve_real_path`) between
// absolutizing and relativizing when `--repo-root` is set, without
// duplicating the base-trimming/prefix-match logic.
std::string make_relative(llvm::StringRef relativize_base, llvm::StringRef absolute) {
  llvm::StringRef base = relativize_base;
  while (!base.empty() && llvm::sys::path::is_separator(base.back())) {
    base = base.drop_back();
  }
  if (!base.empty() && absolute.starts_with(base) && absolute.size() > base.size() &&
      llvm::sys::path::is_separator(absolute[base.size()])) {
    return std::string(absolute.substr(base.size() + 1));
  }
  return std::string(absolute);
}

// Implements the file-table `relative_path` rule: `entry_name` is first
// absolutized against `absolutize_base` (the COMPILE directory -- a
// relative entry name always means "relative to where the compiler ran"),
// then made relative to `relativize_base` when it lies under it, else
// returned absolute. The two bases differ whenever `--repo-root` is set
// and the compilation database compiles from a subdirectory (colcon runs
// from build/<pkg>/): the FileFact contract wants REPOSITORY-relative
// paths, but relative entry names are still compile-directory-relative.
// Used only for the NO-`--repo-root` case (`intern_file` handles the
// `--repo-root` case itself, via `resolve_real_path` +
// `FactBuilder::resolved_repo_root` + `make_relative`, so a symlinked path
// gets canonicalized before it is relativized).
std::string relative_or_absolute(const std::string &absolutize_base,
                                 const std::string &relativize_base,
                                 llvm::StringRef entry_name) {
  const std::string absolute = to_absolute(absolutize_base, entry_name);
  return make_relative(relativize_base, absolute);
}

// Whether absolute path `path` lies at, or in a subdirectory of, absolute
// directory `root` -- a path-component prefix match (via a following path
// separator), not a raw string prefix, so e.g. "/repo-extra" is correctly
// not considered under root "/repo". Shared implementation behind
// `FactBuilder::is_external`.
bool is_under_root(llvm::StringRef path, llvm::StringRef root) {
  while (!root.empty() && llvm::sys::path::is_separator(root.back())) {
    root = root.drop_back();
  }
  if (root.empty() || path == root) {
    return true;
  }
  return path.starts_with(root) && path.size() > root.size() &&
         llvm::sys::path::is_separator(path[root.size()]);
}

} // namespace

FactBuilder::FactBuilder(uint32_t build_context, std::string extractor_version,
                          std::string compile_directory, std::optional<std::string> repo_root)
    : build_context_(build_context), extractor_version_(std::move(extractor_version)),
      compile_directory_(std::move(compile_directory)), repo_root_(std::move(repo_root)),
      schema_version_(kSchemaVersion) {}

std::optional<uint32_t> FactBuilder::find_symbol(const clang::Decl *canonical_decl) const {
  const auto it = symbol_ids_.find(canonical_decl);
  if (it == symbol_ids_.end()) {
    return std::nullopt;
  }
  return it->second;
}

uint32_t FactBuilder::reserve_symbol_id(const clang::Decl *canonical_decl) {
  const uint32_t id = next_symbol_id_++;
  symbol_ids_.try_emplace(canonical_decl, id);
  return id;
}

void FactBuilder::push_symbol(SymbolFact fact) { batch_.symbols.push_back(std::move(fact)); }

uint32_t FactBuilder::intern_file(clang::SourceManager &source_manager, clang::FileID fid) {
  const auto it = file_ids_.find(fid);
  if (it != file_ids_.end()) {
    return it->second;
  }

  const uint32_t id = next_file_id_++;
  file_ids_.try_emplace(fid, id);

  std::string relative_path;
  if (const clang::OptionalFileEntryRef entry = source_manager.getFileEntryRefForID(fid)) {
    // The FileFact contract (codekb-schema protocol.rs) is REPOSITORY-ROOT
    // relative, or absolute for a file outside the repository. Relativizing
    // against the COMPILE directory instead silently violated it whenever
    // the two differ: a colcon build compiles from build/<pkg>/, so a
    // generated rosidl header came out as "rosidl_generator_c/...", the
    // Rust side joined that against the repo root, found nothing to hash,
    // and every shard touching generated headers re-extracted forever --
    // the C++ twin of the Rust worker's workspace-root rebase defect
    // (plan item 24's incremental-update triage, 2,297 of 2,592 Autoware
    // shards). Without --repo-root, the old compile-directory behavior is
    // kept: the golden fixtures' compile directory IS their root.
    if (repo_root_.has_value()) {
      // Resolve symlinks the same way `is_external` does (see its doc
      // comment for the colcon `--symlink-install` motivation): the SAME
      // physical header reached via an `install/` symlink from one
      // package and directly from `src/` in another must record ONE
      // repo-relative path, not two, or the store would see two files
      // where there is only one.
      const std::string lexical_absolute = to_absolute(compile_directory_, entry->getName());
      const std::string absolute = resolve_real_path(fid, lexical_absolute);
      relative_path = make_relative(resolved_repo_root(), absolute);
    } else {
      relative_path =
          relative_or_absolute(compile_directory_, compile_directory_, entry->getName());
    }
  } else {
    // No backing file entry (a scratch/builtin buffer, e.g. `<built-in>` or
    // a `-D` command-line macro buffer): fall back to whatever name the
    // `SourceManager` reports, which is always safe to call even then. An
    // EMPTY name is normalized to a pseudo name so downstream incremental
    // bookkeeping can classify it (an empty path can never be hashed, and
    // used to invalidate its shard on every update -- plan item 24).
    relative_path =
        std::string(source_manager.getFilename(source_manager.getLocForStartOfFile(fid)));
    if (relative_path.empty()) {
      relative_path = "<unknown>";
    }
  }
  batch_.files.push_back(FileFact{id, relative_path});
  return id;
}

std::string FactBuilder::resolve_real_path(clang::FileID file_id,
                                           const std::string &lexical_absolute) const {
  if (const auto it = real_path_cache_.find(file_id); it != real_path_cache_.end()) {
    return it->second;
  }
  // `real_path` hits the filesystem, so this is memoized per `FileID` --
  // this runs on the same hot path as `is_external` (every declaration
  // visited or referenced) and `intern_file` (once per distinct file, but
  // still filesystem I/O either way). A failure (broken symlink,
  // permission error, or `lexical_absolute` naming a path with no real
  // filesystem entry) falls back to the lexical path unresolved -- a
  // filesystem hiccup must never abort extraction. `intern_file` already
  // keeps pseudo/scratch-buffer names (an empty name, `<built-in>`, ...)
  // out of this path entirely by only calling it when a `FileEntryRef`
  // exists (see its own `else` branch and `is_external`'s `!entry` check).
  llvm::SmallString<256> resolved;
  const std::error_code error = llvm::sys::fs::real_path(lexical_absolute, resolved);
  const std::string result = error ? lexical_absolute : std::string(resolved.str());
  real_path_cache_.try_emplace(file_id, result);
  return result;
}

const std::string &FactBuilder::resolved_repo_root() const {
  if (!resolved_repo_root_.has_value()) {
    // Resolved once, the same way as every file path (`resolve_real_path`
    // above), so containment comparisons stay symlink-consistent on both
    // sides: comparing a resolved file path against an UNRESOLVED root
    // would spuriously report "not under root" whenever the repository
    // root itself is reached through a symlink (e.g. a scratch checkout
    // under a symlinked `/tmp` on some platforms). Precondition: only
    // called when `repo_root_.has_value()` -- both call sites below
    // (`is_external`, `intern_file`) check that first.
    llvm::SmallString<256> resolved;
    const std::string &root = *repo_root_;
    const std::error_code error = llvm::sys::fs::real_path(root, resolved);
    resolved_repo_root_ = error ? root : std::string(resolved.str());
  }
  return *resolved_repo_root_;
}

std::optional<std::string> FactBuilder::file_relative_path(uint32_t file_id) const {
  // Ids are assigned densely from 0 in `intern_file`, and `batch_.files` is
  // appended to in that same order, so `batch_.files[file_id]` is always
  // the entry for `file_id` when it is in range.
  if (file_id >= batch_.files.size()) {
    return std::nullopt;
  }
  const auto index = static_cast<std::size_t>(file_id);
  return batch_.files.at(index).relative_path;
}

// `--repo-root` is an explicit statement, from the CALLER, about what the
// repository is, and it must outrank a heuristic that a build system can
// flip with a single compile flag: colcon/ROS compiles each downstream
// package with its dependencies' install trees passed as `-isystem` (e.g.
// `-isystem
// /autoware_workspace/install/autoware_vehicle_info_utils/include/autoware_vehicle_info_utils`,
// captured verbatim from an Autoware compile command), and those install
// trees are UNDER the declared repository root. Before this ordering,
// `isInSystemHeader` -- driven purely by that `-isystem` flag -- decided
// first and won unconditionally, so every repository header seen through a
// dependency's include path was misclassified as external: no definition
// span, no `contains` edge, no type-position reference, for any
// declaration in it, from every downstream package's translation unit
// (plan item 34; measured on `autoware::vehicle_info_utils::VehicleInfo`,
// 7 of its 11 sessions were declaration-only stubs for exactly this
// reason). Once `--repo-root` is given, repository containment is what
// decides, full stop -- `isInSystemHeader` is consulted only when the
// caller supplied no root at all, which is exactly this driver's original,
// pre-`--repo-root` behavior.
bool FactBuilder::is_external(clang::SourceManager &source_manager,
                              clang::SourceLocation loc) const {
  if (loc.isInvalid()) {
    return false;
  }
  if (!repo_root_.has_value()) {
    return source_manager.isInSystemHeader(loc);
  }
  const clang::FileID file_id = source_manager.getFileID(loc);
  if (file_id.isInvalid()) {
    return false;
  }
  const clang::OptionalFileEntryRef entry = source_manager.getFileEntryRefForID(file_id);
  if (!entry) {
    return false; // a scratch/built-in buffer: not a real file to judge.
  }
  // Resolve symlinks before comparing: a colcon `--symlink-install` tree
  // makes an installed header a SYMLINK to its `src/` original, and
  // `entry->getName()` reports whichever path Clang opened (the
  // `install/` one, seen from a downstream package's TU). A symlink
  // pointing INSIDE the repository root resolves to an in-repo path here,
  // so it is correctly never external; a symlink pointing OUTSIDE the
  // root -- e.g. into a system-wide install -- correctly still resolves to
  // an external path. `resolved_repo_root()` resolves the other side of
  // the comparison the same way, so a repo root itself reached through a
  // symlink does not spuriously break containment.
  const std::string lexical_absolute = to_absolute(compile_directory_, entry->getName());
  const std::string absolute = resolve_real_path(file_id, lexical_absolute);
  return !is_under_root(absolute, resolved_repo_root());
}

uint32_t FactBuilder::intern_type(const clang::Decl *canonical_decl, std::string name,
                                  std::optional<uint32_t> symbol) {
  const auto it = type_ids_.find(canonical_decl);
  if (it != type_ids_.end()) {
    return it->second;
  }
  const uint32_t id = next_type_id_++;
  type_ids_.try_emplace(canonical_decl, id);
  batch_.types.push_back(TypeFact{id, std::move(name), symbol});
  return id;
}

uint32_t FactBuilder::intern_file_symbol(uint32_t file_id, const std::string &relative_path) {
  const auto it = file_symbol_ids_.find(file_id);
  if (it != file_symbol_ids_.end()) {
    return it->second;
  }

  const uint32_t id = next_symbol_id_++;
  file_symbol_ids_.try_emplace(file_id, id);

  // The semantic path of a `File`-kind symbol is its relative path itself
  // (docs/semantic-model.md section 4.3: "canonical qualified path"; a
  // repository-relative path is already exactly that for a source file, and
  // matches the bare paths fixtures such as `generated_headers` assert for
  // an `includes` relation's endpoints). Fingerprinted on the same string,
  // matching task 4's "fingerprint = MD5 of the path string".
  const std::string &semantic_path = relative_path;
  std::string fingerprint = md5_hex(relative_path);

  StableSymbolKey key{schema_version_, semantic_path, SymbolKind::File, fingerprint};

  const uint64_t evidence_id = add_evidence(std::nullopt);
  SymbolFact fact{id,
                  key,
                  language_,
                  SymbolKind::File,
                  relative_path,
                  semantic_path,
                  std::nullopt,
                  build_context_,
                  Visibility::Public,
                  evidence_id};
  push_symbol(std::move(fact));
  return id;
}

uint32_t FactBuilder::intern_macro_symbol(const std::string &name,
                                          std::optional<SourceSpan> definition_span) {
  const uint32_t id = next_symbol_id_++;

  // Macros have no C++ scoping, so the semantic path is the bare name.
  const std::string fingerprint = md5_hex("macro:" + name);
  StableSymbolKey key{schema_version_, name, SymbolKind::Macro, fingerprint};

  const uint64_t evidence_id = add_evidence(definition_span);
  SymbolFact fact{id,   key,  language_,      SymbolKind::Macro, name,
                  name, definition_span, build_context_, Visibility::Public,
                  evidence_id};
  push_symbol(std::move(fact));
  return id;
}

uint64_t FactBuilder::add_evidence(std::optional<SourceSpan> source_span,
                                    std::optional<SourceSpan> expansion_span) {
  const uint64_t id = next_evidence_id_++;
  batch_.evidence.push_back(
      Evidence{id, source_span, expansion_span, extractor_version_, build_context_});
  return id;
}

void FactBuilder::add_relation(RelationKind kind, uint32_t subject, uint32_t object,
                                uint64_t evidence) {
  if (!emitted_relations_.emplace(static_cast<int>(kind), subject, object).second) {
    return;
  }
  batch_.relations.push_back(RelationFact{subject, kind, object, build_context_, evidence});
}

bool FactBuilder::relation_recorded(RelationKind kind, uint32_t subject, uint32_t object) const {
  return emitted_relations_.find(std::make_tuple(static_cast<int>(kind), subject, object)) !=
         emitted_relations_.end();
}

uint32_t FactBuilder::add_call_site(uint32_t caller, SourceSpan span, DispatchKind dispatch,
                                     std::optional<uint32_t> declared_target,
                                     std::optional<uint32_t> receiver_type, Resolution resolution,
                                     uint64_t evidence) {
  const uint32_t id = next_call_site_id_++;
  batch_.call_sites.push_back(CallSiteFact{id, caller, span, dispatch, declared_target,
                                            receiver_type, resolution, build_context_, evidence});
  return id;
}

void FactBuilder::add_call_target(uint32_t call_site, uint32_t target, EdgeModality modality,
                                   uint64_t evidence) {
  batch_.call_targets.push_back(CallTargetFact{call_site, target, modality, evidence});
}

std::optional<SourceSpan> FactBuilder::make_span_impl(
    clang::SourceManager &source_manager, const clang::LangOptions &lang_opts,
    clang::SourceRange range,
    clang::SourceLocation (clang::SourceManager::*resolve_loc)(clang::SourceLocation) const) {
  if (range.isInvalid()) {
    return std::nullopt;
  }
  const clang::SourceLocation begin = (source_manager.*resolve_loc)(range.getBegin());
  const clang::SourceLocation end_start = (source_manager.*resolve_loc)(range.getEnd());
  if (begin.isInvalid() || end_start.isInvalid()) {
    return std::nullopt;
  }
  const clang::SourceLocation end =
      clang::Lexer::getLocForEndOfToken(end_start, 0, source_manager, lang_opts);
  if (end.isInvalid()) {
    return std::nullopt;
  }

  const clang::FileID file_id = source_manager.getFileID(begin);
  if (file_id.isInvalid()) {
    return std::nullopt;
  }
  const uint32_t file = intern_file(source_manager, file_id);

  SourceSpan span;
  span.file = file;
  span.start_line = source_manager.getSpellingLineNumber(begin);
  span.start_col = source_manager.getSpellingColumnNumber(begin);
  span.end_line = source_manager.getSpellingLineNumber(end);
  span.end_col = source_manager.getSpellingColumnNumber(end);
  return span;
}

std::optional<SourceSpan> FactBuilder::make_span(clang::SourceManager &source_manager,
                                                  const clang::LangOptions &lang_opts,
                                                  clang::SourceRange range) {
  return make_span_impl(source_manager, lang_opts, range, &clang::SourceManager::getSpellingLoc);
}

std::optional<SourceSpan> FactBuilder::make_expansion_span(clang::SourceManager &source_manager,
                                                            const clang::LangOptions &lang_opts,
                                                            clang::SourceRange range) {
  return make_span_impl(source_manager, lang_opts, range, &clang::SourceManager::getExpansionLoc);
}

FactBatch FactBuilder::take_batch() {
  FactBatch result = std::move(batch_);
  batch_ = FactBatch{};
  return result;
}

} // namespace codekb
