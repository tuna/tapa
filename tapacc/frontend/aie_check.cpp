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
#include "clang/AST/Mangle.h"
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

void StreamCloses::Collect(
    clang::ASTContext& ctx, const Program& view,
    const std::map<const clang::FunctionDecl*, TaskModel*>& leaves) {
  struct Visitor : CallVisitor<Visitor> {
    Visitor(StreamCloses& graph, clang::ASTContext& ctx)
        : graph(graph), ctx(ctx), names(ctx) {}
    StreamCloses& graph;
    const clang::ASTContext& ctx;
    clang::ASTNameGenerator names;
    std::map<const clang::FunctionDecl*, Parameters*> seen;
    std::vector<const clang::FunctionDecl*> work;
    std::map<const clang::ValueDecl*, Selection> aliases;

    // A redeclaration can rename or omit every parameter. Match by
    // position within the linked function, including overloads, methods
    // and template specializations. Local helpers stay local to this AST.
    Parameters& Bind(const clang::FunctionDecl* func) {
      auto [it, fresh] = seen.try_emplace(func->getCanonicalDecl());
      if (fresh) {
        const auto symbol =
            func->isExternallyVisible() ? names.getName(func) : "";
        it->second = symbol.empty() ? &graph.locals_.emplace_back()
                                    : &graph.symbols_[symbol];
        const clang::FunctionDecl* def = nullptr;
        if (func->hasBody(def)) work.push_back(def);
      }
      return *it->second;
    }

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
      if (channel) selection.lane = channel->index;
      return selection;
    }

    // A constexpr if still executes its initializer. Only a discarded
    // branch cannot close a stream or pass one to a helper.
    bool TraverseIfStmt(clang::IfStmt* stmt) {
      if (const auto active = stmt->getNondiscardedCase(ctx))
        return TraverseStmt(stmt->getInit()) &&
               TraverseStmt(stmt->getConditionVariableDeclStmt()) &&
               TraverseStmt(*active);
      return CallVisitor<Visitor>::TraverseIfStmt(stmt);
    }

    bool VisitVarDecl(clang::VarDecl* var) {
      if (auto port = PortOf(var->getInit())) aliases[var] = *port;
      return true;
    }

    bool VisitCXXMemberCallExpr(clang::CXXMemberCallExpr* call) {
      const auto* method = call->getMethodDecl();
      if (method != nullptr && method->getDeclName().isIdentifier()) {
        const auto op = method->getName();
        if (op == "close" || op == "try_close") {
          if (auto port = PortOf(call->getImplicitObjectArgument()))
            graph.pending_.push_back(*port);
        }
      }
      return true;
    }

    void Follow(const clang::FunctionDecl* callee, Args args) {
      for (unsigned i = 0; i < callee->getNumParams() && i < args.size(); ++i)
        if (auto source = PortOf(args[i]))
          Bind(callee)[i].callers.push_back(*source);
    }
  } visitor(*this, ctx);

  // A helper's only caller may be in a different source file. Include
  // separately instantiated specializations as well as written functions.
  for (const auto* funcs : {&view.file_funcs, &view.instantiated}) {
    for (const auto* func : *funcs) {
      if (!func->isExternallyVisible() || func->isDependentContext() ||
          !func->hasBody())
        continue;
      for (const auto* param : func->parameters()) {
        const auto kind = ClassifyTapaType(param);
        if (IsStreamInterface(kind) || IsStreamInstance(kind)) {
          visitor.Bind(func);
          break;
        }
      }
    }
  }
  for (const auto& [def, task] : leaves) leaves_[task] = &visitor.Bind(def);
  while (!visitor.work.empty()) {
    const auto* def = visitor.work.back();
    visitor.work.pop_back();
    auto& parameters = visitor.Bind(def);
    visitor.aliases.clear();
    for (const auto* param : def->parameters())
      visitor.aliases[param] = {&parameters[param->getFunctionScopeIndex()],
                                std::nullopt};
    visitor.TraverseBody(def);
  }
}

void StreamCloses::Resolve() {
  // Each formal lane reaches its callers once, even in recursive helpers.
  while (!pending_.empty()) {
    const auto [param, lane] = pending_.back();
    pending_.pop_back();
    if (!param->closed.insert(lane).second) continue;
    for (const auto& caller : param->callers)
      pending_.push_back({caller.param, lane ? lane : caller.lane});
  }
  for (const auto& [task, parameters] : leaves_) {
    for (const auto& [i, param] : *parameters) {
      if (param.closed.empty()) continue;
      const auto& name = task->parameters.at(i).name;
      for (const auto& lane : param.closed)
        task->closed_ports.insert(lane ? ArrayNameAt(name, *lane) : name);
    }
  }
}

}  // namespace tapa::cc
