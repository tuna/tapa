#include "classify.h"

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/IgnoreExpr.h"
#include "clang/Basic/Builtins.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/StringRef.h"

#include "type_args.h"

namespace tapa::cc {

TapaKind ClassifyTapaType(clang::QualType type) {
  type = type.getNonReferenceType();
  const clang::NamedDecl* decl = type->getAsRecordDecl();
  // A dependent specialization may have only its template declaration.
  // A bare template parameter has neither.
  if (!decl) {
    if (const auto* spec = type->getAsNonAliasTemplateSpecializationType())
      decl = spec->getTemplateName().getAsTemplateDecl();
  }
  if (!decl) return TapaKind::kNotTapa;
  // Clang also prints the typedef name of an anonymous record.
  const auto text = decl->getQualifiedNameAsString();
  llvm::StringRef name(text);
  if (name.consume_front("tapa::"))
    for (const auto& record : detail::kRecords)
      if (record.spelling == name) return record.kind;
  return TapaKind::kNotTapa;
}

bool HasStreamParameter(const clang::FunctionDecl* func) {
  return llvm::any_of(func->parameters(), [](const auto* param) {
    return IsStream(ClassifyTapaType(param));
  });
}

int64_t StreamDepth(const clang::ValueDecl* decl, TapaKind kind) {
  if (!IsStreamInstance(kind)) return 0;
  return IntTemplateArg(decl->getType(), IsChannelArray(kind) ? 2 : 1)
      .value_or(0);
}

namespace {

// An xvalue can cast directly to a base view. Keep unwrapping through
// reference casts, including those exposing a materialized temporary.
const clang::Expr* IgnoreReferenceCasts(const clang::Expr* expr,
                                        const clang::ASTContext& ctx) {
  return clang::IgnoreExprNodes(
      expr, clang::IgnoreImplicitSingleStep, clang::IgnoreBaseCastsSingleStep,
      [&](clang::Expr* e) { return e->IgnoreParenNoopCasts(ctx); });
}

llvm::StringRef StdName(const clang::NamedDecl* decl) {
  return decl && decl->isInStdNamespace() && decl->getIdentifier()
             ? decl->getName()
             : llvm::StringRef();
}

// A direct address names its operand in both *&out and (&out)->close().
// An overloaded operator& can return a different object.
const clang::Expr* AddressOperand(const clang::Expr* expr,
                                  bool receiver = false) {
  if (const auto* op = llvm::dyn_cast<clang::UnaryOperator>(expr);
      op && (op->getOpcode() == clang::UO_AddrOf ||
             (receiver && op->getOpcode() == clang::UO_Deref)))
    return op->getSubExpr();
  const auto* call = llvm::dyn_cast<clang::CallExpr>(expr);
  if (!call || call->getNumArgs() != 1) return nullptr;
  const auto* fn = call->getDirectCallee();
  if (fn && (fn->getBuiltinID() == clang::Builtin::BI__builtin_addressof ||
             (!fn->isVariadic() && StdName(fn) == "addressof")))
    return call->getArg(0);
  return nullptr;
}

// A reference or its address can come from the same selected operand.
const clang::Expr* SelectedOperand(const clang::Expr* expr,
                                   const clang::ASTContext& ctx,
                                   bool receiver = false) {
  if (const auto* list = llvm::dyn_cast<clang::InitListExpr>(expr);
      list && list->getNumInits() == 1)
    return list->getInit(0);
  if (const auto* cond = llvm::dyn_cast<clang::ConditionalOperator>(expr)) {
    if (auto test = cond->getCond()->getIntegerConstantExpr(ctx))
      return test->isZero() ? cond->getFalseExpr() : cond->getTrueExpr();
  }
  if (const auto* op = llvm::dyn_cast<clang::BinaryOperator>(expr);
      op && op->getOpcode() == clang::BO_Comma &&
      (receiver || !op->getLHS()->HasSideEffects(ctx)))
    return op->getRHS();
  return receiver ? AddressOperand(expr, /*receiver=*/true) : nullptr;
}

// Follow builtins and known forwarding calls. Only a reference wrapper
// can be passed by value without copying the referenced object.
const clang::Expr* ForwardedOperand(const clang::Expr* expr,
                                    const clang::ASTContext& ctx) {
  if (const auto* next = SelectedOperand(expr, ctx)) return next;
  if (const auto* op = llvm::dyn_cast<clang::UnaryOperator>(expr);
      op && op->getOpcode() == clang::UO_Deref) {
    expr = op->getSubExpr()->IgnoreParens();
    while (const auto* next = SelectedOperand(expr, ctx))
      expr = next->IgnoreParens();
    return AddressOperand(expr);
  }
  const auto* call = llvm::dyn_cast<clang::CallExpr>(expr);
  if (!call || call->getNumArgs() != 1) return nullptr;
  const auto* fn = call->getDirectCallee();
  // -ffreestanding and -fno-builtin hide std::move's builtin ID.
  if (!fn || fn->isVariadic()) return nullptr;
  const auto name = StdName(fn);
  if (expr->isPRValue())
    return name == "ref" || name == "cref" ? call->getArg(0) : nullptr;
  if (name == "move" || name == "forward" || name == "forward_like" ||
      name == "as_const" || name == "move_if_noexcept")
    return call->getArg(0);
  return nullptr;
}

// Each temporary wrapper, including a copy, must lead back to an lvalue
// of the accessor's result type. Never look through a value-owning proxy.
const clang::Expr* ReferenceOperand(const clang::Expr* expr,
                                    const clang::ASTContext& ctx) {
  if (!expr->isGLValue()) return nullptr;
  const auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(expr);
  if (!member) return ForwardedOperand(expr, ctx);
  const auto* method = member->getMethodDecl();
  if (!method || !member->isLValue() || member->getNumArgs() ||
      !(llvm::isa<clang::CXXConversionDecl>(method) ||
        (method->getIdentifier() && method->getName() == "get")))
    return nullptr;
  const clang::Expr* arg = member->getImplicitObjectArgument();
  do {
    arg = IgnoreReferenceCasts(arg, ctx);
    if (StdName(arg->getType()->getAsRecordDecl()) != "reference_wrapper")
      return nullptr;
    if (const auto* init = llvm::dyn_cast<clang::CXXConstructExpr>(arg);
        init && init->getNumArgs() == 1)
      arg = init->getArg(0);
    else
      arg = ForwardedOperand(arg, ctx);
  } while (arg && !ctx.hasSameUnqualifiedType(arg->getType(), expr->getType()));
  return arg && arg->isLValue() ? arg : nullptr;
}

}  // namespace

bool IsBindingOperation(const clang::Expr* expr, const clang::ASTContext& ctx) {
  const auto type = expr->getType();
  if (const auto* call = llvm::dyn_cast<clang::CallExpr>(expr)) {
    return ClassifyTapaType(type) == TapaKind::kExecutable ||
           AddressOperand(call) || GetNamedSource(call) ||
           (call->isPRValue() ? ForwardedOperand(call, ctx)
                              : ReferenceOperand(call, ctx));
  }
  const auto name = StdName(type->getAsRecordDecl());
  return ClassifyTapaType(type) != TapaKind::kNotTapa ||
         name == "reference_wrapper" || name == "basic_string";
}

const clang::Expr* Referent(const clang::Expr* expr,
                            const clang::ASTContext& ctx) {
  while (!expr->isValueDependent()) {
    expr = IgnoreReferenceCasts(expr, ctx);
    const auto* next = ReferenceOperand(expr, ctx);
    if (!next) break;
    expr = next;
  }
  return expr;
}

std::optional<NamedSource> GetNamedSource(const clang::Expr* expr,
                                          const clang::ASTContext* ctx,
                                          bool receiver) {
  if (!expr) return std::nullopt;
  // A copied handle still refers to the same queue. A copied array has
  // its own invocation cursor, which a fixed subscript bypasses.
  bool copied = false;
  const clang::Expr* subscript = nullptr;
  while (true) {
    expr = expr->IgnoreParenImpCasts();
    if (ctx) {
      expr = Referent(expr, *ctx);
      copied |= expr->isPRValue();
      if (const auto* copy = llvm::dyn_cast<clang::CXXConstructExpr>(expr);
          copy && copy->getConstructor()->isCopyOrMoveConstructor()) {
        expr = copy->getArg(0);
        continue;
      }
      if (const auto* selected = SelectedOperand(expr, *ctx, receiver)) {
        expr = selected;
        continue;
      }
    }
    // The receiver of close() can come from a write. An invocation
    // must never discard a side effect to recover a binding.
    const auto* call = llvm::dyn_cast<clang::CallExpr>(expr);
    if (!call) break;
    const auto* member = llvm::dyn_cast<clang::CXXMemberCallExpr>(call);
    const auto* method =
        llvm::dyn_cast_or_null<clang::CXXMethodDecl>(call->getDirectCallee());
    if (!method || !method->isImplicitObjectMemberFunction() ||
        (!receiver && member) || call->getNumArgs() != (member ? 1u : 2u))
      break;
    const auto op = method->getOverloadedOperator();
    const auto type = method->getFunctionObjectParameterType();
    if (op == clang::OO_Subscript && IsChannelArray(ClassifyTapaType(type)))
      subscript = call->getArg(member ? 0 : 1);
    else if (!receiver || !ctx || op != clang::OO_LessLess ||
             ClassifyTapaType(type) != TapaKind::kOStream)
      break;
    expr = member ? member->getImplicitObjectArgument() : call->getArg(0);
  }
  // A close can select a reference or its direct address.
  const bool choice = receiver && llvm::isa<clang::ConditionalOperator>(expr);
  // An unrecognized handle initializer must not create a second queue.
  if (!subscript && !choice &&
      (ctx ? llvm::isa<clang::CXXConstructExpr, clang::InitListExpr>(expr)
           : !llvm::isa<clang::DeclRefExpr>(expr)))
    return std::nullopt;
  auto type = expr->getType();
  // Check the HLS lane even if the pointer is unknown. Tracing a close
  // can only use the direct addresses in a choice.
  if (receiver && (!ctx || choice) && !type.isNull() && type->isPointerType())
    type = type->getPointeeType();
  const auto kind = type.isNull() ? TapaKind::kNotTapa : ClassifyTapaType(type);
  return NamedSource{expr, kind, copied && !subscript && IsChannelArray(kind),
                     subscript};
}

std::optional<uint32_t> FixedLane(const clang::Expr* array,
                                  const clang::Expr* subscript,
                                  const clang::ASTContext& ctx) {
  const auto count = IntTemplateArg(array->getType(), 1).value_or(0);
  const auto index = subscript->getIntegerConstantExpr(ctx);
  if (count > 0 && count <= UINT32_MAX && index && !index->isNegative() &&
      index->getActiveBits() <= 32 &&
      index->getZExtValue() < static_cast<uint64_t>(count))
    return static_cast<uint32_t>(index->getZExtValue());
  return std::nullopt;
}

const char* TapaKindCat(TapaKind kind) {
  if (IsMmapArray(kind)) kind = TapaKind::kMmap;
  if (IsMmapInterface(kind) || IsStreamInterface(kind)) {
    return TapaTypeName(kind);
  }
  return "scalar";
}

}  // namespace tapa::cc
