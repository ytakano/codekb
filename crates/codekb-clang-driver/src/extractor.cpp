#include "extractor.hpp"

#include <optional>
#include <string>
#include <string_view>
#include <unordered_set>
#include <utility>
#include <vector>

#include <clang/AST/ASTConsumer.h>
#include <clang/AST/ASTContext.h>
#include <clang/AST/Decl.h>
#include <clang/AST/DeclCXX.h>
#include <clang/AST/DeclTemplate.h>
#include <clang/AST/Expr.h>
#include <clang/AST/ExprCXX.h>
#include <clang/AST/PrettyPrinter.h>
#include <clang/AST/RecursiveASTVisitor.h>
#include <clang/AST/Type.h>
#include <clang/AST/TypeLoc.h>
#include <clang/Basic/LangOptions.h>
#include <clang/Basic/SourceManager.h>
#include <clang/Basic/Specifiers.h>
#include <clang/Frontend/CompilerInstance.h>
#include <clang/Index/USRGeneration.h>
#include <clang/Lex/PPCallbacks.h>
#include <clang/Lex/Preprocessor.h>
#include <clang/Lex/Token.h>

#include <llvm/ADT/DenseMap.h>
#include <llvm/ADT/SmallPtrSet.h>
#include <llvm/ADT/SmallString.h>
#include <llvm/Support/Casting.h>
#include <llvm/Support/raw_ostream.h>

// This driver deliberately does not emit `declares`/`defines` relations:
// `SymbolFact::definition` already records whether this TU saw a
// definition, and no fixture asserts either relation.
// `RelationKind::Contains`, `Inherits`, `References`, `Includes`,
// `Overrides`, `Specializes`, `Instantiates`, `Constructs`, `Destroys`, and
// Phase 13a's effect relations `Throws`, `Allocates`, `AccessesGlobalState`
// are emitted instead (see facts.hpp's `RelationKind`).
//
// Dispatch semantics (docs/semantic-model.md sections 3, 5.2, 6):
//   * virtual member calls devirtualize when possible (a qualified call, or
//     Clang's own `CXXMethodDecl::getDevirtualizedMethod`), else become a
//     `CandidateSet` over the overrides visible in this TU
//     (`SemanticVisitor::handle_virtual_call`);
//   * calls through a function pointer resolve via a simple local-init
//     heuristic or else are `Unresolved` (`handle_function_pointer_call`),
//     with a distinct reason for a pointer sourced from `dlsym`;
//   * calls through a pointer-to-member become a `CandidateSet` of
//     same-signature methods on the pointer's class, or `Unresolved` if
//     none match (`handle_member_pointer_call`);
//   * any fact whose location is inside a macro expansion carries both a
//     spelling-based and an expansion-based span, and a macro-generated
//     call site reports `DispatchKind::MacroGenerated` regardless of what
//     dispatch it would otherwise have had.
//
// Type-position `references` (plan/codekb.md item 33, docs/semantic-model.md
// 5.1, mirroring codekb-ra-worker's `body.rs`): a small family of leaf
// `VisitXTypeLoc` overrides (`VisitRecordTypeLoc`, `VisitEnumTypeLoc`,
// `VisitTypedefTypeLoc`, `VisitUsingTypeLoc`,
// `VisitTemplateSpecializationTypeLoc`) each resolve their own `TypeLoc`
// kind to a `NamedDecl` and hand it to `handle_type_position_reference`,
// which attributes it to whatever declaration `type_context_stack_`'s top
// frame says is "currently being defined" -- a function (signature and
// body alike), a record (covering its fields, since a field has no
// enclosing function of its own), a type alias (its own right-hand side,
// deliberately included: `using SharedPtr = std::shared_ptr<Widget>;`
// keeps `Widget`'s impact graph connected through every `SharedPtr`
// consumer), or a namespace-scope variable -- pushed and popped in
// `TraverseDecl`/`TraverseCXXBaseSpecifier`, which also documents the
// self-type drop and the deliberate base-specifier suppression. Generic
// `VisitTypeLoc` is deliberately NOT overridden: Clang wraps nearly every
// written type name in `ElaboratedType`, so a plain `VisitTypeLoc` override
// would double-fire (once for the elaborating sugar, once for the named
// type underneath); the five leaf kinds above are exactly the ones that can
// resolve to a `NamedDecl` this driver models, and none of them nests
// another one of the five as its own immediate sugar layer.
// `handle_type_position_reference`'s doc comment covers the full filter
// order and the class-template-specialization resolution decision;
// namespace-scope variable/typedef right-hand-side inclusion, and the
// template-default-argument/implicit-instantiation/alias-template
// exclusions, are documented at `type_context_stack_`'s declaration.

namespace codekb {

namespace {

// Computes `decl`'s canonical qualified name (docs/semantic-model.md
// section 4.3's `semantic_path`), using a printing policy that suppresses
// inline-namespace components so `app::inline_v1::Widget` prints as
// `app::Widget` -- the fixtures' expected paths never mention an inline
// namespace's own name.
//
// `getNameForDiagnostic` (rather than `printQualifiedName` directly)
// matters for template specializations: `ClassTemplateSpecializationDecl`
// and `FunctionDecl` both override it to append the specialization's own
// template arguments after the qualified name (e.g. producing
// "app::Box<int>" for the specialization decl itself), which
// `printQualifiedName` alone never does -- it only special-cases a
// specialization *ancestor* while building a nested-name-specifier prefix
// (e.g. correctly printing "app::Container<int>::front" for a member of an
// instantiated class template), not the specialization decl itself. For
// every other decl kind the two are identical, since the default
// `NamedDecl::getNameForDiagnostic` just calls `printQualifiedName`.
std::string qualified_name_of(const clang::NamedDecl *decl, const clang::LangOptions &lang_opts) {
  clang::PrintingPolicy policy(lang_opts);
  policy.SuppressInlineNamespace = true;
  std::string out;
  llvm::raw_string_ostream os(out);
  decl->getNameForDiagnostic(os, policy, /*Qualified=*/true);
  return out;
}

// The precise per-fact language for a translation unit whose parsed
// `LangOptions` is `lang_opts`: authoritative and the ONLY source consulted
// -- never the source file's extension or the compile command's driver
// mode string, both of which a compilation database can spell in ways that
// do not match Clang's own parse (e.g. a `.h` header compiled as C++, or an
// explicit `-x c`/`-x c++` override) -- so this is always Clang's own
// answer to "did this translation unit actually parse as C++". Called once
// per session by `SemanticFrontendAction::BeginSourceFileAction`, which
// feeds the result into `FactBuilder::set_language`.
Language language_of(const clang::LangOptions &lang_opts) {
  return lang_opts.CPlusPlus ? Language::Cxx : Language::C;
}

// The `FunctionDecl` whose parameter list determines `decl`'s printed
// signature suffix (see `signature_suffix_of` below): `decl` itself when it
// already is one (covers plain functions, methods, constructors, and
// operators alike, since all four are `FunctionDecl` subclasses), or the
// templated pattern when `decl` is a `FunctionTemplateDecl` (the class of
// symbol `ensure_symbol` actually receives for a function template, per
// `classify_kind`). Returns `nullptr` for every other decl kind (records,
// namespaces, ...), which never need a signature suffix.
const clang::FunctionDecl *function_decl_for_signature(const clang::NamedDecl *decl) {
  if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
    return function;
  }
  if (const auto *function_template = llvm::dyn_cast<clang::FunctionTemplateDecl>(decl)) {
    return function_template->getTemplatedDecl();
  }
  return nullptr;
}

// Renders `function`'s parameter list exactly as Clang prints each parameter
// type, e.g. `"(int)"` or `"(const Input &)"`. Appended to a function-like
// symbol's plain name to produce `SymbolFact::display_name` (`qualified_name`
// deliberately stays parameter-free; see this driver's module doc comment
// and docs/semantic-model.md section 4.3), so a caller can reconstruct a
// signature-qualified path from `qualified_name` + this suffix to
// disambiguate overloads sharing one `semantic_path`.
std::string signature_suffix_of(const clang::FunctionDecl *function,
                                const clang::LangOptions &lang_opts) {
  clang::PrintingPolicy policy(lang_opts);
  policy.SuppressInlineNamespace = true;
  std::string out = "(";
  bool first = true;
  for (const clang::ParmVarDecl *param : function->parameters()) {
    if (!first) {
      out += ", ";
    }
    first = false;
    out += param->getType().getAsString(policy);
  }
  out += ")";
  return out;
}

// Computes `StableSymbolKey::signature_fingerprint`: the MD5 of the decl's
// Unified Symbol Resolution (USR) string, which already encodes parameter
// types/const-ref qualifiers/etc., so two overloads sharing one
// `semantic_path` still get distinct fingerprints. Falls back to hashing
// the decl kind plus its qualified name for the rare decl
// `generateUSRForDecl` declines to handle (e.g. an anonymous entity), so a
// fingerprint is always produced rather than silently left empty.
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

// The definition source range for `decl`, or `std::nullopt` if this TU
// never saw one. `ClassTemplateDecl`/`FunctionTemplateDecl` delegate to
// their templated pattern decl's definition, since a class/function
// template's own body *is* the pattern's body (task 17: without this, a
// template's own symbol would always report `has_definition = false`,
// since neither is itself a `FunctionDecl`/`TagDecl`/`VarDecl`).
std::optional<clang::SourceRange> definition_range_of(const clang::Decl *decl) {
  if (const auto *class_template = llvm::dyn_cast<clang::ClassTemplateDecl>(decl)) {
    return definition_range_of(class_template->getTemplatedDecl());
  }
  if (const auto *function_template = llvm::dyn_cast<clang::FunctionTemplateDecl>(decl)) {
    return definition_range_of(function_template->getTemplatedDecl());
  }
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

// Implements the visibility mapping: `public`/`protected`/`private` access
// map to `Public`/`Restricted`/`Private` for class members; namespace-scope
// symbols (`AS_none`) are `Public` unless nested (at any depth) inside an
// anonymous namespace, in which case they are `Crate` -- `Crate` is
// repurposed here to model C++ internal linkage, since the core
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

// The `SymbolKind` for a function-like decl: constructor/destructor/
// operator/method/free-function, in that priority order. Shared between
// `classify_kind`'s own `FunctionDecl` case and its `FunctionTemplateDecl`
// case (which applies this to the template's templated pattern, since a
// `FunctionTemplateDecl` has no function-ness of its own to inspect).
SymbolKind function_kind_of(const clang::FunctionDecl *function) {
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

// Whether `function` is a plain (non-template) member function *pattern*
// written directly inside a class template's body -- e.g. `Container<T>::
// front`, as opposed to `Container<int>::front`, whose `DeclContext` is a
// concrete, non-dependent specialization and already passes
// `classify_kind`'s general path below untouched. Such a pattern is
// otherwise excluded by the general `isTemplated()` bailout (its
// `DeclContext` is dependent), but this driver still needs a symbol for it
// to serve as the `to` of a member-level `instantiates` edge
// (docs/semantic-model.md section 5.2), even though it is never reached
// through ordinary call/reference resolution.
bool is_class_template_member_function_pattern(const clang::FunctionDecl *function) {
  if (function->getDescribedFunctionTemplate() != nullptr) {
    return false; // a member function *template*: not modeled this task.
  }
  const auto *record = llvm::dyn_cast_or_null<clang::CXXRecordDecl>(function->getDeclContext());
  return record != nullptr && record->getDescribedClassTemplate() != nullptr;
}

// Implements the kind mapping. Returns `std::nullopt` for anything not
// modeled by this driver: implicit (compiler-synthesized) decls, anything
// inside a template this driver does not special-case below, ordinary
// local variables and parameters, lambda closure types, and decl kinds
// this driver does not emit symbols for at all (using-decls, access
// specifiers, ...).
std::optional<SymbolKind> classify_kind(const clang::NamedDecl *decl) {
  // A class/function template's own declaration: `Decl::isTemplated()` is
  // true for these (they *are* templates), so they must be classified
  // before the general `isImplicit()`/`isTemplated()` bailout below, which
  // would otherwise exclude them along with genuinely uninstantiated
  // template patterns.
  if (const auto *class_template = llvm::dyn_cast<clang::ClassTemplateDecl>(decl)) {
    switch (class_template->getTemplatedDecl()->getTagKind()) {
    case clang::TagTypeKind::Union:
      return SymbolKind::Union;
    case clang::TagTypeKind::Struct:
    case clang::TagTypeKind::Class:
      return SymbolKind::Class;
    default:
      return std::nullopt;
    }
  }
  if (const auto *function_template = llvm::dyn_cast<clang::FunctionTemplateDecl>(decl)) {
    return function_kind_of(function_template->getTemplatedDecl());
  }
  if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
    if (is_class_template_member_function_pattern(function)) {
      return function_kind_of(function);
    }
  }

  if (decl->isImplicit() || decl->isTemplated()) {
    return std::nullopt;
  }
  if (llvm::isa<clang::NamespaceDecl>(decl)) {
    return SymbolKind::Namespace;
  }
  if (const auto *cxx_record = llvm::dyn_cast<clang::CXXRecordDecl>(decl)) {
    if (cxx_record->isLambda()) {
      return std::nullopt;
    }
    switch (cxx_record->getTagKind()) {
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
  // A C translation unit's `struct`/`union` is a plain `clang::RecordDecl`,
  // never a `CXXRecordDecl` -- that subclass exists only when compiling as
  // C++ (`CPlusPlus` in `LangOptions`), so this branch is checked separately
  // AFTER the `CXXRecordDecl` one above (which it would never reach:
  // `CXXRecordDecl` derives from `RecordDecl`, so the `dyn_cast` above
  // already claims every C++ record). Without this branch, every C
  // struct/union `RecordDecl` fell through to the final `return
  // std::nullopt` below and the driver silently produced no `SymbolFact`
  // for any C struct at all (found auditing `fixtures/cxx/c_basics`; see
  // `docs/semantic-model.md`'s C language-coverage note). `isLambda`/
  // `getTagKind() == Class` never arise on a plain `RecordDecl` (a lambda
  // closure and a `class` keyword both require C++), so this branch is
  // simpler than the one above rather than a truncated copy of it.
  if (const auto *record = llvm::dyn_cast<clang::RecordDecl>(decl)) {
    switch (record->getTagKind()) {
    case clang::TagTypeKind::Union:
      return SymbolKind::Union;
    case clang::TagTypeKind::Struct:
      return SymbolKind::Class;
    default:
      return std::nullopt;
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
    return function_kind_of(function);
  }
  if (llvm::isa<clang::FieldDecl>(decl)) {
    return SymbolKind::Field;
  }
  if (const auto *var = llvm::dyn_cast<clang::VarDecl>(decl)) {
    // SKIP ordinary locals and parameters: only symbols with global storage
    // (globals, namespace/file statics, static data members, function-local
    // statics) are modeled as `Variable`.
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
//
// `RecordDecl` rather than `CXXRecordDecl`: a plain C struct/union is a
// `RecordDecl`, not a `CXXRecordDecl` (see `classify_kind`'s C branch), and
// `isa<RecordDecl>` already matches every `CXXRecordDecl` too (it is the
// base class), so this one check covers both a C struct's fields and a C++
// class/struct/union's members without a separate C-specific arm.
bool is_container_kind(const clang::DeclContext *context) {
  return llvm::isa<clang::NamespaceDecl>(context) || llvm::isa<clang::RecordDecl>(context) ||
         llvm::isa<clang::EnumDecl>(context);
}

// The class `function`'s own type-position references must drop as
// self-mentions (filter-order step 3 of `handle_type_position_reference`):
// `function`'s parent class when it is a (non-static) method, else
// `nullptr` for a free function/static function, which has no `Self` to
// speak of. Mirrors `codekb-ra-worker`'s `body.rs::enclosing_self_adt`,
// which drops the same shape of self-mention on the Rust side.
const clang::CXXRecordDecl *enclosing_self_record(const clang::FunctionDecl *function) {
  const auto *method = llvm::dyn_cast<clang::CXXMethodDecl>(function);
  return method != nullptr ? method->getParent() : nullptr;
}

// Recognizes a devirtualizing syntax `CXXMethodDecl::getDevirtualizedMethod`
// itself does not cover: a qualified member call (`Base::run()`), whose
// callee sub-expression is a `MemberExpr` with a nested-name-specifier
// qualifier. By C++ language rule a qualified call always suppresses
// virtual dispatch, independent of `final`/prvalue-receiver reasoning, so
// this is checked as a separate, prior condition in
// `SemanticVisitor::handle_virtual_call`.
bool is_devirtualized(const clang::CallExpr *call) {
  const auto *member_call = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
  if (member_call == nullptr) {
    return false;
  }
  const auto *member_expr =
      llvm::dyn_cast<clang::MemberExpr>(member_call->getCallee()->IgnoreParenImpCasts());
  return member_expr != nullptr && member_expr->hasQualifier();
}

// The static record type of the object expression `this_arg` -- e.g.
// `Derived` for `d.greet()` even when `greet` is only declared on `Base`
// and never redeclared on `Derived` (docs/semantic-model.md section 7.4:
// "receiver_type holds the static receiver type";
// fixtures/cxx/inheritance asserts exactly this case).
// `CXXMemberCallExpr::getRecordDecl()` is not used for this because Sema
// inserts an implicit `CK_(Unchecked)DerivedToBase` cast on the object
// argument whenever the found member lives in a base class, which would
// make `getRecordDecl()` report `Base` instead -- `IgnoreParenBaseCasts()`
// strips exactly that adjustment (and no other) before the type is read.
// Shared between `static_receiver_record` (a `.`/`->` member call's
// implicit object argument) and `static_operator_receiver_record` (a
// member operator invoked via operator syntax, whose implicit object
// argument is the call's first argument instead).
const clang::CXXRecordDecl *static_record_of(const clang::Expr *this_arg) {
  if (this_arg == nullptr) {
    return nullptr;
  }
  const clang::QualType type = this_arg->IgnoreParenBaseCasts()->getType();
  if (type->isAnyPointerType()) {
    return type->getPointeeType()->getAsCXXRecordDecl();
  }
  return type->getAsCXXRecordDecl();
}

const clang::CXXRecordDecl *static_receiver_record(const clang::CXXMemberCallExpr *member_call) {
  return static_record_of(member_call->getImplicitObjectArgument());
}

// The static receiver type of a member operator invoked via operator
// syntax (`a + b` where `operator+` is a member of `a`'s class): unlike a
// `.`/`->` member call, this is a `CXXOperatorCallExpr`, not a
// `CXXMemberCallExpr`, and its implicit object argument is `getArg(0)`
// (the left operand) rather than a `MemberExpr` base
// (fixtures/cxx/operators asserts `receiver_type` for exactly this case).
const clang::CXXRecordDecl *
static_operator_receiver_record(const clang::CXXOperatorCallExpr *operator_call) {
  if (operator_call->getNumArgs() == 0) {
    return nullptr;
  }
  return static_record_of(operator_call->getArg(0));
}

// A method's *direct* overriders, keyed by the *overridden* method
// (canonical decls both ways). Built once per translation unit by
// `OverrideIndexBuilder` ahead of `SemanticVisitor`'s own traversal, so
// `SemanticVisitor::collect_virtual_candidates` can walk from a virtual
// call's statically named method to every method that (transitively)
// overrides it, regardless of whether the overriding class's declaration
// happens to appear before or after the call site in source order.
using ReverseOverrideIndex =
    llvm::DenseMap<const clang::CXXMethodDecl *, std::vector<const clang::CXXMethodDecl *>>;

// A small, separate pre-pass over the whole translation unit that indexes
// every `overrides` edge Clang itself resolved
// (`CXXMethodDecl::overridden_methods()`). Run once per translation unit,
// ahead of `SemanticVisitor`'s own traversal (see
// `SemanticASTConsumer::HandleTranslationUnit`), since a virtual call
// site's candidate set may need to see an override declared later in the
// same file than the call.
//
// Deliberately indexes *every* method, external ones included (no
// `FactBuilder::is_external` check here, unlike `SemanticVisitor`): this
// index never emits a fact by itself -- it is pure internal bookkeeping
// `collect_virtual_candidates` walks -- so excluding an external method from
// it would silently break a transitive override chain that passes through
// external code (e.g. an in-repo `Derived` overriding an in-repo `Middle`
// that itself overrides an external `Base`: the `Base -> Middle` edge must
// still be indexed, keyed on `Base`, for `collect_virtual_candidates` to
// ever reach `Middle` -> `Derived` starting from a call declared against
// `Base`). Whether any of these methods ever gets an emitted symbol is
// decided later, on demand, by `ensure_symbol` -- this index only has to be
// complete, not scoped.
class OverrideIndexBuilder : public clang::RecursiveASTVisitor<OverrideIndexBuilder> {
public:
  bool shouldVisitTemplateInstantiations() const { return false; }
  bool shouldVisitImplicitCode() const { return false; }

  bool VisitCXXMethodDecl(clang::CXXMethodDecl *method) {
    if (method->isImplicit()) {
      return true;
    }
    const auto *canonical_method = llvm::cast<clang::CXXMethodDecl>(method->getCanonicalDecl());
    for (const clang::CXXMethodDecl *overridden : method->overridden_methods()) {
      const auto *canonical_overridden =
          llvm::cast<clang::CXXMethodDecl>(overridden->getCanonicalDecl());
      index_[canonical_overridden].push_back(canonical_method);
    }
    return true;
  }

  const ReverseOverrideIndex &index() const { return index_; }

private:
  ReverseOverrideIndex index_;
};

// Walks one translation unit's AST, populating `FactBuilder` with symbols,
// relations, and call sites/targets. `#include`/macro-definition handling
// lives in `PreprocessorRecorder` below (a `PPCallbacks`, since both are
// preprocessor concepts the AST does not represent).
class SemanticVisitor : public clang::RecursiveASTVisitor<SemanticVisitor> {
public:
  SemanticVisitor(FactBuilder &builder, clang::ASTContext &context,
                   const ReverseOverrideIndex &reverse_overrides)
      : builder_(builder), context_(context), source_manager_(context.getSourceManager()),
        lang_opts_(context.getLangOpts()), reverse_overrides_(reverse_overrides) {}

  // Template instantiations and compiler-synthesized code are out of scope
  // for general traversal (instantiations are instead reached deliberately,
  // by resolving a call/reference target -- see `ensure_symbol`'s doc
  // comment); the default traversal already skips both, but this is kept
  // explicit since the whole pipeline's correctness depends on it (an
  // instantiated template's decls would otherwise shadow the pattern's
  // canonical decl in confusing ways).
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
  //
  // `type_context_stack_` rides alongside `function_stack_`, pushed for
  // every kind of declaration whose own type-position mentions
  // (plan/codekb.md item 33) should attribute to ITS symbol rather than to
  // whatever the next enclosing pushed frame is: a `FunctionDecl` (signature
  // and body alike -- pushing before traversing and popping after means the
  // function's own parameter/return `TypeLoc`s, visited while
  // `RecursiveASTVisitor::TraverseDecl(decl)` dispatches into
  // `TraverseFunctionDecl`'s signature walk, fall strictly inside this
  // window and attribute to `decl` itself, exactly like every other
  // per-function fact this visitor already collects), a `CXXRecordDecl`
  // (covers its fields and default member initializers, which have no
  // enclosing function of their own), a `TypedefNameDecl` (a type alias's
  // own right-hand side -- deliberately INCLUDED, unlike the analogous
  // exclusion in the task's original filter list: `using SharedPtr =
  // std::shared_ptr<Widget>;` is the dominant "alias wrapping a type"
  // idiom, and dropping it would silently break the chain `Widget ->
  // SharedPtr -> every function taking a SharedPtr` that change-impact
  // analysis exists to answer), and a namespace-scope `VarDecl` (also
  // deliberately included, symmetrically with the alias case; a
  // function-local static or a class-scope static data member is NOT given
  // its own frame here, since it stays lexically part of its enclosing
  // function/record, which already has one -- see `is_global_var`).
  // Everything else (a parameter, a local variable, an enum constant, ...)
  // pushes nothing and simply inherits whatever frame is already on top,
  // which is exactly the field/local-variable attribution rule above.
  bool TraverseDecl(clang::Decl *decl) {
    if (decl == nullptr) {
      return RecursiveASTVisitor::TraverseDecl(decl);
    }
    if (auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
      function_stack_.push_back(caller_symbol_for(function));
      type_context_stack_.push_back(type_context_for_function(function));
      const bool result = RecursiveASTVisitor::TraverseDecl(decl);
      type_context_stack_.pop_back();
      function_stack_.pop_back();
      return result;
    }
    if (auto *record = llvm::dyn_cast<clang::CXXRecordDecl>(decl)) {
      if (record->isImplicit() || record->isLambda() || !record->isCompleteDefinition()) {
        return RecursiveASTVisitor::TraverseDecl(decl);
      }
      type_context_stack_.push_back(type_context_for_record(record));
      const bool result = RecursiveASTVisitor::TraverseDecl(decl);
      type_context_stack_.pop_back();
      return result;
    }
    if (auto *alias = llvm::dyn_cast<clang::TypedefNameDecl>(decl)) {
      type_context_stack_.push_back(TypeRefContext{attribute_symbol_if_in_repo(alias), nullptr});
      const bool result = RecursiveASTVisitor::TraverseDecl(decl);
      type_context_stack_.pop_back();
      return result;
    }
    if (auto *var = llvm::dyn_cast<clang::VarDecl>(decl); var != nullptr && is_global_var(var)) {
      type_context_stack_.push_back(TypeRefContext{attribute_symbol_if_in_repo(var), nullptr});
      const bool result = RecursiveASTVisitor::TraverseDecl(decl);
      type_context_stack_.pop_back();
      return result;
    }
    return RecursiveASTVisitor::TraverseDecl(decl);
  }

  // Suppresses `references` for a base-class specifier's own type
  // (`class Derived : public Base<Foo> {...}`): `VisitCXXRecordDecl`
  // already records the more specific `inherits` edge for `Base`
  // (docs/semantic-model.md 5.1: "any resolved use not covered by a more
  // specific relation"), and `RecursiveASTVisitor::TraverseCXXRecordHelper`
  // traverses every base specifier's `TypeLoc` (including `Foo` in
  // `Base<Foo>`) as part of the record's own subtree -- i.e. strictly
  // inside the `type_context_for_record` frame `TraverseDecl` just pushed,
  // so without this override both `Base` and `Foo` would inherit the
  // record's own subject and be reported redundantly alongside `inherits`.
  // Pushing an explicit, empty (`subject = std::nullopt`) frame -- rather
  // than doing nothing -- is what actually suppresses this: doing nothing
  // would leave the record's frame on top of the stack, which is exactly
  // the behavior being suppressed here.
  bool TraverseCXXBaseSpecifier(const clang::CXXBaseSpecifier &base) {
    type_context_stack_.push_back(TypeRefContext{});
    const bool result = RecursiveASTVisitor::TraverseCXXBaseSpecifier(base);
    type_context_stack_.pop_back();
    return result;
  }

  // Fires for every `NamedDecl` in the AST (namespaces, records, enums,
  // enumerators, aliases, functions/methods/ctors/dtors/operators, fields,
  // variables, templates): `RecursiveASTVisitor`'s generated `WalkUpFrom*`
  // chain calls every ancestor class's `Visit*` method, so this single
  // override is the whole symbol-classification entry point for ordinary
  // declaration-order traversal.
  //
  // An external `decl` (`FactBuilder::is_external`: a system header always,
  // or -- when `--repo-root` is set -- anything outside it) is skipped
  // entirely here: no symbol, no evidence, nothing. `ensure_symbol` is still
  // reached for such a decl, but only from a *reference* site (a call
  // target, a `declared_target`, an override/inherits/specializes endpoint
  // reached from an in-repo subject, a receiver/type interning, or
  // `caller_symbol_for`'s own callee-side lookup) -- i.e. on demand, when
  // code inside `--repo-root` actually names it. Without this guard, every
  // external declaration merely *visited* while walking an included
  // header's AST (the vast majority of them, never referenced by anything
  // in the repo) would still get a full stub -- exactly the eager-emission
  // volume bound `--repo-root` exists to avoid (plan/codekb.md item 24:
  // measured on Autoware, ~1.5M of 1.53M session symbols were external
  // stubs from this traversal path alone, re-emitting the same ~51.6k
  // distinct external declarations roughly 29x per translation unit, while
  // only ~5k relations/call targets ever referenced one).
  bool VisitNamedDecl(clang::NamedDecl *decl) {
    if (builder_.is_external(source_manager_, decl->getLocation())) {
      return true;
    }
    ensure_symbol(decl);
    return true;
  }

  // `inherits` edges are only visible on the specific `CXXRecordDecl` node
  // that is the class's definition, so this is a separate, narrower
  // override rather than folded into `ensure_symbol` (which runs once per
  // canonical decl, not once per redeclaration).
  bool VisitCXXRecordDecl(clang::CXXRecordDecl *record) {
    if (!record->isCompleteDefinition() || record->isImplicit() || record->isTemplated()) {
      return true;
    }
    if (builder_.is_external(source_manager_, record->getLocation())) {
      return true;
    }
    const std::optional<uint32_t> derived_id = ensure_symbol(record);
    if (!derived_id) {
      return true;
    }
    for (const clang::CXXBaseSpecifier &base : record->bases()) {
      if (base.getType()->isDependentType()) {
        continue; // dependent bases are a class template pattern's own bases.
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
      const SpanPair spans = make_span_pair(base.getSourceRange());
      const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
      builder_.add_relation(RelationKind::Inherits, *derived_id, *base_id, evidence);
    }
    return true;
  }

  // `CallExpr` also covers `CXXMemberCallExpr` and `CXXOperatorCallExpr`
  // (both derive from it), so this one override handles free calls, member
  // calls, and operator calls alike. `CXXConstructExpr` does not derive
  // from `CallExpr` and is handled separately below.
  bool VisitCallExpr(clang::CallExpr *call) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return true;
    }

    if (clang::FunctionDecl *callee = call->getDirectCallee()) {
      handle_resolved_call(*caller, call, callee);
      return true;
    }

    // Not statically resolvable to one declaration: either a call through
    // a pointer-to-member (`(w.*fn)()`/`(w->*fn)()`) or a call through a
    // plain function-pointer value (or a value-dependent callee, which
    // never occurs outside a template pattern this driver does not visit).
    clang::Expr *callee_expr = call->getCallee();
    if (const auto *ptr_mem =
            llvm::dyn_cast<clang::BinaryOperator>(callee_expr->IgnoreParenCasts());
        ptr_mem != nullptr && ptr_mem->isPtrMemOp()) {
      handle_member_pointer_call(*caller, call, ptr_mem);
      return true;
    }
    handle_function_pointer_call(*caller, call);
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
    const std::optional<uint64_t> evidence =
        emit_call(*caller, ctor, construct->getSourceRange(), DispatchKind::Constructor);
    if (!evidence) {
      return true;
    }
    if (const std::optional<uint32_t> record_symbol = ensure_symbol(ctor->getParent())) {
      builder_.add_relation(RelationKind::Constructs, *caller, *record_symbol, *evidence);
    }
    return true;
  }

  // `binds_function_pointer`, initializer half (plan/codekb.md item 43
  // Stage FP-1; docs/semantic-model.md's C language-coverage discussion):
  // a struct/union initializer list binding a concrete function into a
  // function-pointer field, e.g. a designated `{ .read = read_slow }` or
  // the Linux kernel's `static const struct file_operations x = { .read_iter
  // = f, ... }` shape. `current_caller()` is deliberately NOT consulted --
  // unlike a call site or a `throws`/`allocates` effect, this edge is a
  // structural property of the initializer itself, not of whichever
  // function's body happens to contain it (mirroring `VisitCXXBaseSpecifier`
  // recording `inherits` regardless of caller context). See
  // `collect_function_pointer_bindings` for why only the SEMANTIC form is
  // walked.
  bool VisitInitListExpr(clang::InitListExpr *list) {
    // The node `RecursiveASTVisitor`'s default traversal actually reaches
    // here is NOT reliably the semantic form: a plain (non-designated,
    // non-reordered) list has no separate dual at all, so IT is already
    // semantic (`isSemanticForm()` true, `getSemanticForm()` null); a
    // designated or reordering list, in contrast, is reached in its
    // SYNTACTIC form (`isSemanticForm()` false), and its semantic dual --
    // the one with inits reordered/padded to declaration order, which
    // `collect_function_pointer_bindings` needs -- is only reachable via
    // `getSemanticForm()`. Redirecting here, rather than filtering on
    // `isSemanticForm()` and skipping the rest, is what makes both a
    // designated (`{ .read = f }`) and a positional (`{ f, g }`) top-level
    // initializer work uniformly.
    clang::InitListExpr *semantic = list->isSemanticForm() ? list : list->getSemanticForm();
    if (semantic != nullptr) {
      collect_function_pointer_bindings(semantic);
    }
    return true;
  }

  // `binds_function_pointer`, assignment half: `o->read = read_fast;`. Only
  // a direct function reference on the RHS counts (matching the
  // initializer half's rule) -- a null, another pointer value, or a call
  // result is never a binding this pass tracks.
  bool VisitBinaryOperator(clang::BinaryOperator *binop) {
    if (binop->getOpcode() != clang::BO_Assign) {
      return true;
    }
    auto *member = llvm::dyn_cast<clang::MemberExpr>(binop->getLHS()->IgnoreParenCasts());
    if (member == nullptr) {
      return true;
    }
    auto *field = llvm::dyn_cast<clang::FieldDecl>(member->getMemberDecl());
    if (field == nullptr || !is_function_pointer_field(field)) {
      return true;
    }
    if (clang::FunctionDecl *function = strip_to_function_ref(binop->getRHS())) {
      emit_binds_function_pointer(field, function, binop->getSourceRange());
    }
    return true;
  }

  // `throws` (docs/semantic-model.md Phase 13a): extraction method is the
  // syntactic presence of a `throw` expression, so a rethrow (`throw;`,
  // `getSubExpr() == nullptr`) counts as a throw site here; propagation of
  // an exception through a callee is not traced (that is Phase 13b's
  // transitively-derived relation, not this base fact). `object` is the
  // thrown expression's class-type symbol when one can be named, else a
  // self-edge onto the throwing function itself, documented as "unknown
  // thrown type" (a primitive/enum/pointer throw, or a rethrow with no
  // operand to inspect).
  bool VisitCXXThrowExpr(clang::CXXThrowExpr *throw_expr) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return true;
    }
    const SpanPair spans = make_span_pair(throw_expr->getSourceRange());
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    uint32_t object = *caller; // unknown thrown type: self-edge fallback.
    if (const clang::Expr *thrown = throw_expr->getSubExpr()) {
      if (const clang::CXXRecordDecl *record = thrown->getType()->getAsCXXRecordDecl()) {
        if (const std::optional<uint32_t> record_symbol = ensure_symbol(record)) {
          object = *record_symbol;
        }
      }
    }
    builder_.add_relation(RelationKind::Throws, *caller, object, evidence);
    return true;
  }

  // `allocates` (docs/semantic-model.md Phase 13a): extraction method is the
  // syntactic presence of a `new` expression. `object` is the allocated
  // type's symbol when it is a class type, else a self-edge onto the
  // allocating function (e.g. `new int(42)`: no record type to name).
  bool VisitCXXNewExpr(clang::CXXNewExpr *new_expr) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return true;
    }
    const SpanPair spans = make_span_pair(new_expr->getSourceRange());
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    uint32_t object = *caller; // no record type to name: self-edge fallback.
    if (const clang::CXXRecordDecl *record = new_expr->getAllocatedType()->getAsCXXRecordDecl()) {
      if (const std::optional<uint32_t> record_symbol = ensure_symbol(record)) {
        object = *record_symbol;
      }
    }
    builder_.add_relation(RelationKind::Allocates, *caller, object, evidence);
    return true;
  }

  // Best-effort compiler-attributed implicit end-of-scope destructor calls
  // (docs/semantic-model.md section 5.3's `destroys`: "best-effort; absence
  // is not proof"): an automatic local variable of class type with a
  // non-trivial destructor is destroyed when it goes out of scope, even
  // though no `CXXDestructorDecl` call appears in the source. Explicit
  // destructor calls (`w.~Widget()`) are handled in `handle_resolved_call`
  // instead, since those already have their own `CXXMemberCallExpr` node.
  bool VisitVarDecl(clang::VarDecl *var) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller || llvm::isa<clang::ParmVarDecl>(var) || !var->hasLocalStorage()) {
      return true;
    }
    const clang::CXXRecordDecl *record = var->getType()->getAsCXXRecordDecl();
    if (record == nullptr) {
      return true;
    }
    const clang::CXXRecordDecl *def = record->getDefinition();
    if (def == nullptr || def->hasTrivialDestructor()) {
      return true;
    }
    clang::CXXDestructorDecl *dtor = def->getDestructor();
    if (dtor == nullptr) {
      return true;
    }
    emit_destructor_call(*caller, dtor, def, var->getSourceRange());
    return true;
  }

  // `references`: only for variables/fields/enumerators, never functions --
  // a function reference is already reported as a call site, and excluding
  // functions here is what keeps the two from ever double-reporting the
  // same site (a call's callee `DeclRefExpr`/`MemberExpr` always resolves
  // to a `FunctionDecl`).
  bool VisitDeclRefExpr(clang::DeclRefExpr *expr) {
    handle_reference(expr->getDecl(), expr->getLocation());
    handle_global_state_access(expr->getDecl(), expr->getLocation());
    return true;
  }

  bool VisitMemberExpr(clang::MemberExpr *expr) {
    handle_reference(expr->getMemberDecl(), expr->getMemberLoc());
    return true;
  }

  // Type-position `references` (plan/codekb.md item 33): five LEAF
  // `VisitXTypeLoc` overrides, one per `TypeLoc` kind that can itself name a
  // `NamedDecl` this driver models, each just resolving its own node's decl
  // and range and handing them to `handle_type_position_reference` (which
  // documents the full filter order). Deliberately NOT a single overridden
  // `VisitTypeLoc`: Clang wraps nearly every written type name in
  // `ElaboratedType` (`RecursiveASTVisitor::TraverseElaboratedTypeLoc`
  // always recurses into the named type underneath), so a generic
  // `VisitTypeLoc` override fires twice for one written mention -- once for
  // the elaborating sugar (which names nothing of its own) and once for the
  // named type -- and Clang 18's `TraverseUsingTypeLoc`/`TraverseTypedefTypeLoc`
  // have an EMPTY traversal body (no recursion into any wrapped type at
  // all), so a using-introduced or typedef name would need special-casing
  // either way. Splitting into leaf hooks makes both properties structural
  // rather than something every call site has to remember: each hook fires
  // exactly once per mention of its own kind, and `VisitUsingTypeLoc`
  // specifically exists because nothing else would ever see that mention.
  bool VisitRecordTypeLoc(clang::RecordTypeLoc loc) {
    handle_type_position_reference(loc.getDecl(), loc.getLocalSourceRange());
    return true;
  }

  bool VisitEnumTypeLoc(clang::EnumTypeLoc loc) {
    handle_type_position_reference(loc.getDecl(), loc.getLocalSourceRange());
    return true;
  }

  bool VisitTypedefTypeLoc(clang::TypedefTypeLoc loc) {
    handle_type_position_reference(loc.getTypedefNameDecl(), loc.getLocalSourceRange());
    return true;
  }

  // `using ns::Foo;` followed by a bare `Foo` mention introduces a
  // `UsingType` (docs at `clang::UsingType`: sugar naming lookup through a
  // `UsingShadowDecl`) rather than a plain `RecordType`/`EnumType`/
  // `TypedefType` -- and, per this override's own doc comment above,
  // `DEF_TRAVERSE_TYPELOC(UsingType, {})` never recurses into the shadowed
  // declaration's own type either, so without this override such a mention
  // would silently emit nothing at all rather than merely double-firing.
  // `getFoundDecl()->getTargetDecl()` is the actual `Foo` the using-decl
  // introduced (`UsingShadowDecl` is itself a thin indirection, never the
  // right object to name).
  bool VisitUsingTypeLoc(clang::UsingTypeLoc loc) {
    clang::UsingShadowDecl *found = loc.getTypePtr()->getFoundDecl();
    clang::NamedDecl *target = found != nullptr ? found->getTargetDecl() : nullptr;
    handle_type_position_reference(target, loc.getLocalSourceRange());
    return true;
  }

  // A class template specialization mention (`std::vector<Widget>`):
  // resolution target decision documented on `handle_type_position_reference`.
  // `getSourceRange()` (not `getLocalSourceRange()`, unlike the four leaf
  // hooks above) is used for the evidence span so it covers the whole
  // `Name<Args>` mention, matching how this driver spans every other
  // multi-token fact.
  bool VisitTemplateSpecializationTypeLoc(clang::TemplateSpecializationTypeLoc loc) {
    clang::TemplateDecl *template_decl = loc.getTypePtr()->getTemplateName().getAsTemplateDecl();
    handle_type_position_reference(template_decl, loc.getSourceRange());
    return true;
  }

private:
  // A source range's spelling-location-based span, plus its
  // expansion-location-based span when (and only when) the range's
  // location is inside a macro expansion (docs/semantic-model.md section 8:
  // `expansion_span` is populated only for a fact that exists solely
  // post-expansion, alongside the spelling location).
  struct SpanPair {
    std::optional<SourceSpan> source_span;
    std::optional<SourceSpan> expansion_span;
  };

  // The call-site id and evidence id of one just-emitted `CallSiteFact`,
  // returned together so a caller that needs both (to add call targets, or
  // to attach a same-evidence relation like `constructs`/`destroys`) does
  // not have to look either back up.
  struct EmittedCallSite {
    uint32_t call_site = 0;
    uint64_t evidence = 0;
  };

  std::optional<uint32_t> current_caller() const {
    if (function_stack_.empty()) {
      return std::nullopt;
    }
    return function_stack_.back();
  }

  // A function is only a valid call/reference *caller* when it is itself
  // TU-local, non-external code (see `FactBuilder::is_external`: a system
  // header always, or -- when `--repo-root` is set -- anything outside it
  // too). This is a stricter condition than `ensure_symbol` alone enforces,
  // since `ensure_symbol` still creates a declaration-only stub for an
  // external symbol reached as a *callee*; that stub must never itself be
  // treated as a caller context. This is also what makes a relation/call
  // site whose own location is external simply never get emitted: every
  // Visit* method below that emits one first calls `current_caller()`,
  // which is `std::nullopt` for exactly this case.
  std::optional<uint32_t> caller_symbol_for(const clang::FunctionDecl *function) {
    if (builder_.is_external(source_manager_, function->getLocation())) {
      return std::nullopt;
    }
    return ensure_symbol(function);
  }

  // One `type_context_stack_` frame (plan/codekb.md item 33): `subject` is
  // the symbol a type-position mention found while this frame is on top
  // should be attributed to, or `std::nullopt` both when nothing is
  // attributable (no frame at all: namespace scope with no enclosing
  // function/record/alias/global-variable in progress) and when the
  // current frame explicitly SUPPRESSES attribution
  // (`TraverseCXXBaseSpecifier`'s empty frame). `self_record` drives the
  // self-type drop and is only ever non-null for a method's own frame (its
  // parent class) or a record's own frame (the record itself).
  struct TypeRefContext {
    std::optional<uint32_t> subject;
    const clang::CXXRecordDecl *self_record = nullptr;
  };

  const TypeRefContext &current_type_context() const {
    static const TypeRefContext empty{};
    return type_context_stack_.empty() ? empty : type_context_stack_.back();
  }

  // Computes the type-context frame `TraverseDecl` pushes for `function`
  // (signature and body alike): `self_record` is `function`'s own class
  // when it is a method (drives the self-type drop below), and `subject`
  // is ordinarily `caller_symbol_for(function)` -- EXCEPT when `function`
  // is itself a function template's pattern (`getDescribedFunctionTemplate()
  // != nullptr`), which `classify_kind` (line ~286's `isTemplated()`
  // bailout) never classifies on its own, so `ensure_symbol`/
  // `caller_symbol_for` would silently produce `std::nullopt` for it. That
  // same blind spot already exists for CALL resolution today
  // (`caller_symbol_for` has no such redirect), so a call made from inside
  // a plain function template's body is already unattributed; this is a
  // pre-existing gap this task does not fix, only avoids repeating for
  // type-position references specifically, by attributing to the
  // `FunctionTemplateDecl` instead (which `classify_kind` DOES classify
  // directly). A member function *pattern* of a class template (e.g.
  // `Container<T>::front`, `is_class_template_member_function_pattern`)
  // needs no such redirect: `classify_kind` already special-cases it ahead
  // of the generic bailout, so `caller_symbol_for` succeeds on it directly.
  TypeRefContext type_context_for_function(clang::FunctionDecl *function) {
    const clang::CXXRecordDecl *self_record = enclosing_self_record(function);
    if (clang::FunctionTemplateDecl *described = function->getDescribedFunctionTemplate()) {
      return TypeRefContext{attribute_symbol_if_in_repo(described), self_record};
    }
    return TypeRefContext{caller_symbol_for(function), self_record};
  }

  // Computes the type-context frame `TraverseDecl` pushes for a record's
  // own complete definition: `self_record` is always `record` itself. A
  // method pushes its OWN frame with its own `self_record` (see
  // `type_context_for_function`), so this value is actually read by
  // fields and any other member traversed directly inside the class body
  // that pushes no frame of its own. `subject` redirects to
  // `getDescribedClassTemplate()` for a class template's own pattern decl,
  // symmetrically with the function case above (`classify_kind` classifies
  // the `ClassTemplateDecl` directly, never the templated pattern's own
  // `isTemplated() == true` `CXXRecordDecl`); an explicit/implicit
  // specialization's `CXXRecordDecl` has no described template and
  // classifies directly (`ensure_symbol` already creates symbols for these
  // today, e.g. fixtures/cxx/explicit_specialization's `app::Describe<int>`).
  TypeRefContext type_context_for_record(clang::CXXRecordDecl *record) {
    if (clang::ClassTemplateDecl *described = record->getDescribedClassTemplate()) {
      return TypeRefContext{attribute_symbol_if_in_repo(described), record};
    }
    return TypeRefContext{attribute_symbol_if_in_repo(record), record};
  }

  // Whether `var` gets its own `type_context_stack_` frame: a true
  // namespace/global-scope variable only (`DeclContext::isFileContext()`),
  // matching `handle_global_state_access`'s own "global-ness" rule below.
  // `hasGlobalStorage()` alone is not enough to gate on: it is also true
  // for a function-local `static` and a class-scope static data member,
  // and giving THOSE their own frame would attribute their type to
  // themselves instead of to their enclosing function/record --
  // inconsistent with every other local declaration's "inherit the
  // enclosing frame" rule, and this driver has no `contains` edge from a
  // function to a local static (`is_container_kind` only recognizes
  // namespace/record/enum contexts) to connect it back to its function if
  // it did.
  static bool is_global_var(const clang::VarDecl *var) {
    return !llvm::isa<clang::ParmVarDecl>(var) && var->hasGlobalStorage() &&
           var->getDeclContext()->isFileContext();
  }

  // The type-position-reference subject for a newly entered
  // record/alias/global-variable/function-template-pattern frame:
  // `std::nullopt` when `decl` itself is external (mirrors
  // `caller_symbol_for`'s rule for functions), else `ensure_symbol(decl)`
  // (which may still be `std::nullopt` for a decl kind `classify_kind`
  // does not model -- e.g. an alias TEMPLATE's own pattern
  // `TypedefNameDecl`, a known, undocumented-elsewhere recall gap this
  // task does not attempt to close).
  std::optional<uint32_t> attribute_symbol_if_in_repo(const clang::NamedDecl *decl) {
    if (decl == nullptr || builder_.is_external(source_manager_, decl->getLocation())) {
      return std::nullopt;
    }
    return ensure_symbol(decl);
  }

  // Memoized `FactBuilder::is_external`, keyed by `clang::FileID`: every
  // location in the SAME file is external or not together (the underlying
  // check is a `getFileEntryRefForID` plus a `--repo-root`-relative path
  // comparison, both file-granularity operations, per `is_external`'s own
  // doc comment), so caching by file gives the highest hit rate across
  // every DISTINCT declaration this task's new, much higher-volume
  // TypeLoc traversal resolves from a shared header -- not just repeated
  // mentions of one declaration, which a `const Decl*`-keyed cache would
  // only capture. `loc.isFileID()` gates the cache: a macro-expansion
  // location's own bookkeeping `FileID` (from `getFileID`) is not the file
  // `is_external`/`isInSystemHeader` actually judge (the expansion
  // location), so a macro-sourced `loc` always takes the uncached path
  // rather than risk caching the wrong file's answer under the wrong key.
  bool is_external_cached(clang::SourceLocation loc) {
    if (!loc.isFileID()) {
      return builder_.is_external(source_manager_, loc);
    }
    const clang::FileID file_id = source_manager_.getFileID(loc);
    if (file_id.isInvalid()) {
      return builder_.is_external(source_manager_, loc);
    }
    if (const auto it = external_file_cache_.find(file_id); it != external_file_cache_.end()) {
      return it->second;
    }
    const bool result = builder_.is_external(source_manager_, loc);
    external_file_cache_.try_emplace(file_id, result);
    return result;
  }

  // The single entry point every `VisitXTypeLoc` leaf hook funnels through
  // (module doc comment). `resolved` is whatever `NamedDecl` that hook's
  // own `TypeLoc` kind names (already `nullptr` for a shape with nothing
  // to name, e.g. a `UsingTypeLoc` whose shadow decl could not be
  // resolved); `range` is the span to use if a `references` relation ends
  // up emitted. Filter order, cheapest/most-decisive first:
  //
  //   1. `resolved == nullptr`, or no attributable frame at all
  //      (`current_type_context().subject` empty) -- by far the most
  //      common outcomes (most `TypeLoc` nodes are wrapper/sugar shapes
  //      with no `Visit*` override at all, per the module doc comment, and
  //      most of a header's OWN declarations are traversed with no active
  //      frame -- see `TraverseDecl`).
  //   2. Self-type drop: `resolved`'s canonical decl is the current
  //      frame's own `self_record` (a method or the record itself
  //      re-mentioning its own type) -- the C++ mirror of
  //      `codekb-ra-worker`'s `body.rs::emit_path_type_reference` self-ADT
  //      drop, needed for the same reason: without it, every method's
  //      mentions of its own class (starting with `&self`'s type standing
  //      in for every by-value/by-ref parameter shaped like it) would
  //      dominate `references` volume for a fact `contains` already
  //      implies.
  //   3. `ensure_symbol(resolved)`: this is also where external-ness is
  //      actually decided (`is_external_cached`, the volume-control bound
  //      for STL/ROS/Boost/Eigen mentions plan/codekb.md item 33 exists
  //      for) -- checked explicitly here, BEFORE `ensure_symbol` ever
  //      runs, rather than inside `ensure_symbol` itself, specifically so
  //      an external type mentioned only in type position never gets a
  //      stub at all (unlike a call target/override/inherits endpoint,
  //      where an on-demand external stub is the intended, already-bounded
  //      behavior -- see `ensure_symbol`'s own doc comment). Skipping
  //      BEFORE calling `ensure_symbol` is what keeps this bound: the
  //      volume risk plan item 24 measured was specifically about
  //      creating a stub for an external declaration that is not
  //      otherwise rare, and type-position mentions of `std::string`/
  //      `std::shared_ptr`-shaped STL types are exactly that.
  //   4. `builder_.relation_recorded(...)`: skip building `Evidence` for a
  //      duplicate that `add_relation` would drop anyway (its own doc
  //      comment explains why this path makes duplicates the normal case,
  //      not the rare one).
  void handle_type_position_reference(const clang::NamedDecl *resolved, clang::SourceRange range) {
    if (resolved == nullptr) {
      return;
    }
    const TypeRefContext &context = current_type_context();
    if (!context.subject) {
      return;
    }
    const clang::Decl *canonical = resolved->getCanonicalDecl();
    if (context.self_record != nullptr &&
        canonical == context.self_record->getCanonicalDecl()) {
      return; // self-type drop.
    }
    if (is_external_cached(resolved->getLocation())) {
      return; // the C++ external-header volume bound; see this function's doc comment.
    }
    const auto *named_canonical = llvm::dyn_cast<clang::NamedDecl>(canonical);
    if (named_canonical == nullptr) {
      return;
    }
    const std::optional<uint32_t> target = ensure_symbol(named_canonical);
    if (!target) {
      return;
    }
    if (builder_.relation_recorded(RelationKind::References, *context.subject, *target)) {
      return; // already emitted: skip creating an orphaned Evidence record.
    }
    const SpanPair spans = make_span_pair(range);
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    builder_.add_relation(RelationKind::References, *context.subject, *target, evidence);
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
    const SpanPair spans = make_span_pair(clang::SourceRange(loc, loc));
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    builder_.add_relation(RelationKind::References, *caller, *target, evidence);
  }

  // `accesses_global_state` (docs/semantic-model.md Phase 13a): a reference
  // to a variable with static storage duration declared at namespace scope
  // (`DeclContext::isFileContext()` -- the global namespace or any named
  // namespace), excluding `const`/`constexpr` globals (immutable,
  // compile-time data, not mutable shared state). Function-local statics
  // and class-scope static data members already have `hasGlobalStorage()`
  // (they are `Variable` symbols per `classify_kind`), but their
  // `DeclContext` is the function/record, not a file context, so they are
  // excluded here even though `handle_reference` still records the more
  // general `references` edge for them.
  void handle_global_state_access(clang::ValueDecl *referenced, clang::SourceLocation loc) {
    const std::optional<uint32_t> caller = current_caller();
    if (!caller) {
      return;
    }
    const auto *var = llvm::dyn_cast_or_null<clang::VarDecl>(referenced);
    if (var == nullptr || var->getStorageDuration() != clang::SD_Static) {
      return;
    }
    if (!var->getDeclContext()->isFileContext()) {
      return; // function-local static or class-scope static data member.
    }
    if (var->getType().isConstQualified()) {
      return; // const/constexpr global: immutable, not shared mutable state.
    }
    const std::optional<uint32_t> target = ensure_symbol(var);
    if (!target) {
      return;
    }
    const SpanPair spans = make_span_pair(clang::SourceRange(loc, loc));
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    builder_.add_relation(RelationKind::AccessesGlobalState, *caller, *target, evidence);
  }

  // `range`'s spelling-location span (always), plus its expansion-location
  // span when `range`'s location is inside a macro expansion (else
  // `std::nullopt`) -- the pair `Evidence::source_span`/
  // `Evidence::expansion_span` share.
  SpanPair make_span_pair(clang::SourceRange range) {
    SpanPair result;
    result.source_span = builder_.make_span(source_manager_, lang_opts_, range);
    if (range.getBegin().isMacroID()) {
      result.expansion_span = builder_.make_expansion_span(source_manager_, lang_opts_, range);
    }
    return result;
  }

  // `dispatch`, unless `loc` is inside a macro expansion, in which case the
  // call exists only post-expansion and is reported as `MacroGenerated`
  // regardless of what dispatch it would otherwise have had
  // (docs/semantic-model.md section 6: "the call exists only
  // post-expansion; provenance keeps both spans" -- the underlying
  // resolution/targets are unaffected, only the reported dispatch changes).
  static DispatchKind macro_adjust(clang::SourceLocation loc, DispatchKind dispatch) {
    return loc.isMacroID() ? DispatchKind::MacroGenerated : dispatch;
  }

  // The single low-level call-site emission point: computes both spans,
  // resolves the macro-adjusted dispatch, and appends the `CallSiteFact`
  // plus its `Evidence`. `range`'s *expansion* span becomes the call
  // site's own `span` (docs/semantic-model.md section 6: "the call exists
  // only post-expansion" -- the call site's span is where the code
  // actually runs), while `Evidence::source_span`/`expansion_span` follow
  // `make_span_pair`'s usual rule. Returns `std::nullopt` if the range's
  // span cannot be computed (an invalid location).
  std::optional<EmittedCallSite> emit_call_site(uint32_t caller, clang::SourceRange range,
                                                DispatchKind dispatch, Resolution resolution,
                                                std::optional<uint32_t> declared_target,
                                                std::optional<uint32_t> receiver_type) {
    const std::optional<SourceSpan> call_span =
        builder_.make_expansion_span(source_manager_, lang_opts_, range);
    if (!call_span) {
      return std::nullopt;
    }
    const SpanPair evidence_spans = make_span_pair(range);
    const uint64_t evidence =
        builder_.add_evidence(evidence_spans.source_span, evidence_spans.expansion_span);
    const DispatchKind adjusted = macro_adjust(range.getBegin(), dispatch);
    const uint32_t call_site = builder_.add_call_site(caller, *call_span, adjusted,
                                                       declared_target, receiver_type, resolution,
                                                       evidence);
    return EmittedCallSite{call_site, evidence};
  }

  // Emits a single-target, exactly-resolved call site to `callee` (the
  // common case: direct/operator/constructor/destructor/resolved-
  // function-pointer calls, and non-virtual member calls). Returns the
  // evidence id shared with the call site, so a caller that also needs a
  // `constructs`/`destroys` relation on the same evidence can attach it, or
  // `std::nullopt` if `callee` is not an emitted symbol or the span is
  // invalid.
  std::optional<uint64_t> emit_call(uint32_t caller, clang::FunctionDecl *callee,
                                    clang::SourceRange range, DispatchKind dispatch,
                                    std::optional<uint32_t> receiver_type = std::nullopt) {
    const std::optional<uint32_t> target = ensure_symbol(callee);
    if (!target) {
      return std::nullopt; // e.g. a templated callee.
    }
    const std::optional<EmittedCallSite> site =
        emit_call_site(caller, range, dispatch, Resolution::exact(), std::nullopt, receiver_type);
    if (!site) {
      return std::nullopt;
    }
    builder_.add_call_target(site->call_site, *target, EdgeModality::Must, site->evidence);
    return site->evidence;
  }

  // `declared_target` defaults to `std::nullopt` for the pointer-to-member
  // call site (still unresolved with no field/member to name); the plain
  // function-pointer call site (`handle_function_pointer_call`) passes the
  // callee's own field symbol when the callee is a `MemberExpr` (plan/
  // codekb.md item 43 Stage FP-1).
  void emit_unresolved_call(uint32_t caller, clang::SourceRange range, DispatchKind dispatch,
                            ResolutionFailure failure,
                            std::optional<uint32_t> declared_target = std::nullopt) {
    emit_call_site(caller, range, dispatch, Resolution::unresolved(failure), declared_target,
                   std::nullopt);
  }

  void emit_destructor_call(uint32_t caller, clang::CXXDestructorDecl *dtor,
                            const clang::CXXRecordDecl *record, clang::SourceRange range) {
    const std::optional<uint64_t> evidence =
        emit_call(caller, dtor, range, DispatchKind::Destructor);
    if (!evidence) {
      return;
    }
    if (const std::optional<uint32_t> record_symbol = ensure_symbol(record)) {
      builder_.add_relation(RelationKind::Destroys, caller, *record_symbol, *evidence);
    }
  }

  // Dispatches a call whose callee resolved to a single declaration:
  // explicit destructor calls, virtual member calls, plain (non-virtual)
  // member calls (which still carry a receiver type), and free/operator
  // calls.
  void handle_resolved_call(uint32_t caller, clang::CallExpr *call, clang::FunctionDecl *callee) {
    if (auto *dtor = llvm::dyn_cast<clang::CXXDestructorDecl>(callee)) {
      emit_destructor_call(caller, dtor, dtor->getParent(), call->getCallee()->getSourceRange());
      return;
    }
    if (auto *method = llvm::dyn_cast<clang::CXXMethodDecl>(callee)) {
      if (auto *member_call = llvm::dyn_cast<clang::CXXMemberCallExpr>(call)) {
        if (method->isVirtual()) {
          handle_virtual_call(caller, member_call, method);
        } else {
          const std::optional<uint32_t> receiver_type =
              intern_receiver_type(static_receiver_record(member_call));
          emit_call(caller, method, member_call->getCallee()->getSourceRange(),
                    DispatchKind::Direct, receiver_type);
        }
        return;
      }
      // A member operator invoked via operator syntax (`a + b`) is a
      // `CXXOperatorCallExpr`, not a `CXXMemberCallExpr`, even when its
      // callee is a member `CXXMethodDecl` -- handled separately here so it
      // still carries a `receiver_type` (fixtures/cxx/operators).
      if (auto *operator_call = llvm::dyn_cast<clang::CXXOperatorCallExpr>(call)) {
        const std::optional<uint32_t> receiver_type =
            intern_receiver_type(static_operator_receiver_record(operator_call));
        emit_call(caller, method, call->getCallee()->getSourceRange(), DispatchKind::Operator,
                  receiver_type);
        return;
      }
    }
    const DispatchKind dispatch = llvm::isa<clang::CXXOperatorCallExpr>(call)
                                      ? DispatchKind::Operator
                                      : DispatchKind::Direct;
    emit_call(caller, callee, call->getCallee()->getSourceRange(), dispatch);
  }

  // Interns `record` (a receiver's static class type) into the batch's
  // type table, using its definition when this TU has one (so a forward
  // declaration and its definition intern as the same type) and linking it
  // to its own `SymbolId` via `ensure_symbol` (task 1: "TypeFact.symbol
  // links to the record's SymbolId when the record decl is an emitted
  // symbol").
  std::optional<uint32_t> intern_receiver_type(const clang::CXXRecordDecl *record) {
    if (record == nullptr) {
      return std::nullopt;
    }
    const clang::CXXRecordDecl *def = record->getDefinition();
    const clang::CXXRecordDecl *for_naming = def != nullptr ? def : record;
    const clang::Decl *canonical = for_naming->getCanonicalDecl();
    const std::string name = qualified_name_of(for_naming, lang_opts_);
    const std::optional<uint32_t> symbol = ensure_symbol(for_naming);
    return builder_.intern_type(canonical, name, symbol);
  }

  // Collects the candidate target set for a virtual call declared against
  // `method` (docs/semantic-model.md section 6, `CxxVirtual` ->
  // `CandidateSet`): `method` itself (unless pure) plus every method that
  // (transitively) overrides it, per `reverse_overrides_`, that is visible
  // in this translation unit (unless pure). `reverse_overrides_` only ever
  // relates a method to overriders in classes derived from its own
  // declaring class, so the transitive closure computed here is exactly
  // the set of methods declared in classes derived (directly or
  // transitively) from `method`'s declaring class -- there is no separate
  // "is this class derived from the receiver's static class" check to
  // make.
  //
  // The completeness of this set is always `CompleteWithinBuildContext`:
  // it is complete with respect to the class hierarchy visible to *this
  // single compilation* (this translation unit plus the headers it
  // includes). Widening it across translation units when the hierarchy is
  // not sealed here (-> `RepositoryLocal`) and degrading it when a
  // contributing TU failed to parse (-> `Partial`, see
  // fixtures/cxx/partial_candidates, whose expected `partial` reflects the
  // *merged* view across `good.cpp` and the unparseable `broken.cpp`) are
  // both judgments that require seeing every build context in the
  // repository at once, which is the normalizer/coordinator's job when
  // merging per-TU extraction results, not this single-TU driver's.
  std::vector<const clang::CXXMethodDecl *>
  collect_virtual_candidates(const clang::CXXMethodDecl *method) const {
    const auto *canonical_method = llvm::cast<clang::CXXMethodDecl>(method->getCanonicalDecl());
    std::vector<const clang::CXXMethodDecl *> result;
    llvm::SmallPtrSet<const clang::CXXMethodDecl *, 8> seen;
    std::vector<const clang::CXXMethodDecl *> stack{canonical_method};
    seen.insert(canonical_method);
    while (!stack.empty()) {
      const clang::CXXMethodDecl *current = stack.back();
      stack.pop_back();
      if (!current->isPureVirtual()) {
        result.push_back(current);
      }
      const auto it = reverse_overrides_.find(current);
      if (it == reverse_overrides_.end()) {
        continue;
      }
      for (const clang::CXXMethodDecl *overrider : it->second) {
        if (seen.insert(overrider).second) {
          stack.push_back(overrider);
        }
      }
    }
    return result;
  }

  // Handles a `CXXMemberCallExpr` whose statically named method (`method`)
  // is virtual. Devirtualizes first -- via the qualified-call syntax check
  // (`Base::run()`) or Clang's own `CXXMethodDecl::getDevirtualizedMethod`
  // (covers `final` methods/classes, prvalue receivers, and local
  // variables of concrete record type) -- and falls back to a
  // `CandidateSet` otherwise.
  void handle_virtual_call(uint32_t caller, clang::CXXMemberCallExpr *member_call,
                           clang::CXXMethodDecl *method) {
    const std::optional<uint32_t> declared_symbol = ensure_symbol(method);
    if (!declared_symbol) {
      return;
    }
    const std::optional<uint32_t> receiver_type =
        intern_receiver_type(static_receiver_record(member_call));
    const clang::SourceRange range = member_call->getCallee()->getSourceRange();

    clang::CXXMethodDecl *devirtualized =
        is_devirtualized(member_call)
            ? method
            : method->getDevirtualizedMethod(member_call->getImplicitObjectArgument(),
                                             /*IsAppleKext=*/false);
    if (devirtualized != nullptr) {
      const std::optional<uint32_t> target = ensure_symbol(devirtualized);
      if (!target) {
        return;
      }
      const std::optional<EmittedCallSite> site =
          emit_call_site(caller, range, DispatchKind::CxxVirtual, Resolution::exact(),
                         declared_symbol, receiver_type);
      if (!site) {
        return;
      }
      builder_.add_call_target(site->call_site, *target, EdgeModality::Must, site->evidence);
      return;
    }

    const std::vector<const clang::CXXMethodDecl *> candidates =
        collect_virtual_candidates(method);
    const std::optional<EmittedCallSite> site = emit_call_site(
        caller, range, DispatchKind::CxxVirtual,
        Resolution::candidate_set(CandidateCompleteness::CompleteWithinBuildContext),
        declared_symbol, receiver_type);
    if (!site) {
      return;
    }
    for (const clang::CXXMethodDecl *candidate : candidates) {
      if (const std::optional<uint32_t> target = ensure_symbol(candidate)) {
        builder_.add_call_target(site->call_site, *target, EdgeModality::May, site->evidence);
      }
    }
  }

  // Handles a call through a pointer-to-member-function (`(w.*fn)()`/
  // `(w->*fn)()`): the candidate set is every non-special, non-static
  // method of the member pointer's class whose type matches its pointee
  // (member-pointer *value* flow is not tracked, so this is necessarily an
  // over-approximation of the true target -- hence
  // `CandidateCompleteness::Unknown` rather than a stronger claim).
  void handle_member_pointer_call(uint32_t caller, clang::CallExpr *call,
                                  const clang::BinaryOperator *ptr_mem) {
    const clang::SourceRange range = call->getCallee()->getSourceRange();
    const auto *member_ptr_type = ptr_mem->getRHS()->getType()->getAs<clang::MemberPointerType>();
    clang::CXXRecordDecl *record =
        member_ptr_type != nullptr ? member_ptr_type->getMostRecentCXXRecordDecl() : nullptr;

    std::vector<clang::CXXMethodDecl *> candidates;
    if (record != nullptr) {
      const clang::QualType pointee = member_ptr_type->getPointeeType();
      for (clang::CXXMethodDecl *candidate : record->methods()) {
        if (candidate->isImplicit() || candidate->isStatic() ||
            llvm::isa<clang::CXXConstructorDecl>(candidate) ||
            llvm::isa<clang::CXXDestructorDecl>(candidate)) {
          continue;
        }
        if (context_.hasSameType(candidate->getType(), pointee)) {
          candidates.push_back(candidate);
        }
      }
    }

    if (candidates.empty()) {
      emit_unresolved_call(caller, range, DispatchKind::CxxMemberPointer,
                           ResolutionFailure::UnknownFunctionPointerTarget);
      return;
    }

    const std::optional<uint32_t> receiver_type = intern_receiver_type(record);
    const std::optional<EmittedCallSite> site = emit_call_site(
        caller, range, DispatchKind::CxxMemberPointer,
        Resolution::candidate_set(CandidateCompleteness::Unknown), std::nullopt, receiver_type);
    if (!site) {
      return;
    }
    for (clang::CXXMethodDecl *candidate : candidates) {
      if (const std::optional<uint32_t> target = ensure_symbol(candidate)) {
        builder_.add_call_target(site->call_site, *target, EdgeModality::May, site->evidence);
      }
    }
  }

  // What a call through a plain function-pointer *value* (as opposed to a
  // pointer-to-member) resolves to, per the local-initialization heuristic:
  // only the callee expression's own declaration and that variable's
  // *sole* initializer are inspected -- no dataflow, no reassignment
  // tracking. `Dlsym` is a distinct outcome (rather than folding into
  // `None`) because it maps to a different, more specific
  // `ResolutionFailure` (docs/semantic-model.md section 3.3).
  struct PointerResolution {
    enum class Kind { None, Function, Dlsym } kind = Kind::None;
    clang::FunctionDecl *function = nullptr; // valid iff kind == Function.
  };

  // A plain function reference stripped of parens/implicit casts and an
  // optional leading `&`: `&f` or `f`. Shared by `resolve_pointer_callee`
  // (a function-pointer VARIABLE's initializer) and the function-pointer
  // FIELD binding collectors below (an initializer/assignment RHS) -- both
  // need exactly the same "does this expression name a function directly"
  // check (plan/codekb.md item 43 Stage FP-1: "do NOT emit for non-function
  // RHS -- only direct function references").
  static clang::FunctionDecl *strip_to_function_ref(clang::Expr *expr) {
    clang::Expr *target_expr = expr->IgnoreParenCasts();
    if (auto *unary = llvm::dyn_cast<clang::UnaryOperator>(target_expr);
        unary != nullptr && unary->getOpcode() == clang::UO_AddrOf) {
      target_expr = unary->getSubExpr()->IgnoreParenCasts();
    }
    if (auto *fn_ref = llvm::dyn_cast<clang::DeclRefExpr>(target_expr)) {
      return llvm::dyn_cast<clang::FunctionDecl>(fn_ref->getDecl());
    }
    return nullptr;
  }

  static PointerResolution resolve_pointer_callee(clang::Expr *callee_expr) {
    auto *decl_ref = llvm::dyn_cast<clang::DeclRefExpr>(callee_expr->IgnoreParenCasts());
    if (decl_ref == nullptr) {
      return {};
    }
    auto *var = llvm::dyn_cast<clang::VarDecl>(decl_ref->getDecl());
    if (var == nullptr) {
      return {};
    }
    clang::Expr *init = var->getInit();
    if (init == nullptr) {
      return {}; // no initializer at all -- covers parameters.
    }
    clang::Expr *init_stripped = init->IgnoreParenCasts();

    // dlsym provenance: the initializer (through any cast, including
    // `reinterpret_cast`) is itself a call to a function literally named
    // "dlsym".
    if (auto *init_call = llvm::dyn_cast<clang::CallExpr>(init_stripped)) {
      if (clang::FunctionDecl *init_callee = init_call->getDirectCallee();
          init_callee != nullptr && init_callee->getName() == "dlsym") {
        return PointerResolution{PointerResolution::Kind::Dlsym, nullptr};
      }
    }

    if (clang::FunctionDecl *function = strip_to_function_ref(init_stripped)) {
      return PointerResolution{PointerResolution::Kind::Function, function};
    }
    return {};
  }

  // The struct/union field a call's callee expression names, when it is a
  // `MemberExpr` on one (plan/codekb.md item 43 Stage FP-1: `o->read(x)`'s
  // declared_target becomes `ops::read`'s own symbol, via the same
  // `ensure_symbol`/`get_symbol_in_group` stub path every other
  // cross-group reference uses). `std::nullopt` for every other
  // unresolved-function-pointer-call shape (a plain variable, an array
  // element, ...), which leaves `declared_target` unset exactly as before
  // this task for those cases.
  std::optional<uint32_t> declared_field_target(clang::Expr *callee_expr) {
    auto *member = llvm::dyn_cast<clang::MemberExpr>(callee_expr->IgnoreParenCasts());
    if (member == nullptr) {
      return std::nullopt;
    }
    auto *field = llvm::dyn_cast<clang::FieldDecl>(member->getMemberDecl());
    if (field == nullptr) {
      return std::nullopt;
    }
    return ensure_symbol(field);
  }

  void handle_function_pointer_call(uint32_t caller, clang::CallExpr *call) {
    const clang::SourceRange range = call->getCallee()->getSourceRange();
    const PointerResolution resolution = resolve_pointer_callee(call->getCallee());
    if (resolution.kind == PointerResolution::Kind::Function) {
      emit_call(caller, resolution.function, range, DispatchKind::FunctionPointer);
      return;
    }
    const ResolutionFailure failure = resolution.kind == PointerResolution::Kind::Dlsym
                                          ? ResolutionFailure::UnsupportedDynamicLoading
                                          : ResolutionFailure::UnknownFunctionPointerTarget;
    emit_unresolved_call(caller, range, DispatchKind::FunctionPointer, failure,
                         declared_field_target(call->getCallee()));
  }

  // Whether `field`'s CANONICAL type is a function pointer (plan/codekb.md
  // item 43 Stage FP-1's binding filter): a `typedef`'d function-pointer
  // field must still count, hence `getCanonicalType()` rather than a direct
  // check on the as-written type.
  static bool is_function_pointer_field(const clang::FieldDecl *field) {
    return field->getType().getCanonicalType()->isFunctionPointerType();
  }

  // Emits one `binds_function_pointer` relation: `field` (a function-
  // pointer-typed struct/union field) -> `function` (the concrete function
  // bound into it), evidenced at `range` (the initializer/assignment
  // expression). A no-op if either endpoint cannot be interned as a symbol.
  void emit_binds_function_pointer(const clang::FieldDecl *field, clang::FunctionDecl *function,
                                   clang::SourceRange range) {
    const std::optional<uint32_t> field_symbol = ensure_symbol(field);
    if (!field_symbol) {
      return;
    }
    const std::optional<uint32_t> function_symbol = ensure_symbol(function);
    if (!function_symbol) {
      return;
    }
    const SpanPair spans = make_span_pair(range);
    const uint64_t evidence = builder_.add_evidence(spans.source_span, spans.expansion_span);
    builder_.add_relation(RelationKind::BindsFunctionPointer, *field_symbol, *function_symbol,
                          evidence);
  }

  // One (field, initializer expression) pair from a SEMANTIC
  // `InitListExpr`, reached either directly from
  // `collect_function_pointer_bindings`'s struct/union zip or its union
  // arm. Recurses into a nested `InitListExpr` (a record-typed field, e.g.
  // the kernel's array-of-ops-tables shape's per-element sub-object) via
  // `collect_function_pointer_bindings` itself; skips an implicit filler
  // (`ImplicitValueInitExpr`, the semantic form's placeholder for a field
  // the source never mentioned); and otherwise emits a
  // `binds_function_pointer` edge only when `field` is itself
  // function-pointer-typed and `init` (after stripping) names a function
  // directly -- never for a null/other-pointer/call-result RHS.
  void bind_function_pointer_field_init(const clang::FieldDecl *field, clang::Expr *init) {
    if (init == nullptr || llvm::isa<clang::ImplicitValueInitExpr>(init)) {
      return;
    }
    if (auto *nested = llvm::dyn_cast<clang::InitListExpr>(init)) {
      collect_function_pointer_bindings(nested);
      return;
    }
    if (!is_function_pointer_field(field)) {
      return;
    }
    if (clang::FunctionDecl *function = strip_to_function_ref(init)) {
      emit_binds_function_pointer(field, function, init->getSourceRange());
    }
  }

  // Walks one SEMANTIC `InitListExpr` for `binds_function_pointer` edges
  // (plan/codekb.md item 43 Stage FP-1). An array type recurses into each
  // element that is itself an `InitListExpr` (the kernel's
  // array-of-ops-tables shape); a union picks its one
  // `getInitializedFieldInUnion()` initializer; a struct (or a plain C
  // union is handled above, so this arm is structs only) zips
  // `RecordDecl::fields()` against `InitListExpr::getInit(i)` by POSITION
  // -- valid only because the SEMANTIC form (unlike the syntactic,
  // as-written form) always reorders and pads its inits to declaration
  // order regardless of whether the source used designated or positional
  // syntax, so this one zip handles both uniformly without needing to
  // inspect any designator itself.
  //
  // Marks every list it visits in `processed_init_lists_` FIRST (returning
  // immediately if already marked): `VisitInitListExpr` always redirects to
  // a list's semantic form before calling here, but Clang's default
  // `RecursiveASTVisitor` traversal separately walks the AS-WRITTEN
  // (syntactic) children too, so a nested record-typed field's own
  // initializer list can be reached BOTH by this function's own recursion
  // (from a semantic parent's `getInit(i)`) AND, independently, by
  // `VisitInitListExpr` firing again for that nested list's own written
  // form and redirecting it to its semantic dual -- this guard is what
  // keeps that case (and the plain, no-separate-form case, which is
  // trivially its own semantic form) to exactly one emission attempt.
  void collect_function_pointer_bindings(clang::InitListExpr *list) {
    if (list == nullptr || !processed_init_lists_.insert(list).second) {
      return;
    }
    const clang::QualType type = list->getType();
    if (type->isArrayType()) {
      for (unsigned i = 0; i < list->getNumInits(); ++i) {
        if (auto *element = llvm::dyn_cast_or_null<clang::InitListExpr>(list->getInit(i))) {
          collect_function_pointer_bindings(element);
        }
      }
      return;
    }
    const clang::RecordDecl *record = type->getAsRecordDecl();
    if (record == nullptr) {
      return;
    }
    if (const clang::RecordDecl *def = record->getDefinition()) {
      record = def;
    }
    if (record->isUnion()) {
      if (clang::FieldDecl *field = list->getInitializedFieldInUnion();
          field != nullptr && list->getNumInits() > 0) {
        bind_function_pointer_field_init(field, list->getInit(0));
      }
      return;
    }
    unsigned index = 0;
    for (const clang::FieldDecl *field : record->fields()) {
      if (index >= list->getNumInits()) {
        break;
      }
      bind_function_pointer_field_init(field, list->getInit(index));
      ++index;
    }
  }

  // `overrides` edges: one per direct overridden method Clang resolved,
  // object = the *canonical* overridden method's symbol. `method` (the
  // subject) is always in-repo here -- this is only ever called from
  // `ensure_symbol`'s own `!external` branch -- so an overridden method
  // that is itself external (a system header, or outside `--repo-root`
  // when set) is a reference site like any other: `ensure_symbol` still
  // interns it, as a declaration-only stub, rather than being skipped.
  void emit_overrides_edges(const clang::CXXMethodDecl *method, uint32_t method_symbol,
                            uint64_t evidence) {
    for (const clang::CXXMethodDecl *overridden : method->overridden_methods()) {
      const clang::Decl *canonical_overridden = overridden->getCanonicalDecl();
      if (const auto *overridden_named = llvm::dyn_cast<clang::NamedDecl>(canonical_overridden)) {
        if (const std::optional<uint32_t> overridden_symbol = ensure_symbol(overridden_named)) {
          builder_.add_relation(RelationKind::Overrides, method_symbol, *overridden_symbol,
                                evidence);
        }
      }
    }
  }

  // `specializes`/`instantiates` edges for a class template specialization:
  // explicit specializations `specializes` the primary template; implicit
  // instantiations `instantiates` it. Explicit instantiation
  // declarations/definitions produce neither -- no fixture needs one, and
  // this driver has no positive claim to make about them.
  void emit_template_relation_for_record(const clang::ClassTemplateSpecializationDecl *spec,
                                         uint32_t record_symbol, uint64_t evidence) {
    clang::ClassTemplateDecl *primary = spec->getSpecializedTemplate();
    if (primary == nullptr) {
      return;
    }
    const std::optional<uint32_t> primary_symbol = ensure_symbol(primary);
    if (!primary_symbol) {
      return;
    }
    switch (spec->getSpecializationKind()) {
    case clang::TSK_ExplicitSpecialization:
      builder_.add_relation(RelationKind::Specializes, record_symbol, *primary_symbol, evidence);
      return;
    case clang::TSK_ImplicitInstantiation:
      builder_.add_relation(RelationKind::Instantiates, record_symbol, *primary_symbol, evidence);
      return;
    case clang::TSK_Undeclared:
    case clang::TSK_ExplicitInstantiationDeclaration:
    case clang::TSK_ExplicitInstantiationDefinition:
      return;
    }
  }

  // `specializes`/`instantiates` edges for a function: a function template
  // specialization (`identity<int>`) relates to its primary template; a
  // member function instantiated as part of instantiating its enclosing
  // class template (`Container<int>::front`) `instantiates` the member
  // function *pattern* it was instantiated from (`Container::front`, via
  // `getInstantiatedFromMemberFunction()`).
  void emit_template_relation_for_function(const clang::FunctionDecl *function,
                                           uint32_t function_symbol, uint64_t evidence) {
    if (clang::FunctionTemplateDecl *primary = function->getPrimaryTemplate()) {
      const std::optional<uint32_t> primary_symbol = ensure_symbol(primary);
      if (!primary_symbol) {
        return;
      }
      switch (function->getTemplateSpecializationKind()) {
      case clang::TSK_ExplicitSpecialization:
        builder_.add_relation(RelationKind::Specializes, function_symbol, *primary_symbol,
                              evidence);
        return;
      case clang::TSK_ImplicitInstantiation:
        builder_.add_relation(RelationKind::Instantiates, function_symbol, *primary_symbol,
                              evidence);
        return;
      case clang::TSK_Undeclared:
      case clang::TSK_ExplicitInstantiationDeclaration:
      case clang::TSK_ExplicitInstantiationDefinition:
        return;
      }
      return;
    }
    clang::FunctionDecl *pattern = function->getInstantiatedFromMemberFunction();
    if (pattern != nullptr &&
        function->getTemplateSpecializationKind() == clang::TSK_ImplicitInstantiation) {
      if (const std::optional<uint32_t> pattern_symbol = ensure_symbol(pattern)) {
        builder_.add_relation(RelationKind::Instantiates, function_symbol, *pattern_symbol,
                              evidence);
      }
    }
  }

  // The single interning entry point behind every symbol this driver
  // emits, whether reached by declaration-order AST traversal
  // (`VisitNamedDecl`) or by resolving a call/reference/receiver-type/
  // template-relation target ahead of (or instead of) that decl's own
  // traversal -- notably every class/function template instantiation or
  // specialization this driver ever names is reached exactly this way,
  // since `shouldVisitTemplateInstantiations() == false` means ordinary
  // traversal never visits one. Idempotent per canonical decl: this
  // method, not the AST visitation order, is what decides identity.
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

    // External symbols (`FactBuilder::is_external`: a system header always,
    // or -- when `--repo-root` is set -- anything outside it too) still get
    // a declaration-only stub when reached as a call target/declared
    // target/override or inherits endpoint/receiver or type reference: no
    // definition span, no `contains`/`overrides`/`specializes`/
    // `instantiates` edge, but a full stable key/fingerprint (computed
    // exactly as for a full symbol, see `qualified`/`fingerprint` above) so
    // the stub is a stable identity that unifies byte-identically with the
    // same declaration's stub from another translation unit, or with its
    // one authoritative full symbol from whichever build context does have
    // it under its own `--repo-root`.
    const bool external = builder_.is_external(source_manager_, decl->getLocation());

    const std::string qualified = qualified_name_of(decl, lang_opts_);
    std::string display = decl->getNameAsString();
    // For functions, methods, constructors, and operators, `display_name`
    // carries the parameter list as Clang prints it (Part A: "driver
    // signature display"), so overloads sharing one parameter-free
    // `qualified_name` still have a display name a caller can use to
    // reconstruct a signature-qualified path. Destructors are deliberately
    // excluded: a destructor never takes parameters, so there is nothing to
    // disambiguate.
    if (*kind == SymbolKind::Function || *kind == SymbolKind::Method ||
        *kind == SymbolKind::Constructor || *kind == SymbolKind::Operator) {
      if (const clang::FunctionDecl *function = function_decl_for_signature(decl)) {
        display += signature_suffix_of(function, lang_opts_);
      }
    }
    const std::string fingerprint = usr_fingerprint(canonical);

    const uint32_t id = builder_.reserve_symbol_id(canonical);

    const std::optional<clang::SourceRange> definition_range =
        external ? std::nullopt : definition_range_of(canonical);
    std::optional<SourceSpan> definition_span;
    SpanPair evidence_spans;
    if (definition_range) {
      definition_span = builder_.make_span(source_manager_, lang_opts_, *definition_range);
      evidence_spans = make_span_pair(*definition_range);
    } else {
      evidence_spans =
          make_span_pair(clang::SourceRange(decl->getLocation(), decl->getLocation()));
    }
    const uint64_t evidence_id =
        builder_.add_evidence(evidence_spans.source_span, evidence_spans.expansion_span);

    const Visibility visibility = external ? Visibility::Public : visibility_of(decl);

    StableSymbolKey key{builder_.schema_version(), qualified, *kind, fingerprint};
    builder_.push_symbol(SymbolFact{id, key, builder_.language(), *kind, display, qualified,
                                     definition_span, builder_.build_context(), visibility,
                                     evidence_id});

    if (!external) {
      const clang::DeclContext *parent_context = decl->getDeclContext();
      if (parent_context != nullptr && is_container_kind(parent_context)) {
        if (const auto *parent = llvm::dyn_cast<clang::NamedDecl>(parent_context)) {
          if (const std::optional<uint32_t> parent_id = ensure_symbol(parent)) {
            builder_.add_relation(RelationKind::Contains, *parent_id, id, evidence_id);
          }
        }
      }

      if (const auto *method = llvm::dyn_cast<clang::CXXMethodDecl>(decl)) {
        emit_overrides_edges(method, id, evidence_id);
      }
      if (const auto *spec = llvm::dyn_cast<clang::ClassTemplateSpecializationDecl>(decl)) {
        emit_template_relation_for_record(spec, id, evidence_id);
      }
      if (const auto *function = llvm::dyn_cast<clang::FunctionDecl>(decl)) {
        emit_template_relation_for_function(function, id, evidence_id);
      }
    }

    return id;
  }

  FactBuilder &builder_;
  clang::ASTContext &context_;
  clang::SourceManager &source_manager_;
  const clang::LangOptions &lang_opts_;
  const ReverseOverrideIndex &reverse_overrides_;
  std::vector<std::optional<uint32_t>> function_stack_;
  std::vector<TypeRefContext> type_context_stack_;
  llvm::DenseMap<clang::FileID, bool> external_file_cache_;
  // Every semantic `InitListExpr` already walked by
  // `collect_function_pointer_bindings` (plan/codekb.md item 43 Stage
  // FP-1), so a list reached both by that manual recursion and by
  // `VisitInitListExpr`'s own default traversal is only ever processed
  // once; see `collect_function_pointer_bindings`'s doc comment.
  llvm::SmallPtrSet<const clang::InitListExpr *, 16> processed_init_lists_;
};

// Records `#include` directives as `File`-kind symbols plus `includes`
// relations, and preprocessor macro *definitions* as `Macro`-kind symbols.
// Both are preprocessor concepts the AST does not represent, so this is a
// `PPCallbacks`, not part of `SemanticVisitor`.
class PreprocessorRecorder : public clang::PPCallbacks {
public:
  PreprocessorRecorder(FactBuilder &builder, clang::SourceManager &source_manager,
                       const clang::LangOptions &lang_opts)
      : builder_(builder), source_manager_(source_manager), lang_opts_(lang_opts) {}

  // Only records *that* an inclusion happened: resolving it to a `FileID`
  // is deferred to `EndOfMainFile` (below), because the included file has
  // not necessarily been entered into the `SourceManager` yet at this point
  // -- `InclusionDirective` fires before the preprocessor decides whether
  // to actually enter the file (e.g. it may be skipped by an include guard
  // on a later inclusion, and on this, its *first*, inclusion the entry is
  // only created afterward). Eagerly creating a `FileID` here
  // (`SourceManager::getOrCreateFileID`) was tried and produces a second,
  // unused `FileID` for the same physical file distinct from the one the
  // header's own declarations actually end up spanned against,
  // double-counting the file in the file table.
  void InclusionDirective(clang::SourceLocation hash_loc, const clang::Token & /*include_tok*/,
                           llvm::StringRef /*file_name*/, bool /*is_angled*/,
                           clang::CharSourceRange /*filename_range*/,
                           clang::OptionalFileEntryRef file, llvm::StringRef /*search_path*/,
                           llvm::StringRef /*relative_path*/, const clang::Module * /*imported*/,
                           clang::SrcMgr::CharacteristicKind file_type) override {
    if (file_type != clang::SrcMgr::C_User) {
      return; // the included file is a system header: skip.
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

  // Emits one `Macro`-kind symbol per macro name defined in non-system
  // code, the first time it is defined in this session (a redefinition of
  // the same name is not reported a second time). Object-like and
  // function-like macros are not distinguished (no fixture needs it):
  // `CALL_ADD` (fixtures/cxx/macros) only asserts `kind = "macro"`.
  void MacroDefined(const clang::Token &name_token,
                    const clang::MacroDirective *directive) override {
    if (directive == nullptr) {
      return;
    }
    const clang::SourceLocation loc = name_token.getLocation();
    if (loc.isInvalid() || source_manager_.isInSystemHeader(loc)) {
      return;
    }
    // Excludes compiler-injected predefined macros (e.g.
    // `__GCC_HAVE_DWARF2_CFI_ASM`), whose location is a scratch `<built-in>`
    // buffer with no backing file on disk -- never in a system header, so
    // not caught by the check above, but not user code either.
    if (!source_manager_.getFileEntryRefForID(source_manager_.getFileID(loc))) {
      return;
    }
    const clang::IdentifierInfo *identifier = name_token.getIdentifierInfo();
    if (identifier == nullptr) {
      return;
    }
    const std::string name = identifier->getName().str();
    if (!recorded_macros_.insert(name).second) {
      return;
    }
    const std::optional<SourceSpan> definition_span =
        builder_.make_span(source_manager_, lang_opts_, clang::SourceRange(loc, loc));
    builder_.intern_macro_symbol(name, definition_span);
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
  std::unordered_set<std::string> recorded_macros_;
};

class SemanticASTConsumer : public clang::ASTConsumer {
public:
  explicit SemanticASTConsumer(FactBuilder &builder) : builder_(builder) {}

  void HandleTranslationUnit(clang::ASTContext &context) override {
    // Overrides may be declared later in the file than a virtual call that
    // needs to see them, so the reverse-override index is built in a
    // dedicated pre-pass, ahead of (and independent of) `SemanticVisitor`'s
    // own single traversal.
    OverrideIndexBuilder override_index_builder;
    override_index_builder.TraverseDecl(context.getTranslationUnitDecl());

    SemanticVisitor visitor(builder_, context, override_index_builder.index());
    visitor.TraverseDecl(context.getTranslationUnitDecl());
  }

private:
  FactBuilder &builder_;
};

class SemanticFrontendAction : public clang::ASTFrontendAction {
public:
  explicit SemanticFrontendAction(FactBuilder &builder) : builder_(builder) {}

  bool BeginSourceFileAction(clang::CompilerInstance &compiler) override {
    // Set before anything else in this method: every `SymbolFact` this
    // session pushes (from here on, whether via the AST visitor or the
    // preprocessor callback registered right below) is tagged with this
    // translation unit's language (see `language_of`'s and
    // `FactBuilder::set_language`'s doc comments).
    builder_.set_language(language_of(compiler.getLangOpts()));
    // Records this session's main file id (per-header-dedup plan Stage 2,
    // `grouping.hpp`'s `group_facts`): a driver invocation is always exactly
    // one translation unit (see `main.cpp::run`), so one call here, before
    // any traversal or preprocessor callback runs, covers the whole
    // session. `getMainFileID()` is already valid at this point --
    // `BeginSourceFileAction` runs after `CompilerInstance` initializes the
    // source manager with the main file entered.
    clang::SourceManager &source_manager = compiler.getSourceManager();
    builder_.set_main_file_id(builder_.intern_file(source_manager, source_manager.getMainFileID()));
    clang::Preprocessor &preprocessor = compiler.getPreprocessor();
    preprocessor.addPPCallbacks(std::make_unique<PreprocessorRecorder>(
        builder_, compiler.getSourceManager(), compiler.getLangOpts()));
    return true;
  }

  std::unique_ptr<clang::ASTConsumer>
  CreateASTConsumer(clang::CompilerInstance & /*compiler*/, llvm::StringRef /*file*/) override {
    return std::make_unique<SemanticASTConsumer>(builder_);
  }

private:
  FactBuilder &builder_;
};

} // namespace

SemanticActionFactory::SemanticActionFactory(FactBuilder &builder) : builder_(builder) {}

std::unique_ptr<clang::FrontendAction> SemanticActionFactory::create() {
  return std::make_unique<SemanticFrontendAction>(builder_);
}

} // namespace codekb
