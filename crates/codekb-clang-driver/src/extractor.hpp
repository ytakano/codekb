#pragma once

// The AST-walking half of fact extraction: an `ASTFrontendAction` +
// `RecursiveASTVisitor` pipeline that populates a `codekb::FactBuilder`
// (facts.hpp) from one translation unit, plus a `PPCallbacks` that records
// `#include` directives. `main.cpp` owns the `FactBuilder`/
// `ExtractionStats` for the whole driver invocation and hands a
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
// `builder`/`stats` by reference.
class SemanticActionFactory : public clang::tooling::FrontendActionFactory {
public:
  SemanticActionFactory(FactBuilder &builder, ExtractionStats &stats);

  std::unique_ptr<clang::FrontendAction> create() override;

private:
  FactBuilder &builder_;
  ExtractionStats &stats_;
};

} // namespace codekb
