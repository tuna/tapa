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
#include "llvm/ADT/APSInt.h"
#include "llvm/Support/JSON.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "discover.h"
#include "names.h"
#include "program_builder.h"
#include "type_args.h"

namespace tapa::cc {

const Port& Endpoint::Formal() const { return task->ports.at(port.first); }

std::string Endpoint::PortName() const {
  const auto& name = Formal().name;
  return port.second ? ArrayNameAt(name, *port.second) : name;
}

namespace {

// Read the declared FIFO depth both when comparing bindings and when
// constructing the owner's channels. Ports have no local storage.
int64_t StreamDepth(const clang::ValueDecl* decl, TapaKind kind) {
  if (!IsStreamInstance(kind)) return 0;
  return IntTemplateArg(decl->getType(), kind == TapaKind::kStreams ? 2 : 1)
      .value_or(0);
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

// An initialized handle can alias an existing channel. A parameter always
// refers to the caller's endpoint, even if it has a default argument.
std::optional<NamedSource> StreamAlias(const clang::VarDecl* var) {
  if (llvm::isa<clang::ParmVarDecl>(var)) return std::nullopt;
  auto source = GetNamedSource(var->getInit());
  return source && IsStream(source->kind) ? source : std::nullopt;
}

// Decode one argument before expanding lanes. Only the owner diagnoses a
// bad binding, after task discovery, arity and target selection.
InvokeArguments::Binding ResolveBinding(const clang::Expr* arg, TapaKind kind,
                                        const clang::FunctionDecl* caller,
                                        clang::QualType type) {
  using Error = InvokeArguments::Error;
  if (arg->isValueDependent() || type->isDependentType())
    return Error::kUnbound;
  auto& ctx = caller->getASTContext();
  const bool stream = IsStreamInterface(ClassifyTapaType(type));
  if (!stream && kind == TapaKind::kSeq)
    return InvokeArguments::Constant{ScalarType(ctx, type).Width(),
                                     std::nullopt};

  InvokeArguments::Named binding;
  std::set<const clang::ValueDecl*> aliases;
  auto source = GetNamedSource(arg);
  while (source) {
    if (source->indexed) {
      if (source->kind == TapaKind::kMmaps) return Error::kIndexedMmap;
      if (!source->index || binding.lane) return Error::kBadIndex;
      binding.lane = source->index;
    }
    if (!stream) break;
    const auto* var = llvm::dyn_cast<clang::VarDecl>(source->decl);
    if (!var || var->getDeclContext() != caller || var->hasExternalStorage())
      return Error::kNoStream;
    const auto alias = StreamAlias(var);
    if (!alias) break;
    if (!aliases.insert(var).second) return Error::kNoStream;
    if (!var->getType()->isReferenceType() && !binding.lane &&
        binding.cursor.empty() && IsChannelArray(source->kind))
      binding.cursor = var->getNameAsString();
    source = alias;
  }
  if (stream && !source) return Error::kUnbound;
  clang::Expr::EvalResult eval;
  if (source) {
    const auto* decl = source->decl;
    const auto kind = source->kind;
    if (IsChannelArray(kind)) binding.channels = ArraySize(decl);
    // A local copy or same-named global cannot stand in for a parameter.
    if (const auto* own = llvm::dyn_cast<clang::ParmVarDecl>(decl);
        own && own->getDeclContext() == caller) {
      if (stream && !IsStreamInterface(kind)) return Error::kNoStream;
      binding.declaration = own->getFunctionScopeIndex();
      return binding;
    }
    if (stream && !IsStreamInstance(kind)) return Error::kNoStream;
    binding.declaration = decl->getNameAsString();
    binding.depth = StreamDepth(decl, kind);
    // Only language constants may fold from a declaration. A scoped enum
    // cannot promote to an integer but can bind its own type directly.
    const auto from = arg->getType();
    if (stream || binding.lane || !from->isIntegralOrEnumerationType() ||
        (from->isScopedEnumeralType() &&
         !ctx.hasSameUnqualifiedType(from, type)) ||
        !arg->isCXX11ConstantExpr(ctx, &eval.Val) || !eval.Val.isInt())
      return binding;
  } else if (!arg->EvaluateAsInt(eval, ctx)) {
    return Error::kUnbound;
  }
  if (!FitsIn64Bits(eval)) return Error::kWideConstant;
  const ScalarType dest(ctx, type);
  InvokeArguments::Constant value{dest.Width(), std::nullopt};
  if (value.width && value.width <= 64)
    value.bits = dest.Convert(eval.Val.getInt());
  return value;
}

}  // namespace

InvokeArguments::InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                                 const clang::FunctionDecl* caller,
                                 const clang::FunctionDecl* callee)
    : arity(invoke->getNumArgs()) {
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
    auto& ctx = caller->getASTContext();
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
        name_error = name ? Error::kInvalidUtf8 : Error::kUnbound;
      name.reset();
    }
    // invoke.inc appends a replica suffix when the array extent exceeds
    // one, even when the first character is a null.
    if (name && name->empty() && (!repeat || array->getSize().isOne()))
      name.reset();
  }
  ports.reserve(callee->getNumParams());
  for (unsigned i = first; i < arity; ++i) {
    const auto* arg = invoke->getArg(i);
    const auto kind = ClassifyTapaType(arg->getType());
    if (kind == TapaKind::kExecutable) continue;
    const unsigned index = ports.size();
    auto& port = ports.emplace_back(PortArg{i, kind, Error::kUnbound});
    // Keep the original arity for diagnostics even for an ill-formed call.
    if (index < callee->getNumParams()) {
      port.binding = ResolveBinding(arg, kind, caller,
                                    callee->getParamDecl(index)->getType());
    }
  }
}

namespace {

// Access positions belong to the whole upper task. A stream array hands out
// its read and write ends independently.
struct UpperTaskContext {
  const clang::FunctionDecl* func;
  clang::ASTContext& ctx;
  const std::vector<Port>& parameters;
  TaskBody& body;
  // One diagnostic location per declaration, shared by all its lanes.
  std::map<std::string, clang::SourceLocation> stream_locs;
  const bool is_top;
  uint32_t position = 0;
  std::map<std::string, int64_t> istreams_pos;
  std::map<std::string, int64_t> ostreams_pos;
  std::map<std::string, int64_t> mmaps_pos;

  UpperTaskContext(const clang::FunctionDecl* func, TaskModel& task,
                   bool is_top)
      : func(func),
        ctx(func->getASTContext()),
        parameters(task.ports),
        body(*task.body),
        is_top(is_top) {}

  bool HasFatalError() const {
    return ctx.getDiagnostics().hasFatalErrorOccurred();
  }

  void MarkEndpoint(const std::string& name, bool input, const unsigned* port,
                    std::optional<uint32_t> lane, const Endpoint& endpoint,
                    clang::SourceLocation loc) {
    // A middle task hands a parameter to exactly one child. Only the top
    // represents it as a depth-less external FIFO.
    if (port && !is_top) {
      if (!body.forwarded.emplace(StreamPort{*port, lane}, endpoint).second) {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, loc,
                         "stream port '%0' is passed to more than one task; a "
                         "stream has exactly one reader and one writer")
            << name;
      }
      return;
    }
    const auto it =
        port ? body.streams.try_emplace(name).first : body.streams.find(name);
    if (it == body.streams.end()) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, loc,
                       "stream '%0' has no channel in the parent task")
          << name;
      return;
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
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       var->getLocation(),
                       "tapa::stream '%0' must be declared at the top "
                       "level of the task body")
          << name;
      continue;
    }
    if (StreamAlias(var)) continue;
    uc.stream_locs.emplace(name, var->getBeginLoc());
    const bool array = kind == TapaKind::kStreams;
    const int64_t depth = StreamDepth(var, kind);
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
    if (uc.HasFatalError()) return;
    for (uint32_t i = 0; i < n; ++i) {
      uc.body.streams[array ? ArrayNameAt(name, i) : name] =
          StreamDecl{static_cast<uint64_t>(depth)};
    }
  }
}

void DiagnoseBinding(const clang::ASTContext& ctx, const clang::Expr* arg,
                     InvokeArguments::Error failure) {
  using Error = InvokeArguments::Error;
  const auto loc = arg->getBeginLoc();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  switch (failure) {
    case Error::kIndexedMmap:
      ReportCustomDiag(ctx, error, loc,
                       "a region of tapa::mmaps cannot be bound by index; "
                       "pass the whole mmaps, which hands each invocation "
                       "its next region");
      break;
    case Error::kBadIndex:
      ReportCustomDiag(ctx, error, loc,
                       "a channel array element bound to a task port "
                       "needs an integer constant index inside the "
                       "array; hardware binds one fixed channel");
      break;
    case Error::kWideConstant:
      ReportCustomDiag(ctx, error, loc,
                       "integer constant bound to a task port does not "
                       "fit the task graph's 64-bit constant form");
      break;
    case Error::kInvalidUtf8:
      ReportCustomDiag(ctx, error, loc,
                       "instance name must be valid UTF-8 in the task graph");
      break;
    case Error::kNoStream:
      ReportCustomDiag(ctx, error, loc,
                       "a stream argument must name a port of the parent task "
                       "or a channel declared in its body");
      break;
    case Error::kUnbound:
      ReportCustomDiag(
          ctx, error, loc,
          "cannot bind a %0 here; each invoke argument after the task must "
          "be a stream or mmap channel, a scalar naming a parent task "
          "parameter, or an integer constant")
          << arg->getStmtClassName();
      break;
  }
}

// Bind a scalar after resolving its name or value. invoke takes Args&&...,
// so Clang has not inserted a conversion to the child port's type.
void BindScalar(const clang::ASTContext& ctx, Instance& instance,
                const std::string& port, clang::QualType type,
                const clang::Expr* arg, const InvokeArguments::Binding& binding,
                const std::string& name, bool parent_param, int64_t lane) {
  const auto loc = arg->getBeginLoc();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  if (const auto* value = std::get_if<InvokeArguments::Constant>(&binding)) {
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
    const auto bits = value->bits ? *value->bits
                                  : ScalarType(ctx, type).Convert(
                                        llvm::APSInt(llvm::APInt(64, lane)));
    instance.args[port] =
        Arg::Constant(bits, static_cast<uint32_t>(width), TapaKind::kNotTapa);
  } else if (arg->getType()->isFloatingType() && !parent_param) {
    ReportCustomDiag(
        ctx, error, loc,
        "floating-point argument '%0' for task port '%1' must name "
        "a parent task parameter; floating-point constants are "
        "unsupported")
        << name << port;
  } else if (!ScalarType(ctx, type).CanForwardFrom(arg->getType())) {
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

void BindPort(UpperTaskContext& uc, Instance& instance, Endpoint endpoint,
              clang::QualType type, const InvokeArguments::PortArg& source,
              const clang::Expr* arg, int64_t lane) {
  const auto& param = endpoint.Formal();
  const auto& port = param.name;
  using Error = InvokeArguments::Error;
  const auto loc = arg->getBeginLoc();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  const auto& binding = source.binding;
  if (const auto* failure = std::get_if<Error>(&binding)) {
    DiagnoseBinding(uc.ctx, arg, *failure);
    return;
  }
  const auto* named = std::get_if<InvokeArguments::Named>(&binding);
  const auto* parent = named ? named->parameter() : nullptr;
  std::string name;
  if (named) {
    name = parent ? uc.parameters.at(*parent).name
                  : std::get<std::string>(named->declaration);
    if (named->channels == 0u && param.channels != 0) {
      ReportCustomDiag(
          uc.ctx, error, loc,
          "empty channel array '%0' has no element for task port '%1'")
          << name << port;
      return;
    }
    if (named->lane) name = ArrayNameAt(name, *named->lane);
  }
  const auto next =
      [&](auto& positions) -> std::pair<std::string, std::optional<uint32_t>> {
    if (!named || !named->channels || named->lane)
      return {name, named ? named->lane : std::nullopt};
    auto& pos = positions[named->cursor.empty() ? name : named->cursor];
    const uint32_t i = pos++ % *named->channels;
    return {ArrayNameAt(name, i), i};
  };
  const TapaKind kind = param.kind;
  if (IsStreamInterface(kind)) {
    const bool input = IsInputStream(kind);
    const bool array = IsStreamArrayPort(kind);
    const TapaKind channel =
        array ? (input ? TapaKind::kIStream : TapaKind::kOStream) : kind;
    auto& positions = input ? uc.istreams_pos : uc.ostreams_pos;
    for (uint32_t i = 0; i < param.channels; ++i) {
      auto [element, source_lane] = next(positions);
      if (array) endpoint.port.second = i;
      uc.MarkEndpoint(element, input, parent, source_lane, endpoint, loc);
      if (uc.HasFatalError()) return;
      instance.args[endpoint.PortName()] =
          Arg::Named(std::move(element), channel);
    }
    return;
  }

  const bool direct = parent && !named->lane;
  if (IsMmapArray(kind)) {
    // A whole memory passes through in place. The child starts distributing
    // its regions afresh from the first.
    if (!direct ||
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
      for (uint32_t i = 0; i < param.channels; ++i) {
        instance.args[ArrayNameAt(port, i)] =
            Arg::Named(ArrayNameAt(name, i), TapaKind::kMmap);
      }
    }
  } else if (IsMmapInterface(kind)) {
    if (!direct) {
      ReportCustomDiag(uc.ctx, error, loc,
                       "memory argument '%0' for task port '%1' must "
                       "name a parent task parameter")
          << name << port;
      return;
    }
    if (IsAsyncMmap(source.kind)) {
      uc.MarkHandedOn(name, loc);
    }
    instance.args[port] = Arg::Named(next(uc.mmaps_pos).first, kind);
  } else {
    BindScalar(uc.ctx, instance, port, type, arg, binding, name, direct, lane);
  }
}

// The owner has already checked the call against its indexed edge.
void BindInvocation(UpperTaskContext& uc, const SourceFunction::Call& call,
                    const InvokeArguments& args, const TaskModel& child,
                    bool returning_pl_leaf) {
  const auto& [invoke, task_fn] = call;
  if (args.ports.size() != task_fn->getNumParams()) {
    ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                     invoke->getArg(0)->getBeginLoc(),
                     "invoke binds %0 port arguments to task '%1', which "
                     "has %2 parameters; bind every parameter once")
        << std::to_string(args.ports.size()) << task_fn->getNameAsString()
        << std::to_string(task_fn->getNumParams());
    return;
  }
  const int64_t count = InvokeCount(args.repeat);
  if (!count) return;
  // Hardware starts a detached task once per invocation of its parent, so
  // one that returns does not keep running.
  if (args.step < 0 && returning_pl_leaf) {
    ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Warning,
                     invoke->getArg(0)->getBeginLoc(),
                     "detached task '%0' can return: in hardware it runs "
                     "once per invocation of '%1', which does not wait for "
                     "it to finish; a task meant to run continuously must "
                     "never return")
        << task_fn->getNameAsString() << uc.func->getNameAsString();
  }
  if (args.name_error)
    DiagnoseBinding(uc.ctx, invoke->getArg(1), *args.name_error);
  // A fatal diagnostic stops emission. Continuing to materialize the
  // remaining lanes could still allocate billions of invalid instances.
  if (uc.HasFatalError()) return;
  auto& instances = uc.body.instances[child.name];
  for (int64_t lane = 0; lane < count; ++lane) {
    const auto index = static_cast<uint32_t>(instances.size());
    Instance& instance = instances.emplace_back(
        Instance{args.step, args.name, {}, uc.position++});
    if (instance.name && args.repeat)
      *instance.name += "_" + std::to_string(lane);
    for (unsigned i = 0; i < args.ports.size(); ++i) {
      const auto& source = args.ports[i];
      BindPort(uc, instance, {&child, index, {i, std::nullopt}},
               task_fn->getParamDecl(i)->getType(), source,
               invoke->getArg(source.index), lane);
      if (uc.HasFatalError()) return;
    }
  }
}

// Prune unused FIFOs and report unbalanced producer/consumer pairs.
void ValidateStreams(UpperTaskContext& uc) {
  for (auto it = uc.body.streams.begin(); it != uc.body.streams.end();) {
    const auto& [name, stream] = *it;
    if (!stream.depth) {
      ++it;  // The kernel boundary provides the other endpoint.
      continue;
    }
    const auto loc = uc.stream_locs.at(ArrayBaseName(name));
    if (!stream.produced_by && !stream.consumed_by) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Warning, loc,
                       "stream '%0' is declared but never used")
          << name;
      it = uc.body.streams.erase(it);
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
      ReportCustomDiag(
          ctx, clang::DiagnosticsEngine::Error, invoke->getExprLoc(),
          "task '%0' invokes a task outside the first tapa::task() "
          "statement of its body; hardware instantiates only that "
          "statement's invokes and runs any other as a plain call, "
          "so chain every invoke onto one tapa::task() statement")
          .AddString(func->getNameAsString());
    });
    if (!first || IsPassiveStmt(ctx, child)) continue;
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, child->getBeginLoc(),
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
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, func->getLocation(),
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
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, what->getBeginLoc(),
                     "an invoke must name its task function directly; a "
                     "function pointer, a lambda or any other callable "
                     "names no task to instantiate");
  }
}

bool ProgramBuilder::ParseTaskBody(const SourceFunction& source, Function& task,
                                   FunctionNames& names) {
  const auto& edges = task.invokes;
  if (!source.chain) return !task.body && edges.empty();
  if (!task.body) return false;
  const auto* body = source.decl->getBody();
  UpperTaskContext uc(source.decl, task, task.name == top_);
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

  // Ignore indirect calls here, diagnosed in every TU before replay.
  // Arguments may shift across TUs, but the owner's own arity must agree.
  bool complete = source.invalid_chain.isInvalid();
  auto next = edges.begin();
  for (const auto& call : source.calls) {
    if (!complete || uc.HasFatalError()) break;
    if (!call.callee) continue;
    const InvokeArguments args(call.invoke, source.decl, call.callee);
    if (next == edges.end() || next->callee.key != names.Get(call.callee).key ||
        next->args.arity != args.arity || !(next->args == args)) {
      complete = false;
      break;
    }
    const auto& child = (next++)->callee;
    BindInvocation(uc, call, args, child,
                   !task.calls.empty() && child.returns &&
                       child.level == TaskLevel::kLower &&
                       child.target == SynthTarget::HLS);
  }
  // Only live AI Engine routes need the bindings after the one-use check.
  if (!stream_closes_ || task.calls.empty()) uc.body.forwarded.clear();
  if (!uc.HasFatalError()) ValidateStreams(uc);
  return complete && next == edges.end();
}

}  // namespace tapa::cc
