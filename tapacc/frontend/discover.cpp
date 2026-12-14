#include "discover.h"

#include <memory>
#include <optional>
#include <set>

#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/CFG.h"

#include "classify.h"

namespace tapa::cc {

bool CanReturn(const clang::FunctionDecl* func, ReturnCache& cache) {
  const clang::FunctionDecl* def = nullptr;
  if (func == nullptr || !func->hasBody(def)) return false;
  struct Search {
    std::optional<bool>& result;
    std::unique_ptr<clang::CFG> cfg;
    std::vector<const clang::CFGBlock*> work{&cfg->getEntry()};
    std::set<const clang::CFGBlock*> seen{};
    const clang::CFGBlock* block = nullptr;
    size_t next = 0;
  };
  std::vector<Search> stack;
  std::vector<ReturnCache::iterator> added;
  bool recursive = false;
  // Suspend at a fresh call until its body is known. An unfinished entry
  // means recursion or a missing CFG, neither of which proves non-return.
  const auto visit =
      [&](const clang::FunctionDecl* body) -> std::optional<bool> {
    auto [it, fresh] = cache.try_emplace(body);
    if (!fresh) {
      recursive |= !it->second;
      return it->second.value_or(true);
    }
    added.push_back(it);
    auto cfg =
        clang::CFG::buildCFG(body, body->getBody(), &body->getASTContext(),
                             clang::CFG::BuildOptions());
    if (!cfg) return true;
    stack.push_back({it->second, std::move(cfg)});
    return std::nullopt;
  };
  visit(def);
  while (!stack.empty()) {
    auto& s = stack.back();
    if (!s.block) {
      if (s.work.empty() || s.work.back() == &s.cfg->getExit()) {
        s.result = !s.work.empty();
        stack.pop_back();
        continue;
      }
      const auto* block = s.work.back();
      s.work.pop_back();
      if (block->hasNoReturnElement() || !s.seen.insert(block).second) continue;
      s.block = block;
      s.next = 0;
    }
    if (s.next == s.block->size()) {
      for (const clang::CFGBlock* next : s.block->succs())
        if (next) s.work.push_back(next);
      s.block = nullptr;
      continue;
    }
    const auto stmt = (*s.block)[s.next].getAs<clang::CFGStmt>();
    const auto* call =
        stmt ? llvm::dyn_cast<clang::CallExpr>(stmt->getStmt()) : nullptr;
    const auto* callee = call ? call->getDirectCallee() : nullptr;
    const clang::FunctionDecl* child = nullptr;
    if (callee && callee->hasBody(child)) {
      const auto returns = visit(child);
      if (!returns) continue;
      if (!*returns) s.block = nullptr;
    }
    ++s.next;
  }
  const bool result = cache.at(def).value_or(false);
  // A recursive call was provisionally counted as returning. Do not reuse
  // conclusions based on that assumption when starting at another root.
  if (recursive)
    for (auto it : added) cache.erase(it);
  return result;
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
