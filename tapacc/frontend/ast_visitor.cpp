#include <algorithm>
#include <cstdint>
#include <deque>
#include <optional>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/DeclCXX.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/Mangle.h"
#include "clang/AST/RecursiveASTVisitor.h"
#include "clang/Basic/SourceManager.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SetVector.h"
#include "llvm/ADT/SmallPtrSet.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringSwitch.h"

#include "build_program.h"
#include "classify.h"
#include "diag.h"
#include "discover.h"
#include "program_builder.h"

namespace tapa::cc {

namespace {

// Share one instantiation of Clang's visitor across declaration collection
// and both AI Engine checks. Its statement queue keeps deeply nested
// expressions off the C++ call stack.
class AstVisitor : public clang::RecursiveASTVisitor<AstVisitor> {
 public:
  virtual ~AstVisitor() = default;

  virtual bool VisitFunctionDecl(clang::FunctionDecl*) { return true; }
  virtual bool VisitExplicitInstantiationDecl(
      clang::ExplicitInstantiationDecl*) {
    return true;
  }
  virtual bool VisitVarDecl(clang::VarDecl*) { return true; }
  virtual bool VisitDeclRefExpr(clang::DeclRefExpr*) { return true; }

  // A body analysis can skip a member's base or a discarded branch.
  virtual bool TraverseMemberExpr(clang::MemberExpr* member,
                                  DataRecursionQueue* queue = nullptr) {
    return RecursiveASTVisitor::TraverseMemberExpr(member, queue);
  }

  using Args = llvm::ArrayRef<clang::Expr*>;
  explicit AstVisitor(const clang::ASTContext& ctx) : ctx(ctx) {}
  const clang::ASTContext& ctx;

  virtual void Follow(const clang::FunctionDecl*, Args) {}
  virtual void EnterBody(const clang::FunctionDecl*) {}
  virtual bool SelectBranch(clang::IfStmt*) { return true; }
  virtual void MemberCall(clang::CXXMemberCallExpr*, llvm::StringRef) {}

  virtual bool VisitCallExpr(clang::CallExpr* call) {
    const auto* callee = call->getDirectCallee();
    if (!callee) return true;
    Args args(call->getArgs(), call->getNumArgs());
    // Member operators (including lambdas) put their object before the
    // arguments that correspond to formal parameters.
    const auto* method = llvm::dyn_cast<clang::CXXMethodDecl>(callee);
    if (llvm::isa<clang::CXXOperatorCallExpr>(call) && method &&
        method->isImplicitObjectMemberFunction())
      args = args.drop_front();
    Follow(callee, args);
    if (method && method->getDeclName().isIdentifier())
      if (auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(call))
        MemberCall(member, method->getName());
    return true;
  }

  bool VisitCXXConstructExpr(clang::CXXConstructExpr* call) {
    Follow(call->getConstructor(), {call->getArgs(), call->getNumArgs()});
    return true;
  }

  // A constexpr if still executes its initializer. Its discarded arm
  // needs no stack or movers and cannot close or forward a stream.
  bool TraverseIfStmt(clang::IfStmt* stmt,
                      DataRecursionQueue* queue = nullptr) {
    if (stmt->isConstexpr() && SelectBranch(stmt)) {
      if (const auto active = stmt->getNondiscardedCase(ctx))
        return TraverseStmt(stmt->getInit(), queue) &&
               TraverseStmt(stmt->getConditionVariableDeclStmt(), queue) &&
               TraverseStmt(*active, queue);
    }
    return RecursiveASTVisitor::TraverseIfStmt(stmt, queue);
  }

  // A fresh callee waits until the current body has been visited. A long
  // chain of helpers then consumes no extra C++ call stack.
  void QueueBody(const clang::FunctionDecl* func) {
    const clang::FunctionDecl* def = nullptr;
    if (func->hasBody(def)) work_.push_back(def);
  }

  void TraverseBodies() {
    while (!work_.empty()) {
      const auto* def = work_.front();
      work_.pop_front();
      EnterBody(def);
      if (const auto* ctor = llvm::dyn_cast<clang::CXXConstructorDecl>(def)) {
        for (const auto* init : ctor->inits()) TraverseStmt(init->getInit());
      }
      TraverseStmt(def->getBody());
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
  return llvm::StringSwitch<const char*>(op)
      .Cases({"close", "try_close", "open", "try_open", "eot", "try_eot"},
             "AI Engine streams carry no end-of-transmission token; loop "
             "over an element count instead")
      .Cases({"peek", "try_peek", "empty", "full"},
             "AI Engine streams are blocking and expose no occupancy; use "
             "the blocking read() and write()")
      .Default(nullptr);
}

// The AI Engine compiler inlines callees and constructors into the kernel.
// Check stream operations and count local storage once per definition.
// Only the kernel's formal memory ports can name PL movers.
class KernelVisitor final : public AstVisitor {
 public:
  KernelVisitor(const clang::FunctionDecl* def, const TaskModel& task)
      : AstVisitor(def->getASTContext()), def_(def), task_(task) {}

  uint64_t bytes = 0;

  void EnterBody(const clang::FunctionDecl* def) override { current_ = def; }

  bool SelectBranch(clang::IfStmt* stmt) override {
    // Even a discarded arm must have valid nondependent names. Clang
    // can drop that arm from an instantiation, so check its pattern.
    if (const auto* pattern = current_->getTemplateInstantiationPattern())
      syntax_.insert(pattern);
    else if (active_ && IsLiteralCondition(stmt))
      syntax_.insert(current_);
    else
      return false;
    return active_;
  }

  void Analyze() {
    Follow(def_);
    TraverseBodies();
    // Check source last. Shared callees have already contributed storage.
    active_ = false;
    for (size_t i = 0; i < syntax_.size(); ++i) {
      QueueBody(syntax_[i]);
      TraverseBodies();
    }
  }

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

  void Follow(const clang::FunctionDecl* callee, Args = {}) override {
    if (callee && visited_.insert(callee->getCanonicalDecl()).second)
      QueueBody(callee);
  }

  void MemberCall(clang::CXXMemberCallExpr* call, llvm::StringRef op) override {
    if (!replay_.empty()) return;
    const auto* object = call->getImplicitObjectArgument();
    if (!object || !IsStream(ClassifyTapaType(object->getType()))) return;
    if (const char* problem = AieStreamOpProblem(op, call->getNumArgs());
        problem && reported_.insert(call->getExprLoc()).second) {
      ErrorAt(ctx, call->getExprLoc(),
              "'%0' in AI Engine task '%1' has no AI Engine form: %2")
          << op << task_.name << problem;
    }
  }

  bool VisitVarDecl(clang::VarDecl* var) override {
    const clang::QualType type = var->getType();
    // Clang visits a lambda both at its definition and through operator().
    // Only concrete declarations occupy storage, once per specialization.
    if (active_ && var->isLocalVarDecl() && !var->isStaticLocal() &&
        !var->getDeclContext()->isDependentContext() &&
        !type->isDependentType() && !type->isIncompleteType() &&
        type->isConstantSizeType() && visited_.insert(var).second) {
      bytes +=
          static_cast<uint64_t>(ctx.getTypeSizeInChars(type).getQuantity());
    }
    return true;
  }

  // A recognized field consumes its direct reference to the port.
  // Every other use can hand the full interface to a helper.
  bool TraverseMemberExpr(clang::MemberExpr* member,
                          DataRecursionQueue* queue) override {
    const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(
        member->getBase()->IgnoreParenImpCasts());
    if (auto* use = Memory(ref)) {
      const auto* id = member->getMemberDecl()->getIdentifier();
      for (const auto& [name, payload, writes] : kAsyncChannels) {
        if (!id || id->getName() != name) continue;
        use->active[writes] = true;
        if (payload == AsyncPayload::kResponse) use->responses = true;
        return true;
      }
    }
    return AstVisitor::TraverseMemberExpr(member, queue);
  }

  bool VisitDeclRefExpr(clang::DeclRefExpr* ref) override {
    if (auto* use = Memory(ref)) {
      // A reference to the whole interface may use every channel in a helper.
      use->active = {true, true};
      use->responses = true;
    }
    return true;
  }

 private:
  AieMemory::Channels* Memory(const clang::DeclRefExpr* ref) {
    if (!active_ || !ref) return nullptr;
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
  std::set<clang::SourceLocation> reported_;
  bool active_ = true;
  const clang::FunctionDecl* current_ = def_;
  llvm::SmallSetVector<const clang::FunctionDecl*, 4> syntax_;
  llvm::SmallPtrSet<const clang::Decl*, 8> visited_;
};

void CheckAiePorts(const clang::FunctionDecl* def, const TaskModel& task) {
  for (const clang::ParmVarDecl* param : def->parameters()) {
    const auto& port = task.Parameter(param);
    const auto kind = port.kind;
    if (IsAsyncMmap(kind)) {
      if (!port.width) continue;  // Already diagnosed at the definition.
      // A memory beat holds a whole number of AI Engine words. The AXI
      // size field encodes up to 128 bytes per beat.
      if (port.width < 32 || port.width > 1024 ||
          (port.width & (port.width - 1)) != 0) {
        DeclError(param,
                  "async_mmap '%0' of AI Engine task '%1' has %2-bit "
                  "elements. Use a power-of-two width from 32 to 1024 "
                  "bits")
            << param->getNameAsString() << task.name << port.width;
      }
    } else if (IsMmapInterface(kind)) {
      // An upper task can hand an mmap to each child as its own async_mmap.
      if (task.level == TaskLevel::kUpper && kind == TapaKind::kMmap) continue;
      DeclError(param,
                "AI Engine task '%0' takes the memory port '%1'; an AI "
                "Engine task reaches memory through a "
                "'tapa::async_mmap<T>&' port, which TAPA serves from "
                "the PL (an upper task may also hand on a "
                "'tapa::mmap<T>')")
          << task.name << param->getNameAsString();
    } else if (IsStreamInterface(kind) && port.width % 32 != 0) {
      DeclError(param,
                "stream '%0' of AI Engine task '%1' carries %2-bit "
                "elements; an AI Engine stream element must be a "
                "multiple of 32 bits, so pack narrower data into a "
                "tapa::vec_t or a wider integer")
          << param->getNameAsString() << task.name << port.width;
    }
  }
}

}  // namespace

bool IsExternalFreeFunction(const clang::FunctionDecl* func) {
  // isGlobal() also holds for static member functions.
  return func->isGlobal() && !llvm::isa<clang::CXXMethodDecl>(func);
}

std::vector<const clang::FunctionDecl*> CollectSourceFunctions(
    const clang::ASTContext& ctx, const std::set<clang::FileID>& files,
    std::vector<const clang::FunctionDecl*>* instantiated, CallCheck check) {
  struct Collector final : AstVisitor {
    Collector(const clang::ASTContext& ctx,
              const std::set<clang::FileID>& files,
              std::vector<const clang::FunctionDecl*>* instantiated,
              CallCheck check)
        : AstVisitor(ctx),
          files(files),
          instantiated(instantiated),
          check(check) {}

    bool SelectBranch(clang::IfStmt*) override { return false; }
    const std::set<clang::FileID>& files;
    std::vector<const clang::FunctionDecl*>* instantiated;
    CallCheck check;
    std::vector<const clang::FunctionDecl*> decls{};

    bool VisitCallExpr(clang::CallExpr* call) override {
      if (check) check(*call);
      return true;
    }

    bool VisitFunctionDecl(clang::FunctionDecl* func) override {
      if (!func->isImplicit() && !func->isDefaulted() && !func->isDeleted() &&
          InSource(func))
        decls.push_back(func);
      return true;
    }

    bool VisitExplicitInstantiationDecl(
        clang::ExplicitInstantiationDecl* decl) override {
      if (!instantiated || decl->isExternTemplate() || !InSource(decl))
        return true;
      const auto* spec = decl->getSpecialization();
      if (const auto* func = llvm::dyn_cast<clang::FunctionDecl>(spec)) {
        instantiated->push_back(func);
      } else if (const auto* record =
                     llvm::dyn_cast<clang::CXXRecordDecl>(spec)) {
        for (const auto* method : record->methods())
          instantiated->push_back(method);
      }
      return true;
    }

    bool InSource(const clang::Decl* decl) const {
      const auto& sm = ctx.getSourceManager();
      const auto loc = decl->getLocation();
      return loc.isValid() &&
             files.count(sm.getFileID(sm.getExpansionLoc(loc)));
    }
  } collector{ctx, files, instantiated, check};
  collector.TraverseDecl(ctx.getTranslationUnitDecl());
  return std::move(collector.decls);
}

bool ProgramBuilder::CanShareAieMovers(const clang::FunctionDecl* def,
                                       const TaskModel& task) {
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
  kernel.Analyze();
  task.aie_stack_bytes =
      static_cast<uint32_t>(std::min<uint64_t>(kernel.bytes, UINT32_MAX));
  for (const auto& port : task.ports) {
    for (const bool writes : {false, true}) {
      if (!port.UsedMover(writes)) continue;
      auto& mover = port.aie_memory->movers[writes];
      mover.readable_name = mover.name;
      mover.ports = port.MoverPorts(writes);
      // A mover is self-contained. If the header defines it in multiple
      // TUs, HLS must compile just one copy of the generated top function.
      const auto& owner = task.MoverOwner();
      by_name_.emplace(mover.name,
                       Entry{mover, owner.shared ? &owner : nullptr});
    }
  }
}

void ProgramBuilder::StreamCloses::Collect(const TuIndex& tu) {
  struct Visitor final : AstVisitor {
    Visitor(StreamCloses& graph, clang::ASTContext& ctx)
        : AstVisitor(ctx), graph(graph), names(ctx) {}
    StreamCloses& graph;
    clang::ASTNameGenerator names;
    llvm::SmallDenseMap<const clang::FunctionDecl*, Parameters*> seen;
    Parameters* current = nullptr;
    using Ports = llvm::SmallVector<PortIndex, 1>;
    llvm::SmallDenseMap<const clang::ValueDecl*, Ports> aliases;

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
      // A later declaration of a linked symbol must keep earlier edges.
      auto& callers = it->second->callers;
      if (callers.size() < func->getNumParams())
        callers.resize(func->getNumParams());
      return *it->second;
    }

    void EnterBody(const clang::FunctionDecl* def) override {
      current = &Bind(def);
      aliases.clear();
      for (const auto* param : def->parameters())
        aliases[param].emplace_back(param->getFunctionScopeIndex(),
                                    std::nullopt);
    }

    // A run-time choice can close either stream. Keep distinct lanes
    // through copies and helpers, including a selection before indexing.
    Ports PortsOf(const clang::Expr* expr,
                  const clang::Expr* subscript = nullptr) const {
      auto source = GetNamedSource(expr, &ctx);
      // A close follows the result of a comma or write. An invoke
      // argument must not discard the operation that produced the handle.
      while (source && IsStream(source->kind)) {
        if (source->subscript) subscript = source->subscript;
        if (const auto* comma =
                llvm::dyn_cast<clang::BinaryOperator>(source->object);
            comma && comma->getOpcode() == clang::BO_Comma) {
          source = GetNamedSource(comma->getRHS(), &ctx);
          continue;
        }
        const auto* call = llvm::dyn_cast<clang::CallExpr>(source->object);
        if (!call) break;
        const auto* method = llvm::dyn_cast_or_null<clang::CXXMethodDecl>(
            call->getDirectCallee());
        if (!method || !method->isImplicitObjectMemberFunction()) break;
        const auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
        const auto op = method->getOverloadedOperator();
        const auto owner =
            ClassifyTapaType(method->getFunctionObjectParameterType());
        if (op == clang::OO_Subscript && member && member->getNumArgs() == 1 &&
            IsChannelArray(owner)) {
          subscript = member->getArg(0);
        } else if (op != clang::OO_LessLess || owner != TapaKind::kOStream) {
          break;
        }
        source = GetNamedSource(
            member ? member->getImplicitObjectArgument() : call->getArg(0),
            &ctx);
      }
      if (!source) return {};
      const auto* decl = source->Declaration();
      if (const auto* choice =
              llvm::dyn_cast<clang::ConditionalOperator>(source->object)) {
        auto ports = PortsOf(choice->getTrueExpr(), subscript);
        for (const auto& port : PortsOf(choice->getFalseExpr(), subscript))
          if (!llvm::is_contained(ports, port)) ports.push_back(port);
        return ports;
      }
      auto ports = aliases.lookup(decl);
      if (subscript && !ports.empty()) {
        const auto lane = FixedLane(decl, subscript);
        for (auto& port : ports) port.second = lane;
      }
      return ports;
    }

    bool VisitVarDecl(clang::VarDecl* var) override {
      if (auto ports = PortsOf(var->getInit()); !ports.empty())
        aliases[var] = std::move(ports);
      return true;
    }

    void MemberCall(clang::CXXMemberCallExpr* call,
                    llvm::StringRef op) override {
      if (op == "close" || op == "try_close")
        for (auto port : PortsOf(call->getImplicitObjectArgument()))
          graph.pending_.emplace_back(current, port);
    }

    void Follow(const clang::FunctionDecl* callee, Args args) override {
      for (unsigned i = 0; i < callee->getNumParams() && i < args.size(); ++i)
        for (auto source : PortsOf(args[i]))
          Bind(callee).callers[i].emplace_back(current, source);
    }
  } visitor(*this, tu.ctx);

  // A helper's only caller may be in a different source file. Include
  // separately instantiated specializations as well as written functions.
  for (const auto* funcs : {&tu.file_funcs, &tu.instantiated}) {
    for (const auto* func : *funcs) {
      if (!func->isExternallyVisible() || func->isDependentContext() ||
          !func->hasBody())
        continue;
      if (llvm::any_of(func->parameters(), [](const auto* param) {
            return IsStream(ClassifyTapaType(param));
          }))
        visitor.Bind(func);
    }
  }
  for (const auto* task : tu.unit.owned)
    if (task->level == TaskLevel::kLower && task->target == SynthTarget::HLS)
      leaves_[task] = &visitor.Bind(tu.Definition(*task)->decl);
  visitor.TraverseBodies();
}

void ProgramBuilder::StreamCloses::Resolve() {
  // Each formal lane reaches its callers once, even in recursive helpers.
  while (!pending_.empty()) {
    const auto [function, port] = pending_.back();
    pending_.pop_back();
    if (!function->closed.insert(port).second) continue;
    const auto& [position, lane] = port;
    for (auto [caller, source] : function->callers[position]) {
      if (lane) source.second = lane;
      pending_.emplace_back(caller, source);
    }
  }
}

bool ProgramBuilder::StreamCloses::Closed(const Endpoint& producer) const {
  const auto leaf = leaves_.find(producer.task);
  if (leaf == leaves_.end()) return false;
  const auto& closed = leaf->second->closed;
  return closed.count(producer.port) ||
         closed.count({producer.port.first, std::nullopt});
}

}  // namespace tapa::cc
