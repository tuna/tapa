#include "classify.h"

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/IgnoreExpr.h"
#include "clang/Basic/Builtins.h"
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

int64_t StreamDepth(const clang::ValueDecl* decl, TapaKind kind) {
  if (!IsStreamInstance(kind)) return 0;
  return IntTemplateArg(decl->getType(), IsChannelArray(kind) ? 2 : 1)
      .value_or(0);
}

namespace {

// An explicit cast can expose another materialized temporary.
const clang::Expr* IgnoreReferenceCasts(const clang::Expr* expr,
                                        const clang::ASTContext& ctx) {
  return clang::IgnoreExprNodes(
      expr, clang::IgnoreImplicitSingleStep,
      [&](clang::Expr* e) { return e->IgnoreParenNoopCasts(ctx); });
}

llvm::StringRef StdName(const clang::NamedDecl* decl) {
  return decl && decl->isInStdNamespace() && decl->getIdentifier()
             ? decl->getName()
             : llvm::StringRef();
}

// A reference or its address can come from the same selected operand.
const clang::Expr* SelectedOperand(const clang::Expr* expr,
                                   const clang::ASTContext& ctx) {
  if (const auto* list = llvm::dyn_cast<clang::InitListExpr>(expr);
      list && list->getNumInits() == 1)
    return list->getInit(0);
  if (const auto* cond = llvm::dyn_cast<clang::ConditionalOperator>(expr)) {
    if (auto test = cond->getCond()->getIntegerConstantExpr(ctx))
      return test->isZero() ? cond->getFalseExpr() : cond->getTrueExpr();
  }
  if (const auto* op = llvm::dyn_cast<clang::BinaryOperator>(expr);
      op && op->getOpcode() == clang::BO_Comma &&
      !op->getLHS()->HasSideEffects(ctx))
    return op->getRHS();
  return nullptr;
}

// Follow builtins and known forwarding calls. Only a reference wrapper
// can be passed by value without copying the referenced object.
const clang::Expr* ForwardedOperand(const clang::Expr* expr,
                                    const clang::ASTContext& ctx) {
  if (const auto* next = SelectedOperand(expr, ctx)) return next;
  const auto* op = llvm::dyn_cast<clang::UnaryOperator>(expr);
  const bool deref = op && op->getOpcode() == clang::UO_Deref;
  if (deref) {
    expr = op->getSubExpr()->IgnoreParens();
    while (const auto* next = SelectedOperand(expr, ctx))
      expr = next->IgnoreParens();
    if (const auto* addr = llvm::dyn_cast<clang::UnaryOperator>(expr);
        addr && addr->getOpcode() == clang::UO_AddrOf)
      return addr->getSubExpr();
  }
  const auto* call = llvm::dyn_cast<clang::CallExpr>(expr);
  if (!call || call->getNumArgs() != 1) return nullptr;
  const auto* fn = call->getDirectCallee();
  if (!fn) return nullptr;
  if (deref && fn->getBuiltinID() == clang::Builtin::BI__builtin_addressof)
    return call->getArg(0);
  // -ffreestanding and -fno-builtin hide std::move's builtin ID.
  if (fn->isVariadic()) return nullptr;
  const auto name = StdName(fn);
  if (!deref && expr->isPRValue())
    return name == "ref" || name == "cref" ? call->getArg(0) : nullptr;
  if (deref ? name == "addressof"
            : name == "move" || name == "forward" || name == "forward_like" ||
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
                                          const clang::ASTContext* ctx) {
  if (!expr) return std::nullopt;
  const auto operand = [ctx](const clang::Expr* arg) {
    arg = arg->IgnoreParenImpCasts();
    return ctx ? Referent(arg, *ctx) : arg;
  };
  expr = operand(expr);
  const bool temporary = expr->isPRValue();
  // A copied stream handle still refers to the same queue. In C++14 a
  // selected lane can have a copy even when the source spells none.
  if (!llvm::isa<clang::DeclRefExpr, clang::CXXOperatorCallExpr>(expr) &&
      !expr->getType().isNull() &&
      IsStream(ClassifyTapaType(expr->getType()))) {
    if (!ctx) expr = operand(expr->IgnoreUnlessSpelledInSource());
    while (true) {
      if (const auto* copy = llvm::dyn_cast<clang::CXXConstructExpr>(expr)) {
        if (!copy->getConstructor()->isCopyOrMoveConstructor())
          return std::nullopt;
        expr = operand(copy->getArg(0));
        continue;
      }
      const auto* selected = ctx ? SelectedOperand(expr, *ctx) : nullptr;
      if (!selected) break;
      expr = operand(selected);
    }
  }
  if (const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(expr)) {
    const auto* decl = ref->getDecl();
    const auto kind = ClassifyTapaType(decl->getType());
    return NamedSource{decl, kind, false, temporary && IsChannelArray(kind)};
  }
  // An unrecognized handle initializer must not create a second queue.
  std::optional<NamedSource> unresolved;
  if (ctx && !llvm::isa<clang::InitListExpr>(expr))
    unresolved = NamedSource{nullptr, TapaKind::kNotTapa};
  const auto* op = llvm::dyn_cast<clang::CXXOperatorCallExpr>(expr);
  if (!op || op->getOperator() != clang::OO_Subscript || op->getNumArgs() != 2)
    return unresolved;
  const auto* array = operand(op->getArg(0));
  const auto kind = ClassifyTapaType(array->getType());
  if (!IsChannelArray(kind)) return unresolved;
  NamedSource element{nullptr, kind, true};
  if (const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(array)) {
    element.decl = ref->getDecl();
    const auto index =
        op->getArg(1)->getIntegerConstantExpr(element.decl->getASTContext());
    if (index && !index->isNegative() && index->getActiveBits() <= 32 &&
        index->getZExtValue() < ArraySize(element.decl))
      element.index = static_cast<uint32_t>(index->getZExtValue());
  }
  return element;
}

const char* TapaKindCat(TapaKind kind) {
  if (IsMmapArray(kind)) kind = TapaKind::kMmap;
  if (IsMmapInterface(kind) || IsStreamInterface(kind)) {
    return TapaTypeName(kind);
  }
  return "scalar";
}

}  // namespace tapa::cc
