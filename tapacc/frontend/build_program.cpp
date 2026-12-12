#include "build_program.h"

#include <utility>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Expr.h"
#include "clang/AST/RecursiveASTVisitor.h"
#include "clang/Basic/SourceManager.h"

namespace tapa::cc {

bool IsExternalFreeFunction(const clang::FunctionDecl* func) {
  // isGlobal() also holds for static member functions.
  return func->isGlobal() && !llvm::isa<clang::CXXMethodDecl>(func);
}

std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files,
    std::vector<const clang::FunctionDecl*>* instantiated, CallCheck check) {
  class Collector : public clang::RecursiveASTVisitor<Collector> {
   public:
    Collector(const clang::SourceManager& sm,
              const std::set<clang::FileID>& files,
              std::vector<const clang::FunctionDecl*>* instantiated,
              CallCheck check)
        : sm_(sm), files_(files), instantiated_(instantiated), check_(check) {}

    bool VisitCallExpr(clang::CallExpr* call) {
      if (check_) check_(*call);
      return true;
    }

    bool VisitFunctionDecl(clang::FunctionDecl* func) {
      if (!func->isImplicit() && !func->isDefaulted() && !func->isDeleted() &&
          InSource(func))
        decls.push_back(func);
      return true;
    }

    bool VisitExplicitInstantiationDecl(
        clang::ExplicitInstantiationDecl* decl) {
      if (!instantiated_ || decl->isExternTemplate() || !InSource(decl))
        return true;
      const auto* spec = decl->getSpecialization();
      if (const auto* func = llvm::dyn_cast<clang::FunctionDecl>(spec)) {
        instantiated_->push_back(func);
      } else if (const auto* record =
                     llvm::dyn_cast<clang::CXXRecordDecl>(spec)) {
        for (const auto* method : record->methods())
          instantiated_->push_back(method);
      }
      return true;
    }

    std::vector<const clang::FunctionDecl*> decls;

   private:
    bool InSource(const clang::Decl* decl) const {
      const auto loc = decl->getLocation();
      return loc.isValid() &&
             files_.count(sm_.getFileID(sm_.getExpansionLoc(loc)));
    }

    const clang::SourceManager& sm_;
    const std::set<clang::FileID>& files_;
    std::vector<const clang::FunctionDecl*>* instantiated_;
    CallCheck check_;
  } collector(ctx.getSourceManager(), files, instantiated, check);
  collector.TraverseDecl(ctx.getTranslationUnitDecl());
  return std::move(collector.decls);
}

}  // namespace tapa::cc
