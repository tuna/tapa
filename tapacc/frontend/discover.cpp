#include "discover.h"

#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/CFG.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/DepthFirstIterator.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SetVector.h"

#include "classify.h"

namespace tapa::cc {

bool CanReturn(const clang::FunctionDecl* func, ReturnCache& cache) {
  const clang::FunctionDecl* def = nullptr;
  if (func == nullptr || !func->hasBody(def)) return false;
  // Start optimistically, including on recursive calls. A function loses
  // its last path to the exit at most once. Revisit only the callers that
  // relied on that path, even when they share mutually recursive helpers.
  using Decl = const clang::FunctionDecl*;
  llvm::SmallVector<Decl, 8> work;
  llvm::SmallSetVector<Decl, 8> revisit;
  llvm::SmallDenseMap<Decl, llvm::SmallSetVector<Decl, 2>> callers;
  const auto discover = [&](Decl body) {
    auto [it, fresh] = cache.try_emplace(body, true);
    if (fresh) work.push_back(body);
    return it->second.value_or(true);
  };
  discover(def);
  // Visit fresh bodies first. Several non-returning callees can then
  // invalidate the same caller together.
  while (!work.empty() || !revisit.empty()) {
    const auto body =
        work.empty() ? revisit.pop_back_val() : work.pop_back_val();
    auto& result = cache.at(body);
    if (!result.value_or(false)) continue;
    const auto cfg =
        clang::CFG::buildCFG(body, body->getBody(), &body->getASTContext(),
                             clang::CFG::BuildOptions());
    if (!cfg) {
      result.reset();  // No analysis. A caller must still assume a return.
      continue;
    }
    const auto stops = [&](const clang::CFGElement& element) {
      const auto stmt = element.getAs<clang::CFGStmt>();
      const auto* call =
          stmt ? llvm::dyn_cast<clang::CallExpr>(stmt->getStmt()) : nullptr;
      const auto* callee = call ? call->getDirectCallee() : nullptr;
      Decl child = nullptr;
      if (!callee || !callee->hasBody(child)) return false;
      if (!discover(child)) return true;
      callers[child].insert(body);
      return false;
    };

    // Clang's graph traits follow only reachable successors.
    auto block = llvm::df_begin(cfg.get());
    while (block.getPathLength()) {
      if (block->hasNoReturnElement() || llvm::any_of(**block, stops))
        block.skipChildren();
      else
        ++block;
    }
    if (!block.nodeVisited(&cfg->getExit())) {
      result = false;
      revisit.insert_range(callers[body]);
    }
  }
  return cache.at(def).value_or(false);
}

const clang::CXXMemberCallExpr* TapaInvoke(const clang::Stmt* stmt) {
  const auto* call = llvm::dyn_cast<clang::CXXMemberCallExpr>(stmt);
  const auto* method = call ? call->getMethodDecl() : nullptr;
  if (!method || !method->getIdentifier() || method->getName() != "invoke" ||
      ClassifyTapaType(call->getObjectType()) != TapaKind::kTask)
    return nullptr;
  return call;
}

// Check only the operand containing the invoke. For example, typeid can
// evaluate a polymorphic glvalue, and sizeof can evaluate a variable bound.
static bool Unevaluated(const clang::Stmt* parent, const clang::Stmt* child,
                        const clang::ASTContext& ctx) {
  if (const auto* trait =
          llvm::dyn_cast<clang::UnaryExprOrTypeTraitExpr>(parent))
    return !trait->getTypeOfArgument()->isVariablyModifiedType();
  if (const auto* type = llvm::dyn_cast<clang::CXXTypeidExpr>(parent))
    return !type->isPotentiallyEvaluated() &&
           (type->isTypeOperand() ||
            !type->getExprOperand()->isTypeDependent());
  if (const auto* call = llvm::dyn_cast<clang::CallExpr>(parent))
    return call->isUnevaluatedBuiltinCall(ctx);
  if (const auto* choice = llvm::dyn_cast<clang::ChooseExpr>(parent))
    return !choice->isConditionDependent() &&
           choice->getChosenSubExpr() != child;
  if (const auto* choice = llvm::dyn_cast<clang::GenericSelectionExpr>(parent))
    return !choice->isResultDependent() && choice->getResultExpr() != child;
  if (const auto* stmt = llvm::dyn_cast<clang::IfStmt>(parent)) {
    if (const auto taken = stmt->getNondiscardedCase(ctx))
      return (child == stmt->getThen() || child == stmt->getElse()) &&
             child != *taken;
  }
  return llvm::isa<clang::CXXNoexceptExpr, clang::CXXUuidofExpr,
                   clang::ExpressionTraitExpr>(parent);
}

bool SourceFunction::Bind(const clang::FunctionDecl* func) {
  const bool definition = func->isThisDeclarationADefinition();
  if (decl && (!definition || decl->isThisDeclarationADefinition()))
    return false;
  decl = func;
  if (!definition) return false;
  const auto* body = func->getBody();
  if (!body) return true;
  for (const auto* child : body->children()) {
    const auto* expr = llvm::dyn_cast_or_null<clang::Expr>(child);
    if (expr && ClassifyTapaType(expr->getType()) == TapaKind::kTask) {
      chain = expr;
      break;
    }
  }

  const clang::Stmt* subtree = nullptr;
  const clang::Stmt* deferred = nullptr;
  VisitStatements(chain, [&](const auto* node, const auto* parent) {
    if (const auto* call = TapaInvoke(node)) {
      const auto* arg =
          call->getNumArgs() ? call->getArg(0)->IgnoreParenImpCasts() : nullptr;
      const auto* ref = llvm::dyn_cast_or_null<clang::DeclRefExpr>(arg);
      calls.push_back(
          {call, ref ? llvm::dyn_cast<clang::FunctionDecl>(ref->getDecl())
                     : nullptr});
      subtree = node;
      deferred = nullptr;
    }
    // Postorder visits a parent after all its children. Carry the latest
    // invoke up to its ancestors, even through casts and comma expressions.
    // A conditional in an argument alone does not guard the call.
    if (!parent || node != subtree || invalid_chain.isValid()) return;
    subtree = parent;
    if (const auto* cond =
            llvm::dyn_cast<clang::AbstractConditionalOperator>(parent);
        cond && (node == cond->getTrueExpr() || node == cond->getFalseExpr()))
      invalid_chain = cond->getQuestionLoc();
    const auto* op = llvm::dyn_cast<clang::BinaryOperator>(parent);
    if (op && op->isLogicalOp() && node == op->getRHS())
      invalid_chain = op->getOperatorLoc();

    if (Unevaluated(parent, node, func->getASTContext())) {
      hidden = true;
      invalid_chain = parent->getBeginLoc();
      return;
    }

    // Capture initializers execute immediately. A lambda body runs only
    // on a call, so follow the value of the closure until it is discarded
    // or used. The final expression of a GNU statement expression escapes
    // its compound statement and can still be called.
    if (const auto* lambda = llvm::dyn_cast<clang::LambdaExpr>(parent);
        lambda && node == lambda->getBody() && node != deferred) {
      deferred = lambda;
      return;
    }
    if (!deferred) return;
    const auto* expr = llvm::dyn_cast<clang::Expr>(node);
    if ((expr ? expr->IgnoreUnlessSpelledInSource() : node) != deferred) return;
    if (llvm::isa<clang::CompoundStmt>(node))
      hidden = !llvm::isa<clang::StmtExpr>(parent);
    else if (const auto* block = llvm::dyn_cast<clang::CompoundStmt>(parent))
      hidden = node != block->body_back();
    else if (op && op->getOpcode() == clang::BO_Comma)
      hidden = node == op->getLHS();
    else if (const auto* cast = llvm::dyn_cast<clang::CastExpr>(parent);
             cast && cast->getCastKind() == clang::CK_ToVoid)
      hidden = true;
    else if (!llvm::isa<clang::LambdaExpr>(parent))
      return;
    if (hidden) invalid_chain = deferred->getBeginLoc();
    deferred = parent;
  });
  return true;
}

const clang::Stmt* LoopBody(const clang::Stmt* stmt) {
  if (const auto* s = llvm::dyn_cast<clang::DoStmt>(stmt)) return s->getBody();
  if (const auto* s = llvm::dyn_cast<clang::ForStmt>(stmt)) return s->getBody();
  if (const auto* s = llvm::dyn_cast<clang::WhileStmt>(stmt)) {
    return s->getBody();
  }
  if (const auto* s = llvm::dyn_cast<clang::CXXForRangeStmt>(stmt)) {
    return s->getBody();
  }
  return nullptr;
}

}  // namespace tapa::cc
