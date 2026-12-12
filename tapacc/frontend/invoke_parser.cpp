#include "invoke_parser.h"

#include <limits>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <vector>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/APFloat.h"
#include "llvm/ADT/APSInt.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "discover.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

// The element an indexed channel array argument (`q[2]`) names: hardware
// binds one fixed channel, so the index must be an integer constant inside
// the array.
InvokeArguments::Binding ArrayElementArg(const clang::ASTContext& ctx,
                                         const clang::CXXOperatorCallExpr* op) {
  constexpr auto invalid = InvokeArguments::Error::kBadIndex;
  if (op->getNumArgs() != 2) return invalid;
  const auto* base =
      llvm::dyn_cast<clang::DeclRefExpr>(op->getArg(0)->IgnoreParenImpCasts());
  if (base == nullptr) return invalid;
  const std::optional<llvm::APSInt> index =
      op->getArg(1)->getIntegerConstantExpr(ctx);
  if (!index || index->isNegative() || index->getActiveBits() > 32 ||
      index->getZExtValue() >= ArraySize(base->getDecl())) {
    return invalid;
  }
  return ArrayNameAt(base->getNameInfo().getAsString(), index->getZExtValue());
}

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

// Convert `value` to `type` before serializing its bits. Integral ports
// extend or truncate the value; float and double ports take the numeric
// conversion using the target's floating semantics. Preserve the source's
// signedness so unsigned high bits are not mistaken for negative values.
uint64_t ConvertToPortType(const clang::ASTContext& ctx,
                           const llvm::APSInt& value, clang::QualType type) {
  // A boolean conversion is not an integral one: every nonzero value becomes
  // `true`, rather than the low bit surviving a truncation.
  if (type->isBooleanType()) return !value.isZero() ? 1 : 0;
  if (type->isSpecificBuiltinType(clang::BuiltinType::Float) ||
      type->isSpecificBuiltinType(clang::BuiltinType::Double)) {
    llvm::APFloat converted(ctx.getFloatTypeSemantics(type));
    converted.convertFromAPInt(value, value.isSigned(),
                               llvm::APFloat::rmNearestTiesToEven);
    return converted.bitcastToAPInt().getZExtValue();
  }
  // `tapa::u<W>` and `tapa::i<W>` wrap a value to W bits, as an integral
  // conversion does; their object is wider than W, so the bits above W
  // must not survive either.
  if (const std::optional<uint32_t> width = ArbitraryIntWidth(type);
      width && *width <= 64) {
    return value.extOrTrunc(*width).getZExtValue();
  }
  const unsigned width =
      type->isIntegralOrEnumerationType() ? ctx.getIntWidth(type) : 64;
  return value.extOrTrunc(width).getZExtValue();
}

// Decode one argument before expanding lanes. Only the owner diagnoses a
// bad binding, after task discovery, arity and target selection.
InvokeArguments::Binding ResolveBinding(InvokeArguments::PortArg& port,
                                        const clang::FunctionDecl* caller,
                                        clang::QualType type) {
  using Error = InvokeArguments::Error;
  const auto* arg = port.expr;
  if (arg->isValueDependent() || type->isDependentType())
    return Error::kUnbound;
  auto& ctx = caller->getASTContext();
  if (port.kind == TapaKind::kSeq)
    return InvokeArguments::Constant{ScalarWidth(ctx, type), std::nullopt};
  const auto* ref =
      llvm::dyn_cast<clang::DeclRefExpr>(arg->IgnoreParenImpCasts());
  if (ref) {
    if (port.kind == TapaKind::kMmaps || port.kind == TapaKind::kStreams ||
        IsStreamArrayPort(port.kind))
      port.channels = ArraySize(ref->getDecl());
    // A local copy or same-named global cannot stand in for a parameter.
    if (const auto* own = llvm::dyn_cast<clang::ParmVarDecl>(ref->getDecl());
        own && own->getDeclContext() == caller)
      return own->getFunctionScopeIndex();
  }
  const auto* mat =
      llvm::dyn_cast<clang::MaterializeTemporaryExpr>(arg->IgnoreParens());
  if (const auto* op = mat ? llvm::dyn_cast<clang::CXXOperatorCallExpr>(
                                 mat->getSubExpr()->IgnoreParenImpCasts())
                           : nullptr) {
    return ArrayElementArg(ctx, op);
  }
  // Only language constants may fold from a named declaration.
  clang::Expr::EvalResult eval;
  if ((!ref || arg->isIntegerConstantExpr(ctx)) &&
      arg->EvaluateAsInt(eval, ctx)) {
    if (!FitsIn64Bits(eval)) return Error::kWideConstant;
    InvokeArguments::Constant value{ScalarWidth(ctx, type), std::nullopt};
    if (value.width && value.width <= 64)
      value.bits = ConvertToPortType(ctx, eval.Val.getInt(), type);
    return value;
  }
  if (ref) return ref->getNameInfo().getAsString();
  return Error::kUnbound;
}

}  // namespace

InvokeArguments::InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                                 const clang::FunctionDecl* caller,
                                 const clang::FunctionDecl* callee) {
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
    const unsigned index = ports.size();
    auto& port = ports.emplace_back(PortArg{arg, kind, Error::kUnbound});
    // Keep the original arity for diagnostics even for an ill-formed call.
    if (index < callee->getNumParams()) {
      port.binding =
          ResolveBinding(port, caller, callee->getParamDecl(index)->getType());
    }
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

namespace {

// The width of an integer whose bits forward raw: a non-boolean builtin
// integer's, or an arbitrary-precision integer's declared W.
std::optional<uint32_t> ForwardableIntWidth(const clang::ASTContext& ctx,
                                            clang::QualType type) {
  if (type->isIntegerType()) {
    if (type->isBooleanType()) return std::nullopt;
    return static_cast<uint32_t>(ctx.getIntWidth(type));
  }
  return ArbitraryIntWidth(type);
}

// Both control pipelines forward raw scalar bits. Distributed control packs
// each source into a field sized for the child, so even integral resizing
// requires a conversion that the generated wiring does not provide.
bool CanForwardScalar(const clang::ASTContext& ctx, clang::QualType source,
                      clang::QualType destination) {
  if (ctx.hasSameUnqualifiedType(source, destination)) return true;
  const std::optional<uint32_t> from = ForwardableIntWidth(ctx, source);
  const std::optional<uint32_t> to = ForwardableIntWidth(ctx, destination);
  return from && to && *from == *to;
}

// Access positions belong to the whole upper task. A stream array hands out
// its read and write ends independently.
struct UpperTaskContext {
  clang::ASTContext& ctx;
  TaskModel& task;
  const bool is_top;
  std::map<std::string, int64_t> istreams_pos;
  std::map<std::string, int64_t> ostreams_pos;
  std::map<std::string, int64_t> mmaps_pos;

  UpperTaskContext(clang::ASTContext& ctx, TaskModel& task, bool is_top)
      : ctx(ctx), task(task), is_top(is_top) {}

  void MarkEndpoint(const std::string& name, bool input,
                    const Endpoint& endpoint, clang::SourceLocation loc) {
    auto it = task.streams.find(name);
    if (it == task.streams.end()) {
      const Port* port = FindPort(task, ArrayBaseName(name));
      if (port == nullptr || !IsStreamInterface(port->kind)) return;
      // A middle task passes its port through by name to exactly one child.
      // At the top the port is an external FIFO without a depth.
      if (!is_top) {
        if (!passed_ports.insert(name).second) {
          ReportCustomDiag(
              ctx, clang::DiagnosticsEngine::Error, loc,
              "stream port '%0' is passed to more than one task; a "
              "stream has exactly one reader and one writer")
              << name;
        }
        return;
      }
      it = task.streams.try_emplace(name).first;
    }
    auto& side = input ? it->second.consumed_by : it->second.produced_by;
    if (side) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, loc,
                       "tapa::stream '%0' %1 more than once")
          << name << (input ? "consumed" : "produced");
    }
    side = endpoint;
  }

  // Sharing one async_mmap between child ports shares its channels only in
  // simulation. In hardware each port gets its own channels.
  void MarkHandedOn(const std::string& name, clang::SourceLocation loc) {
    if (handed_on.insert(name).second) return;
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, loc,
                     "tapa::async_mmap '%0' is handed on more than once; "
                     "take a tapa::mmap<T> instead, which each port takes "
                     "as its own async_mmap")
        << name;
  }

 private:
  std::set<std::string> handed_on;
  std::set<std::string> passed_ports;
};

// Hardware keeps only an upper task's channel declarations and invokes, so a
// statement that computes would run in software simulation and silently
// vanish from the RTL; an upper task instantiated from a template is not
// lowered at all. Report both. Constants (constexpr, or const with a constant
// initializer), declarations that declare no variable, and `assert`s, which
// hardware drops as an NDEBUG build does, compute nothing and stay allowed.
bool IsPassiveDecl(clang::ASTContext& ctx, const clang::Decl* decl) {
  const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
  if (var == nullptr) return true;
  if (ClassifyTapaType(var->getType()) != TapaKind::kNotTapa) return true;
  if (var->isConstexpr()) return true;
  const clang::Expr* init = var->getInit();
  return var->getType().isConstQualified() && init != nullptr &&
         init->isEvaluatable(ctx);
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

void DiagnoseUpperBody(UpperTaskContext& uc, const clang::FunctionDecl* func) {
  // An explicit specialization spells a body of its own, which is lowered
  // like any upper task's; an instantiated body is not.
  if (func->isTemplateInstantiation() ||
      func->getDescribedFunctionTemplate() != nullptr) {
    ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                     func->getLocation(),
                     "upper task '%0' is instantiated from a template; only a "
                     "leaf task may be, and an upper task may be an explicit "
                     "specialization (template <>) instead")
        .AddString(func->getNameAsString());
  }
  for (const clang::Stmt* child : func->getBody()->children()) {
    if (IsPassiveStmt(uc.ctx, child)) continue;
    ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                     child->getBeginLoc(),
                     "upper task '%0' computes outside its invokes; hardware "
                     "keeps only its channel declarations and invokes, so "
                     "move this into a leaf task")
        .AddString(func->getNameAsString());
  }
}

// Each declarator of a top-level statement can introduce a FIFO or a FIFO
// array. A nested declaration is invisible to hardware.
void CollectStreamDecls(UpperTaskContext& uc, const clang::Stmt* stmt,
                        bool nested) {
  if (stmt == nullptr) return;
  const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt);
  if (decls == nullptr) {
    for (const clang::Stmt* child : stmt->children()) {
      CollectStreamDecls(uc, child, /*nested=*/true);
    }
    return;
  }
  for (const clang::Decl* decl : decls->decls()) {
    const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
    if (var == nullptr) continue;
    const TapaKind kind = ClassifyTapaType(var->getType());
    if (!IsStreamInstance(kind)) continue;
    const std::string name = var->getNameAsString();
    if (nested) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       var->getLocation(),
                       "tapa::stream '%0' must be declared at the top "
                       "level of the task body")
          << name;
      continue;
    }
    const bool array = kind == TapaKind::kStreams;
    const int64_t depth =
        IntTemplateArg(var->getType(), array ? 2 : 1).value_or(0);
    // A zero-depth FIFO would block its writer forever.
    if (depth < 1 || depth > std::numeric_limits<uint32_t>::max()) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       var->getLocation(),
                       "stream '%0' has depth %1; a stream holds 1 to "
                       "2^32 - 1 elements")
          << name << std::to_string(static_cast<uint64_t>(depth));
    }
    const uint32_t n =
        array ? GraphSizeArg(var, 1, "channel count").value_or(0) : 1;
    for (uint32_t i = 0; i < n; ++i) {
      uc.task.streams[array ? ArrayNameAt(name, i) : name] =
          StreamDecl{static_cast<uint64_t>(depth), var};
    }
  }
}

void DiagnoseUnbound(const clang::ASTContext& ctx, const clang::Expr* arg) {
  // mmaps::operator[] returns a reference, unlike an indexed stream.
  if (const auto* op = llvm::dyn_cast<clang::CXXOperatorCallExpr>(
          arg->IgnoreParenImpCasts());
      op != nullptr && op->getOperator() == clang::OO_Subscript &&
      ClassifyTapaType(op->getArg(0)->getType()) == TapaKind::kMmaps) {
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
                     "a region of tapa::mmaps cannot be bound by index; "
                     "pass the whole mmaps, which hands each invocation "
                     "its next region");
    return;
  }
  ReportCustomDiag(
      ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
      "cannot bind a %0 here; each invoke argument after the task must "
      "be a stream or mmap channel, a scalar naming a parent task "
      "parameter, or an integer constant")
      << arg->getStmtClassName();
}

// Bind a scalar after resolving its name or value. invoke takes Args&&...,
// so Clang has not inserted a conversion to the child port's type.
void BindScalar(const clang::ASTContext& ctx, Instance& instance,
                const std::string& port, clang::QualType type,
                const InvokeArguments::PortArg& source, const std::string& name,
                int64_t lane) {
  const auto* arg = source.expr;
  const auto loc = arg->getBeginLoc();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  const bool parent_param = std::holds_alternative<unsigned>(source.binding);
  if (const auto* value =
          std::get_if<InvokeArguments::Constant>(&source.binding)) {
    const auto width = value->width;
    if (width == 0 || width > 64) {
      ReportCustomDiag(ctx, error, loc,
                       "integer constant bound to the %0-bit task "
                       "port '%1' does not fit the task graph's "
                       "64-bit constant form")
          << std::to_string(width) << port;
      return;
    }
    // A fresh seq{} starts at zero and advances once per replica.
    const auto bits =
        value->bits
            ? *value->bits
            : ConvertToPortType(ctx, llvm::APSInt(llvm::APInt(64, lane)), type);
    instance.args[port] =
        Arg::Constant(bits, static_cast<uint32_t>(width), TapaKind::kNotTapa);
  } else if (arg->getType()->isFloatingType() && !parent_param) {
    ReportCustomDiag(
        ctx, error, loc,
        "floating-point argument '%0' for task port '%1' must name "
        "a parent task parameter; floating-point constants are "
        "unsupported")
        << name << port;
  } else if (!CanForwardScalar(ctx, arg->getType(), type)) {
    ReportCustomDiag(
        ctx, error, loc,
        "unsupported runtime scalar conversion from '%0' to '%1' "
        "for task port '%2'; use matching scalar types and convert "
        "inside a leaf task")
        << arg->getType().getAsString() << type.getAsString() << port;
  } else if (!parent_param) {
    ReportCustomDiag(
        ctx, error, loc,
        "runtime scalar argument '%0' for task port '%1' must name "
        "a parent task parameter")
        << name << port;
  } else {
    instance.args[port] = Arg::Named(name, TapaKind::kNotTapa);
  }
}

void BindPort(UpperTaskContext& uc, Instance& instance,
              const Endpoint& endpoint, const TaskParameter& param,
              clang::QualType type, const InvokeArguments::PortArg& source,
              int64_t lane) {
  const auto& port = param.name;
  const auto* arg = source.expr;
  using Error = InvokeArguments::Error;
  const auto loc = arg->getBeginLoc();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  const auto& binding = source.binding;
  const auto* parent = std::get_if<unsigned>(&binding);
  std::string name;
  if (parent) {
    name = uc.task.def->getParamDecl(*parent)->getNameAsString();
  } else if (const auto* local = std::get_if<std::string>(&binding)) {
    name = *local;
  } else if (const auto* failure = std::get_if<Error>(&binding)) {
    if (*failure == Error::kBadIndex) {
      ReportCustomDiag(uc.ctx, error, loc,
                       "a channel array element bound to a task port "
                       "needs an integer constant index inside the "
                       "array; hardware binds one fixed channel");
    } else if (*failure == Error::kWideConstant) {
      ReportCustomDiag(uc.ctx, error, loc,
                       "integer constant bound to a task port does not "
                       "fit the task graph's 64-bit constant form");
    } else {
      DiagnoseUnbound(uc.ctx, arg);
    }
    return;
  }

  // Only a whole channel array advances in order of use. An explicitly
  // indexed element already names a single channel.
  const auto next = [&](auto& positions) {
    return source.channels
               ? ArrayNameAt(name, positions[name]++ % source.channels)
               : name;
  };
  const TapaKind kind = param.kind;
  if (IsStreamInterface(kind)) {
    const bool input = IsInputStream(kind);
    const bool array = IsStreamArrayPort(kind);
    const TapaKind channel =
        array ? (input ? TapaKind::kIStream : TapaKind::kOStream) : kind;
    auto& positions = input ? uc.istreams_pos : uc.ostreams_pos;
    for (uint32_t i = 0; i < param.bindings; ++i) {
      const std::string element = next(positions);
      uc.MarkEndpoint(element, input, endpoint, loc);
      instance.args[array ? ArrayNameAt(port, i) : port] =
          Arg::Named(element, channel);
    }
    return;
  }

  if (IsMmapArray(kind)) {
    // A whole memory passes through in place. The child starts distributing
    // its regions afresh from the first.
    if (!parent ||
        !uc.ctx.hasSameUnqualifiedType(
            arg->IgnoreParenImpCasts()->getType().getNonReferenceType(),
            type.getNonReferenceType())) {
      ReportCustomDiag(uc.ctx, error, loc,
                       "memory argument '%0' for task port '%1' must "
                       "name a parent task parameter of type '%2'")
          << name << port
          << type.getNonReferenceType().getAsString(uc.ctx.getPrintingPolicy());
      return;
    }
    if (kind == TapaKind::kHmap) {
      instance.args[port] = Arg::Named(name, TapaKind::kMmap);
    } else {
      for (uint32_t i = 0; i < param.bindings; ++i) {
        instance.args[ArrayNameAt(port, i)] =
            Arg::Named(ArrayNameAt(name, i), TapaKind::kMmap);
      }
    }
  } else if (IsMmapInterface(kind)) {
    if (!parent) {
      ReportCustomDiag(uc.ctx, error, loc,
                       "memory argument '%0' for task port '%1' must "
                       "name a parent task parameter")
          << name << port;
      return;
    }
    if (IsAsyncMmap(source.kind)) {
      uc.MarkHandedOn(name, loc);
    }
    instance.args[port] = Arg::Named(next(uc.mmaps_pos), kind);
  } else {
    BindScalar(uc.ctx, instance, port, type, source, name, lane);
  }
}

// Resolve each invoke once, then bind its ports in source order for each lane.
void ParseInvocations(UpperTaskContext& uc, const clang::Expr* task_obj,
                      ResolveInvoke resolve) {
  uint32_t position = 0;
  for (const clang::CXXMemberCallExpr* invoke : GetInvokes(task_obj)) {
    const clang::FunctionDecl* task_fn = InvokeCallee(invoke);
    // The graph instantiates a task by its function; a callable reached
    // any other way would silently drop out of it.
    if (task_fn == nullptr) {
      const clang::Expr* what =
          invoke->getNumArgs() == 0 ? invoke : invoke->getArg(0);
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       what->getBeginLoc(),
                       "an invoke must name its task function directly; a "
                       "function pointer, a lambda or any other callable "
                       "names no task to instantiate");
      continue;
    }
    // `invoke` forwards its arguments to the task through a function
    // reference, which applies no default argument: one per parameter.
    const InvokeArguments args(invoke, uc.task.def, task_fn);
    if (args.ports.size() != task_fn->getNumParams()) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       invoke->getArg(0)->getBeginLoc(),
                       "invoke binds %0 port arguments to task '%1', which "
                       "has %2 parameters; bind every parameter once")
          << std::to_string(args.ports.size()) << task_fn->getNameAsString()
          << std::to_string(task_fn->getNumParams());
      continue;
    }
    const auto target = resolve(task_fn);
    // Hardware starts a detached task once per invocation of its parent, so
    // one that returns does not keep running.
    if (args.step < 0 && target.returning_pl_leaf) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Warning,
                       invoke->getArg(0)->getBeginLoc(),
                       "detached task '%0' can return: in hardware it runs "
                       "once per invocation of '%1', which does not wait for "
                       "it to finish; a task meant to run continuously must "
                       "never return")
          << task_fn->getNameAsString() << uc.task.def->getNameAsString();
    }
    const int64_t count = args.repeat.value_or(1);
    if (count <= 0) continue;
    if (args.invalid_name) DiagnoseUnbound(uc.ctx, args.invalid_name);
    auto& instances = uc.task.instances[target.name];
    for (int64_t lane = 0; lane < count; ++lane) {
      const Endpoint endpoint{target.name,
                              static_cast<uint32_t>(instances.size())};
      Instance& instance = instances.emplace_back(
          Instance{args.step, args.name, {}, position++});
      if (instance.name && args.repeat)
        *instance.name += "_" + std::to_string(lane);
      for (unsigned i = 0; i < args.ports.size(); ++i) {
        BindPort(uc, instance, endpoint, target.parameters.at(i),
                 task_fn->getParamDecl(i)->getType(), args.ports[i], lane);
      }
    }
  }
}

// Prune unused FIFOs and report unbalanced producer/consumer pairs.
void ValidateStreams(UpperTaskContext& uc) {
  for (auto it = uc.task.streams.begin(); it != uc.task.streams.end();) {
    const auto& [name, stream] = *it;
    if (stream.decl == nullptr) {
      ++it;  // The kernel boundary provides the other endpoint.
      continue;
    }
    const auto loc = stream.decl->getBeginLoc();
    if (!stream.produced_by && !stream.consumed_by) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Warning, loc,
                       "stream '%0' is declared but never used")
          << name;
      it = uc.task.streams.erase(it);
      continue;
    }
    if (!stream.produced_by || !stream.consumed_by) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error, loc,
                       "stream '%0' is %1 but never %2")
          << name << (stream.consumed_by ? "consumed" : "produced")
          << (stream.consumed_by ? "produced" : "consumed");
    }
    ++it;
  }
}

}  // namespace

void DiagnoseStrayInvokes(clang::ASTContext& ctx,
                          const clang::FunctionDecl* func) {
  if (func == nullptr || !func->hasBody()) return;
  const std::vector<const clang::CXXMemberCallExpr*> chained =
      GetInvokes(GetTapaTaskObject(func->getBody()));
  const std::set<const clang::CXXMemberCallExpr*> lowered(chained.begin(),
                                                          chained.end());
  for (const clang::CXXMemberCallExpr* invoke : GetInvokes(func->getBody())) {
    if (lowered.count(invoke) != 0) continue;
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, invoke->getExprLoc(),
                     "task '%0' invokes a task outside the first tapa::task() "
                     "statement of its body; hardware instantiates only that "
                     "statement's invokes and runs any other as a plain call, "
                     "so chain every invoke onto one tapa::task() statement")
        .AddString(func->getNameAsString());
  }
}

void ParseUpperTask(clang::ASTContext& ctx, TaskModel& task, bool is_top,
                    ResolveInvoke resolve) {
  const clang::FunctionDecl* func = task.def;
  if (func == nullptr || !func->hasBody()) return;
  const clang::Expr* task_obj = GetTapaTaskObject(func->getBody());
  if (task_obj == nullptr) return;  // leaf task

  UpperTaskContext uc(ctx, task, is_top);
  DiagnoseUpperBody(uc, func);
  for (const clang::Stmt* stmt : func->getBody()->children()) {
    CollectStreamDecls(uc, stmt, /*nested=*/false);
  }
  ParseInvocations(uc, task_obj, resolve);
  ValidateStreams(uc);
}

}  // namespace tapa::cc
