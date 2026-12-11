#include "build_program.h"

#include <utility>

#include "clang/AST/RecursiveASTVisitor.h"
#include "clang/Basic/SourceManager.h"

#include "program.h"

namespace tapa::cc {

bool IsExternalFreeFunction(const clang::FunctionDecl* func) {
  // isGlobal() also holds for static member functions.
  return func->isGlobal() && !llvm::isa<clang::CXXMethodDecl>(func);
}

std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files,
    Program* view) {
  class Collector : public clang::RecursiveASTVisitor<Collector> {
   public:
    Collector(const clang::SourceManager& sm,
              const std::set<clang::FileID>& files, Program* view)
        : sm_(sm), files_(files), view_(view) {}

    bool VisitFunctionDecl(clang::FunctionDecl* func) {
      const auto loc = func->getLocation();
      if (loc.isInvalid() ||
          !files_.count(sm_.getFileID(sm_.getExpansionLoc(loc)))) {
        return true;
      }
      const bool written =
          !func->isImplicit() && !func->isDefaulted() && !func->isDeleted();
      if (written) decls.push_back(func);
      if (view_ == nullptr) return true;
      // A global's forward declarations also need the signature rewrite.
      // Local helpers get only their definition rewritten, and stay separate
      // so a method with the same name as a task never matches it.
      if (IsExternalFreeFunction(func)) {
        if (func->hasBody()) view_->file_funcs.push_back(func);
      } else if (written && func->isThisDeclarationADefinition()) {
        view_->local_funcs.push_back(func);
      }
      return true;
    }

    std::vector<const clang::FunctionDecl*> decls;

   private:
    const clang::SourceManager& sm_;
    const std::set<clang::FileID>& files_;
    Program* view_;
  } collector(ctx.getSourceManager(), files, view);
  collector.TraverseDecl(ctx.getTranslationUnitDecl());
  return std::move(collector.decls);
}

}  // namespace tapa::cc
