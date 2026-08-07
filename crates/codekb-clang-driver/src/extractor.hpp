#pragma once

// The AST-walking half of fact extraction: an `ASTFrontendAction` +
// `RecursiveASTVisitor` pipeline that populates a `codekb::FactBuilder`
// (facts.hpp) from one translation unit, plus a `PPCallbacks` that records
// `#include` directives and macro definitions. `main.cpp` owns the
// `FactBuilder` for the whole driver invocation and hands a
// `SemanticActionFactory` to `ClangTool::run`, so the same accumulator
// backs every frontend action `ClangTool` creates (in practice exactly one,
// since this driver is invoked for a single main file).

#include <memory>

#include <clang/Frontend/FrontendAction.h>
#include <clang/Tooling/Tooling.h>

#include "facts.hpp"

namespace codekb {

// Builds one `SemanticFrontendAction` per `create()` call (as
// `clang::tooling::FrontendActionFactory` requires), all sharing the same
// `builder` by reference.
class SemanticActionFactory : public clang::tooling::FrontendActionFactory {
public:
  explicit SemanticActionFactory(FactBuilder &builder);

  std::unique_ptr<clang::FrontendAction> create() override;

private:
  FactBuilder &builder_;
};

} // namespace codekb
