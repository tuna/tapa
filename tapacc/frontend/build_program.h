#ifndef TAPA_FRONTEND_BUILD_PROGRAM_H_
#define TAPA_FRONTEND_BUILD_PROGRAM_H_

#include <set>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"

namespace clang {
class CallExpr;
}

namespace tapa::cc {

using CallCheck = void (*)(const clang::CallExpr&);

// Only a free function with external linkage can be a task.
bool IsExternalFreeFunction(const clang::FunctionDecl* func);

// All written declarations and definitions in mirrored files, in source order.
// Explicit instantiations can supply a helper body for a different TU.
// Keep those separate from declarations with their own source spelling.
// The optional check sees calls across the entire translation unit.
std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files,
    std::vector<const clang::FunctionDecl*>* instantiated = nullptr,
    CallCheck check = nullptr);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_BUILD_PROGRAM_H_
