#ifndef TAPA_FRONTEND_BUILD_PROGRAM_H_
#define TAPA_FRONTEND_BUILD_PROGRAM_H_

#include <set>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"

namespace tapa::cc {

struct Program;

// Only a free function with external linkage can be a task.
bool IsExternalFreeFunction(const clang::FunctionDecl* func);

// All written declarations and definitions in the mirrored files, in source
// order. In the rewrite pass, also collect the functions to edit in `view`.
// Implicit template instantiations are discovered through their invokes.
std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files,
    Program* view = nullptr);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_BUILD_PROGRAM_H_
