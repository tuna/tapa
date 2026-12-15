#include "aie_check.h"

#include <algorithm>
#include <cstdint>
#include <deque>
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
#include "diag.h"
#include "program_builder.h"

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

  // A fresh callee waits until the current body has been visited. A long
  // chain of helpers then consumes no extra C++ call stack.
  void QueueBody(const clang::FunctionDecl* func) {
    const clang::FunctionDecl* def = nullptr;
    if (func->hasBody(def)) work_.push_back(def);
  }

  void EnterBody(const clang::FunctionDecl*) {}

  void TraverseBodies() {
    while (!work_.empty()) {
      const auto* def = work_.front();
      work_.pop_front();
      this->getDerived().EnterBody(def);
      if (const auto* ctor = llvm::dyn_cast<clang::CXXConstructorDecl>(def)) {
        for (const auto* init : ctor->inits())
          this->TraverseStmt(init->getInit());
      }
      this->TraverseStmt(def->getBody());
    }
  }

 private:
  std::deque<const clang::FunctionDecl*> work_;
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
  KernelVisitor(const clang::FunctionDecl* def, const TaskModel& task)
      : def_(def), task_(task), ctx_(def->getASTContext()) {}

  uint64_t bytes = 0;

  // In a repeated definition only the kernel body can refer to its
  // parameters. A helper sees the whole interface at the call site.
  bool SameMovers() {
    replay_.resize(task_.ports.size());
    TraverseStmt(def_->getBody());
    for (unsigned i = 0; i < replay_.size(); ++i) {
      const auto* memory = task_.ports[i].aie_memory;
      if (memory && (memory->channels.active != replay_[i].active ||
                     memory->channels.responses != replay_[i].responses))
        return false;
    }
    return true;
  }

  void Follow(const clang::FunctionDecl* callee, Args = {}) {
    if (callee && visited_.insert(callee->getCanonicalDecl()).second)
      QueueBody(callee);
  }

  bool VisitCXXMemberCallExpr(clang::CXXMemberCallExpr* call) {
    if (!replay_.empty()) return true;
    const auto* object = call->getImplicitObjectArgument();
    const auto* method = call->getMethodDecl();
    if (!object || !method || !method->getDeclName().isIdentifier())
      return true;
    const auto kind = ClassifyTapaType(object->getType());
    if (!IsStream(kind)) return true;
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
    // Clang visits a lambda both at its definition and through operator().
    // Only concrete declarations occupy storage, once per specialization.
    if (var->isLocalVarDecl() && !var->isStaticLocal() &&
        !var->getDeclContext()->isDependentContext() &&
        !type->isDependentType() && !type->isIncompleteType() &&
        type->isConstantSizeType() && visited_.insert(var).second) {
      bytes +=
          static_cast<uint64_t>(ctx_.getTypeSizeInChars(type).getQuantity());
    }
    return true;
  }

  // A recognized field consumes its direct reference to the port.
  // Every other use can hand the full interface to a helper.
  bool TraverseMemberExpr(clang::MemberExpr* member,
                          DataRecursionQueue* queue = nullptr) {
    const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(
        member->getBase()->IgnoreParenImpCasts());
    if (auto* use = Memory(ref)) {
      const auto* id = member->getMemberDecl()->getIdentifier();
      for (const auto& [name, direction, writes] : kAsyncChannels) {
        if (!id || id->getName() != name) continue;
        use->active[writes] = true;
        if (writes && IsInputStream(direction)) use->responses = true;
        return true;
      }
    }
    return CallVisitor<KernelVisitor>::TraverseMemberExpr(member, queue);
  }

  bool VisitDeclRefExpr(clang::DeclRefExpr* ref) {
    if (auto* use = Memory(ref)) {
      // A reference to the whole interface may use every channel in a helper.
      use->active = {true, true};
      use->responses = true;
    }
    return true;
  }

 private:
  AieMemory::Channels* Memory(const clang::DeclRefExpr* ref) {
    if (!ref) return nullptr;
    const auto* param = llvm::dyn_cast<clang::ParmVarDecl>(ref->getDecl());
    if (!param || param->getDeclContext() != def_) return nullptr;
    auto* memory = task_.Parameter(param).aie_memory;
    if (!memory) return nullptr;
    return replay_.empty() ? &memory->channels
                           : &replay_[param->getFunctionScopeIndex()];
  }

  std::vector<AieMemory::Channels> replay_;
  const clang::FunctionDecl* def_;
  const TaskModel& task_;
  const clang::ASTContext& ctx_;
  std::set<const clang::Decl*> visited_;
};

// The ports of a mover (tapa/base/mover.h) serving one direction of the AI
// Engine task's async_mmap port `memory`: a write request and its data share
// the request channel.
std::vector<Port> MoverPorts(const Port& memory, bool writes, bool responses) {
  // Both the write header and a data element occupy whole transfers.
  constexpr uint64_t kBurstBits = 128;
  const bool burst = !writes || memory.width > kBurstBits;
  std::vector<Port> ports{
      {"mem", TapaKind::kAsyncMmap, memory.element, memory.width},
      {"requests", TapaKind::kIStream, burst ? "tapa::burst" : memory.element,
       burst ? kBurstBits : memory.width}};
  if (!writes) {
    ports.push_back({"data", TapaKind::kOStream, memory.element, memory.width});
  } else if (responses) {
    ports.push_back({"responses", TapaKind::kOStream, "uint32_t", 32});
  }
  return ports;
}

void CheckAiePorts(const clang::FunctionDecl* def, const TaskModel& task) {
  const auto& ctx = def->getASTContext();
  for (const clang::ParmVarDecl* param : def->parameters()) {
    const auto& port = task.Parameter(param);
    const auto kind = port.kind;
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
    if (!port.width) continue;  // Already diagnosed at the definition.
    if (IsAsyncMmap(kind)) {
      // A memory beat holds a whole number of AI Engine words. The AXI
      // size field encodes up to 128 bytes per beat.
      if (port.width < 32 || port.width > 1024 ||
          (port.width & (port.width - 1)) != 0) {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         param->getLocation(),
                         "async_mmap '%0' of AI Engine task '%1' has %2-bit "
                         "elements. Use a power-of-two width from 32 to 1024 "
                         "bits")
            << param->getNameAsString() << task.name << port.width;
      }
      continue;
    }
    if (!IsStreamInterface(kind)) continue;
    if (port.width % 32 != 0) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "stream '%0' of AI Engine task '%1' carries %2-bit "
                       "elements; an AI Engine stream element must be a "
                       "multiple of 32 bits, so pack narrower data into a "
                       "tapa::vec_t or a wider integer")
          << param->getNameAsString() << task.name << port.width;
    }
  }
}

}  // namespace

bool CanShareAieMovers(const clang::FunctionDecl* def, const TaskModel& task) {
  // No splice is needed unless the owner actually generated a mover.
  return std::any_of(task.ports.begin(), task.ports.end(),
                     [](const Port& p) {
                       return p.UsedMover(false) || p.UsedMover(true);
                     }) &&
         KernelVisitor(def, task).SameMovers();
}

void ProgramBuilder::FillAieTask(Function& task,
                                 const clang::FunctionDecl* def) {
  CheckAiePorts(def, task);
  if (!task.IsAieKernel()) return;
  KernelVisitor kernel(def, task);
  kernel.Follow(def);
  kernel.TraverseBodies();
  task.aie_stack_bytes =
      static_cast<uint32_t>(std::min<uint64_t>(kernel.bytes, UINT32_MAX));
  for (const auto& port : task.ports) {
    for (const bool writes : {false, true}) {
      if (!port.UsedMover(writes)) continue;
      auto& mover = port.aie_memory->movers[writes];
      mover.readable_name = mover.name;
      mover.ports =
          MoverPorts(port, writes, port.aie_memory->channels.responses);
      // A mover is self-contained. If the header defines it in multiple
      // TUs, HLS must compile just one copy of the generated top function.
      const auto& owner = task.MoverOwner();
      by_name_.emplace(mover.name,
                       Entry{mover, owner.shared ? owner.tu : nullptr});
    }
  }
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
        QueueBody(func);
      }
      return *it->second;
    }

    void EnterBody(const clang::FunctionDecl* def) {
      auto& parameters = Bind(def);
      aliases.clear();
      for (const auto* param : def->parameters())
        aliases[param] = {&parameters[param->getFunctionScopeIndex()],
                          std::nullopt};
    }

    // Follow casts, stream subscripts and local aliases by declaration.
    std::optional<Selection> PortOf(const clang::Expr* expr) const {
      const auto source = GetNamedSource(expr);
      if (!source) return std::nullopt;
      const auto it = aliases.find(source->decl);
      if (it == aliases.end()) return std::nullopt;
      auto selection = it->second;
      if (source->indexed) selection.lane = source->index;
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
        if (IsStream(kind)) {
          visitor.Bind(func);
          break;
        }
      }
    }
  }
  for (const auto& [def, task] : leaves) leaves_[task] = &visitor.Bind(def);
  visitor.TraverseBodies();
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
}

bool StreamCloses::Closed(const Endpoint& producer) const {
  const auto leaf = leaves_.find(producer.task);
  if (leaf == leaves_.end()) return false;
  const auto [position, lane] = producer.port;
  const auto param = leaf->second->find(position);
  if (param == leaf->second->end()) return false;
  const auto& closed = param->second.closed;
  return closed.count(std::nullopt) || closed.count(lane);
}

}  // namespace tapa::cc
