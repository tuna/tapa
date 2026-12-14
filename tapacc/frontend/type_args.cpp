#include "type_args.h"

#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/Basic/LangOptions.h"
#include "llvm/ADT/APFloat.h"
#include "llvm/ADT/StringExtras.h"
#include "llvm/Support/raw_ostream.h"

#include "diag.h"
#include "tapa/base/fixed.h"

namespace tapa::cc {

namespace {

const clang::TemplateArgument* CanonicalArg(clang::QualType type,
                                            unsigned idx) {
  const auto* spec =
      llvm::dyn_cast_or_null<clang::ClassTemplateSpecializationDecl>(
          type->getAsRecordDecl());
  if (spec == nullptr) return nullptr;
  const auto args = spec->getTemplateArgs().asArray();
  return idx < args.size() ? &args[idx] : nullptr;
}

}  // namespace

clang::QualType PeelType(clang::QualType type) {
  for (;;) {
    if (const auto* ref = type->getAs<clang::ReferenceType>()) {
      type = ref->getPointeeType();
    } else if (const auto* subst =
                   type->getAs<clang::SubstTemplateTypeParmType>()) {
      type = subst->getReplacementType();
    } else if (const auto* spec =
                   type->getAs<clang::TemplateSpecializationType>();
               spec != nullptr && spec->isTypeAlias()) {
      // An alias may add qualifiers or rearrange its arguments.
      type = spec->getAliasedType();
    } else {
      return type;
    }
  }
}

const clang::TemplateArgument* GetTemplateArg(clang::QualType type,
                                              unsigned idx) {
  type = PeelType(type);
  // Keep the element's source spelling, including typedefs.
  if (const auto* spec = type->getAs<clang::TemplateSpecializationType>()) {
    const auto args = spec->template_arguments();
    if (idx < args.size()) return &args[idx];
  }
  return CanonicalArg(type, idx);
}

std::optional<int64_t> IntTemplateArg(clang::QualType type, unsigned idx) {
  // Only the canonical specialization has evaluated non-type arguments.
  const auto* arg = CanonicalArg(PeelType(type), idx);
  if (arg == nullptr || arg->getKind() != clang::TemplateArgument::Integral)
    return std::nullopt;
  return arg->getAsIntegral().getSExtValue();
}

std::string TemplateArgName(const clang::TemplateArgument& arg) {
  std::string name;
  llvm::raw_string_ostream os(name);
  clang::LangOptions options;
  options.CPlusPlus = true;
  options.Bool = true;
  const clang::PrintingPolicy policy(options);
  arg.print(policy, os, /*IncludeType=*/false);
  return name;
}

uint64_t BitWidth(const clang::ASTContext& ctx, clang::QualType type) {
  if (type->isIncompleteType()) return 0;
  return ctx.getTypeSize(type);
}

std::string ElementTypeName(const clang::ParmVarDecl* param) {
  if (const auto* arg = GetTemplateArg(param->getType(), 0)) {
    return TemplateArgName(*arg);
  }
  return "";
}

uint64_t ElementWidth(const clang::ParmVarDecl* param) {
  if (const auto* arg = GetTemplateArg(param->getType(), 0)) {
    if (arg->getKind() == clang::TemplateArgument::Type) {
      return BitWidth(param->getASTContext(), arg->getAsType());
    }
  }
  return 0;
}

std::optional<uint32_t> GraphSizeArg(const clang::ValueDecl* decl, unsigned idx,
                                     const char* what) {
  const auto* arg = CanonicalArg(PeelType(decl->getType()), idx);
  if (!arg || arg->getKind() != clang::TemplateArgument::Integral)
    return std::nullopt;
  const auto& n = arg->getAsIntegral();
  if (!n.isNegative() && n.getActiveBits() <= 32)
    return static_cast<uint32_t>(n.getZExtValue());
  if (what) {
    ReportCustomDiag(decl->getASTContext(), clang::DiagnosticsEngine::Error,
                     decl->getLocation(),
                     "%0 '%1' has %2 %3; the task graph records it in 32 bits")
        << (llvm::isa<clang::ParmVarDecl>(decl) ? "parameter" : "stream")
        << decl->getNameAsString() << what << llvm::toString(n, 10);
  }
  return std::nullopt;
}

ScalarType::ScalarType(const clang::ASTContext& ctx, clang::QualType type)
    : ctx_(ctx), type_(type) {
  if (type->isIntegerType() && !type->isBooleanType()) {
    kind_ = Kind::kInteger;
    width_ = ctx.getIntWidth(type);
    return;
  }
  const auto* record = PeelType(type).getCanonicalType()->getAsRecordDecl();
  if (!record) return;
  const auto name = record->getQualifiedNameAsString();
  if (name == "tapa::u" || name == "tapa::i" || name == "ap_uint" ||
      name == "ap_int") {
    kind_ = Kind::kInteger;
  } else if (name == "tapa::fixed" || name == "ap_fixed") {
    kind_ = Kind::kFixed;
  } else if (name == "tapa::ufixed" || name == "ap_ufixed") {
    kind_ = Kind::kUFixed;
  } else {
    return;
  }
  const auto width = IntTemplateArg(type, 0);
  if (!width) {
    kind_ = Kind::kObject;
  } else if (*width > 0 && *width <= UINT32_MAX) {
    width_ = static_cast<uint32_t>(*width);
  }
}

uint64_t ScalarType::Width() const {
  // The declaration can expose W before the layout is instantiated.
  return HasDeclaredWidth() ? width_ : BitWidth(ctx_, type_);
}

bool ScalarType::CanForwardFrom(clang::QualType source) const {
  // Both control pipelines forward raw bits. Only equal-width integers
  // may differ in type without a runtime conversion.
  if (ctx_.hasSameUnqualifiedType(source, type_)) return true;
  if (kind_ != Kind::kInteger) return false;
  const ScalarType from(ctx_, source);
  return from.kind_ == Kind::kInteger && width_ == from.width_;
}

uint64_t ScalarType::Convert(const llvm::APSInt& value) const {
  if (type_->isBooleanType()) return !value.isZero();
  if (type_->isRealFloatingType()) {
    llvm::APFloat converted(ctx_.getFloatTypeSemantics(type_));
    converted.convertFromAPInt(value, value.isSigned(),
                               llvm::APFloat::rmNearestTiesToEven);
    return converted.bitcastToAPInt().getZExtValue();
  }
  if (kind_ == Kind::kFixed || kind_ == Kind::kUFixed) {
    // A signed extra bit represents both INT64_MIN and UINT64_MAX exactly.
    const auto raw = value.isNegative() ? i<65>(value.getSExtValue())
                                        : i<65>(value.getZExtValue());
    const auto arg = [&](unsigned idx, auto fallback) {
      return static_cast<decltype(fallback)>(
          IntTemplateArg(type_, idx).value_or(static_cast<int>(fallback)));
    };
    const int width = static_cast<int>(width_);
    const auto bits = internal::fixed_bits<64>(
        raw, int64_t{width} - arg(1, width), width, kind_ == Kind::kFixed,
        arg(2, q_mode::trn), arg(3, o_mode::wrap), arg(4, 0));
    return llvm::APInt(64, bits.to_uint64()).zextOrTrunc(width_).getZExtValue();
  }
  const unsigned width = kind_ == Kind::kInteger   ? width_
                         : type_->isEnumeralType() ? ctx_.getIntWidth(type_)
                                                   : 64;
  return value.extOrTrunc(width).getZExtValue();
}

uint64_t StreamElementWidth(const clang::ParmVarDecl* param) {
  const auto* arg = GetTemplateArg(param->getType(), 0);
  if (arg == nullptr || arg->getKind() != clang::TemplateArgument::Type) {
    return 0;
  }
  // HLS bit-packs the lanes of a vector, including nested vectors, before
  // adding the stream's EoT bit. Object layout still governs other records.
  const auto& ctx = param->getASTContext();
  const auto element = arg->getAsType();
  auto lane = element;
  uint64_t lanes = 1;
  while (const auto* record = lane->getAsRecordDecl()) {
    if (record->getQualifiedNameAsString() != "tapa::vec_t") break;
    const auto* inner = CanonicalArg(lane, 0);
    const auto count = IntTemplateArg(lane, 1);
    if (!inner || inner->getKind() != clang::TemplateArgument::Type || !count ||
        *count <= 0)
      return BitWidth(ctx, element);
    if (static_cast<uint64_t>(*count) > UINT32_MAX / lanes) return 0;
    lanes *= *count;
    lane = inner->getAsType();
  }
  const ScalarType scalar(ctx, lane);
  return scalar.HasDeclaredWidth() ? lanes * scalar.Width()
                                   : BitWidth(ctx, element);
}

}  // namespace tapa::cc
