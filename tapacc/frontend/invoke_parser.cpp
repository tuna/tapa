#include "invoke_parser.h"

#include <limits>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <vector>

#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/APFloat.h"
#include "llvm/ADT/APSInt.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "discover.h"
#include "names.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

// The element an indexed channel array argument (`q[2]`) names: hardware
// binds one fixed channel, so the index must be an integer constant inside
// the array, or nullopt.
std::optional<std::string> ArrayElementArg(
    const clang::ASTContext& ctx, const clang::CXXOperatorCallExpr* op) {
  const auto* base =
      llvm::dyn_cast<clang::DeclRefExpr>(op->getArg(0)->IgnoreParenImpCasts());
  if (base == nullptr || op->getNumArgs() != 2) return std::nullopt;
  const std::optional<llvm::APSInt> index =
      op->getArg(1)->getIntegerConstantExpr(ctx);
  const int64_t length = IntTemplateArg(base->getType(), 1).value_or(0);
  if (!index || index->isNegative() || index->getActiveBits() > 63 ||
      index->getExtValue() >= length) {
    return std::nullopt;
  }
  return ArrayNameAt(base->getNameInfo().getAsString(),
                     static_cast<int>(index->getExtValue()));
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
  const uint64_t bits = value.extOrTrunc(64).getZExtValue();
  if (!type->isIntegralOrEnumerationType()) return bits;
  llvm::APSInt converted(llvm::APInt(/*numBits=*/64, bits),
                         /*isUnsigned=*/true);
  converted = converted.extOrTrunc(ctx.getIntWidth(type));
  converted.setIsSigned(type->isSignedIntegerOrEnumerationType());
  return converted.getZExtValue();
}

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

// step (bulk-synchronous mode), vector length, and whether an explicit instance
// name is present, from the invoke method's template specialization arguments.
struct InvokeMode {
  int64_t step = 0;
  int64_t vec_length = 1;
  bool has_name = false;
};

InvokeMode GetInvokeMode(const clang::CXXMemberCallExpr* invoke) {
  InvokeMode mode;
  const auto* method =
      llvm::dyn_cast_or_null<clang::CXXMethodDecl>(invoke->getCalleeDecl());
  if (method == nullptr) return mode;
  const auto* spec_args = method->getTemplateSpecializationArgs();
  if (spec_args == nullptr) return mode;
  const auto args = spec_args->asArray();
  using TA = clang::TemplateArgument;

  // Key the mode off the overload's own shape, never off flat
  // template-argument positions: an empty Args pack contributes nothing to
  // the flat list, so a name-only invoke's name_size would otherwise be
  // misread as the vector length — spawning one instance per name
  // character instead of one instance, named.
  if (const auto* fun_template = method->getPrimaryTemplate()) {
    bool step_seen = false;
    const auto params = fun_template->getTemplateParameters()->asArray();
    for (unsigned pos = 0; pos < params.size() && pos < args.size(); ++pos) {
      const auto* nttp =
          llvm::dyn_cast<clang::NonTypeTemplateParmDecl>(params[pos]);
      if (nttp == nullptr || args[pos].getKind() != TA::Integral) continue;
      const clang::QualType type = nttp->getType();
      if (type->isEnumeralType()) {
        // The InvokeMode argument (join/detach/sequential).
        mode.step = args[pos].getAsIntegral().getSExtValue();
        step_seen = true;
      } else if (type->isSpecificBuiltinType(clang::BuiltinType::Int)) {
        // The stub spells the mode int and follows it with n; the real
        // headers spell it InvokeMode and follow it with n. Either way the
        // first int non-type parameter is the mode and the second is n; a
        // size_t parameter is the name length and carries no mode.
        if (!step_seen) {
          mode.step = args[pos].getAsIntegral().getSExtValue();
          step_seen = true;
        } else {
          mode.vec_length = args[pos].getAsIntegral().getSExtValue();
        }
      }
    }
  }

  mode.has_name = InvokeNamesInstance(invoke);
  return mode;
}

// Distribute an array over scalar ports in order of use, wrapping at its
// length. An explicitly indexed channel already names a single element.
std::string NextElement(const std::string& name, const clang::DeclRefExpr* ref,
                        std::map<std::string, int64_t>& positions) {
  if (ref == nullptr) return name;
  const TapaKind kind = ClassifyTapaType(ref->getType());
  if (kind != TapaKind::kMmaps && kind != TapaKind::kStreams &&
      !IsStreamArrayPort(kind)) {
    return name;
  }
  const int64_t len = IntTemplateArg(ref->getType(), 1).value_or(0);
  return len > 0 ? ArrayNameAt(name, positions[name]++ % len) : name;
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
    const int64_t n = array ? IntTemplateArg(var->getType(), 1).value_or(0) : 1;
    for (int64_t i = 0; i < n; ++i) {
      uc.task.streams[array ? ArrayNameAt(name, i) : name] =
          StreamDecl{static_cast<uint64_t>(depth), var};
    }
  }
}

// Walk `task_obj`'s `tapa::task::invoke(...)` chain: resolve the callee task,
// push one `Instance` per vector lane, and bind each argument to its callee
// port — distributing array arguments across scalar ports by access position
// and marking each stream endpoint as it is bound.
void ParseInvocations(
    UpperTaskContext& uc, const clang::Expr* task_obj,
    llvm::function_ref<std::string(const clang::FunctionDecl*, unsigned)>
        parameter_name,
    llvm::function_ref<bool(const clang::FunctionDecl*)> returning_pl_leaf) {
  const auto mangler = CreateMangleContext(uc.ctx);
  std::map<const clang::Expr*, int> seq_pos;
  uint32_t position = 0;

  for (const clang::CXXMemberCallExpr* invoke : GetInvokes(task_obj)) {
    const clang::FunctionDecl* task_fn = InvokeCallee(invoke);
    // The graph instantiates a task by its function; a callable reached
    // any other way would silently drop out of it.
    if (invoke->getNumArgs() == 0 || task_fn == nullptr) {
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
    if (const unsigned params = task_fn->getNumParams(),
        bound = static_cast<unsigned>(InvokePortArgs(invoke).size());
        bound != params) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                       invoke->getArg(0)->getBeginLoc(),
                       "invoke binds %0 port arguments to task '%1', which "
                       "has %2 parameters; bind every parameter once")
          << std::to_string(bound) << task_fn->getNameAsString()
          << std::to_string(params);
      continue;
    }
    const InvokeMode mode = GetInvokeMode(invoke);
    // Hardware starts a detached task once per invocation of its parent, so
    // one that returns does not keep running.
    if (mode.step < 0 && returning_pl_leaf(task_fn)) {
      ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Warning,
                       invoke->getArg(0)->getBeginLoc(),
                       "detached task '%0' can return: in hardware it runs "
                       "once per invocation of '%1', which does not wait for "
                       "it to finish; a task meant to run continuously must "
                       "never return")
          << task_fn->getNameAsString() << uc.task.def->getNameAsString();
    }
    bool has_executable = false;
    std::string task_name;
    const clang::FunctionDecl* callee = nullptr;

    for (int64_t i_vec = 0; i_vec < mode.vec_length; ++i_vec) {
      for (unsigned i = 0; i < invoke->getNumArgs(); ++i) {
        const clang::Expr* arg = invoke->getArg(i);
        const clang::Expr* unparenthesized = arg->IgnoreParens();
        const clang::Expr* core = unparenthesized->IgnoreImpCasts();

        if (ClassifyTapaType(arg->getType()) == TapaKind::kExecutable) {
          has_executable = true;
          continue;
        }

        const auto* decl_ref = llvm::dyn_cast<clang::DeclRefExpr>(core);
        const auto* mat =
            llvm::dyn_cast<clang::MaterializeTemporaryExpr>(unparenthesized);
        const auto* op_call =
            mat ? llvm::dyn_cast<clang::CXXOperatorCallExpr>(
                      mat->getSubExpr()->IgnoreParenImpCasts())
                : nullptr;
        const bool is_seq = ClassifyTapaType(arg->getType()) == TapaKind::kSeq;
        clang::Expr::EvalResult int_eval;
        // Named integers must be language constants; a read-only runtime
        // parameter cannot be folded from its declaration alone.
        const bool evaluates_to_int =
            !op_call && !is_seq &&
            (!decl_ref || arg->isIntegerConstantExpr(uc.ctx)) &&
            arg->EvaluateAsInt(int_eval, uc.ctx);
        std::optional<llvm::APSInt> as_int;
        bool too_wide = false;
        if (evaluates_to_int) {
          if (FitsIn64Bits(int_eval)) {
            as_int = int_eval.Val.getInt();
          } else {
            too_wide = true;
          }
        }
        const bool is_int_constant = evaluates_to_int && !too_wide;

        std::string arg_name;
        // Set instead of `arg_name` when the argument is an integer constant.
        std::optional<llvm::APSInt> arg_value;
        if (too_wide) {
          ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                           arg->getBeginLoc(),
                           "integer constant bound to a task port does not "
                           "fit the task graph's 64-bit constant form");
          continue;
        } else if (is_int_constant) {
          arg_value = *as_int;
        } else if (decl_ref != nullptr) {
          arg_name = decl_ref->getNameInfo().getAsString();
        } else if (op_call != nullptr) {
          const std::optional<std::string> element =
              ArrayElementArg(uc.ctx, op_call);
          if (!element) {
            ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                             arg->getBeginLoc(),
                             "a channel array element bound to a task port "
                             "needs an integer constant index inside the "
                             "array; hardware binds one fixed channel");
            continue;
          }
          arg_name = *element;
        }

        if (decl_ref != nullptr || op_call != nullptr || is_int_constant ||
            is_seq) {
          if (i == 0) {
            callee = decl_ref == nullptr
                         ? nullptr
                         : llvm::dyn_cast_or_null<clang::FunctionDecl>(
                               decl_ref->getDecl()->getAsFunction());
            if (callee == nullptr) break;  // not a task reference
            task_name = TaskName(*mangler, callee);
            uc.task.instances[task_name].push_back(
                Instance{mode.step, std::nullopt, {}, position++});
            continue;
          }
          if (callee == nullptr) continue;

          const int skip = (mode.has_name ? 1 : 0) + (has_executable ? 1 : 0);
          const int param_idx = static_cast<int>(i) - 1 - skip;
          if (param_idx < 0 ||
              param_idx >= static_cast<int>(callee->getNumParams())) {
            continue;
          }
          const clang::ParmVarDecl* param = callee->getParamDecl(param_idx);
          const std::string port = parameter_name(callee, param_idx);
          const TapaKind pk = ClassifyTapaType(param);

          std::vector<Instance>& insts = uc.task.instances[task_name];
          const uint32_t inst_index = static_cast<uint32_t>(insts.size() - 1);

          auto set_arg = [&](const std::string& a, const std::string& p,
                             TapaKind cat) {
            insts.back().args[p] = Arg::Named(a, cat);
          };
          // Constants are sized to the child scalar port. `invoke` binds its
          // arguments to `Args&&...`, so the AST never holds an implicit
          // conversion to the child's parameter type -- the frontend has to
          // ask clang for one.
          auto set_const = [&](const llvm::APSInt& v, const std::string& p) {
            const clang::QualType type = param->getType();
            const uint32_t width = ScalarWidth(uc.ctx, type);
            if (width > 64) {
              ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                               arg->getBeginLoc(),
                               "integer constant bound to the %0-bit task "
                               "port '%1' does not fit the task graph's "
                               "64-bit constant form")
                  << std::to_string(width) << p;
              return;
            }
            insts.back().args[p] = Arg::Constant(
                ConvertToPortType(uc.ctx, v, type), width, TapaKind::kNotTapa);
          };

          if (pk == TapaKind::kMmap || pk == TapaKind::kAsyncMmap) {
            // Memory reaches a task through the parent's own port; a local
            // copy of the parent's mmap names no port the graph can wire.
            if (decl_ref == nullptr ||
                !llvm::isa<clang::ParmVarDecl>(decl_ref->getDecl()) ||
                decl_ref->getDecl()->getDeclContext() != uc.task.def) {
              ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                               arg->getBeginLoc(),
                               "memory argument '%0' for task port '%1' must "
                               "name a parent task parameter")
                  << arg_name << port;
              continue;
            }
            if (ClassifyTapaType(decl_ref->getType()) == TapaKind::kAsyncMmap) {
              uc.MarkHandedOn(arg_name, arg->getBeginLoc());
            }
            set_arg(NextElement(arg_name, decl_ref, uc.mmaps_pos), port, pk);
          } else if (IsMmapArray(pk)) {
            // An upper task hands its whole mmaps or hmap on to another
            // upper task: each port of the child binds the parent's port in
            // the same place, and the child hands its regions out afresh
            // from the first, as software simulation does.
            if (decl_ref == nullptr ||
                !llvm::isa<clang::ParmVarDecl>(decl_ref->getDecl()) ||
                decl_ref->getDecl()->getDeclContext() != uc.task.def ||
                !uc.ctx.hasSameUnqualifiedType(
                    decl_ref->getType().getNonReferenceType(),
                    param->getType().getNonReferenceType())) {
              ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                               arg->getBeginLoc(),
                               "memory argument '%0' for task port '%1' must "
                               "name a parent task parameter of type '%2'")
                  << arg_name << port
                  << param->getType().getNonReferenceType().getAsString(
                         uc.ctx.getPrintingPolicy());
              continue;
            }
            if (pk == TapaKind::kHmap) {
              set_arg(arg_name, port, TapaKind::kMmap);
            } else {
              const int64_t n = IntTemplateArg(param->getType(), 1).value_or(0);
              for (int64_t j = 0; j < n; ++j) {
                set_arg(ArrayNameAt(arg_name, static_cast<int>(j)),
                        ArrayNameAt(port, static_cast<int>(j)),
                        TapaKind::kMmap);
              }
            }
          } else if (IsStreamInterface(pk)) {
            const bool input = IsInputStream(pk);
            const bool array = IsStreamArrayPort(pk);
            const TapaKind channel =
                array ? (input ? TapaKind::kIStream : TapaKind::kOStream) : pk;
            auto& positions = input ? uc.istreams_pos : uc.ostreams_pos;
            const int64_t n = array ? ArraySize(param) : 1;
            for (int64_t j = 0; j < n; ++j) {
              const std::string element =
                  NextElement(arg_name, decl_ref, positions);
              uc.MarkEndpoint(element, input, Endpoint{task_name, inst_index},
                              arg->getBeginLoc());
              set_arg(element, array ? ArrayNameAt(port, j) : port, channel);
            }
          } else if (is_seq) {
            set_const(llvm::APSInt(llvm::APInt(64, seq_pos[arg]++)), port);
          } else if (arg_value) {
            set_const(*arg_value, port);
          } else {
            // Names identify parent ports, not arbitrary scalar variables
            // whose unqualified names might collide with those ports.
            const bool names_parent_parameter =
                decl_ref &&
                llvm::isa<clang::ParmVarDecl>(decl_ref->getDecl()) &&
                decl_ref->getDecl()->getDeclContext() == uc.task.def;
            if (arg->getType()->isFloatingType() && !names_parent_parameter) {
              auto diag = ReportCustomDiag(
                  uc.ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
                  "floating-point argument '%0' for task port '%1' must name "
                  "a parent task parameter; floating-point constants are "
                  "unsupported");
              diag.AddString(arg_name);
              diag.AddString(port);
              continue;
            }
            if (!CanForwardScalar(uc.ctx, arg->getType(), param->getType())) {
              auto diag = ReportCustomDiag(
                  uc.ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
                  "unsupported runtime scalar conversion from '%0' to '%1' "
                  "for task port '%2'; use matching scalar types and convert "
                  "inside a leaf task");
              diag.AddString(arg->getType().getAsString());
              diag.AddString(param->getType().getAsString());
              diag.AddString(port);
              continue;
            }
            if (!names_parent_parameter) {
              auto diag = ReportCustomDiag(
                  uc.ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
                  "runtime scalar argument '%0' for task port '%1' must name "
                  "a parent task parameter");
              diag.AddString(arg_name);
              diag.AddString(port);
              continue;
            }
            set_arg(arg_name, port, TapaKind::kNotTapa);  // scalar
          }
          continue;
        }

        if (const auto* str = llvm::dyn_cast<clang::StringLiteral>(core)) {
          if (i == 1 && mode.has_name && !task_name.empty()) {
            std::string name = str->getString().str();
            if (mode.vec_length > 1) {
              name += "_" + std::to_string(i_vec);
            }
            uc.task.instances[task_name].back().name = std::move(name);
            continue;
          }
        }

        // `mmaps::operator[]` hands out a reference, so an indexed region
        // arrives here, not as an indexed stream does.
        if (const auto* op = llvm::dyn_cast<clang::CXXOperatorCallExpr>(core);
            op != nullptr && op->getOperator() == clang::OO_Subscript &&
            ClassifyTapaType(op->getArg(0)->getType()) == TapaKind::kMmaps) {
          ReportCustomDiag(uc.ctx, clang::DiagnosticsEngine::Error,
                           arg->getBeginLoc(),
                           "a region of tapa::mmaps cannot be bound by index; "
                           "pass the whole mmaps, which hands each invocation "
                           "its next region");
          continue;
        }
        ReportCustomDiag(
            uc.ctx, clang::DiagnosticsEngine::Error, arg->getBeginLoc(),
            "cannot bind a %0 here; each invoke argument after the task must "
            "be a stream or mmap channel, a scalar naming a parent task "
            "parameter, or an integer constant")
            .AddString(arg->getStmtClassName());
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

void ParseUpperTask(
    clang::ASTContext& ctx, TaskModel& task, bool is_top,
    llvm::function_ref<std::string(const clang::FunctionDecl*, unsigned)>
        parameter_name,
    llvm::function_ref<bool(const clang::FunctionDecl*)> returning_pl_leaf) {
  const clang::FunctionDecl* func = task.def;
  if (func == nullptr || !func->hasBody()) return;
  const clang::Expr* task_obj = GetTapaTaskObject(func->getBody());
  if (task_obj == nullptr) return;  // leaf task

  UpperTaskContext uc(ctx, task, is_top);
  DiagnoseUpperBody(uc, func);
  for (const clang::Stmt* stmt : func->getBody()->children()) {
    CollectStreamDecls(uc, stmt, /*nested=*/false);
  }
  ParseInvocations(uc, task_obj, parameter_name, returning_pl_leaf);
  ValidateStreams(uc);
}

}  // namespace tapa::cc
