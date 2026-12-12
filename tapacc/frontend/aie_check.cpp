#include "aie_check.h"

#include <algorithm>
#include <cstdint>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <utility>

#include "clang/AST/ASTContext.h"
#include "clang/AST/DeclCXX.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/RecursiveASTVisitor.h"
#include "llvm/ADT/ArrayRef.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"

namespace tapa::cc {

namespace {

// Visit explicit arguments by formal position, including constructors.
// Initializers are part of a constructor's execution, ahead of its body.
template <typename Visitor>
class CallVisitor : public clang::RecursiveASTVisitor<Visitor> {
 public:
  using Args = llvm::ArrayRef<clang::Expr*>;

  bool VisitCallExpr(clang::CallExpr* call) {
    const auto* callee = call->getDirectCallee();
    if (!callee) return true;
    Args args(call->getArgs(), call->getNumArgs());
    // Member operators (including lambdas) put their object before the
    // arguments that correspond to formal parameters.
    const auto* method = llvm::dyn_cast<clang::CXXMethodDecl>(callee);
    if (llvm::isa<clang::CXXOperatorCallExpr>(call) && method &&
        method->isImplicitObjectMemberFunction())
      args = args.drop_front();
    this->getDerived().Follow(callee, args);
    return true;
  }

  bool VisitCXXConstructExpr(clang::CXXConstructExpr* call) {
    this->getDerived().Follow(call->getConstructor(),
                              {call->getArgs(), call->getNumArgs()});
    return true;
  }

  void TraverseBody(const clang::FunctionDecl* def) {
    if (const auto* ctor = llvm::dyn_cast<clang::CXXConstructorDecl>(def)) {
      for (const auto* init : ctor->inits())
        this->TraverseStmt(init->getInit());
    }
    this->TraverseStmt(def->getBody());
  }
};

// Map helpers' closed parameters back through the actual arguments at each
// call. Only the function definition owns the names: a forward declaration
// can rename or omit every parameter.
class CloseAnalysis {
  // Formal position and, when known, the particular lane of that port.
  using Selection = std::pair<unsigned, std::optional<uint32_t>>;
  using Parameters = std::set<Selection>;

 public:
  const Parameters& Closed(const clang::FunctionDecl* func) {
    const auto* def = func == nullptr ? nullptr : func->getDefinition();
    // A recursive call sees the empty summary until this visit finishes.
    auto [entry, fresh] = cache_.try_emplace(def);
    if (!fresh || def == nullptr || !def->hasBody()) return entry->second;

    struct Visitor : public CallVisitor<Visitor> {
      explicit Visitor(CloseAnalysis& self) : self(self) {}

      CloseAnalysis& self;
      std::map<const clang::ValueDecl*, Selection> aliases;
      Parameters closed;

      // Follow casts, stream subscripts and local aliases by declaration.
      std::optional<Selection> PortOf(const clang::Expr* expr) const {
        if (!expr) return std::nullopt;
        expr = expr->IgnoreParenImpCasts();
        const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(expr);
        const auto channel = GetChannelSubscript(expr);
        const auto* decl = ref ? ref->getDecl() : nullptr;
        const auto it = aliases.find(channel ? channel->array : decl);
        if (it == aliases.end()) return std::nullopt;
        auto selection = it->second;
        if (channel) selection.second = channel->index;
        return selection;
      }

      bool VisitVarDecl(clang::VarDecl* var) {
        if (auto port = PortOf(var->getInit())) aliases[var] = *port;
        return true;
      }

      void Close(const clang::Expr* expr, std::optional<uint32_t> lane = {}) {
        if (auto port = PortOf(expr)) {
          if (lane) port->second = lane;
          closed.insert(*port);
        }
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

      void Follow(const clang::FunctionDecl* callee, Args args) {
        for (const auto& [i, lane] : self.Closed(callee))
          if (i < args.size()) Close(args[i], lane);
      }
    } visitor(*this);
    for (const auto* param : def->parameters())
      visitor.aliases[param] = {param->getFunctionScopeIndex(), std::nullopt};
    visitor.TraverseBody(def);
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

// The AI Engine compiler inlines callees and constructors into the kernel.
// Check stream operations and count local storage once per definition.
// Only the kernel's formal memory ports can name PL movers.
class KernelVisitor : public CallVisitor<KernelVisitor> {
 public:
  explicit KernelVisitor(const TaskModel& task)
      : task_(task), ctx_(task.def->getASTContext()) {}

  uint64_t bytes = 0;
  std::map<unsigned, MemoryUse> memories;

  void Follow(const clang::FunctionDecl* callee, Args = {}) {
    const clang::FunctionDecl* def = nullptr;
    if (callee && callee->hasBody(def) && visited_.insert(def).second)
      TraverseBody(def);
  }

  bool VisitCXXMemberCallExpr(clang::CXXMemberCallExpr* call) {
    const auto* object = call->getImplicitObjectArgument();
    const auto* method = call->getMethodDecl();
    if (!object || !method || !method->getDeclName().isIdentifier())
      return true;
    const auto kind = ClassifyTapaType(object->getType());
    if (!IsStreamInterface(kind) && !IsStreamInstance(kind)) return true;
    const auto op = method->getName();
    if (const char* problem = AieStreamOpProblem(op, call->getNumArgs())) {
      ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error,
                       call->getExprLoc(),
                       "'%0' in AI Engine task '%1' has no AI Engine form: %2")
          << op << task_.name << problem;
    }
    return true;
  }

  bool VisitVarDecl(clang::VarDecl* var) {
    const clang::QualType type = var->getType();
    if (var->isLocalVarDecl() && !var->isStaticLocal() &&
        !type->isDependentType() && !type->isIncompleteType() &&
        type->isConstantSizeType()) {
      bytes +=
          static_cast<uint64_t>(ctx_.getTypeSizeInChars(type).getQuantity());
    }
    return true;
  }

  bool VisitMemberExpr(clang::MemberExpr* member) {
    const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(
        member->getBase()->IgnoreParenImpCasts());
    if (auto* use = Memory(ref)) {
      members_.insert(ref);
      const auto name = member->getMemberDecl()->getNameAsString();
      if (name == "read_addr" || name == "read_data") {
        use->reads = true;
      } else if (name == "write_addr" || name == "write_data") {
        use->writes = true;
      } else if (name == "write_resp") {
        use->writes = use->responses = true;
      } else {
        *use = {true, true, true};
      }
    }
    return true;
  }

  bool VisitDeclRefExpr(clang::DeclRefExpr* ref) {
    // RecursiveASTVisitor visits a member before its base. Any remaining
    // reference can hand the complete interface to another function.
    if (auto* use = Memory(ref); use && !members_.count(ref))
      *use = {true, true, true};
    return true;
  }

 private:
  MemoryUse* Memory(const clang::DeclRefExpr* ref) {
    if (!ref) return nullptr;
    const auto* param = llvm::dyn_cast<clang::ParmVarDecl>(ref->getDecl());
    if (!param || param->getDeclContext() != task_.def) return nullptr;
    const auto i = param->getFunctionScopeIndex();
    return IsAsyncMmap(task_.parameters.at(i).kind) ? &memories[i] : nullptr;
  }

  const TaskModel& task_;
  const clang::ASTContext& ctx_;
  std::set<const clang::FunctionDecl*> visited_;
  std::set<const clang::DeclRefExpr*> members_;
};

}  // namespace

std::map<unsigned, MemoryUse> AnalyzeAieTask(TaskModel& task) {
  const auto& ctx = task.def->getASTContext();
  for (const clang::ParmVarDecl* param : task.def->parameters()) {
    const auto& formal = task.parameters.at(param->getFunctionScopeIndex());
    const auto kind = formal.kind;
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
    const Port* port = FindPort(task, formal.name);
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
  if (task.level != TaskLevel::kLower) return {};
  KernelVisitor kernel(task);
  kernel.Follow(task.def);
  task.aie_stack_bytes =
      static_cast<uint32_t>(std::min<uint64_t>(kernel.bytes, UINT32_MAX));
  return std::move(kernel.memories);
}

void RecordClosedPorts(TaskModel& task) {
  CloseAnalysis analysis;
  for (const auto& [i, lane] : analysis.Closed(task.def)) {
    const auto& name = task.parameters.at(i).name;
    task.closed_ports.insert(lane ? ArrayNameAt(name, *lane) : name);
  }
}

}  // namespace tapa::cc
