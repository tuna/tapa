#ifndef TAPA_FRONTEND_DISCOVER_H_
#define TAPA_FRONTEND_DISCOVER_H_

#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"

#include "program.h"

namespace tapa::cc {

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

// Attribute `A` written on parameter `index` of any declaration of `func`,
// the definition's first.
template <typename A>
const A* ParamAttr(const clang::FunctionDecl* func, unsigned index) {
  const clang::FunctionDecl* def = func->getDefinition();
  if (def != nullptr && index < def->getNumParams()) {
    if (const A* attr = def->getParamDecl(index)->getAttr<A>()) return attr;
  }
  for (const clang::FunctionDecl* decl : func->redecls()) {
    if (index >= decl->getNumParams()) continue;
    if (const A* attr = decl->getParamDecl(index)->getAttr<A>()) return attr;
  }
  return nullptr;
}

// Whether a function's body can return: some path through it reaches its end,
// a `return`, or a `throw` without first calling a function that never
// returns, one declared `[[noreturn]]` or whose own body cannot return by
// this rule. A loop without a condition, or with a constant true one, ends
// only through a `break`, `return`, or `goto` that leaves it. False when the
// body is not visible or cannot be analyzed.
bool CanReturn(const clang::FunctionDecl* func);

// Resolve an explicit target against the flow chosen for this design.
SynthTarget ResolveTarget(const clang::TapaTargetAttr& attr,
                          SynthTarget default_target);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DISCOVER_H_
