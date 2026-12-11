#include "build_program.h"

#include <utility>

#include "clang/AST/RecursiveASTVisitor.h"
#include "clang/Basic/SourceManager.h"

namespace tapa::cc {

bool IsExternalFreeFunction(const clang::FunctionDecl* func) {
  // isGlobal() also holds for static member functions.
  return func->isGlobal() && !llvm::isa<clang::CXXMethodDecl>(func);
}

std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files) {
  class Collector : public clang::RecursiveASTVisitor<Collector> {
   public:
    Collector(const clang::SourceManager& sm,
              const std::set<clang::FileID>& files)
        : sm_(sm), files_(files) {}

    bool VisitFunctionDecl(clang::FunctionDecl* func) {
      const auto loc = func->getLocation();
      if (loc.isValid() && !func->isImplicit() && !func->isDefaulted() &&
          !func->isDeleted() &&
          files_.count(sm_.getFileID(sm_.getExpansionLoc(loc)))) {
        decls.push_back(func);
      }
      return true;
    }

    std::vector<const clang::FunctionDecl*> decls;

   private:
    const clang::SourceManager& sm_;
    const std::set<clang::FileID>& files_;
  } collector(ctx.getSourceManager(), files);
  collector.TraverseDecl(ctx.getTranslationUnitDecl());
  return std::move(collector.decls);
}

}  // namespace tapa::cc
