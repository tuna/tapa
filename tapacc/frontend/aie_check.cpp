#include "aie_check.h"

#include <algorithm>
#include <cstdint>
#include <map>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/DeclCXX.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/RecursiveASTVisitor.h"

#include "classify.h"
#include "diag.h"
#include "names.h"

namespace tapa::cc {

namespace {

// Map helpers' closed parameters back through the actual arguments at each
// call. Only the function definition owns the names: a forward declaration
// can rename or omit every parameter.
class CloseAnalysis {
  using Parameters = std::set<const clang::ParmVarDecl*>;

 public:
  const Parameters& Closed(const clang::FunctionDecl* func) {
    const auto* def = func == nullptr ? nullptr : func->getDefinition();
    // A recursive call sees the empty summary until this visit finishes.
    auto [entry, fresh] = cache_.try_emplace(def);
    if (!fresh || def == nullptr || !def->hasBody()) return entry->second;

    struct Visitor : public clang::RecursiveASTVisitor<Visitor> {
      explicit Visitor(CloseAnalysis& self) : self(self) {}

      CloseAnalysis& self;
      std::map<const clang::ValueDecl*, const clang::ParmVarDecl*> aliases;
      Parameters closed;

      // Follow casts, stream subscripts and local aliases by declaration.
      const clang::ParmVarDecl* PortOf(const clang::Expr* expr) const {
        if (expr == nullptr) return nullptr;
        expr = expr->IgnoreParenImpCasts();
        if (const auto* call =
                llvm::dyn_cast<clang::CXXOperatorCallExpr>(expr)) {
          if (call->getOperator() == clang::OO_Subscript &&
              call->getNumArgs()) {
            return PortOf(call->getArg(0));
          }
        }
        const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(expr);
        if (ref == nullptr) return nullptr;
        const auto it = aliases.find(ref->getDecl());
        return it == aliases.end() ? nullptr : it->second;
      }

      bool VisitVarDecl(clang::VarDecl* var) {
        if (const auto* port = PortOf(var->getInit())) aliases[var] = port;
        return true;
      }

      void Close(const clang::Expr* expr) {
        if (const auto* port = PortOf(expr)) closed.insert(port);
      }

      bool VisitCXXMemberCallExpr(clang::CXXMemberCallExpr* call) {
        const auto* method = call->getMethodDecl();
        if (method != nullptr && method->getDeclName().isIdentifier()) {
          const auto op = method->getName();
          if (op == "close" || op == "try_close") {
            Close(call->getImplicitObjectArgument());
          }
        }
        return true;
      }

      bool VisitCallExpr(clang::CallExpr* call) {
        const auto* callee = call->getDirectCallee();
        if (callee == nullptr) return true;
        // A member operator (including a lambda call) puts its implicit
        // object before its parameters in the argument list.
        const auto* method = llvm::dyn_cast<clang::CXXMethodDecl>(callee);
        const bool object = llvm::isa<clang::CXXOperatorCallExpr>(call) &&
                            method && method->isImplicitObjectMemberFunction();
        for (const auto* param : self.Closed(callee)) {
          const unsigned i = param->getFunctionScopeIndex() + object;
          if (i < call->getNumArgs()) Close(call->getArg(i));
        }
        return true;
      }
    } visitor(*this);
    for (const auto* param : def->parameters()) visitor.aliases[param] = param;
    visitor.TraverseStmt(def->getBody());
    return entry->second = std::move(visitor.closed);
  }

 private:
  std::map<const clang::FunctionDecl*, Parameters> cache_;
};

// Why a stream operation has no AI Engine form, or null when it has one.
const char* AieStreamOpProblem(llvm::StringRef op, unsigned num_args) {
  // `read(bool&)` and `read(nullptr)`; the bulk `read(dst, n)` blocks.
  if (op == "read" && num_args == 1) {
    return "AI Engine stream reads are blocking; use read() without "
           "arguments";
  }
  for (const char* eot :
       {"close", "try_close", "open", "try_open", "eot", "try_eot"}) {
    if (op == eot) {
      return "AI Engine streams carry no end-of-transmission token; loop "
             "over an element count instead";
    }
  }
  for (const char* nonblocking : {"peek", "try_peek", "empty", "full"}) {
    if (op == nonblocking) {
      return "AI Engine streams are blocking and expose no occupancy; use "
             "the blocking read() and write()";
    }
  }
  return nullptr;
}

// Follows each function a body calls, and each constructor it runs with its
// member initializers, into its definition, once: the AI Engine compiler
// inlines them all into the kernel, so they are the kernel's code too.
template <typename Derived>
class CalleeWalker : public clang::RecursiveASTVisitor<Derived> {
 public:
  bool VisitCallExpr(clang::CallExpr* call) {
    Follow(call->getDirectCallee());
    return true;
  }

  bool VisitCXXConstructExpr(clang::CXXConstructExpr* construct) {
    Follow(construct->getConstructor());
    return true;
  }

 private:
  void Follow(const clang::FunctionDecl* callee) {
    const clang::FunctionDecl* def = nullptr;
    if (callee == nullptr || !callee->hasBody(def) ||
        !visited_.insert(def).second) {
      return;
    }
    if (const auto* ctor = llvm::dyn_cast<clang::CXXConstructorDecl>(def)) {
      for (const clang::CXXCtorInitializer* init : ctor->inits()) {
        this->TraverseStmt(init->getInit());
      }
    }
    this->TraverseStmt(def->getBody());
  }

  std::set<const clang::FunctionDecl*> visited_;
};

// Every member call on a TAPA stream in a body and the code it calls.
template <typename F>
class StreamCalls : public CalleeWalker<StreamCalls<F>> {
 public:
  explicit StreamCalls(F visit) : visit_(std::move(visit)) {}

  bool VisitCXXMemberCallExpr(clang::CXXMemberCallExpr* call) {
    const clang::Expr* object = call->getImplicitObjectArgument();
    const clang::CXXMethodDecl* method = call->getMethodDecl();
    if (object != nullptr && method != nullptr &&
        method->getDeclName().isIdentifier()) {
      const TapaKind kind = ClassifyTapaType(object->getType());
      if (IsStreamInterface(kind) || IsStreamInstance(kind)) visit_(*call);
    }
    return true;
  }

 private:
  F visit_;
};

// The bytes of the local variables of a body and the code it calls, which
// share the kernel's stack, each counted once.
class LocalVars : public CalleeWalker<LocalVars> {
 public:
  explicit LocalVars(const clang::ASTContext& ctx) : ctx_(ctx) {}

  bool VisitVarDecl(clang::VarDecl* var) {
    const clang::QualType type = var->getType();
    if (var->isLocalVarDecl() && !var->isStaticLocal() &&
        !type->isDependentType() && !type->isIncompleteType() &&
        type->isConstantSizeType()) {
      bytes_ +=
          static_cast<uint64_t>(ctx_.getTypeSizeInChars(type).getQuantity());
    }
    return true;
  }

  uint64_t bytes() const { return bytes_; }

 private:
  const clang::ASTContext& ctx_;
  uint64_t bytes_ = 0;
};

}  // namespace

void CheckAieTask(const clang::ASTContext& ctx, const TaskModel& task) {
  for (const clang::ParmVarDecl* param : task.def->parameters()) {
    const TapaKind kind = ClassifyTapaType(param);
    // An upper task may also hand on a 'tapa::mmap<T>', which each of its
    // tasks takes as its own async_mmap, as on the PL.
    const bool upper_mmap =
        task.level == TaskLevel::kUpper && kind == TapaKind::kMmap;
    if (IsMmapInterface(kind) && !IsAsyncMmap(kind) && !upper_mmap) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "AI Engine task '%0' takes the memory port '%1'; an AI "
                       "Engine task reaches memory through a "
                       "'tapa::async_mmap<T>&' port, which TAPA serves from "
                       "the PL (an upper task may also hand on a "
                       "'tapa::mmap<T>')")
          << task.name << param->getNameAsString();
      continue;
    }
    const Port* port = FindPort(task, TaskPortName(param));
    if (IsAsyncMmap(kind)) {
      if (port != nullptr && port->width != 32 && port->width != 64 &&
          port->width != 128) {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         param->getLocation(),
                         "async_mmap '%0' of AI Engine task '%1' has %2-bit "
                         "elements; an AI Engine memory element is 32, 64 or "
                         "128 bits, the widths that cross a PLIO and line up "
                         "with a 128-bit request")
            << param->getNameAsString() << task.name << port->width;
      }
      continue;
    }
    if (!IsStreamInterface(kind)) continue;
    if (port != nullptr && (port->width == 0 || port->width % 32 != 0)) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "stream '%0' of AI Engine task '%1' carries %2-bit "
                       "elements; an AI Engine stream element must be a "
                       "multiple of 32 bits, so pack narrower data into a "
                       "tapa::vec_t or a wider integer")
          << param->getNameAsString() << task.name << port->width;
    }
  }
  if (task.level != TaskLevel::kLower || !task.def->hasBody()) return;
  StreamCalls calls([&](const clang::CXXMemberCallExpr& call) {
    const llvm::StringRef op = call.getMethodDecl()->getName();
    const char* problem = AieStreamOpProblem(op, call.getNumArgs());
    if (problem == nullptr) return;
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, call.getExprLoc(),
                     "'%0' in AI Engine task '%1' has no AI Engine form: %2")
        << op << task.name << problem;
  });
  calls.TraverseStmt(task.def->getBody());
}

namespace {

// How a body names one parameter: through which members, and whether it
// is ever named otherwise.
class MemoryUseVisitor : public clang::RecursiveASTVisitor<MemoryUseVisitor> {
 public:
  explicit MemoryUseVisitor(const clang::ParmVarDecl* param) : param_(param) {}

  bool VisitMemberExpr(clang::MemberExpr* member) {
    const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(
        member->getBase()->IgnoreParenImpCasts());
    if (ref == nullptr || ref->getDecl() != param_) return true;
    through_member_.insert(ref);
    const std::string name = member->getMemberDecl()->getNameAsString();
    if (name == "read_addr" || name == "read_data") {
      use_.reads = true;
    } else if (name == "write_addr" || name == "write_data") {
      use_.writes = true;
    } else if (name == "write_resp") {
      use_.writes = true;
      use_.responses = true;
    } else {
      use_ = {true, true, true};
    }
    return true;
  }

  bool VisitDeclRefExpr(clang::DeclRefExpr* ref) {
    if (ref->getDecl() == param_) refs_.push_back(ref);
    return true;
  }

  MemoryUse Result() const {
    for (const clang::DeclRefExpr* ref : refs_) {
      if (through_member_.count(ref) == 0) return {true, true, true};
    }
    return use_;
  }

 private:
  const clang::ParmVarDecl* param_;
  MemoryUse use_;
  std::vector<const clang::DeclRefExpr*> refs_;
  std::set<const clang::DeclRefExpr*> through_member_;
};

}  // namespace

MemoryUse UsedDirections(const clang::FunctionDecl* def,
                         const clang::ParmVarDecl* param) {
  if (def == nullptr || !def->hasBody()) return {true, true, true};
  MemoryUseVisitor visitor(param);
  visitor.TraverseStmt(def->getBody());
  return visitor.Result();
}

uint32_t LocalBytes(const clang::ASTContext& ctx,
                    const clang::FunctionDecl* def) {
  LocalVars locals(ctx);
  locals.TraverseStmt(def->getBody());
  return static_cast<uint32_t>(std::min<uint64_t>(locals.bytes(), UINT32_MAX));
}

std::set<std::string> ClosedPorts(const clang::FunctionDecl* def) {
  CloseAnalysis analysis;
  std::set<std::string> ports;
  for (const auto* param : analysis.Closed(def)) {
    ports.insert(TaskPortName(param));
  }
  return ports;
}

}  // namespace tapa::cc
