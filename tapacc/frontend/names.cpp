#include "names.h"

#include <algorithm>

#include "llvm/Support/raw_ostream.h"

#include "codegen/conventions.h"

namespace tapa::cc {

std::unique_ptr<clang::MangleContext> CreateMangleContext(
    clang::ASTContext& ctx) {
  return std::unique_ptr<clang::MangleContext>(
      clang::ItaniumMangleContext::create(ctx, ctx.getDiagnostics()));
}

std::string MangledTaskName(clang::MangleContext& mangler,
                            const clang::FunctionDecl* func) {
  std::string name;
  llvm::raw_string_ostream os(name);
  os.write(kMangledPrefix.data(), kMangledPrefix.size());
  mangler.mangleName(func, os);
  os.flush();
  return name;
}

std::string ReadableTaskName(const clang::ASTContext& ctx,
                             const clang::FunctionDecl* func) {
  std::string name;
  llvm::raw_string_ostream os(name);
  func->getNameForDiagnostic(os, ctx.getPrintingPolicy(), /*Qualified=*/true);
  os.flush();
  return name;
}

std::string TaskPortName(const clang::ParmVarDecl* param) {
  std::string name = param->getNameAsString();
  const auto* task =
      llvm::dyn_cast<clang::FunctionDecl>(param->getDeclContext());
  if (name.empty() || !task || !task->isFunctionTemplateSpecialization())
    return name;

  const auto taken = [&](llvm::StringRef candidate) {
    return std::any_of(task->param_begin(), task->param_end(),
                       [&](const auto* other) {
                         return other != param && other->getName() == candidate;
                       });
  };
  if (!taken(name)) return name;
  // Positions distinguish expansions even with multiple packs. An ordinary
  // parameter can already own the indexed spelling, so reserve it first.
  name += "_" + std::to_string(param->getFunctionScopeIndex());
  while (taken(name)) name = "tapa_" + name;
  return name;
}

std::string TaskName(clang::MangleContext& mangler,
                     const clang::FunctionDecl* func) {
  if (func->isFunctionTemplateSpecialization()) {
    return MangledTaskName(mangler, func);
  }
  return func->getNameAsString();
}

}  // namespace tapa::cc
