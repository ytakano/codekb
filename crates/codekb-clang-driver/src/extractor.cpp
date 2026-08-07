#include "extractor.hpp"

#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <clang/AST/ASTConsumer.h>
#include <clang/AST/ASTContext.h>
#include <clang/AST/Decl.h>
#include <clang/AST/DeclCXX.h>
#include <clang/AST/Expr.h>
#include <clang/AST/ExprCXX.h>
#include <clang/AST/PrettyPrinter.h>
#include <clang/AST/RecursiveASTVisitor.h>
#include <clang/AST/Type.h>
#include <clang/Basic/LangOptions.h>
#include <clang/Basic/SourceManager.h>
#include <clang/Frontend/CompilerInstance.h>
#include <clang/Index/USRGeneration.h>
#include <clang/Lex/PPCallbacks.h>
#include <clang/Lex/Preprocessor.h>

#include <llvm/ADT/SmallString.h>
#include <llvm/Support/Casting.h>
#include <llvm/Support/raw_ostream.h>

// This task (see plan/codekb.md's task list and docs/semantic-model.md
// sections 4-6) deliberately does not emit `declares`/`defines` relations:
// none of the fixtures this task targets (namespaces, member_calls,
// overload_resolution, argument_dependent_lookup, inheritance) assert
// either, and `SymbolFact::definition` already records whether this TU saw
// a definition. `RelationKind::Contains`, `Inherits`, `References`, and
// `Includes` are emitted instead (see facts.hpp's `RelationKind`).
//
// Virtual dispatch and function-pointer calls are recognized but skipped
// (counted in `ExtractionStats` and surfaced as `Diagnostic` notes by
// `main.cpp`) -- both are explicitly out of scope for this task (virtual
// dispatch, along with templates and macros, is task 17).

namespace codekb {

namespace {

// Computes `decl`'s canonical qualified name (docs/semantic-model.md
// section 4.3's `semantic_path`), using a printing policy that suppresses
// inline-namespace components so `app::inline_v1::Widget` prints as
// `app::Widget` -- the fixtures' expected paths never mention an inline
// namespace's own name.
std::string qualified_name_of(const clang::NamedDecl *decl, const clang::LangOptions &lang_opts) {
  clang::PrintingPolicy policy(lang_opts);
  policy.SuppressInlineNamespace = true;
  std::string out;
  llvm::raw_string_ostream os(out);
  decl->printQualifiedName(os, policy);
  return out;
}

// Computes `StableSymbolKey::signature_fingerprint` (task 3): the MD5 of the
// decl's Unified Symbol Resolution (USR) string, which already encodes
// parameter types/const-ref qualifiers/etc., so two overloads sharing one
// `semantic_path` still get distinct fingerprints. Falls back to hashing the
// decl kind plus its qualified name for the rare decl `generateUSRForDecl`
// declines to handle (e.g. an anonymous entity), so a fingerprint is always
// produced rather than silently left empty.
std::string usr_fingerprint(const clang::Decl *decl) {
  llvm::SmallString<128> usr;
  const bool ignore = clang::index::generateUSRForDecl(decl, usr);
  if (ignore || usr.empty()) {
    std::string fallback = decl->getDeclKindName();
    if (const auto *named = llvm::dyn_cast<clang::NamedDecl>(decl)) {
      fallback += ":";
      fallback += named->getQualifiedNameAsString();
    }
    return md5_hex(fallback);
  }
  return md5_hex(std::string_view(usr.data(), usr.size()));
}

// Implements task 3's definition-span rule: the definition's source range
// when this TU sees one (`FunctionDecl`/`TagDecl`/`VarDecl` definitions),
// else `std::nullopt` (e.g. namespaces, enumerators, fields, forward
// declarations without a definition in this TU).
std::optional<clang::SourceRange> definition_range_of(const clang::Decl *decl) {
  if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
    if (const clang::FunctionDecl *def = function->getDefinition()) {
      return def->getSourceRange();
    }
    return std::nullopt;
  }
  if (const auto *tag = llvm::dyn_cast<clang::TagDecl>(decl)) {
    if (const clang::TagDecl *def = tag->getDefinition()) {
      return def->getSourceRange();
    }
    return std::nullopt;
  }
  if (const auto *var = llvm::dyn_cast<clang::VarDecl>(decl)) {
    if (const clang::VarDecl *def = var->getDefinition()) {
      return def->getSourceRange();
    }
    return std::nullopt;
  }
  return std::nullopt;
}

// Implements task 3's visibility mapping: `public`/`protected`/`private`
// access map to `Public`/`Restricted`/`Private` for class members;
// namespace-scope symbols (`AS_none`) are `Public` unless nested (at any
// depth) inside an anonymous namespace, in which case they are `Crate` --
// `Crate` is repurposed here to model C++ internal linkage, since the core
// `Visibility` vocabulary has no C++-specific "internal linkage" variant.
Visibility visibility_of(const clang::NamedDecl *decl) {
  switch (decl->getAccess()) {
  case clang::AS_public:
    return Visibility::Public;
  case clang::AS_protected:
    return Visibility::Restricted;
  case clang::AS_private:
    return Visibility::Private;
  case clang::AS_none:
    break;
  }
  const clang::DeclContext *context = decl->getDeclContext();
  while (context != nullptr) {
    if (const auto *ns = llvm::dyn_cast<clang::NamespaceDecl>(context)) {
      if (ns->isAnonymousNamespace()) {
        return Visibility::Crate;
      }
    }
    context = context->getParent();
  }
  return Visibility::Public;
}

// Implements task 3's kind mapping. Returns `std::nullopt` for anything not
// modeled this task: implicit (compiler-synthesized) decls, anything inside
// a template (task 17's territory), ordinary local variables and
// parameters, lambda closure types, and decl kinds this driver does not
// emit symbols for at all (using-decls, access specifiers, ...).
std::optional<SymbolKind> classify_kind(const clang::NamedDecl *decl) {
  if (decl->isImplicit() || decl->isTemplated()) {
    return std::nullopt;
  }
  if (llvm::isa<clang::NamespaceDecl>(decl)) {
    return SymbolKind::Namespace;
  }
  if (const auto *record = llvm::dyn_cast<clang::CXXRecordDecl>(decl)) {
    if (record->isLambda()) {
      return std::nullopt;
    }
    switch (record->getTagKind()) {
    case clang::TagTypeKind::Union:
      return SymbolKind::Union;
    case clang::TagTypeKind::Struct:
    case clang::TagTypeKind::Class:
      // C++ `struct` and `class` both normalize to `SymbolKind::Class`; see
      // facts.hpp's `SymbolKind` doc comment and
      // fixtures/cxx/{inheritance,argument_dependent_lookup}/expected/
      // facts.toml, which both expect kind = "class" for a `struct`.
      return SymbolKind::Class;
    default:
      return std::nullopt; // __interface and other MSVC-isms: not modeled.
    }
  }
  if (llvm::isa<clang::EnumDecl>(decl)) {
    return SymbolKind::Enum;
  }
  if (llvm::isa<clang::EnumConstantDecl>(decl)) {
    return SymbolKind::EnumVariant;
  }
  if (llvm::isa<clang::TypedefNameDecl>(decl)) {
    return SymbolKind::TypeAlias;
  }
  if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
    if (llvm::isa<clang::CXXConstructorDecl>(function)) {
      return SymbolKind::Constructor;
    }
    if (llvm::isa<clang::CXXDestructorDecl>(function)) {
      return SymbolKind::Destructor;
    }
    if (function->isOverloadedOperator()) {
      return SymbolKind::Operator;
    }
    if (llvm::isa<clang::CXXMethodDecl>(function)) {
      return SymbolKind::Method;
    }
    return SymbolKind::Function;
  }
  if (llvm::isa<clang::FieldDecl>(decl)) {
    return SymbolKind::Field;
  }
  if (const auto *var = llvm::dyn_cast<clang::VarDecl>(decl)) {
    // SKIP ordinary locals and parameters (task 3): only symbols with
    // global storage (globals, namespace/file statics, static data
    // members, function-local statics) are modeled as `Variable`.
    if (llvm::isa<clang::ParmVarDecl>(var) || !var->hasGlobalStorage()) {
      return std::nullopt;
    }
    return SymbolKind::Variable;
  }
  return std::nullopt;
}

// Whether `context` is a kind of container this driver records `contains`
// edges for (docs/semantic-model.md section 5.1: "namespace->type,
// module->item, type->member").
bool is_container_kind(const clang::DeclContext *context) {
  return llvm::isa<clang::NamespaceDecl>(context) || llvm::isa<clang::CXXRecordDecl>(context) ||
         llvm::isa<clang::EnumDecl>(context);
}

// Recognizes the one devirtualizing syntax task 5 calls out: a qualified
// member call (`Base::method()`), whose callee sub-expression is a
// `MemberExpr` with a nested-name-specifier qualifier. `final` methods and
// classes also devirtualize in principle, but are not implemented this
// task, matching the "SKIP virtual dispatch entirely" scope.
bool is_devirtualized(const clang::CallExpr *call) {
  const auto *member_call = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
  if (member_call == nullptr) {
    return false;
  }
  const auto *member_expr =
      llvm::dyn_cast<clang::MemberExpr>(member_call->getCallee()->IgnoreParenImpCasts());
  return member_expr != nullptr && member_expr->hasQualifier();
}

// Walks one translation unit's AST, populating `FactBuilder` with symbols,
// `contains`/`inherits`/`references` relations, and call sites/targets for
// resolved direct calls (task 2-5). `#include` handling lives in
// `InclusionRecorder` below (a `PPCallbacks`, since includes are a
// preprocessor concept the AST does not represent).
class SemanticVisitor : public clang::RecursiveASTVisitor<SemanticVisitor> {
public:
  SemanticVisitor(FactBuilder &builder, ExtractionStats &stats, clang::ASTContext &context)
      : builder_(builder), stats_(stats), source_manager_(context.getSourceManager()),
        lang_opts_(context.getLangOpts()) {}

  // Template instantiations and compiler-synthesized code are out of scope
  // this task (task 17 covers templates); the default traversal already
  // skips both, but this is kept explicit since the whole pipeline's
  // correctness depends on it (an instantiated template's decls would
  // otherwise shadow the pattern's canonical decl in confusing ways).
  bool shouldVisitTemplateInstantiations() const { return false; }
  bool shouldVisitImplicitCode() const { return false; }

  // Tracks the innermost enclosing function/method as call sites and
  // references are visited, by pushing/popping the caller's `SymbolId` (or
  // `std::nullopt` when the enclosing function is not itself an emitted
  // symbol, e.g. it lives in a system header) around every `FunctionDecl`
  // subtree. `TraverseDecl` is the single entry point every `Decl` node --
  // top-level or nested -- passes through (`TraverseDeclContextHelper`
  // calls it for every child of a `DeclContext`), so overriding it here
  // covers `FunctionDecl`, `CXXMethodDecl`, `CXXConstructorDecl`,
  // `CXXConversionDecl`, and `CXXDestructorDecl` alike without needing a
  // separate override per kind.
  bool TraverseDecl(clang::Decl *decl) {
    if (decl == nullptr) {
      return RecursiveASTVisitor::TraverseDecl(decl);
    }
    if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
      function_stack_.push_back(caller_symbol_for(function));
      const bool result = RecursiveASTVisitor::TraverseDecl(decl);
      function_stack_.pop_back();
      return result;
    }
    return RecursiveASTVisitor::TraverseDecl(decl);
  }

  // Fires for every `NamedDecl` in the AST (namespaces, records, enums,
  // enumerators, aliases, functions/methods/ctors/dtors/operators, fields,
  // variables): `RecursiveASTVisitor`'s generated `WalkUpFrom*` chain calls
  // every ancestor class's `Visit*` method, so this single override is
  // task 3's whole symbol-classification entry point.
  bool VisitNamedDecl(clang::NamedDecl *decl) {
    ensure_symbol(decl);
    return true;
  }

  // `inherits` edges (task 4) are only visible on the specific
  // `CXXRecordDecl` node that is the class's definition, so this is a
  // separate, narrower override rather than folded into `ensure_symbol`
  // (which runs once per canonical decl, not once per redeclaration).
  bool VisitCXXRecordDecl(clang::CXXRecordDecl *record) {
    if (!record->isCompleteDefinition() || record->isImplicit() || record->isTemplated()) {
      return true;
    }
    if (source_manager_.isInSystemHeader(record->getLocation())) {
      return true;
    }
    const std::optional<uint32_t> derived_id = ensure_symbol(record);
    if (!derived_id) {
      return true;
    }
    for (const clang::CXXBaseSpecifier &base : record->bases()) {
      if (base.getType()->isDependentType()) {
        continue; // dependent bases are task 17's territory.
      }
      const clang::CXXRecordDecl *base_decl = base.getType()->getAsCXXRecordDecl();
      if (base_decl == nullptr) {
        continue;
      }
      if (const clang::CXXRecordDecl *base_def = base_decl->getDefinition()) {
        base_decl = base_def;
      }
      const std::optional<uint32_t> base_id = ensure_symbol(base_decl);
      if (!base_id) {
        continue;
      }
      const std::optional<SourceSpan> span =
          builder_.make_span(source_manager_, lang_opts_, base.getSourceRange());
      const uint64_t evidence = builder_.add_evidence(span);
      builder_.add_relation(RelationKind::Inherits, *derived_id, *base_id, evidence);
    }
    return true;
  }

  // `CallExpr` also covers `CXXMemberCallExpr` and `CXXOperatorCallExpr`
  // (both derive from it), so this one override handles free calls, member
  // calls, and operator calls alike (task 5). `CXXConstructExpr` does not
  // derive from `CallExpr` and is handled separately below.
  bool VisitCallExpr(clang::CallExpr *call) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return true;
    }
    clang::FunctionDecl *callee = call->getDirectCallee();
    if (callee == nullptr) {
      // Not statically resolvable to one declaration: a call through a
      // function pointer/pointer-to-member, or a value-dependent callee.
      // Formalizing these as unresolved records is a later task; for now
      // this driver only counts them (see `ExtractionStats`).
      ++stats_.skipped_function_pointer_calls;
      return true;
    }
    if (const auto *method = llvm::dyn_cast<clang::CXXMethodDecl>(callee)) {
      if (method->isVirtual() && !is_devirtualized(call)) {
        ++stats_.skipped_virtual_calls;
        return true;
      }
    }
    const DispatchKind dispatch = llvm::isa<clang::CXXOperatorCallExpr>(call)
                                       ? DispatchKind::Operator
                                       : DispatchKind::Direct;
    emit_call(*caller, callee, call->getCallee()->getSourceRange(), dispatch);
    return true;
  }

  bool VisitCXXConstructExpr(clang::CXXConstructExpr *construct) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return true;
    }
    clang::CXXConstructorDecl *ctor = construct->getConstructor();
    if (ctor == nullptr) {
      return true;
    }
    emit_call(*caller, ctor, construct->getSourceRange(), DispatchKind::Constructor);
    return true;
  }

  // `references` (task 4): only for variables/fields/enumerators, never
  // functions -- a function reference is already reported as a call site,
  // and excluding functions here is what keeps the two from ever
  // double-reporting the same site (a call's callee `DeclRefExpr`/
  // `MemberExpr` always resolves to a `FunctionDecl`).
  bool VisitDeclRefExpr(clang::DeclRefExpr *expr) {
    handle_reference(expr->getDecl(), expr->getLocation());
    return true;
  }

  bool VisitMemberExpr(clang::MemberExpr *expr) {
    handle_reference(expr->getMemberDecl(), expr->getMemberLoc());
    return true;
  }

private:
  std::optional<uint32_t> current_caller() const {
    if (function_stack_.empty()) {
      return std::nullopt;
    }
    return function_stack_.back();
  }

  // A function is only a valid call/reference *caller* when it is itself
  // TU-local, non-system code (task 5: "CallExpr ... in non-system code
  // with an enclosing emitted function symbol as caller"). This is a
  // stricter condition than `ensure_symbol` alone enforces, since
  // `ensure_symbol` still creates a declaration-only stub for a
  // system-header symbol reached as a *callee* (task 2); that stub must
  // never itself be treated as a caller context.
  std::optional<uint32_t> caller_symbol_for(const clang::FunctionDecl *function) {
    if (source_manager_.isInSystemHeader(function->getLocation())) {
      return std::nullopt;
    }
    return ensure_symbol(function);
  }

  void handle_reference(clang::ValueDecl *referenced, clang::SourceLocation loc) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller || referenced == nullptr) {
      return;
    }
    if (llvm::isa<clang::FunctionDecl>(referenced)) {
      return;
    }
    const std::optional<uint32_t> target = ensure_symbol(referenced);
    if (!target) {
      return; // e.g. a local variable/parameter: never an emitted symbol.
    }
    const std::optional<SourceSpan> span =
        builder_.make_span(source_manager_, lang_opts_, clang::SourceRange(loc, loc));
    const uint64_t evidence = builder_.add_evidence(span);
    builder_.add_relation(RelationKind::References, *caller, *target, evidence);
  }

  void emit_call(uint32_t caller, clang::FunctionDecl *callee, clang::SourceRange span_range,
                 DispatchKind dispatch) {
    const std::optional<uint32_t> target = ensure_symbol(callee);
    if (!target) {
      return; // e.g. a templated callee: task 17's territory.
    }
    const std::optional<SourceSpan> span =
        builder_.make_span(source_manager_, lang_opts_, span_range);
    if (!span) {
      return;
    }
    const uint64_t evidence = builder_.add_evidence(span);
    const uint32_t call_site = builder_.add_call_site(caller, *span, dispatch, evidence);
    builder_.add_call_target(call_site, *target, evidence);
  }

  // The single interning entry point behind every symbol this driver
  // emits, whether reached by declaration-order AST traversal
  // (`VisitNamedDecl`) or by resolving a call/reference target ahead of
  // that decl's own traversal. Idempotent per canonical decl: this method,
  // not the AST visitation order, is what decides identity.
  std::optional<uint32_t> ensure_symbol(const clang::NamedDecl *decl) {
    if (decl == nullptr) {
      return std::nullopt;
    }
    const clang::Decl *canonical = decl->getCanonicalDecl();
    if (const std::optional<uint32_t> existing = builder_.find_symbol(canonical)) {
      return existing;
    }

    const std::optional<SymbolKind> kind = classify_kind(decl);
    if (!kind) {
      return std::nullopt;
    }

    // System-header symbols still get a declaration-only stub when reached
    // as a call target (task 2): no definition span, no `contains` edge,
    // but a full stable key/fingerprint so the stub is a stable identity.
    const bool system = source_manager_.isInSystemHeader(decl->getLocation());

    const std::string qualified = qualified_name_of(decl, lang_opts_);
    const std::string display = decl->getNameAsString();
    const std::string fingerprint = usr_fingerprint(canonical);

    const uint32_t id = builder_.reserve_symbol_id(canonical);

    std::optional<SourceSpan> definition_span;
    if (!system) {
      if (const std::optional<clang::SourceRange> range = definition_range_of(canonical)) {
        definition_span = builder_.make_span(source_manager_, lang_opts_, *range);
      }
    }

    std::optional<SourceSpan> evidence_span = definition_span;
    if (!evidence_span) {
      evidence_span = builder_.make_span(
          source_manager_, lang_opts_, clang::SourceRange(decl->getLocation(), decl->getLocation()));
    }
    const uint64_t evidence_id = builder_.add_evidence(evidence_span);

    const Visibility visibility = system ? Visibility::Public : visibility_of(decl);

    StableSymbolKey key{builder_.schema_version(), qualified, *kind, fingerprint};
    builder_.push_symbol(SymbolFact{id, key, *kind, display, qualified, definition_span,
                                     builder_.build_context(), visibility, evidence_id});

    if (!system) {
      const clang::DeclContext *parent_context = decl->getDeclContext();
      if (parent_context != nullptr && is_container_kind(parent_context)) {
        if (const auto *parent = llvm::dyn_cast<clang::NamedDecl>(parent_context)) {
          if (const std::optional<uint32_t> parent_id = ensure_symbol(parent)) {
            builder_.add_relation(RelationKind::Contains, *parent_id, id, evidence_id);
          }
        }
      }
    }

    return id;
  }

  FactBuilder &builder_;
  ExtractionStats &stats_;
  clang::SourceManager &source_manager_;
  const clang::LangOptions &lang_opts_;
  std::vector<std::optional<uint32_t>> function_stack_;
};

// Records `#include` directives as `File`-kind symbols plus `includes`
// relations (task 4). Preprocessing happens before/alongside AST
// construction, so this is a `PPCallbacks`, not part of `SemanticVisitor`.
class InclusionRecorder : public clang::PPCallbacks {
public:
  InclusionRecorder(FactBuilder &builder, clang::SourceManager &source_manager,
                     const clang::LangOptions &lang_opts)
      : builder_(builder), source_manager_(source_manager), lang_opts_(lang_opts) {}

  // Only records *that* an inclusion happened (task 4): resolving it to a
  // `FileID` is deferred to `EndOfMainFile` (below), because the included
  // file has not necessarily been entered into the `SourceManager` yet at
  // this point -- `InclusionDirective` fires before the preprocessor
  // decides whether to actually enter the file (e.g. it may be skipped by
  // an include guard on a later inclusion, and on this, its *first*,
  // inclusion the entry is only created afterward). Eagerly creating a
  // `FileID` here (`SourceManager::getOrCreateFileID`) was tried and
  // produces a second, unused `FileID` for the same physical file distinct
  // from the one the header's own declarations actually end up spanned
  // against, double-counting the file in the file table.
  void InclusionDirective(clang::SourceLocation hash_loc, const clang::Token & /*include_tok*/,
                           llvm::StringRef /*file_name*/, bool /*is_angled*/,
                           clang::CharSourceRange /*filename_range*/,
                           clang::OptionalFileEntryRef file, llvm::StringRef /*search_path*/,
                           llvm::StringRef /*relative_path*/, const clang::Module * /*imported*/,
                           clang::SrcMgr::CharacteristicKind file_type) override {
    if (file_type != clang::SrcMgr::C_User) {
      return; // the included file is a system header: skip (task 4).
    }
    if (source_manager_.isInSystemHeader(hash_loc)) {
      return; // the includer itself is system code: not of interest.
    }
    if (!file) {
      return; // an unresolved include (e.g. a missing header).
    }
    const clang::FileID includer_fid = source_manager_.getFileID(hash_loc);
    if (includer_fid.isInvalid()) {
      return;
    }
    pending_.push_back(PendingInclude{includer_fid, hash_loc, *file});
  }

  // By the time the main file finishes preprocessing, every file it
  // actually included has a real `FileID` (`SourceManager::translateFile`
  // is a lookup, not a create), so this is where each pending inclusion is
  // actually turned into `File` symbols and an `includes` relation.
  void EndOfMainFile() override {
    for (const PendingInclude &pending : pending_) {
      const uint32_t includer_file_id = builder_.intern_file(source_manager_, pending.includer_fid);
      const std::optional<std::string> includer_path =
          builder_.file_relative_path(includer_file_id);
      if (!includer_path) {
        continue;
      }

      const clang::FileID includee_fid = source_manager_.translateFile(pending.file);
      if (includee_fid.isInvalid()) {
        continue;
      }
      const uint32_t includee_file_id = builder_.intern_file(source_manager_, includee_fid);
      const std::optional<std::string> includee_path =
          builder_.file_relative_path(includee_file_id);
      if (!includee_path) {
        continue;
      }

      const uint32_t includer_symbol =
          builder_.intern_file_symbol(includer_file_id, *includer_path);
      const uint32_t includee_symbol =
          builder_.intern_file_symbol(includee_file_id, *includee_path);

      const std::optional<SourceSpan> span = builder_.make_span(
          source_manager_, lang_opts_, clang::SourceRange(pending.hash_loc, pending.hash_loc));
      const uint64_t evidence = builder_.add_evidence(span);
      builder_.add_relation(RelationKind::Includes, includer_symbol, includee_symbol, evidence);
    }
    pending_.clear();
  }

private:
  struct PendingInclude {
    clang::FileID includer_fid;
    clang::SourceLocation hash_loc;
    clang::FileEntryRef file;
  };

  FactBuilder &builder_;
  clang::SourceManager &source_manager_;
  const clang::LangOptions &lang_opts_;
  std::vector<PendingInclude> pending_;
};

class SemanticASTConsumer : public clang::ASTConsumer {
public:
  SemanticASTConsumer(FactBuilder &builder, ExtractionStats &stats)
      : builder_(builder), stats_(stats) {}

  void HandleTranslationUnit(clang::ASTContext &context) override {
    SemanticVisitor visitor(builder_, stats_, context);
    visitor.TraverseDecl(context.getTranslationUnitDecl());
  }

private:
  FactBuilder &builder_;
  ExtractionStats &stats_;
};

class SemanticFrontendAction : public clang::ASTFrontendAction {
public:
  SemanticFrontendAction(FactBuilder &builder, ExtractionStats &stats)
      : builder_(builder), stats_(stats) {}

  bool BeginSourceFileAction(clang::CompilerInstance &compiler) override {
    clang::Preprocessor &preprocessor = compiler.getPreprocessor();
    preprocessor.addPPCallbacks(std::make_unique<InclusionRecorder>(
        builder_, compiler.getSourceManager(), compiler.getLangOpts()));
    return true;
  }

  std::unique_ptr<clang::ASTConsumer>
  CreateASTConsumer(clang::CompilerInstance & /*compiler*/, llvm::StringRef /*file*/) override {
    return std::make_unique<SemanticASTConsumer>(builder_, stats_);
  }

private:
  FactBuilder &builder_;
  ExtractionStats &stats_;
};

} // namespace

SemanticActionFactory::SemanticActionFactory(FactBuilder &builder, ExtractionStats &stats)
    : builder_(builder), stats_(stats) {}

std::unique_ptr<clang::FrontendAction> SemanticActionFactory::create() {
  return std::make_unique<SemanticFrontendAction>(builder_, stats_);
}

} // namespace codekb
