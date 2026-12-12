#include "discover.h"

#include <map>
#include <memory>
#include <optional>
#include <set>

#include "clang/AST/Attr.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/StmtCXX.h"
#include "clang/Analysis/CFG.h"

#include "classify.h"
#include "type_args.h"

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

// Whether the body of `def` can return (see CanReturn), or nullopt when it
// has no CFG. `memo` holds every function decided so far; one still being
// decided, a recursive call, counts as returning.
std::optional<bool> ReachesExit(
    const clang::FunctionDecl* def,
    std::map<const clang::FunctionDecl*, std::optional<bool>>& memo) {
  if (const auto it = memo.find(def); it != memo.end()) {
    return it->second.value_or(true);
  }
  memo[def] = true;
  const std::unique_ptr<clang::CFG> cfg = clang::CFG::buildCFG(
      def, def->getBody(), &def->getASTContext(), clang::CFG::BuildOptions());
  if (cfg == nullptr) return memo[def] = std::nullopt;
  // A call that never returns ends its block's path. The CFG ends a block at
  // a call to a `[[noreturn]]` function, but links that block to the exit.
  const auto ends_path = [&](const clang::CFGBlock& block) {
    if (block.hasNoReturnElement()) return true;
    for (const clang::CFGElement& element : block) {
      const std::optional<clang::CFGStmt> stmt =
          element.getAs<clang::CFGStmt>();
      const auto* call =
          stmt ? llvm::dyn_cast<clang::CallExpr>(stmt->getStmt()) : nullptr;
      const clang::FunctionDecl* callee =
          call == nullptr ? nullptr : call->getDirectCallee();
      const clang::FunctionDecl* callee_def = nullptr;
      if (callee != nullptr && callee->hasBody(callee_def) &&
          ReachesExit(callee_def, memo) == false) {
        return true;
      }
    }
    return false;
  };
  std::vector<const clang::CFGBlock*> work = {&cfg->getEntry()};
  std::set<const clang::CFGBlock*> seen;
  bool reaches = false;
  while (!work.empty() && !reaches) {
    const clang::CFGBlock* block = work.back();
    work.pop_back();
    if (!seen.insert(block).second || ends_path(*block)) continue;
    reaches = block == &cfg->getExit();
    for (const clang::CFGBlock* next : block->succs()) {
      if (next != nullptr) work.push_back(next);
    }
  }
  return memo[def] = reaches;
}

}  // namespace

bool CanReturn(const clang::FunctionDecl* func) {
  const clang::FunctionDecl* def = nullptr;
  if (func == nullptr || !func->hasBody(def)) return false;
  std::map<const clang::FunctionDecl*, std::optional<bool>> memo;
  return ReachesExit(def, memo).value_or(false);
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

InvokeArguments::InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                                 const clang::FunctionDecl* caller) {
  const auto* method = invoke->getMethodDecl();
  const auto* primary = method->getPrimaryTemplate();
  // Check the declared overload. An array forwarded through Args&&
  // also becomes an array reference after substitution.
  const auto* overload = primary ? primary->getTemplatedDecl() : method;
  unsigned first = 1;
  if (invoke->getNumArgs() > 1 && overload->getNumParams() > 1 &&
      overload->getParamDecl(1)
          ->getType()
          .getNonReferenceType()
          ->isArrayType()) {
    const auto* arg = invoke->getArg(first++);
    const auto* core = arg->IgnoreParenImpCasts();
    if (const auto* str = llvm::dyn_cast<clang::StringLiteral>(core)) {
      if (!str->getString().empty()) name = str->getString().str();
    } else if (!llvm::isa<clang::DeclRefExpr>(core)) {
      invalid_name = arg;
    }
  }
  for (unsigned i = first; i < invoke->getNumArgs(); ++i) {
    const auto* arg = invoke->getArg(i);
    const auto kind = ClassifyTapaType(arg->getType());
    if (kind == TapaKind::kExecutable) continue;
    const auto* ref =
        llvm::dyn_cast<clang::DeclRefExpr>(arg->IgnoreParenImpCasts());
    auto& port = ports.emplace_back(PortArg{arg, ref, kind});
    if (!ref) continue;
    // A local copy or a same-named global cannot stand in for a parameter.
    if (const auto* own = llvm::dyn_cast<clang::ParmVarDecl>(ref->getDecl());
        own && own->getDeclContext() == caller)
      port.parent = own->getFunctionScopeIndex();
    if (kind == TapaKind::kMmaps || kind == TapaKind::kStreams ||
        IsStreamArrayPort(kind))
      port.channels = ArraySize(ref->getDecl());
  }

  const auto* spec = method->getTemplateSpecializationArgs();
  if (!primary || !spec) return;
  // Only mode and count precede the callable type. Inspect the overload's
  // parameters: with an empty Args pack, a name length in the flattened
  // argument list can otherwise look like an explicit count.
  const auto params = primary->getTemplateParameters()->asArray();
  const auto args = spec->asArray();
  const auto number = [&](unsigned i) -> std::optional<int64_t> {
    if (i >= params.size() || i >= args.size() ||
        !llvm::isa<clang::NonTypeTemplateParmDecl>(params[i]) ||
        args[i].getKind() != clang::TemplateArgument::Integral)
      return std::nullopt;
    return args[i].getAsIntegral().getSExtValue();
  };
  step = number(0).value_or(0);
  repeat = number(1);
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

const clang::TapaTargetAttr* TargetAttr(const clang::FunctionDecl* func) {
  if (const clang::FunctionDecl* def = func->getDefinition()) {
    if (const auto* attr = def->getAttr<clang::TapaTargetAttr>()) return attr;
  }
  for (const clang::FunctionDecl* decl : func->redecls()) {
    if (const auto* attr = decl->getAttr<clang::TapaTargetAttr>()) return attr;
  }
  return nullptr;
}

bool IsIgnored(const clang::FunctionDecl* func) {
  if (const auto* attr = TargetAttr(func)) {
    return attr->getTarget() == clang::TapaTargetAttr::TargetType::Ignore;
  }
  return false;
}

TaskLevel LevelOf(const clang::FunctionDecl* func) {
  if (!IsIgnored(func) && GetTapaTaskObject(func->getBody()) != nullptr) {
    return TaskLevel::kUpper;
  }
  return TaskLevel::kLower;
}

SynthTarget ResolveTarget(const clang::FunctionDecl* func,
                          SynthTarget default_target) {
  const auto* attr = TargetAttr(func);
  if (attr == nullptr) return default_target;
  // `hls` builds the task in the design's flow, as a `--target TASK:hls`
  // mapping does; the flow itself is chosen once, on the command line.
  using TT = clang::TapaTargetAttr::TargetType;
  switch (attr->getTarget()) {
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
