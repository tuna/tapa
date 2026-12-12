#include "type_args.h"

#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/Basic/LangOptions.h"
#include "llvm/ADT/StringExtras.h"
#include "llvm/Support/raw_ostream.h"

#include "diag.h"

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

std::optional<uint32_t> ArbitraryIntWidth(clang::QualType type) {
  type = PeelType(type).getCanonicalType();
  const auto* record = type->getAsRecordDecl();
  if (record == nullptr) return std::nullopt;
  const auto name = record->getQualifiedNameAsString();
  if (name != "tapa::u" && name != "tapa::i" && name != "ap_uint" &&
      name != "ap_int") {
    return std::nullopt;
  }
  const auto width = IntTemplateArg(type, 0);
  if (!width) return std::nullopt;
  return *width > 0 && *width <= UINT32_MAX ? static_cast<uint32_t>(*width) : 0;
}

uint64_t StreamElementWidth(const clang::ParmVarDecl* param) {
  const auto* arg = GetTemplateArg(param->getType(), 0);
  if (arg == nullptr || arg->getKind() != clang::TemplateArgument::Type) {
    return 0;
  }
  return ScalarWidth(param->getASTContext(), arg->getAsType());
}

uint64_t ScalarWidth(const clang::ASTContext& ctx, clang::QualType type) {
  // A declaration can expose W without instantiating the integer's layout.
  if (const auto width = ArbitraryIntWidth(type)) return *width;
  if (type->isIntegerType() && !type->isBooleanType())
    return ctx.getIntWidth(type);
  return BitWidth(ctx, type);
}

uint64_t AxisDataWidth(const clang::ParmVarDecl* param) {
  const uint64_t width = StreamElementWidth(param);
  return (width + 7) / 8 * 8;
}

}  // namespace tapa::cc
