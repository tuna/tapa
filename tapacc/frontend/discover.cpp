#include "discover.h"

#include <list>

#include "clang/AST/ASTLambda.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/Analyses/Dominators.h"
#include "clang/Analysis/CFG.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/DepthFirstIterator.h"
#include "llvm/ADT/MapVector.h"
#include "llvm/ADT/SCCIterator.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SetVector.h"
#include "llvm/ADT/TypeSwitch.h"

#include "classify.h"

namespace tapa::cc {

ExitPath FindExit(const clang::FunctionDecl* func, ReturnCache& cache) {
  const clang::FunctionDecl* def = nullptr;
  if (func == nullptr || !func->hasBody(def)) return ExitPath::kUnknown;
  // Start optimistically, including on recursive calls. A function loses
  // its last path to the exit at most once. Revisit only the callers that
  // relied on that path, even when they share mutually recursive helpers.
  using Decl = const clang::FunctionDecl*;
  llvm::SmallVector<Decl, 8> work;
  llvm::SmallSetVector<Decl, 8> revisit;
  llvm::SmallDenseMap<Decl, llvm::SmallSetVector<Decl, 2>> callers;
  const auto discover = [&](Decl body) {
    auto [it, fresh] = cache.try_emplace(body, ExitPath::kPossible);
    if (fresh) work.push_back(body);
    return it->second == ExitPath::kPossible ||
           it->second == ExitPath::kUnknown;
  };
  discover(def);
  // Visit fresh bodies first. Several non-returning callees can then
  // invalidate the same caller together.
  while (!work.empty() || !revisit.empty()) {
    const auto body =
        work.empty() ? revisit.pop_back_val() : work.pop_back_val();
    auto& result = cache.at(body);
    if (result != ExitPath::kPossible) continue;
    const auto cfg =
        clang::CFG::buildCFG(body, body->getBody(), &body->getASTContext(),
                             clang::CFG::BuildOptions());
    if (!cfg) {
      result = ExitPath::kUnknown;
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
      result = llvm::is_contained(llvm::depth_first(cfg.get()), &cfg->getExit())
                   ? ExitPath::kBlocked
                   : ExitPath::kAbsent;
      revisit.insert_range(callers[body]);
    }
  }
  return cache.at(def);
}

const clang::CXXMemberCallExpr* TapaInvoke(const clang::Stmt* stmt) {
  const auto* call = llvm::dyn_cast<clang::CXXMemberCallExpr>(stmt);
  const auto* method = call ? call->getMethodDecl() : nullptr;
  if (!method || !method->getIdentifier() || method->getName() != "invoke" ||
      ClassifyTapaType(call->getObjectType()) != TapaKind::kTask)
    return nullptr;
  return call;
}

static bool IsAssertion(const clang::Stmt* stmt, const clang::ASTContext& ctx) {
  const auto& sm = ctx.getSourceManager();
  for (auto loc = stmt->getBeginLoc(); loc.isMacroID();
       loc = sm.getImmediateExpansionRange(loc).getBegin())
    if (clang::Lexer::getImmediateMacroName(loc, sm, ctx.getLangOpts()) ==
        "assert")
      return true;
  return false;
}

// An update can write through a reference or through a proxy returned by
// value (for example, a bit or range of a TAPA integer).
static bool CanWriteThrough(clang::QualType type) {
  const auto writable = [](clang::QualType t) {
    return t->isReferenceType() && !t.getNonReferenceType().isConstQualified();
  };
  if (writable(type)) return true;
  const auto* record = type.getNonReferenceType()->getAsCXXRecordDecl();
  const auto* def = record ? record->getDefinition() : nullptr;
  return def && ((type->isReferenceType() && def->hasMutableFields()) ||
                 llvm::any_of(def->fields(), [&](const auto* field) {
                   return writable(field->getType());
                 }));
}

// A selector must expose writable storage and have a writable receiver.
// Both explicit calls and operator syntax update the first operand.
static const clang::Expr* UpdateOperand(const clang::CallExpr* call,
                                        bool selector) {
  const auto* fn = call->getDirectCallee();
  if (!fn) return nullptr;
  const auto* method = llvm::dyn_cast<clang::CXXMethodDecl>(fn);
  const bool member = method && method->isImplicitObjectMemberFunction();
  const auto op = fn->getOverloadedOperator();
  if (selector) {
    if (!member || !CanWriteThrough(fn->getReturnType())) return nullptr;
  } else if (!clang::CXXOperatorCallExpr::isAssignmentOp(op) &&
             op != clang::OO_PlusPlus && op != clang::OO_MinusMinus) {
    // Even a private stream handle still shares its queue.
    if (!member || method->isConst()) return nullptr;
    const auto type = method->getFunctionObjectParameterType();
    return IsStream(ClassifyTapaType(type)) ? call : nullptr;
  }
  const auto type = member ? method->getFunctionObjectParameterReferenceType()
                           : fn->getParamDecl(0)->getType();
  if (!CanWriteThrough(type)) return nullptr;
  if (const auto* explicit_call =
          llvm::dyn_cast<clang::CXXMemberCallExpr>(call))
    return explicit_call->getImplicitObjectArgument();
  return call->getArg(0);
}

// Evaluate in the ordinary call context. A constexpr function can still
// modify a binding when std::is_constant_evaluated() is false.
static bool RunsAtRuntime(const clang::Stmt* stmt,
                          const clang::ASTContext& ctx) {
  const auto* expr = llvm::dyn_cast<clang::Expr>(stmt);
  if (!expr) return true;
  clang::Expr::EvalResult result;
  return expr->isValueDependent() || !expr->EvaluateAsRValue(result, ctx) ||
         result.HasSideEffects;
}

// Default arguments and member initializers have no children in Clang's
// call-site AST. Check them where the closure or aggregate uses them.
static bool UsesRuntimeDefault(const clang::Stmt* node,
                               const clang::ASTContext& ctx) {
  return llvm::any_of(node->children(), [&](const auto* child) {
    return llvm::isa_and_nonnull<clang::CXXDefaultArgExpr,
                                 clang::CXXDefaultInitExpr>(child) &&
           llvm::cast<clang::Expr>(child)->HasSideEffects(ctx) &&
           RunsAtRuntime(child, ctx);
  });
}

// Return the destination of an update or the statement hardware drops.
// A debug predicate may call software but cannot change a binding.
static const clang::Stmt* ComputationSite(const clang::Stmt* node,
                                          const clang::ASTContext& ctx) {
  if (llvm::isa<clang::ReturnStmt>(node)) return node;
  if (llvm::isa<clang::CXXThrowExpr>(node))
    return IsAssertion(node, ctx) ? nullptr : node;
  if (const auto* op = llvm::dyn_cast<clang::BinaryOperator>(node))
    return op->isAssignmentOp() ? op->getLHS() : nullptr;
  if (const auto* op = llvm::dyn_cast<clang::UnaryOperator>(node))
    return op->isIncrementDecrementOp() ? op->getSubExpr() : nullptr;
  const auto* expr = llvm::dyn_cast<clang::Expr>(node);
  if (!expr) return nullptr;
  if (const auto* call = llvm::dyn_cast<clang::CallExpr>(expr)) {
    if (call->isUnevaluatedBuiltinCall(ctx) || IsBindingOperation(call, ctx))
      return nullptr;
    return IsAssertion(call, ctx) ? UpdateOperand(call, /*selector=*/false)
                                  : call;
  }
  const auto* ctor = llvm::dyn_cast<clang::CXXConstructExpr>(expr);
  if (!ctor && !llvm::isa<clang::InitListExpr>(expr)) return nullptr;
  if ((ctor ? ctor->getConstructor()->isTrivial()
            : !UsesRuntimeDefault(node, ctx)) &&
      !expr->getType().isDestructedType())
    return nullptr;
  return IsAssertion(expr, ctx) || IsBindingOperation(expr, ctx) ? nullptr
                                                                 : expr;
}

static bool IsBinding(const clang::Stmt* site, const clang::FunctionDecl* owner,
                      const clang::FunctionDecl* scope) {
  const auto& ctx = owner->getASTContext();
  const auto* target = llvm::cast<clang::Expr>(site);
  while (target) {
    target = Referent(target, ctx);
    if (const auto* member = llvm::dyn_cast<clang::MemberExpr>(target))
      target = member->getBase();
    else if (const auto* elem =
                 llvm::dyn_cast<clang::ArraySubscriptExpr>(target))
      target = elem->getBase();
    else if (const auto* call = llvm::dyn_cast<clang::CallExpr>(target);
             call && !target->getType()->isPointerType())
      target = UpdateOperand(call, /*selector=*/true);
    else
      break;
  }
  if (!target || (target->isPRValue() && !target->getType()->isPointerType()))
    return false;
  const auto source = GetNamedSource(target, &ctx, /*receiver=*/true);
  const auto* decl = source ? source->Declaration() : nullptr;
  if (!decl || decl->getDeclContext() != owner) return false;
  // Only a copy inside the assertion is private to the predicate.
  // A lambda outside it may still pass its copy to a child.
  for (const clang::DeclContext* dc = scope; dc && dc != owner;
       dc = dc->getParent())
    if (const auto* lambda = llvm::dyn_cast<clang::CXXRecordDecl>(dc);
        lambda && lambda->isLambda() &&
        IsAssertion(lambda->getLambdaCallOperator()->getBody(), ctx))
      for (const auto& cap : lambda->captures())
        if (cap.getCaptureKind() == clang::LCK_ByCopy &&
            cap.getCapturedVar() == decl)
          return false;
  return true;
}

// Each lambda contributes its invokes when called. Collect the executable
// sites, then splice nested bodies into their callers in execution order.
static clang::SourceLocation CheckFlow(SourceFunction& source,
                                       const clang::Stmt* statement,
                                       bool returned = false) {
  using Site = const clang::Stmt*;
  using Scope = const clang::FunctionDecl*;
  llvm::SmallDenseMap<Site, Scope, 8> lambdas;
  const auto& ctx = source.decl->getASTContext();
  struct Flow {
    bool local = false;
    Site effect = nullptr;
  };
  llvm::SmallMapVector<Scope, Flow, 2> scopes;
  clang::CFG::BuildOptions options;
  bool check_flow = false;
  Site subtree = nullptr;
  clang::SourceLocation invalid_chain;
  VisitStatements(statement, [&](Site node, Site parent) {
    if (const auto* lambda = llvm::dyn_cast<clang::LambdaExpr>(node))
      scopes[lambda->getCallOperator()].local = true;
    if (const auto* call = TapaInvoke(node)) {
      // Invokes written outside the first chain have their own diagnostic.
      if (!source.chain) return;
      const auto* arg =
          call->getNumArgs() ? call->getArg(0)->IgnoreParenImpCasts() : nullptr;
      const auto* ref = llvm::dyn_cast_or_null<clang::DeclRefExpr>(arg);
      source.calls.push_back(
          {call, ref ? llvm::dyn_cast<clang::FunctionDecl>(ref->getDecl())
                     : nullptr});
      subtree = node;
    } else {
      const auto* expr = llvm::dyn_cast<clang::CallExpr>(node);
      const auto* fn = expr ? expr->getDirectCallee() : nullptr;
      const auto* op = clang::isLambdaCallOperator(fn)
                           ? llvm::cast<clang::CXXMethodDecl>(fn)
                                 ->getParent()
                                 ->getLambdaCallOperator()
                           : nullptr;
      // An assertion can call a software predicate. Otherwise a named
      // lambda declared earlier needs its own body checked, including
      // operations absent from this expression.
      if (op && (scopes.lookup(op).local || !IsAssertion(node, ctx))) {
        if (scopes.try_emplace(op).second) options.setAllAlwaysAdd();
        lambdas[node] = op;
      } else if (ComputationSite(node, ctx)) {
        options.setAlwaysAdd(node->getStmtClass());
        check_flow = true;
      }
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
  if (returned && !source.calls.empty()) {
    source.hidden = true;
    return source.calls.front().invoke->getBeginLoc();
  }
  if (invalid_chain.isValid() || (!check_flow && lambdas.empty()))
    return invalid_chain;
  scopes[source.decl].local = true;

  using Calls = std::list<SourceFunction::Call>;
  llvm::SmallMapVector<Site, Calls, 8> pending;
  for (const auto& call : source.calls) pending[call.invoke].push_back(call);
  Calls order;
  options.setAlwaysAdd(clang::Stmt::LambdaExprClass);
  for (auto& [scope, flow] : scopes) {
    // Analyze just this initializer or task chain. Hardware drops asserts.
    auto* body = scope == source.decl ? const_cast<clang::Stmt*>(statement)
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
          Site node = stmt->getStmt();
          // Snapshot the closure before evaluating its call arguments.
          if (const auto* lambda = llvm::dyn_cast<clang::LambdaExpr>(node);
              lambda && lambda->capture_size())
            order.push_front({nullptr, lambda->getCallOperator(), scope});
          // Returning from a lambda resumes its caller, but a return in a
          // statement expression can bypass the whole task chain.
          if (scope != source.decl && llvm::isa<clang::ReturnStmt>(node))
            continue;
          Scope closure = lambdas.lookup(node);
          if (closure) {
            if (UsesRuntimeDefault(node, ctx) && !IsAssertion(node, ctx))
              flow.effect = node;
            if (Site nested = scopes.lookup(closure).effect;
                nested && RunsAtRuntime(node, ctx))
              flow.effect = nested;
          }
          auto part = pending.find(closure ? closure->getBody() : node);
          if (part == pending.end()) {
            if (closure || (flow.local && TapaInvoke(node))) continue;
            if (Site target = ComputationSite(node, ctx);
                target &&
                (target == node || !IsAssertion(node, ctx) ||
                 IsBinding(target, source.decl, scope)) &&
                RunsAtRuntime(node, ctx))
              flow.effect = node;
            continue;
          }
          if (part->second.empty() || it.hasCycle() ||
              !dom.dominates(block, &cfg->getEntry()))
            return stmt->getStmt()->getBeginLoc();
          if (!closure && scope != source.decl)
            part->second.front().scope = scope;
          order.splice(order.begin(), part->second);
        }
      }
    }

    if (scope != source.decl) {
      if (llvm::any_of(order,
                       [](const auto& call) { return call.invoke != nullptr; }))
        order.swap(pending[scope->getBody()]);
      order.clear();
    }
  }
  for (const auto& [site, missing] : pending) {
    if (missing.empty()) continue;
    source.hidden = true;
    return site->getBeginLoc();
  }
  source.computation = scopes.lookup(source.decl).effect;
  source.calls.assign(order.begin(), order.end());
  return {};
}

const clang::Stmt* SourceFunction::Computation(const clang::Stmt* stmt) const {
  const auto& ctx = decl->getASTContext();
  if (stmt == chain) return computation;
  if (llvm::isa<clang::NullStmt>(stmt)) return nullptr;
  if (const auto* ret = llvm::dyn_cast<clang::ReturnStmt>(stmt))
    return ret->getRetValue();
  const auto inspect = [&](const clang::Stmt* expr) -> const clang::Stmt* {
    SourceFunction local;
    local.decl = decl;
    return CheckFlow(local, expr).isValid() ? expr : local.computation;
  };
  if (IsAssertion(stmt, ctx)) return inspect(stmt);
  if (const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt)) {
    for (const auto* item : decls->decls()) {
      const auto* var = llvm::dyn_cast<clang::VarDecl>(item);
      if (!var || var->isConstexpr()) continue;
      const auto* init = var->getInit();
      if (ClassifyTapaType(var->getType()) == TapaKind::kNotTapa) {
        if (!var->getType().isConstQualified() || !init ||
            (!var->hasConstantInitialization() && RunsAtRuntime(init, ctx)))
          return stmt;
      } else if (init && !var->hasConstantInitialization()) {
        if (const auto* effect = inspect(init)) return effect;
      }
    }
    return nullptr;
  }
  const auto* expr = llvm::dyn_cast<clang::Expr>(stmt);
  return expr && ClassifyTapaType(expr->getType()) == TapaKind::kTask
             ? inspect(expr)
             : stmt;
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

  if (chain) invalid_chain = CheckFlow(*this, chain, returned);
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
