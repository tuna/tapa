#include "discover.h"

#include <list>

#include "clang/AST/ASTLambda.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/Analyses/Dominators.h"
#include "clang/Analysis/CFG.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/DepthFirstIterator.h"
#include "llvm/ADT/MapVector.h"
#include "llvm/ADT/SCCIterator.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SetVector.h"
#include "llvm/ADT/SmallPtrSet.h"
#include "llvm/ADT/TypeSwitch.h"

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

// Clang's control-flow graph also visits operands that never execute.
static bool Unevaluated(const clang::Stmt* node, const clang::Stmt*) {
  if (const auto* call = llvm::dyn_cast<clang::CallExpr>(node)) {
    const auto* callee = call->getDirectCallee();
    return callee && call->isUnevaluatedBuiltinCall(callee->getASTContext());
  }
  return llvm::isa<clang::CXXNoexceptExpr, clang::CXXUuidofExpr,
                   clang::ExpressionTraitExpr>(node);
}

static const clang::Expr* WriteTarget(const clang::Stmt* stmt) {
  if (const auto* op = llvm::dyn_cast<clang::BinaryOperator>(stmt))
    return op->isAssignmentOp() ? op->getLHS() : nullptr;
  if (const auto* op = llvm::dyn_cast<clang::UnaryOperator>(stmt))
    return op->isIncrementDecrementOp() ? op->getSubExpr() : nullptr;
  if (const auto* call = llvm::dyn_cast<clang::CallExpr>(stmt)) {
    const auto* fn = call->getDirectCallee();
    const auto op = fn ? fn->getOverloadedOperator() : clang::OO_None;
    if (clang::CXXOperatorCallExpr::isAssignmentOp(op) ||
        op == clang::OO_PlusPlus || op == clang::OO_MinusMinus) {
      const auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
      return member ? member->getImplicitObjectArgument() : call->getArg(0);
    }
  }
  return nullptr;
}

// A temporary or lambda-local value is private. A reference or a field,
// such as a sequence's pos, can write through to an existing binding.
static bool WritesObject(const clang::FunctionDecl* owner,
                         const clang::Expr* target) {
  if (!target || target->getType().isConstQualified()) return false;
  auto& ctx = owner->getASTContext();
  target = Referent(target, ctx);
  while (const auto* member = llvm::dyn_cast<clang::MemberExpr>(target))
    target = Referent(member->getBase(), ctx);
  if (const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(target)) {
    const auto* var = llvm::dyn_cast<clang::VarDecl>(ref->getDecl());
    return !var || !var->isLocalVarDeclOrParm() ||
           var->getDeclContext() == owner || var->getType()->isReferenceType();
  }
  // A nested assignment is checked at its own site. It can return a
  // reference to a temporary, as in ++(Count{0} = 3).pos.
  return target->isLValue() && !WriteTarget(target);
}

// Each lambda contributes its invokes when called. Collect the executable
// sites, then splice nested bodies into their callers in execution order.
static clang::SourceLocation CheckFlow(SourceFunction& source,
                                       bool constant = false) {
  using Site = const clang::Stmt*;
  llvm::SmallDenseMap<Site, Site, 8> sites;
  llvm::SmallPtrSet<Site, 4> writes;
  llvm::SmallVector<const clang::FunctionDecl*, 2> scopes;
  VisitStatements(
      source.chain,
      [&](Site node, Site) {
        if (const auto* lambda = llvm::dyn_cast<clang::LambdaExpr>(node))
          scopes.push_back(lambda->getCallOperator());
        // A constant initializer cannot modify an existing scalar. An
        // overloaded assignment between empty analysis handles can look
        // constant here but replace a queue in simulation.
        if ((!constant || llvm::isa<clang::CallExpr>(node)) &&
            WritesObject(source.decl, WriteTarget(node)))
          writes.insert(node);
        if (const auto* call = llvm::dyn_cast<clang::CallExpr>(node)) {
          const auto* method = llvm::dyn_cast_or_null<clang::CXXMethodDecl>(
              call->getDirectCallee());
          sites[node] =
              method && clang::isLambdaCallOperator(method)
                  ? method->getParent()->getLambdaCallOperator()->getBody()
                  : node;
        }
      },
      Unevaluated);
  if (writes.empty() && source.calls.empty()) return {};
  scopes.push_back(source.decl);

  using Calls = std::list<SourceFunction::Call>;
  llvm::SmallMapVector<Site, Calls, 8> pending;
  for (const auto& call : source.calls) pending[call.invoke].push_back(call);
  Calls order;
  clang::CFG::BuildOptions options;
  if (!writes.empty()) options.setAllAlwaysAdd();
  for (const auto* scope : scopes) {
    // Analyze just this initializer or task chain. Hardware drops asserts.
    auto* body = scope == source.decl ? const_cast<clang::Expr*>(source.chain)
                                      : scope->getBody();
    const auto cfg =
        clang::CFG::buildCFG(scope, body, &scope->getASTContext(), options);
    if (!cfg) return scope->getBeginLoc();
    clang::CFGPostDomTree dom(cfg.get());
    // Components arrive in reverse topological order. Every path from the
    // entry must pass the call and no cycle may revisit it.
    for (auto it = llvm::scc_begin(cfg.get()); !it.isAtEnd(); ++it) {
      for (const auto* block : *it) {
        for (const auto& element : llvm::reverse(*block)) {
          const auto stmt = element.getAs<clang::CFGStmt>();
          if (!stmt) continue;
          Site site = sites.lookup(stmt->getStmt());
          if (writes.contains(stmt->getStmt()) || writes.contains(site))
            writes.insert(body);
          auto part = pending.find(site);
          if (part == pending.end()) continue;
          if (part->second.empty() || it.hasCycle() ||
              !dom.dominates(block, &cfg->getEntry()))
            return stmt->getStmt()->getBeginLoc();
          order.splice(order.begin(), part->second);
        }
      }
    }
    if (scope != source.decl && !order.empty())
      order.swap(pending[scope->getBody()]);
  }
  for (const auto& [site, missing] : pending) {
    if (missing.empty()) continue;
    source.hidden = true;
    return site->getBeginLoc();
  }
  source.writes_binding = writes.contains(source.chain);
  source.calls.assign(order.begin(), order.end());
  return {};
}

bool SourceFunction::WritesBinding(const clang::Expr* expr,
                                   bool constant) const {
  if (expr == chain) return writes_binding;
  SourceFunction local;
  local.decl = decl;
  local.chain = expr;
  return CheckFlow(local, constant).isValid() || local.writes_binding;
}

bool SourceFunction::Bind(const clang::FunctionDecl* func) {
  const bool definition = func->isThisDeclarationADefinition();
  if (decl && (!definition || decl->isThisDeclarationADefinition()))
    return false;
  decl = func;
  if (!definition) return false;
  const auto* body = func->getBody();
  if (!body) return true;
  bool returned = false;
  for (const auto* child : body->children()) {
    returned |= llvm::isa_and_nonnull<clang::ReturnStmt>(child);
    const auto* expr = llvm::dyn_cast_or_null<clang::Expr>(child);
    if (expr && ClassifyTapaType(expr->getType()) == TapaKind::kTask) {
      chain = expr;
      break;
    }
  }

  bool check_flow = false;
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
    } else if (!check_flow && WriteTarget(node)) {
      check_flow = true;
    }
    // Postorder visits a parent after all its children. Carry the latest
    // invoke up to its ancestors, even through casts and comma expressions.
    // A conditional in an argument alone does not guard the call.
    if (!parent || node != subtree || invalid_chain.isValid()) return;
    subtree = parent;
    // A plain member-call chain already visits every invoke in order.
    check_flow |= !llvm::isa<clang::MemberExpr, clang::CXXMemberCallExpr,
                             clang::ExprWithCleanups, clang::ParenExpr>(parent);
    if (const auto* cond =
            llvm::dyn_cast<clang::AbstractConditionalOperator>(parent);
        cond && (node == cond->getTrueExpr() || node == cond->getFalseExpr()))
      invalid_chain = cond->getQuestionLoc();
    const auto* op = llvm::dyn_cast<clang::BinaryOperator>(parent);
    if (op && op->isLogicalOp() && node == op->getRHS())
      invalid_chain = op->getOperatorLoc();
  });
  if (returned && !calls.empty()) {
    hidden = true;
    invalid_chain = calls.front().invoke->getBeginLoc();
  } else if (check_flow && invalid_chain.isInvalid()) {
    invalid_chain = CheckFlow(*this);
  }
  return true;
}

const clang::Stmt* LoopBody(const clang::Stmt* stmt) {
  return llvm::TypeSwitch<const clang::Stmt*, const clang::Stmt*>(stmt)
      .Case<clang::DoStmt, clang::ForStmt, clang::WhileStmt,
            clang::CXXForRangeStmt>(
          [](const auto* loop) { return loop->getBody(); })
      .Default(nullptr);
}

}  // namespace tapa::cc
