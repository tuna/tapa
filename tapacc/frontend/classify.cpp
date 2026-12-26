#include "classify.h"

#include <utility>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/ExprCXX.h"
#include "llvm/ADT/StringRef.h"

#include "type_args.h"

namespace tapa::cc {

namespace {

// The exact record names Clang prints without template arguments.
constexpr std::pair<TapaKind, llvm::StringLiteral> kTypeNames[] = {
    {TapaKind::kIStream, "istream"},
    {TapaKind::kOStream, "ostream"},
    {TapaKind::kIStreams, "istreams"},
    {TapaKind::kOStreams, "ostreams"},
    {TapaKind::kIFrames, "iframes"},
    {TapaKind::kOFrames, "oframes"},
    {TapaKind::kStream, "stream"},
    {TapaKind::kStreams, "streams"},
    {TapaKind::kMmap, "mmap"},
    {TapaKind::kMmaps, "mmaps"},
    {TapaKind::kAsyncMmap, "async_mmap"},
    {TapaKind::kHmap, "hmap"},
    {TapaKind::kTask, "task"},
    {TapaKind::kSeq, "seq"},
    {TapaKind::kExecutable, "executable"},
};

TapaKind ClassifyByQualifiedName(llvm::StringRef name) {
  if (name.consume_front("tapa::")) {
    for (const auto& [kind, spelling] : kTypeNames) {
      if (name == spelling) return kind;
    }
  }
  return TapaKind::kNotTapa;
}

}  // namespace

TapaKind ClassifyTapaType(clang::QualType type) {
  type = type.getNonReferenceType();
  const clang::NamedDecl* decl = type->getAsRecordDecl();
  // A dependent specialization may have only its template declaration.
  // A bare template parameter has neither.
  if (!decl) {
    if (const auto* spec = type->getAsNonAliasTemplateSpecializationType())
      decl = spec->getTemplateName().getAsTemplateDecl();
  }
  return decl ? ClassifyByQualifiedName(decl->getQualifiedNameAsString())
              : TapaKind::kNotTapa;
}

int64_t StreamDepth(const clang::ValueDecl* decl, TapaKind kind) {
  if (!IsStreamInstance(kind)) return 0;
  return IntTemplateArg(decl->getType(), kind == TapaKind::kStreams ? 2 : 1)
      .value_or(0);
}

const clang::Expr* MoveOperand(const clang::Expr* expr) {
  const auto* call = llvm::dyn_cast<clang::CallExpr>(expr);
  return call && call->isCallToStdMove() ? call->getArg(0) : nullptr;
}

static std::optional<NamedSource> FindSource(const clang::Expr* expr,
                                             bool for_close) {
  if (!expr) return std::nullopt;
  // A close follows the original stream through reference casts and
  // std::move, even inside a handle copy or an array subscript. Invoke
  // arguments have their own rules for the expressions they admit.
  const auto operand = [for_close](const clang::Expr* arg) {
    while (true) {
      arg = arg->IgnoreParenImpCasts();
      if (!for_close || !arg->isGLValue()) return arg;
      const auto* cast = llvm::dyn_cast<clang::CastExpr>(arg);
      if (cast && cast->getCastKind() == clang::CK_NoOp)
        arg = cast->getSubExpr();
      else if (const auto* moved = MoveOperand(arg))
        arg = moved;
      else
        return arg;
    }
  };
  expr = operand(expr);
  // A copied stream handle still refers to the same queue. In C++14 a
  // selected lane can have a copy even when the source spells none.
  if (!llvm::isa<clang::DeclRefExpr, clang::CXXOperatorCallExpr>(expr) &&
      !expr->getType().isNull() &&
      IsStream(ClassifyTapaType(expr->getType()))) {
    expr = operand(expr->IgnoreUnlessSpelledInSource());
    if (const auto* copy = llvm::dyn_cast<clang::CXXConstructExpr>(expr);
        copy && copy->getConstructor()->isCopyOrMoveConstructor())
      expr = operand(copy->getArg(0));
  }
  if (const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(expr)) {
    const auto* decl = ref->getDecl();
    return NamedSource{decl, ClassifyTapaType(decl->getType())};
  }
  const auto* op = llvm::dyn_cast<clang::CXXOperatorCallExpr>(expr);
  if (!op || op->getOperator() != clang::OO_Subscript || op->getNumArgs() != 2)
    return std::nullopt;
  const auto* array = operand(op->getArg(0));
  const auto kind = ClassifyTapaType(array->getType());
  if (!IsChannelArray(kind)) return std::nullopt;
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

std::optional<NamedSource> GetNamedSource(const clang::Expr* expr) {
  return FindSource(expr, /*for_close=*/false);
}

std::optional<NamedSource> GetStreamCloseSource(const clang::Expr* expr) {
  return FindSource(expr, /*for_close=*/true);
}

const char* TapaTypeName(TapaKind kind) {
  for (const auto& [candidate, spelling] : kTypeNames) {
    if (kind == candidate) return spelling.data();
  }
  return "?";
}

const char* TapaKindCat(TapaKind kind) {
  if (IsMmapArray(kind)) kind = TapaKind::kMmap;
  if (IsMmapInterface(kind) || IsStreamInterface(kind)) {
    return TapaTypeName(kind);
  }
  return "scalar";
}

}  // namespace tapa::cc
