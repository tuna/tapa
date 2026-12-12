#include "names.h"

#include "clang/Basic/SourceManager.h"
#include "clang/UnifiedSymbolResolution/USRGeneration.h"
#include "llvm/ADT/SmallString.h"
#include "llvm/Support/raw_ostream.h"

#include "build_program.h"
#include "codegen/conventions.h"

namespace tapa::cc {

// Canonical parameter-type signature: the identity half that makes a
// declaration and its definition (possibly in different TUs) compute the
// same key.
std::string CanonicalSignature(const clang::FunctionDecl* func) {
  const auto& ctx = func->getASTContext();
  clang::PrintingPolicy policy(ctx.getPrintingPolicy());
  policy.SuppressTagKeyword = true;
  std::string signature;
  for (const auto* param : func->parameters()) {
    if (!signature.empty()) signature += ",";
    // A by-value parameter's top-level qualifiers belong to the body.
    const clang::QualType type = ctx.getCanonicalParamType(param->getType());
    signature += type.getAsString(policy);
  }
  return signature;
}

FunctionNames::FunctionNames(clang::ASTContext& ctx) : ctx(ctx) {
  const auto& sm = ctx.getSourceManager();
  main_file = sm.getFilename(sm.getLocForStartOfFile(sm.getMainFileID())).str();
}

const FunctionName& FunctionNames::Get(const clang::FunctionDecl* func) {
  auto [it, inserted] = names_.try_emplace(func->getCanonicalDecl());
  auto& name = it->second;
  if (!inserted) return name;
  if (const auto* def = func->getDefinition()) func = def;
  name.fqn = func->getQualifiedNameAsString();
  name.plain = func->getNameAsString();
  name.internal = !IsExternalFreeFunction(func);
  if (func->isFunctionTemplateSpecialization()) {
    if (!mangler_)
      mangler_.reset(
          clang::ItaniumMangleContext::create(ctx, ctx.getDiagnostics()));
    // Vitis renames symbols starting in '_'. The prefixed Itanium name
    // identifies the specialization and seeds its hardware name.
    name.mangled = kMangledPrefix;
    llvm::raw_string_ostream os(name.mangled);
    mangler_->mangleName(func, os);
    name.key = os.str();
  } else {
    // Primary templates can differ only in their template parameters
    // and methods only in their qualifiers. Clang's USR includes both.
    llvm::SmallString<128> usr;
    if ((name.internal || func->getDescribedFunctionTemplate()) &&
        !clang::index::generateUSRForDecl(func, usr))
      name.key = usr.str().str();
    else
      name.key = name.fqn + "(" + CanonicalSignature(func) + ")";
  }
  // A local helper may share a task's name and signature in another TU.
  if (name.internal) name.key += "@" + main_file;
  return name;
}

}  // namespace tapa::cc
