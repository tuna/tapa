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
  VisitStatements(chain, [&](const auto* node, const auto* parent) {
    if (const auto* call = TapaInvoke(node)) {
      const auto* arg =
          call->getNumArgs() ? call->getArg(0)->IgnoreParenImpCasts() : nullptr;
      const auto* ref = llvm::dyn_cast_or_null<clang::DeclRefExpr>(arg);
      calls.push_back(
          {call, ref ? llvm::dyn_cast<clang::FunctionDecl>(ref->getDecl())
                     : nullptr});
      subtree = node;
    }
    // Postorder visits a parent after all its children. Carry the latest
    // invoke up to its ancestors, even through casts and comma expressions.
    // A conditional in an argument alone does not guard the call.
    if (!parent || node != subtree || branch.isValid()) return;
    subtree = parent;
    if (const auto* cond =
            llvm::dyn_cast<clang::AbstractConditionalOperator>(parent);
        cond && (node == cond->getTrueExpr() || node == cond->getFalseExpr()))
      branch = cond->getQuestionLoc();
    if (const auto* op = llvm::dyn_cast<clang::BinaryOperator>(parent);
        op && op->isLogicalOp() && node == op->getRHS())
      branch = op->getOperatorLoc();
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
