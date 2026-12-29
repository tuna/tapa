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
  virtual bool VisitReturnStmt(clang::ReturnStmt*) { return true; }
  virtual bool VisitVarDecl(clang::VarDecl*) { return true; }
  virtual bool VisitDeclRefExpr(clang::DeclRefExpr*) { return true; }

  // A nested lambda returns to its own caller. Pair the body scopes on
  // Clang's statement stack so nesting costs no extra C++ recursion.
  llvm::SmallVector<const clang::Stmt*, 2> lambda_bodies;
  bool VisitLambdaExpr(clang::LambdaExpr* lambda) {
    lambda_bodies.push_back(lambda->getBody());
    return true;
  }
  bool dataTraverseStmtPost(clang::Stmt* stmt) {
    if (llvm::isa<clang::LambdaExpr>(stmt)) lambda_bodies.pop_back();
    return true;
  }

  // A body analysis can skip a member's base or a discarded branch.
  virtual bool TraverseMemberExpr(clang::MemberExpr* member,
                                  DataRecursionQueue* queue = nullptr) {
    return RecursiveASTVisitor::TraverseMemberExpr(member, queue);
  }

  using Args = llvm::ArrayRef<clang::Expr*>;
  explicit AstVisitor(const clang::ASTContext& ctx) : ctx(ctx) {}
  const clang::ASTContext& ctx;

  virtual void Follow(const clang::FunctionDecl*, Args,
                      const clang::CallExpr* = nullptr) {}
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
    Follow(callee, args, call);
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
      : AstVisitor(def->getASTContext()),
        channels(task.ports.size()),
        def_(def),
        task_(task) {}

  llvm::SmallVector<AieMemory::Channels, 8> channels;
  uint64_t bytes = 0;

  void EnterBody(const clang::FunctionDecl* def) override { current_ = def; }

  bool SelectBranch(clang::IfStmt* stmt) override {
    // Even a discarded arm must have valid nondependent names. Clang
    // can drop that arm from an instantiation, so check its pattern.
    if (const auto* pattern = current_->getTemplateInstantiationPattern())
      syntax_.insert(pattern);
    else if (active_ && IsLiteral(stmt->getCond()))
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

  void Follow(const clang::FunctionDecl* callee, Args = {},
              const clang::CallExpr* = nullptr) override {
    if (callee && visited_.insert(callee->getCanonicalDecl()).second)
      QueueBody(callee);
  }

  void MemberCall(clang::CXXMemberCallExpr* call, llvm::StringRef op) override {
    // A host stream method can poll its own status. Only calls from
    // outside that implementation constrain the device interface.
    if (const char* problem = AieStreamOpProblem(op, call->getNumArgs());
        problem && call->getImplicitObjectArgument() &&
        current_->getDeclContext() !=
            call->getDirectCallee()->getDeclContext() &&
        IsStream(ClassifyTapaType(call->getObjectType())) &&
        reported_.insert(call->getExprLoc()).second) {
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
    return task_.Parameter(param).aie_memory
               ? &channels[param->getFunctionScopeIndex()]
               : nullptr;
  }

  const clang::FunctionDecl* def_;
  const TaskModel& task_;
  std::set<clang::SourceLocation> reported_;
  bool active_ = true;
  const clang::FunctionDecl* current_ = def_;
  llvm::SmallSetVector<const clang::FunctionDecl*, 4> syntax_;
  llvm::SmallPtrSet<const clang::Decl*, 8> visited_;
};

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

bool ProgramBuilder::TuIndex::BindInterface(const Binding& source,
                                            const clang::FunctionDecl* def) {
  auto& task = source.task;
  const bool owner = task.tu == &unit;
  // A combined parse already indexed these exact AST nodes.
  if (!index_ && !task.CheckInterface(def, owner)) return false;
  if (!task.IsAieKernel() || !def->isThisDeclarationADefinition()) return true;
  if (!owner && llvm::none_of(task.ports,
                              [](const auto& port) { return port.aie_memory; }))
    return true;
  KernelVisitor kernel(def, task);
  if (owner) {
    kernel.Analyze();
    task.aie_stack_bytes =
        static_cast<uint32_t>(std::min<uint64_t>(kernel.bytes, UINT32_MAX));
  } else {
    // Only the kernel body can name its parameters. A helper sees the
    // complete interface at the call site.
    kernel.TraverseStmt(def->getBody());
  }
  const auto* site = source.decl ? Definition(task.MoverOwner()) : nullptr;
  for (const auto& [port, current, param] :
       llvm::zip(task.ports, kernel.channels, def->parameters())) {
    auto* memory = port.aie_memory;
    if (!memory) continue;
    if (site) mover_sites.push_back({param, port, site->decl});
    if (!memory->observed) {
      memory->channels = current;
      memory->observed = true;
    } else if (memory->channels.active != current.active ||
               memory->channels.responses != current.responses) {
      DeclError(def,
                "AI Engine task '%0' uses different channels of '%1' across "
                "translation units; shared kernels must rewrite identically")
          << task.readable_name << port.name;
    }
  }
  return true;
}

void ProgramBuilder::FillAieTask(Function& task,
                                 const clang::FunctionDecl* def) {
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
    llvm::SmallDenseMap<const clang::Stmt*, unsigned> results;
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
      auto& slots = *it->second;
      while (slots.size() < func->getNumParams()) {
        slots.push_back(graph.slots_.size());
        graph.slots_.push_back({false, {}});
      }
      return slots;
    }

    void EnterBody(const clang::FunctionDecl* def) override {
      const auto& slots = Bind(def);
      aliases.clear();
      results.clear();
      for (const auto* param : def->parameters())
        aliases[param].emplace_back(slots[param->getFunctionScopeIndex()],
                                    std::nullopt);
    }

    unsigned Result(const clang::Stmt* site) {
      auto [it, fresh] = results.try_emplace(site, graph.slots_.size());
      if (fresh) graph.slots_.push_back({true, {}});
      return it->second;
    }

    // A run-time choice can close either stream. Keep distinct lanes
    // through copies and helpers, including a selection before indexing.
    Ports PortsOf(const clang::Expr* expr,
                  const clang::Expr* subscript = nullptr) {
      const auto source = GetNamedSource(expr, &ctx, /*receiver=*/true);
      if (!source || !IsStream(source->kind)) return {};
      if (source->subscript) subscript = source->subscript;
      if (const auto* choice =
              llvm::dyn_cast<clang::ConditionalOperator>(source->object)) {
        auto ports = PortsOf(choice->getTrueExpr(), subscript);
        for (const auto& port : PortsOf(choice->getFalseExpr(), subscript))
          if (!llvm::is_contained(ports, port)) ports.push_back(port);
        return ports;
      }
      Ports ports;
      if (const auto* call = llvm::dyn_cast<clang::CallExpr>(source->object)) {
        ports.emplace_back(Result(call), std::nullopt);
      } else {
        ports = aliases.lookup(source->Declaration());
      }
      if (subscript && !ports.empty()) {
        const auto lane = FixedLane(source->object, subscript, ctx);
        for (auto& port : ports) port.second = lane;
      }
      return ports;
    }

    bool VisitReturnStmt(clang::ReturnStmt* stmt) override {
      for (auto port : PortsOf(stmt->getRetValue())) {
        if (lambda_bodies.empty())
          graph.returns_.push_back(port);
        else
          graph.slots_[Result(lambda_bodies.back())].inputs.push_back(
              {port, std::nullopt});
      }
      return true;
    }

    bool VisitVarDecl(clang::VarDecl* var) override {
      if (auto ports = PortsOf(var->getInit()); !ports.empty())
        aliases[var] = std::move(ports);
      return true;
    }

    void MemberCall(clang::CXXMemberCallExpr* call,
                    llvm::StringRef op) override {
      if (IsClose(op))
        for (auto port : PortsOf(call->getImplicitObjectArgument()))
          graph.closes_.push_back(port);
    }

    void Follow(const clang::FunctionDecl* callee, Args args,
                const clang::CallExpr* site) override {
      std::optional<unsigned> result;
      if (auto it = results.find(site); it != results.end()) {
        result = it->second;
        // Captures refer to the enclosing body. Formal arguments still
        // bind separately at each call of this lambda.
        if (const auto* method = llvm::dyn_cast<clang::CXXMethodDecl>(callee);
            method && method->getParent()->isLambda()) {
          const auto captures =
              Result(method->getParent()->getLambdaCallOperator()->getBody());
          graph.slots_[*result].inputs.push_back(
              {{captures, std::nullopt}, std::nullopt});
        }
      }
      for (unsigned i = 0; i < callee->getNumParams() && i < args.size(); ++i)
        for (auto source : PortsOf(args[i]))
          graph.slots_[Bind(callee)[i]].inputs.push_back({source, result});
    }
  } visitor(*this, tu.ctx);

  // A helper's only caller may be in a different source file. Include
  // separately instantiated specializations as well as written functions.
  for (const auto* funcs : {&tu.file_funcs, &tu.instantiated}) {
    for (const auto* func : *funcs) {
      if (!func->isExternallyVisible() || func->isDependentContext() ||
          !func->hasBody())
        continue;
      if (HasStreamParameter(func)) visitor.Bind(func);
    }
  }
  for (const auto* task : tu.unit.owned)
    if (task->level == TaskLevel::kLower && task->target == SynthTarget::HLS)
      leaves_[task] = &visitor.Bind(tu.Definition(*task)->decl);
  visitor.TraverseBodies();
}

void ProgramBuilder::StreamCloses::Resolve() {
  // A returned parameter binds only the result of its own call. Resolve
  // those aliases first, then a close can follow ordinary input edges.
  std::set<PortIndex> returned;
  for (bool returning : {true, false}) {
    auto& pending = returning ? returns_ : closes_;
    auto& seen = returning ? returned : closed_;
    while (!pending.empty()) {
      const auto port = pending.back();
      pending.pop_back();
      if (!seen.insert(port).second) continue;
      const auto& slot = slots_[port.first];
      for (auto [source, result] : slot.inputs) {
        if (port.second) source.second = port.second;
        if (!returning || slot.local) {
          pending.push_back(source);
        } else if (result) {
          slots_[*result].inputs.push_back({source, std::nullopt});
          // A caller may already have forwarded this result, including
          // through a recursive helper or a separate translation unit.
          for (auto it = returned.lower_bound({*result, std::nullopt});
               it != returned.end() && it->first == *result; ++it)
            pending.emplace_back(source.first,
                                 it->second ? it->second : source.second);
        }
      }
    }
  }
}

bool ProgramBuilder::StreamCloses::Closed(const Endpoint& producer) const {
  const auto leaf = leaves_.find(producer.task);
  if (leaf == leaves_.end()) return false;
  const auto slot = (*leaf->second)[producer.port.first];
  return closed_.count({slot, producer.port.second}) ||
         closed_.count({slot, std::nullopt});
}

}  // namespace tapa::cc
