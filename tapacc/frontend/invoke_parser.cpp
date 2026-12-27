#include "invoke_parser.h"

#include <limits>
#include <optional>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/EvaluatedExprVisitor.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/APSInt.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SmallPtrSet.h"
#include "llvm/Support/JSON.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "discover.h"
#include "program_builder.h"
#include "type_args.h"

namespace tapa::cc {

const Port& Endpoint::Formal() const { return task->ports.at(port.first); }

int64_t Instance::Step() const { return invoke.step; }

std::optional<std::string> Instance::Name() const {
  if (!invoke.name || !invoke.repeat) return invoke.name;
  return *invoke.name + "_" + std::to_string(lane);
}

struct InvokeArguments::Error {
  llvm::StringLiteral format;
  bool show_expr_kind = false;

  void Report(const clang::ASTContext& ctx, const clang::Expr* arg) const {
    auto diag = ErrorAt(ctx, arg->getBeginLoc(), format);
    if (show_expr_kind) diag << arg->getStmtClassName();
  }
};

namespace {

// Whether an evaluated value survives the task graph's 64-bit constant
// form whole. Check before resizing the evaluated integer; otherwise a
// wider constant would serialize with a truthful-looking width and the
// wrong bits.
bool FitsIn64Bits(const clang::Expr::EvalResult& result) {
  const llvm::APSInt& value = result.Val.getInt();
  // Signed values need their sign bit as well.
  return value.isNegative() ? value.getSignificantBits() <= 64
                            : value.getActiveBits() <= 64;
}

// A parameter or a fresh constructor supplies its own endpoint. Every
// other initializer must resolve to an existing channel when used.
std::optional<NamedSource> StreamAlias(const clang::VarDecl* var) {
  if (llvm::isa<clang::ParmVarDecl>(var)) return std::nullopt;
  return GetNamedSource(var->getInit(), &var->getASTContext());
}

constexpr InvokeArguments::Error kIndexedMmap{
    "a region of tapa::mmaps cannot be bound by index; "
    "pass the whole mmaps, which hands each invocation "
    "its next region"};
constexpr InvokeArguments::Error kBadIndex{
    "a channel array element bound to a task port "
    "needs an integer constant index inside the "
    "array; hardware binds one fixed channel"};
constexpr InvokeArguments::Error kWideConstant{
    "integer constant bound to a task port does not "
    "fit the task graph's 64-bit constant form"};
constexpr InvokeArguments::Error kInvalidUtf8{
    "instance name must be valid UTF-8 in the task graph"};
constexpr InvokeArguments::Error kNoStream{
    "a stream argument must name a port of the parent task "
    "or a channel declared in its body"};
constexpr InvokeArguments::Error kOpaqueStream{
    "cannot determine which stream this handle names; construct a channel "
    "directly in the parent task or select a known stream at compile time"};
constexpr InvokeArguments::Error kInvalidSequence{
    "cannot bind this tapa::seq. Use tapa::seq{} or std::move(next) "
    "with a statically selected local counter and a constant start"};
constexpr InvokeArguments::Error kUnbound{
    "cannot bind a %0 here; each invoke argument after the task must "
    "be a stream or mmap channel, a scalar naming a parent task "
    "parameter, or an integer constant",
    /*show_expr_kind=*/true};

// Passing a seq as an rvalue does not copy it. Follow std::move and local
// references to the object whose pos the host increments. A temporary
// has no declaration. Every used sequence needs a known starting value.
std::pair<const clang::VarDecl*, std::optional<int64_t>> SequenceStart(
    const clang::Expr* arg, const clang::FunctionDecl* caller) {
  if (!arg) return {nullptr, 0};  // no replicas
  if (arg->isLValue() || arg->getType().getCVRQualifiers()) return {};
  auto& ctx = caller->getASTContext();
  const clang::VarDecl* object = nullptr;
  llvm::SmallPtrSet<const clang::VarDecl*, 4> seen;
  while (arg) {
    arg = Referent(arg, ctx);
    if (arg->isValueDependent()) break;
    if (const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(arg)) {
      object = llvm::dyn_cast<clang::VarDecl>(ref->getDecl());
      if (!object || object->getDeclContext() != caller ||
          !object->hasLocalStorage() || llvm::isa<clang::ParmVarDecl>(object) ||
          !seen.insert(object).second)
        break;
      arg = object->getInit();
      continue;
    }
    clang::APValue value;
    if (arg->isCXX11ConstantExpr(ctx, &value) && value.isStruct() &&
        value.getStructNumFields() == 1 && value.getStructField(0).isInt() &&
        value.getStructField(0).getInt().isSignedIntN(32))
      return {object, value.getStructField(0).getInt().getSExtValue()};
    break;
  }
  return {};
}

// Type-check the argument as supplied. Following a handle back to its
// queue recovers the endpoint, but can lose a read or write restriction.
bool CanBindChannel(const clang::ASTContext& ctx, TapaKind source,
                    clang::QualType actual, TapaKind target,
                    clang::QualType expected) {
  if (actual.isVolatileQualified()) return false;
  if (IsMmapArray(target)) return ctx.hasSameUnqualifiedType(actual, expected);
  const auto from = TemplateArgType(ElementArgument(actual));
  const auto to = TemplateArgType(ElementArgument(expected));
  if (from.isNull() || to.isNull()) return false;
  const bool same = ctx.hasSameType(from, to);
  if (IsStreamInterface(target)) {
    if (!same || !IsStream(source) || expected.isVolatileQualified())
      return false;
    if (IsFramesPort(source))
      return ctx.hasSameUnqualifiedType(actual, expected);
    if (!IsStreamInstance(source) &&
        IsInputStream(source) != IsInputStream(target))
      return false;
    // Only a mutable formal selects lanes and constructs frame views.
    // A const formal binds the matching base view directly.
    if (expected.isConstQualified())
      return !IsFramesPort(target) &&
             IsChannelArray(source) == IsStreamArrayPort(target) &&
             (!IsChannelArray(source) ||
              IntTemplateArg(actual, 1) == IntTemplateArg(expected, 1));
    return IsChannelArray(source) ? !actual.isConstQualified()
                                  : !IsStreamArrayPort(target);
  }
  if (!IsMmapInterface(source)) return false;
  if (IsAsyncMmap(target)) {
    if (!same || expected.isVolatileQualified() || to.isConstQualified() ||
        to.isVolatileQualified())
      return false;
    // A const reference can only forward existing channels. Creating
    // channels from a plain view or the next region needs a mutable port.
    if (expected.isConstQualified()) return IsAsyncMmap(source);
    return source != TapaKind::kHmap && !actual.isConstQualified();
  }
  // A plain view can add const. Selecting a region advances the cursor.
  return (source != TapaKind::kMmaps || !actual.isConstQualified()) &&
         (same || ctx.hasSameType(from.withConst(), to));
}

// Decode one argument before expanding lanes. Only the owner diagnoses a
// bad binding, after task discovery, arity and target selection.
InvokeArguments::Binding ResolveBinding(const clang::Expr* arg, bool stream,
                                        const clang::FunctionDecl* caller,
                                        clang::QualType type,
                                        InvokeArguments::Names& names) {
  auto& ctx = caller->getASTContext();
  const auto name = [&](const clang::ValueDecl* decl) {
    return &*names.insert(decl->getNameAsString()).first;
  };
  InvokeArguments::Named binding;
  llvm::SmallPtrSet<const clang::VarDecl*, 4> aliases;
  auto source = GetNamedSource(arg, stream ? &ctx : nullptr);
  binding.temporary = stream && source && source->copied_array;
  while (source) {
    const auto* decl = source->Declaration();
    if (source->subscript) {
      if (source->kind == TapaKind::kMmaps) return &kIndexedMmap;
      const auto lane = FixedLane(decl, source->subscript);
      if (!lane || binding.lane) return &kBadIndex;
      binding.lane = lane;
    }
    if (!stream) break;
    if (!decl) return aliases.empty() ? &kUnbound : &kOpaqueStream;
    if (!IsStream(source->kind)) return &kNoStream;
    const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
    if (!var || var->getDeclContext() != caller || var->hasExternalStorage())
      return &kNoStream;
    const auto alias = StreamAlias(var);
    if (!alias) break;
    if (!aliases.insert(var).second) return &kNoStream;
    if (alias->copied_array && !binding.lane && !binding.cursor &&
        var->getIdentifier())
      binding.cursor = name(var);
    source = alias;
  }
  if (stream && !source) return &kUnbound;
  clang::Expr::EvalResult eval;
  if (source) {
    const auto* decl = source->Declaration();
    const auto kind = source->kind;
    if (IsChannelArray(kind)) binding.channels = ArraySize(decl);
    // A local copy or same-named global cannot stand in for a parameter.
    if (const auto* own = llvm::dyn_cast<clang::ParmVarDecl>(decl);
        own && own->getDeclContext() == caller) {
      if (stream && !IsStreamInterface(kind)) return &kNoStream;
      binding.declaration = own->getFunctionScopeIndex();
      return binding;
    }
    if (stream && !IsStreamInstance(kind)) return &kNoStream;
    binding.declaration = name(decl);
    binding.depth = StreamDepth(decl, kind);
    // Only language constants may fold from a declaration.
    if (stream || binding.lane ||
        !arg->getType()->isIntegralOrEnumerationType() ||
        !arg->isCXX11ConstantExpr(ctx, &eval.Val) || !eval.Val.isInt())
      return binding;
  } else if (!arg->EvaluateAsInt(eval, ctx)) {
    return &kUnbound;
  }
  if (!FitsIn64Bits(eval)) return &kWideConstant;
  const ScalarType dest(ctx, type);
  InvokeArguments::Constant value{dest.Width(), {}};
  if (value.Fits())
    value.bits = dest.Convert(eval.Val.getInt(), arg->getType());
  return value;
}

}  // namespace

InvokeArguments::InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                                 const clang::FunctionDecl* caller,
                                 const clang::FunctionDecl* callee,
                                 Positions& positions, Names& names,
                                 Operands* operands) {
  auto& ctx = caller->getASTContext();
  const unsigned arity = invoke->getNumArgs();
  const auto* method = invoke->getMethodDecl();
  const auto* primary = method->getPrimaryTemplate();
  const auto* spec = method->getTemplateSpecializationArgs();
  // Only mode and count precede the callable type. Inspect the overload's
  // parameters: with an empty Args pack, a name length in the flattened
  // argument list can otherwise look like an explicit count.
  const auto number = [&](unsigned i) -> std::optional<int64_t> {
    if (!primary || !spec) return std::nullopt;
    const auto params = primary->getTemplateParameters()->asArray();
    const auto args = spec->asArray();
    if (i >= params.size() || i >= args.size() ||
        !llvm::isa<clang::NonTypeTemplateParmDecl>(params[i]) ||
        args[i].getKind() != clang::TemplateArgument::Integral)
      return std::nullopt;
    return args[i].getAsIntegral().getSExtValue();
  };
  step = number(0).value_or(0);
  repeat = number(1);

  // Check the declared overload. An array forwarded through Args&&
  // also becomes an array reference after substitution.
  const auto* overload = primary ? primary->getTemplatedDecl() : method;
  unsigned first = 1;
  if (arity > 1 && overload->getNumParams() > 1 &&
      overload->getParamDecl(1)
          ->getType()
          .getNonReferenceType()
          ->isArrayType()) {
    const auto* arg = invoke->getArg(first++)->IgnoreParenImpCasts();
    const auto* array = ctx.getAsConstantArrayType(arg->getType());
    if (array && !arg->isValueDependent() && !arg->HasSideEffects(ctx)) {
      // The host constructs a C string. Model the array decay locally:
      // Clang's cast node borrows a mutable pointer, but evaluation only
      // reads the original expression.
      const clang::ImplicitCastExpr ptr(
          clang::ImplicitCastExpr::OnStack,
          ctx.getPointerType(array->getElementType()),
          clang::CK_ArrayToPointerDecay, const_cast<clang::Expr*>(arg),
          clang::VK_PRValue, {});
      name = ptr.tryEvaluateString(ctx);
    }
    if (!name || !llvm::json::isUTF8(*name)) {
      // A named array that cannot supply a graph string stays unnamed.
      if (!llvm::isa<clang::DeclRefExpr>(arg))
        name_error = name ? &kInvalidUtf8 : &kUnbound;
      name.reset();
    }
    // The builder appends a replica suffix when the array extent exceeds
    // one, even when the first character is a null.
    if (name && name->empty() && (!repeat || array->getSize().isOne()))
      name.reset();
  }
  llvm::SmallDenseMap<const clang::VarDecl*, llvm::SmallVector<Sequence*, 1>>
      uses;
  // Keep sequence pointers stable even if the call has too many arguments.
  ports.reserve(arity - first);
  for (unsigned i = first; i < arity; ++i) {
    const auto* arg = invoke->getArg(i);
    const auto kind = ClassifyTapaType(arg->getType());
    if (kind == TapaKind::kExecutable) continue;
    if (operands) operands->push_back({arg});
    const unsigned index = ports.size();
    auto& binding = ports.emplace_back(&kUnbound);
    // Count even malformed operands for the port count diagnostic.
    if (index >= callee->getNumParams() || arg->isValueDependent()) continue;
    const auto type = callee->getParamDecl(index)->getType();
    if (type->isDependentType()) continue;
    const auto target = ClassifyTapaType(type);
    const bool stream = IsStreamInterface(target);
    if (stream || kind != TapaKind::kSeq) {
      binding = ResolveBinding(arg, stream, caller, type, names);
      if (auto* named = std::get_if<Named>(&binding);
          named && (stream || IsMmapInterface(target)))
        named->compatible = CanBindChannel(ctx, kind, arg->getType(), target,
                                           type.getNonReferenceType());
      continue;
    }
    const auto [object, start] = SequenceStart(Count() ? arg : nullptr, caller);
    if (!start) {
      binding = &kInvalidSequence;
      continue;
    }
    auto& value = binding.emplace<Constant>(
        Constant{ScalarType(ctx, type).Width(), {{*start}}});
    if (object) uses[object].push_back(&value.sequences.front());
  }
  // Each replica binds ports left to right, so an object consumed by
  // multiple ports advances by that many positions in every replica.
  for (const auto& [object, bindings] : uses) {
    auto& next =
        positions.try_emplace(object, bindings.front()->first).first->second;
    for (auto* sequence : bindings) {
      sequence->first = next++;
      if (Count() > 1) sequence->stride = bindings.size();
    }
    next += (Count() - 1) * static_cast<int64_t>(bindings.size());
  }
}

// Equivalent signatures can spell different progressions that yield the
// same bits after conversion. Check these only for lanes we actually emit.
bool ProgramBuilder::InvokeEdge::Merge(const Function* task,
                                       const InvokeArguments& other) {
  if (&callee != task || !(args == other)) return false;
  using Constant = InvokeArguments::Constant;
  for (auto [a, b] : llvm::zip(args.ports, other.ports)) {
    auto* value = std::get_if<Constant>(&a);
    if (!value || value->sequences.empty()) continue;
    for (const auto& seq : std::get<Constant>(b).sequences)
      if (!llvm::is_contained(value->sequences, seq))
        value->sequences.push_back(seq);
  }
  return true;
}

namespace {

// Access positions belong to the whole upper task. A stream array hands out
// its read and write ends independently.
struct UpperTaskContext {
  const clang::FunctionDecl* func;
  TaskModel& task;
  const bool is_top;
  clang::ASTContext& ctx = func->getASTContext();
  TaskBody& body = *task.body;
  // Stream nodes stay put until validation. Locations never leave this TU.
  llvm::DenseMap<const StreamDecl*, clang::SourceLocation> stream_locs{};
  uint32_t position = 0;
  struct Access {
    uint64_t input = 0, output = 0, memory = 0;
    bool handed_on = false;
  };
  std::unordered_map<InvokeArguments::Named::Declaration, Access> accesses{};

  bool HasFatalError() const {
    return ctx.getDiagnostics().hasFatalErrorOccurred();
  }

  void MarkEndpoint(const NamedArg& binding, const unsigned* port,
                    const Endpoint& endpoint, clang::SourceLocation loc) {
    const auto channel = endpoint.port.second.value_or(0);
    // A middle task hands a parameter to exactly one child. Only the top
    // represents it as a depth-less external FIFO.
    if (port && !is_top) {
      const PortIndex key{*port, binding.IndexAt(channel)};
      if (body.forwarded.try_emplace(key, endpoint).second) return;
      return ErrorAt(ctx, loc,
                     "stream port '%0' is passed to more than one task; a "
                     "stream has exactly one reader and one writer")
          .AddString(binding.NameAt(channel));
    }
    auto name = binding.NameAt(channel);
    const auto it = port ? body.streams.try_emplace(std::move(name)).first
                         : body.streams.find(name);
    if (it == body.streams.end())
      return ErrorAt(ctx, loc, "stream '%0' has no channel in the parent task")
          .AddString(name);
    const bool input = IsInputStream(endpoint.Formal().kind);
    auto& side = input ? it->second.consumed_by : it->second.produced_by;
    if (side) {
      ErrorAt(ctx, loc, "tapa::stream '%0' %1 more than once")
          << it->first << (input ? "consumed" : "produced");
    }
    side = endpoint;
  }

  // Sharing one async_mmap between child ports shares its channels only in
  // simulation. In hardware each port gets its own channels.
  void MarkHandedOn(unsigned index, clang::SourceLocation loc) {
    const auto& port = task.ports.at(index);
    if (!IsAsyncMmap(port.kind) ||
        !std::exchange(accesses[index].handed_on, true))
      return;
    ErrorAt(ctx, loc,
            "tapa::async_mmap '%0' is handed on more than once; "
            "take a tapa::mmap<T> instead, which each port takes "
            "as its own async_mmap")
        << port.name;
  }
};

// An unused declaration can change a later binding. Check assignments and
// increments while allowing ordinary construction and reference forwarding.
struct InitializerWrites : clang::ConstEvaluatedExprVisitor<InitializerWrites> {
  using ConstEvaluatedExprVisitor::ConstEvaluatedExprVisitor;
  bool found = false;

  // A constant expression can write to a temporary. Follow a reference or
  // a field such as a sequence's pos to the underlying object. An opaque
  // call returning an lvalue does not establish that identity.
  void Check(const clang::Expr* target) {
    if (target->getType().isConstQualified()) return;
    target = Referent(target, Context);
    while (const auto* member = llvm::dyn_cast<clang::MemberExpr>(target))
      target = Referent(member->getBase(), Context);
    found |= target->isLValue() && !llvm::isa<clang::CallExpr>(target);
  }

  void VisitUnaryOperator(const clang::UnaryOperator* op) {
    if (op->isIncrementDecrementOp()) Check(op->getSubExpr());
    if (!found) VisitStmt(op);
  }

  void VisitCallExpr(const clang::CallExpr* call) {
    const auto* fn = call->getDirectCallee();
    const auto op = fn ? fn->getOverloadedOperator() : clang::OO_None;
    if (clang::CXXOperatorCallExpr::isAssignmentOp(op) ||
        op == clang::OO_PlusPlus || op == clang::OO_MinusMinus) {
      const auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
      Check(member ? member->getImplicitObjectArgument() : call->getArg(0));
    }
    if (!found) ConstEvaluatedExprVisitor::VisitCallExpr(call);
  }

  void VisitBinaryOperator(const clang::BinaryOperator* op) {
    if (op->isAssignmentOp()) Check(op->getLHS());
    if (found) return;
    if (op->isLogicalOp()) {
      const auto test = op->getLHS()->getIntegerConstantExpr(Context);
      if (test && test->isZero() == (op->getOpcode() == clang::BO_LAnd))
        return Visit(op->getLHS());
    }
    VisitStmt(op);
  }

  void VisitConditionalOperator(const clang::ConditionalOperator* cond) {
    if (auto test = cond->getCond()->getIntegerConstantExpr(Context)) {
      Visit(cond->getCond());
      return Visit(test->isZero() ? cond->getFalseExpr() : cond->getTrueExpr());
    }
    VisitStmt(cond);
  }
};

// Hardware keeps only an upper task's channel declarations and invokes, so a
// statement that computes would run in software simulation and silently
// vanish from the RTL; an upper task instantiated from a template is not
// lowered at all. Report both. Constants (constexpr, or const with a constant
// initializer), declarations that declare no variable, and `assert`s, which
// hardware drops as an NDEBUG build does, compute nothing and stay allowed.
bool IsPassiveDecl(clang::ASTContext& ctx, const clang::Decl* decl) {
  const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
  if (!var || var->isConstexpr()) return true;
  const bool handle = ClassifyTapaType(var->getType()) != TapaKind::kNotTapa;
  const clang::Expr* init = var->getInit();
  if (!init) return handle;
  if (!handle &&
      (!var->getType().isConstQualified() || !init->isEvaluatable(ctx)))
    return false;
  // Even a constant initializer can contain assignment between empty
  // analysis stubs. In simulation that assignment replaces a queue.
  InitializerWrites writes(ctx);
  writes.Visit(init);
  return !writes.found;
}

bool IsPassiveStmt(clang::ASTContext& ctx, const clang::Stmt* stmt) {
  if (llvm::isa<clang::NullStmt>(stmt)) return true;
  const clang::SourceLocation begin = stmt->getBeginLoc();
  if (begin.isMacroID() &&
      clang::Lexer::getImmediateMacroName(begin, ctx.getSourceManager(),
                                          ctx.getLangOpts()) == "assert") {
    return true;
  }
  if (const auto* ret = llvm::dyn_cast<clang::ReturnStmt>(stmt)) {
    return ret->getRetValue() == nullptr;
  }
  if (const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt)) {
    for (const clang::Decl* decl : decls->decls()) {
      if (!IsPassiveDecl(ctx, decl)) return false;
    }
    return true;
  }
  const auto* expr = llvm::dyn_cast<clang::Expr>(stmt);
  return expr != nullptr &&
         ClassifyTapaType(expr->getType()) == TapaKind::kTask;
}

// Each declarator of a top-level statement can introduce a FIFO or a FIFO
// array. A nested declaration is invisible to hardware.
void CollectStreamDecls(UpperTaskContext& uc, const clang::DeclStmt* decls,
                        bool nested) {
  for (const clang::Decl* decl : decls->decls()) {
    const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
    if (var == nullptr) continue;
    const TapaKind kind = ClassifyTapaType(var->getType());
    if (!IsStreamInstance(kind)) continue;
    const std::string name = var->getNameAsString();
    if (nested) {
      DeclError(var,
                "tapa::stream '%0' must be declared at the top "
                "level of the task body")
          << name;
      continue;
    }
    if (StreamAlias(var)) continue;
    const bool array = IsChannelArray(kind);
    const int64_t depth = StreamDepth(var, kind);
    // A zero-depth FIFO would block its writer forever.
    if (depth < 1 || depth > std::numeric_limits<uint32_t>::max()) {
      DeclError(var,
                "stream '%0' has depth %1; a stream holds 1 to "
                "2^32 - 1 elements")
          << name << static_cast<uint64_t>(depth);
    }
    const uint32_t n = array ? ArraySize(var, "channel count") : 1;
    if (uc.HasFatalError()) return;
    for (uint32_t i = 0; i < n; ++i) {
      auto& stream = uc.body.streams[array ? ArrayNameAt(name, i) : name];
      stream = StreamDecl{static_cast<uint64_t>(depth)};
      uc.stream_locs.try_emplace(&stream, var->getBeginLoc());
    }
  }
}

// A direct query measures the analysis stub. Named constants, arithmetic
// and other expressions keep the usual integer constant rules.
void WarnHandleQuery(const clang::ASTContext& ctx, const clang::Expr* arg,
                     const std::string& port) {
  const auto* query = llvm::dyn_cast<clang::UnaryExprOrTypeTraitExpr>(
      arg->IgnoreParenImpCasts());
  if (!query) return;
  const auto op = query->getKind();
  if (op != clang::UETT_SizeOf && op != clang::UETT_AlignOf &&
      op != clang::UETT_PreferredAlignOf)
    return;
  const auto type = query->getTypeOfArgument();
  const auto kind = ClassifyTapaType(type);
  if (IsStream(kind) || IsAsyncMmap(kind))
    WarningAt(ctx, query->getOperatorLoc(),
              "%0 on %1 can differ between software simulation and "
              "analysis. Pass an explicit value for task port '%2'")
        << clang::getTraitSpelling(op) << type << port;
}

// Bind a scalar after resolving its name or value. invoke takes Args&&...,
// so Clang has not inserted a conversion to the child port's type.
void BindScalar(const clang::ASTContext& ctx, Instance& instance,
                const Port& param, clang::QualType type, const clang::Expr* arg,
                const InvokeArguments::Binding& binding, NamedArg source,
                bool parent_param) {
  const auto& port = param.name;
  const auto loc = arg->getBeginLoc();
  if (const auto* value = std::get_if<InvokeArguments::Constant>(&binding)) {
    if (!value->Fits()) {
      ErrorAt(ctx, loc,
              "integer constant bound to the %0-bit task "
              "port '%1' does not fit the task graph's "
              "64-bit constant form")
          << value->width << port;
      return;
    }
    auto bits = value->bits;
    for (const auto& seq : value->sequences) {
      const auto position = seq.first + instance.lane * seq.stride;
      if (position >= std::numeric_limits<int32_t>::max()) {
        ErrorAt(ctx, loc,
                "tapa::seq overflows after task port '%0' in replica %1")
            << port << instance.lane;
        return;
      }
      const auto next = ScalarType(ctx, type).Convert(
          llvm::APSInt::get(position), arg->getType());
      if (bits && bits != next) {
        ErrorAt(ctx, loc,
                "shared invoke supplies different sequence values "
                "for task port '%0' in replica %1")
            << port << instance.lane;
        return;
      }
      bits = next;
    }
    if (!bits) {
      ErrorAt(ctx, loc,
              "cannot encode this constant or sequence as type %0 "
              "for task port '%1'; pass a matching parent parameter "
              "or convert inside a leaf task")
          << type << port;
      return;
    }
    if (instance.lane == 0) WarnHandleQuery(ctx, arg, port);
    instance.args.push_back(
        {param, ConstantArg{*bits, static_cast<uint32_t>(value->width)}});
  } else if (arg->getType()->isFloatingType() && !parent_param) {
    ErrorAt(ctx, loc,
            "floating-point argument '%0' for task port '%1' must name "
            "a parent task parameter; floating-point constants are "
            "unsupported")
        << source.NameAt() << port;
  } else if (!ScalarType(ctx, type).CanForwardFrom(arg->getType())) {
    ErrorAt(ctx, loc,
            "unsupported runtime scalar conversion from '%0' to '%1' "
            "for task port '%2'; use matching scalar types and convert "
            "inside a leaf task")
        << arg->getType().getAsString() << type.getAsString() << port;
  } else if (!parent_param) {
    ErrorAt(ctx, loc,
            "runtime scalar argument '%0' for task port '%1' must name "
            "a parent task parameter")
        << source.NameAt() << port;
  } else {
    instance.args.push_back({param, source});
  }
}

void BindPort(UpperTaskContext& uc, Instance& instance, Endpoint endpoint,
              clang::QualType type, InvokeArguments::Operand& operand) {
  const auto* arg = operand.expr;
  const auto& binding = instance.invoke.ports.at(endpoint.port.first);
  const auto& param = endpoint.Formal();
  const auto& port = param.name;
  const auto loc = arg->getBeginLoc();
  if (const auto* failure =
          std::get_if<const InvokeArguments::Error*>(&binding))
    return (*failure)->Report(uc.ctx, arg);
  const auto* named = std::get_if<InvokeArguments::Named>(&binding);
  const auto* parent = named ? named->parameter() : nullptr;
  const auto kind = param.kind;
  const bool stream = IsStreamInterface(kind);
  const bool whole = IsMmapArray(kind);
  static const std::string unnamed;
  const auto& base = parent  ? uc.task.ports.at(*parent).name
                     : named ? *std::get<const std::string*>(named->declaration)
                             : unnamed;
  const bool indexed = named && named->lane;
  NamedArg bound = indexed ? NamedArg{base, *named->lane, 1} : NamedArg{base};
  if (named && named->channels == 0u && param.channels != 0) {
    ErrorAt(uc.ctx, loc,
            "empty channel array '%0' has no element for task port '%1'")
        << base << port;
    return;
  }
  const bool direct = parent && !indexed;
  if (!stream && !IsMmapInterface(kind))
    return BindScalar(uc.ctx, instance, param, type, arg, binding, bound,
                      direct);
  if (!stream && (!direct || (whole && !named->compatible))) {
    ErrorAt(uc.ctx, loc,
            "memory argument '%0' for task port '%1' must "
            "name a parent task parameter%2")
        << bound.NameAt() << port
        << (whole ? " of type '" +
                        type.getNonReferenceType().getAsString(
                            uc.ctx.getPrintingPolicy()) +
                        "'"
                  : "");
    return;
  }
  if (!named->compatible) {
    ErrorAt(uc.ctx, loc,
            "%0 argument '%1' of type %2 cannot bind to task port "
            "'%3' of type %4")
        << (stream ? "stream" : "memory") << bound.NameAt() << arg->getType()
        << port << type;
    return;
  }
  if (!stream) uc.MarkHandedOn(*parent, loc);

  if (named && !indexed && named->channels.value_or(0)) {
    bound.channels = *named->channels;
    if (!whole) {
      auto& cursor = operand.shared ? *operand.shared : operand.local;
      bound.first = cursor % bound.channels;
      cursor += param.channels;
    }
  }
  if (stream) {
    for (uint32_t channel = 0; channel < param.channels; ++channel) {
      if (IsStreamArrayPort(kind)) endpoint.port.second = channel;
      uc.MarkEndpoint(bound, parent, endpoint, loc);
      if (uc.HasFatalError()) return;
    }
  }
  instance.args.push_back({param, bound});
}

// The owner has already checked the call against its indexed edge.
void BindInvocation(UpperTaskContext& uc, const SourceFunction::Call& call,
                    const InvokeArguments& args,
                    InvokeArguments::Operands& operands, const TaskModel& child,
                    bool returning_pl_leaf) {
  const auto& [invoke, task_fn] = call;
  if (args.ports.size() != task_fn->getNumParams()) {
    ErrorAt(uc.ctx, invoke->getArg(0)->getBeginLoc(),
            "invoke binds %0 port arguments to task '%1', which "
            "has %2 parameters; bind every parameter once")
        << args.ports.size() << task_fn->getNameAsString()
        << task_fn->getNumParams();
    return;
  }
  const int64_t count = args.Count();
  if (!count) return;
  // Hardware starts a detached task once per invocation of its parent, so
  // one that returns does not keep running.
  if (args.step < 0 && returning_pl_leaf) {
    WarningAt(uc.ctx, invoke->getArg(0)->getBeginLoc(),
              "detached task '%0' can return: in hardware it runs "
              "once per invocation of '%1', which does not wait for "
              "it to finish; a task meant to run continuously must "
              "never return")
        << task_fn->getNameAsString() << uc.func->getNameAsString();
  }
  if (args.name_error) args.name_error->Report(uc.ctx, invoke->getArg(1));
  // A fatal diagnostic stops emission. Continuing to materialize the
  // remaining lanes could still allocate billions of invalid instances.
  if (uc.HasFatalError()) return;
  // Every argument is evaluated before the first port is bound. A copy
  // snapshots its source position now, then advances across all replicas.
  for (auto [binding, operand, port] :
       llvm::zip(args.ports, operands, child.ports)) {
    const auto* named = std::get_if<InvokeArguments::Named>(&binding);
    if (!named || named->lane || !named->channels || IsMmapArray(port.kind))
      continue;
    auto& access =
        uc.accesses[named->cursor ? named->cursor : named->declaration];
    auto& cursor = !IsStreamInterface(port.kind) ? access.memory
                   : IsInputStream(port.kind)    ? access.input
                                                 : access.output;
    if (named->temporary)
      operand.local = cursor;
    else
      operand.shared = &cursor;
  }
  auto& instances = uc.body.instances[&child];
  for (int64_t lane = 0; lane < count; ++lane) {
    const auto index = static_cast<uint32_t>(instances.size());
    Instance& instance =
        instances.emplace_back(Instance{args, lane, uc.position++, {}});
    instance.args.reserve(args.ports.size());
    for (unsigned i = 0; i < args.ports.size(); ++i) {
      BindPort(uc, instance, {&child, index, {i, std::nullopt}},
               task_fn->getParamDecl(i)->getType(), operands[i]);
      if (uc.HasFatalError()) return;
    }
  }
}

// Prune unused FIFOs and report unbalanced producer/consumer pairs.
void ValidateStreams(UpperTaskContext& uc) {
  for (auto it = uc.body.streams.begin(); it != uc.body.streams.end();) {
    const auto& [name, stream] = *it;
    if (!stream.depth || (stream.produced_by && stream.consumed_by)) {
      ++it;
      continue;
    }
    const auto loc = uc.stream_locs.lookup(&stream);
    if (!stream.produced_by && !stream.consumed_by) {
      WarningAt(uc.ctx, loc, "stream '%0' is declared but never used") << name;
      it = uc.body.streams.erase(it);
      continue;
    }
    ErrorAt(uc.ctx, loc, "stream '%0' is %1 but never %2")
        << name << (stream.consumed_by ? "consumed" : "produced")
        << (stream.consumed_by ? "produced" : "consumed");
    ++it;
  }
}

}  // namespace

void DiagnoseTaskBody(const SourceFunction& function) {
  const auto* func = function.decl;
  const auto* first = function.chain;
  const auto* body = func->getBody();
  if (!body) return;
  auto& ctx = func->getASTContext();
  for (const auto* child : body->children()) {
    if (child == first) continue;
    VisitStatements(child, [&](const auto* stmt, const auto*) {
      const auto* invoke = TapaInvoke(stmt);
      if (!invoke) return;
      ErrorAt(ctx, invoke->getExprLoc(),
              "task '%0' invokes a task outside the first tapa::task() "
              "statement of its body; hardware instantiates only that "
              "statement's invokes and runs any other as a plain call, "
              "so chain every invoke onto one tapa::task() statement")
          .AddString(func->getNameAsString());
    });
    if (!first || IsPassiveStmt(ctx, child)) continue;
    ErrorAt(ctx, child->getBeginLoc(),
            "upper task '%0' computes outside its invokes; hardware "
            "keeps only its channel declarations and invokes, so "
            "move this into a leaf task")
        .AddString(func->getNameAsString());
  }
  if (!first) return;

  // An explicit specialization spells a body of its own, which is lowered
  // like any upper task's; an instantiated body is not.
  if (func->isTemplateInstantiation() ||
      func->getDescribedFunctionTemplate() != nullptr) {
    DeclError(func,
              "upper task '%0' is instantiated from a template; only a "
              "leaf task may be, and an upper task may be an explicit "
              "specialization (template <>) instead")
        .AddString(func->getNameAsString());
  }
  // Only direct function references identify hardware tasks. An indirect
  // call otherwise disappears when the shared upper becomes a shell.
  for (const auto& [invoke, callee] : function.calls) {
    if (callee) continue;
    const clang::Expr* what =
        invoke->getNumArgs() == 0 ? invoke : invoke->getArg(0);
    ErrorAt(ctx, what->getBeginLoc(),
            "an invoke must name its task function directly; a "
            "function pointer, a lambda or any other callable "
            "names no task to instantiate");
  }
}

bool ProgramBuilder::ParseTaskBody(const SourceFunction& source, Function& task,
                                   TuIndex& tu) {
  auto& edges = task.invokes;
  if (!source.chain) return !task.body && edges.empty();
  if (!task.body) return false;
  const auto* body = source.decl->getBody();
  UpperTaskContext uc{source.decl, task, task.name == top_};
  VisitStatements(
      body,
      [&](const auto* stmt, const auto* parent) {
        if (const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt);
            decls && !uc.HasFatalError())
          CollectStreamDecls(uc, decls, parent != body);
      },
      // A declaration's initializer cannot introduce another FIFO.
      [](const auto* stmt, const auto*) {
        return llvm::isa<clang::DeclStmt>(stmt);
      });

  // Arguments may shift across TUs, but the owner's own arity must agree.
  bool complete = source.invalid_chain.isInvalid();
  auto next = edges.begin();
  InvokeArguments::Positions positions;
  for (const auto& call : source.DirectCalls()) {
    if (!complete || uc.HasFatalError()) break;
    InvokeArguments::Operands operands;
    InvokeArguments args(call.invoke, source.decl, call.callee, positions,
                         argument_names_, &operands);
    if (next == edges.end() || next->arity != call.invoke->getNumArgs() ||
        !next->Merge(tu.Lookup(call.callee).task, args)) {
      complete = false;
      break;
    }
    auto& edge = *next++;
    const auto& child = edge.callee;
    BindInvocation(uc, call, edge.args, operands, child,
                   task.issues_calls && child.returns &&
                       child.level == TaskLevel::kLower &&
                       child.target == SynthTarget::HLS);
  }
  // Only live AI Engine routes need the bindings after the one-use check.
  if (!stream_closes_ || !task.issues_calls) uc.body.forwarded.clear();
  if (!uc.HasFatalError()) ValidateStreams(uc);
  return complete && next == edges.end();
}

}  // namespace tapa::cc
