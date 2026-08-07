#include "facts.hpp"

#include "protocol.hpp"

#include <clang/Basic/SourceManager.h>
#include <clang/Lex/Lexer.h>

#include <llvm/ADT/SmallString.h>
#include <llvm/ADT/StringRef.h>
#include <llvm/Support/MD5.h>
#include <llvm/Support/Path.h>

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
  case SymbolKind::File:
    return "file";
  }
  return "function";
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
  }
  return "contains";
}

std::string_view dispatch_kind_name(DispatchKind kind) {
  switch (kind) {
  case DispatchKind::Direct:
    return "direct";
  case DispatchKind::Constructor:
    return "constructor";
  case DispatchKind::Operator:
    return "operator";
  }
  return "direct";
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

// Implements the file-table `relative_path` rule (task 2): relative to
// `compile_directory` when the file lies under it, else the absolute path.
std::string relative_or_absolute(const std::string &compile_directory,
                                  llvm::StringRef entry_name) {
  const std::string absolute = to_absolute(compile_directory, entry_name);

  llvm::StringRef base(compile_directory);
  while (!base.empty() && llvm::sys::path::is_separator(base.back())) {
    base = base.drop_back();
  }
  const llvm::StringRef abs_ref(absolute);
  if (!base.empty() && abs_ref.starts_with(base) && abs_ref.size() > base.size() &&
      llvm::sys::path::is_separator(abs_ref[base.size()])) {
    return std::string(abs_ref.substr(base.size() + 1));
  }
  return absolute;
}

} // namespace

FactBuilder::FactBuilder(uint32_t build_context, std::string extractor_version,
                          std::string compile_directory)
    : build_context_(build_context), extractor_version_(std::move(extractor_version)),
      compile_directory_(std::move(compile_directory)), schema_version_(kSchemaVersion) {}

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
    relative_path = relative_or_absolute(compile_directory_, entry->getName());
  } else {
    // No backing file entry (a scratch/builtin buffer, e.g. `<built-in>` or
    // a `-D` command-line macro buffer): fall back to whatever name the
    // `SourceManager` reports, which is always safe to call even then.
    relative_path =
        std::string(source_manager.getFilename(source_manager.getLocForStartOfFile(fid)));
  }
  batch_.files.push_back(FileFact{id, relative_path});
  return id;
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

uint32_t FactBuilder::intern_file_symbol(uint32_t file_id, const std::string &relative_path) {
  const auto it = file_symbol_ids_.find(file_id);
  if (it != file_symbol_ids_.end()) {
    return it->second;
  }

  const uint32_t id = next_symbol_id_++;
  file_symbol_ids_.try_emplace(file_id, id);

  std::string semantic_path = "file:" + relative_path;
  // Fingerprinted on the relative path alone (not `semantic_path`, which
  // just adds the fixed `"file:"` prefix and would not change which paths
  // collide), matching task 4's "fingerprint = MD5 of the path string".
  std::string fingerprint = md5_hex(relative_path);

  StableSymbolKey key{schema_version_, semantic_path, SymbolKind::File, fingerprint};

  const uint64_t evidence_id = add_evidence(std::nullopt);
  SymbolFact fact{id,
                  key,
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

uint64_t FactBuilder::add_evidence(std::optional<SourceSpan> source_span) {
  const uint64_t id = next_evidence_id_++;
  batch_.evidence.push_back(Evidence{id, source_span, extractor_version_, build_context_});
  return id;
}

void FactBuilder::add_relation(RelationKind kind, uint32_t subject, uint32_t object,
                                uint64_t evidence) {
  batch_.relations.push_back(RelationFact{subject, kind, object, build_context_, evidence});
}

uint32_t FactBuilder::add_call_site(uint32_t caller, SourceSpan span, DispatchKind dispatch,
                                     uint64_t evidence) {
  const uint32_t id = next_call_site_id_++;
  batch_.call_sites.push_back(CallSiteFact{id, caller, span, dispatch, build_context_, evidence});
  return id;
}

void FactBuilder::add_call_target(uint32_t call_site, uint32_t target, uint64_t evidence) {
  batch_.call_targets.push_back(CallTargetFact{call_site, target, evidence});
}

std::optional<SourceSpan> FactBuilder::make_span(clang::SourceManager &source_manager,
                                                  const clang::LangOptions &lang_opts,
                                                  clang::SourceRange range) {
  if (range.isInvalid()) {
    return std::nullopt;
  }
  const clang::SourceLocation begin = source_manager.getSpellingLoc(range.getBegin());
  const clang::SourceLocation end_start = source_manager.getSpellingLoc(range.getEnd());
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

FactBatch FactBuilder::take_batch() {
  FactBatch result = std::move(batch_);
  batch_ = FactBatch{};
  return result;
}

} // namespace codekb
