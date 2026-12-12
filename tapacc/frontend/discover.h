#ifndef TAPA_FRONTEND_DISCOVER_H_
#define TAPA_FRONTEND_DISCOVER_H_

#include <cstdint>
#include <optional>
#include <string>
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

// Decode the selected overload once. Each port argument's index is the
// position of its parameter, independent of names and host executables.
struct InvokeArguments {
  InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                  const clang::FunctionDecl* caller);

  struct PortArg {
    const clang::Expr* expr;
    const clang::DeclRefExpr* ref;
    TapaKind kind;
    std::optional<unsigned> parent = std::nullopt;
    uint32_t channels = 0;  // Nonzero for an array handed out in order.
  };

  int64_t step = 0;
  // An explicit repeat count names each lane, even the only lane.
  std::optional<int64_t> repeat;
  std::optional<std::string> name;
  const clang::Expr* invalid_name = nullptr;
  std::vector<PortArg> ports;
};

// The body of a loop statement, or nullptr if it is not a loop.
const clang::Stmt* LoopBody(const clang::Stmt* stmt);

// The `[[tapa::target]]` written on any declaration of a function, the
// definition's first: the attribute does not inherit across redeclarations,
// and a header declaring a task is where it is usually written.
const clang::TapaTargetAttr* TargetAttr(const clang::FunctionDecl* func);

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

// Whether a function is marked `[[tapa::target("ignore")]]`.
bool IsIgnored(const clang::FunctionDecl* func);

// The upper/lower level of a task function: upper iff its body holds a
// `tapa::task` object and it is not ignored.
TaskLevel LevelOf(const clang::FunctionDecl* func);

// The synthesis target for a task: its `[[tapa::target(...)]]` override, else
// the tool-wide default.
SynthTarget ResolveTarget(const clang::FunctionDecl* func,
                          SynthTarget default_target);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DISCOVER_H_
