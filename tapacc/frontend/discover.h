#ifndef TAPA_FRONTEND_DISCOVER_H_
#define TAPA_FRONTEND_DISCOVER_H_

#include <map>
#include <optional>
#include <vector>

#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/Stmt.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SmallVector.h"

namespace tapa::cc {

// Literal selectors have the same truth value on the host and the AI
// Engine. Even a constant name can hide a target-specific layout test.
inline bool IsLiteralCondition(const clang::IfStmt* branch) {
  const auto* expr = branch->getCond()->IgnoreParenImpCasts();
  return expr->getExprLoc().isFileID() &&
         llvm::isa<clang::CXXBoolLiteralExpr, clang::IntegerLiteral>(expr);
}

// Visit each statement occurrence after its children, in source order.
// A subtree can be owned by another pass. Its root is still visited.
template <typename Visit>
void VisitStatements(const clang::Stmt* root, Visit visit,
                     bool (*skip_children)(const clang::Stmt*,
                                           const clang::Stmt*) = nullptr) {
  struct Frame {
    const clang::Stmt* stmt;
    clang::Stmt::const_child_iterator next = stmt->child_begin();
    clang::Stmt::const_child_iterator end = stmt->child_end();
  };
  llvm::SmallVector<Frame, 8> stack;
  if (root) stack.push_back({root});
  while (!stack.empty()) {
    auto& frame = stack.back();
    const auto* stmt = frame.stmt;
    const auto* parent =
        stack.size() > 1 ? stack[stack.size() - 2].stmt : nullptr;
    if (frame.next != frame.end &&
        !(skip_children && skip_children(stmt, parent))) {
      if (const auto* child = *frame.next++) stack.push_back({child});
      continue;
    }
    stack.pop_back();
    visit(stmt, parent);
  }
}

// A task invoke expression, independent of how the builder was spelled.
const clang::CXXMemberCallExpr* TapaInvoke(const clang::Stmt* stmt);

// The declaration visible in this TU and its first direct task statement.
// A null callee denotes a call through a pointer or other non-task expression.
struct SourceFunction {
  const clang::FunctionDecl* decl = nullptr;
  const clang::Stmt* chain = nullptr;
  // A lambda construction (null invoke) snapshots its captures. A real
  // invoke with no callee is indirect and kept for diagnostics.
  struct Call {
    const clang::CXXMemberCallExpr* invoke;
    const clang::FunctionDecl* callee;
    const clang::FunctionDecl* scope = nullptr;
  };
  std::vector<Call> calls;
  // The first control or unevaluated context enclosing an invoke.
  clang::SourceLocation invalid_chain;
  bool hidden = false;
  const clang::Stmt* computation = nullptr;

  // Point at the computation that hardware would drop from this statement.
  const clang::Stmt* Computation(const clang::Stmt* stmt) const;

  // Indirect calls remain available for diagnostics but have no graph edge.
  auto DirectCalls() const {
    return llvm::make_filter_range(
        calls, [](const Call& call) { return call.invoke && call.callee; });
  }

  // Prefer the definition over a forward declaration. Return true once,
  // when its invoke chain is ready for discovery.
  bool Bind(const clang::FunctionDecl* func);
};

// The body of a loop statement, or nullptr if it is not a loop.
const clang::Stmt* LoopBody(const clang::Stmt* stmt);

// Reuse results only while the definitions' translation unit is alive.
using ReturnCache = std::map<const clang::FunctionDecl*, std::optional<bool>>;

// Whether a function's body can return: some path through it reaches its end,
// a `return`, or a `throw` without first calling a function that never
// returns, one declared `[[noreturn]]` or whose own body cannot return by
// this rule. A loop without a condition, or with a constant true one, ends
// only through a `break`, `return`, or `goto` that leaves it. False when the
// body is not visible or cannot be analyzed.
bool CanReturn(const clang::FunctionDecl* func, ReturnCache& cache);
inline bool CanReturn(const clang::FunctionDecl* func) {
  ReturnCache cache;
  return CanReturn(func, cache);
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DISCOVER_H_
