#include "discover.h"

#include <memory>
#include <optional>
#include <set>

#include "clang/AST/Attr.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/CFG.h"

#include "classify.h"

namespace tapa::cc {

namespace {

// Whether a member call is `tapa::task::invoke`.
bool IsTaskInvoke(const clang::CXXMemberCallExpr* call) {
  const clang::CXXRecordDecl* record = call->getRecordDecl();
  const clang::CXXMethodDecl* method = call->getMethodDecl();
  return record != nullptr && method != nullptr &&
         record->getQualifiedNameAsString() == "tapa::task" &&
         method->getName() == "invoke";
}

void GetInvokesInto(const clang::Stmt* stmt,
                    std::vector<const clang::CXXMemberCallExpr*>& out) {
  if (stmt == nullptr) return;
  for (const clang::Stmt* child : stmt->children()) {
    GetInvokesInto(child, out);
  }
  if (const auto* call = llvm::dyn_cast<clang::CXXMemberCallExpr>(stmt)) {
    if (IsTaskInvoke(call)) out.push_back(call);
  }
}

}  // namespace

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

const clang::Expr* GetTapaTaskObject(const clang::Stmt* body) {
  if (body == nullptr) return nullptr;
  for (const clang::Stmt* child : body->children()) {
    if (const auto* expr = llvm::dyn_cast_or_null<clang::Expr>(child)) {
      if (ClassifyTapaType(expr->getType()) == TapaKind::kTask) {
        return expr;
      }
    }
  }
  return nullptr;
}

std::vector<const clang::CXXMemberCallExpr*> GetInvokes(
    const clang::Stmt* stmt) {
  std::vector<const clang::CXXMemberCallExpr*> out;
  GetInvokesInto(stmt, out);
  return out;
}

const clang::FunctionDecl* InvokeCallee(
    const clang::CXXMemberCallExpr* invoke) {
  if (invoke->getNumArgs() == 0) return nullptr;
  const clang::Expr* arg0 = invoke->getArg(0)->IgnoreParenImpCasts();
  const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(arg0);
  if (ref == nullptr) return nullptr;
  return llvm::dyn_cast<clang::FunctionDecl>(ref->getDecl());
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

SynthTarget ResolveTarget(const clang::TapaTargetAttr& attr,
                          SynthTarget default_target) {
  // `hls` builds the task in the design's flow, as a `--target TASK:hls`
  // mapping does; the flow itself is chosen once, on the command line.
  using TT = clang::TapaTargetAttr::TargetType;
  switch (attr.getTarget()) {
    case TT::HLS:
      return default_target;
    case TT::Ignore:
      return SynthTarget::kIgnore;
    case TT::Aie:
      return SynthTarget::kAie;
  }
  return default_target;
}

}  // namespace tapa::cc
