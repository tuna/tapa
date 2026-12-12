#ifndef TAPA_FRONTEND_DISCOVER_H_
#define TAPA_FRONTEND_DISCOVER_H_

#include <map>
#include <optional>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/Stmt.h"
#include "llvm/ADT/SmallVector.h"

#include "program.h"

namespace tapa::cc {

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

// The `tapa::task` builder object in a function body, or nullptr if the body
// contains none (i.e. the function is a leaf, not an upper-level task).
// Structural: the child expression's type is classified as `kTask`, not
// compared against the canonical string "struct tapa::task".
const clang::Expr* GetTapaTaskObject(const clang::Stmt* body);

// Every `tapa::task::invoke(...)` call under a statement, in source (DFS)
// order.
std::vector<const clang::CXXMemberCallExpr*> GetInvokes(
    const clang::Stmt* stmt);

// The task function an invoke references, or nullptr if its first argument is
// not a plain function reference. A cross-TU invoke yields the declaration
// visible in the invoking TU, not the definition.
const clang::FunctionDecl* InvokeCallee(const clang::CXXMemberCallExpr* invoke);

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

// Resolve an explicit target against the flow chosen for this design.
SynthTarget ResolveTarget(const clang::TapaTargetAttr& attr,
                          SynthTarget default_target);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DISCOVER_H_
