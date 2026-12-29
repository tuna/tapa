#include "program_builder.h"

#include <utility>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/QualTypeNames.h"
#include "clang/UnifiedSymbolResolution/USRGeneration.h"
#include "llvm/ADT/SmallString.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/Support/raw_ostream.h"

#include "build_program.h"
#include "codegen/conventions.h"

namespace tapa::cc {

// Canonical parameter-type signature: the identity half that makes a
// declaration and its definition (possibly in different TUs) compute the
// same key.
std::string ProgramBuilder::CanonicalSignature(
    const clang::FunctionDecl* func) {
  const auto& ctx = func->getASTContext();
  clang::PrintingPolicy policy(ctx.getPrintingPolicy());
  policy.SuppressTagKeyword = true;
  std::string signature;
  llvm::raw_string_ostream out(signature);
  for (const auto* param : func->parameters()) {
    if (!signature.empty()) out << ',';
    // A by-value parameter's top-level qualifiers belong to the body.
    const clang::QualType type = ctx.getCanonicalParamType(param->getType());
    type.print(out, policy);
  }
  return signature;
}

// Unlike a diagnostic, a generated call can resolve names in another
// namespace. Qualify type arguments while preserving non-type values.
std::string ProgramBuilder::Function::TemplateCallName(
    const clang::FunctionDecl* def) const {
  using Arg = clang::TemplateArgument;
  auto& ctx = def->getASTContext();
  const auto& policy = ctx.getPrintingPolicy();
  llvm::SmallVector<Arg> args;
  for (const auto& arg : def->getTemplateSpecializationArgs()->asArray()) {
    const auto elements =
        arg.getKind() == Arg::Pack ? arg.pack_elements() : llvm::ArrayRef(arg);
    for (const auto& a : elements) {
      if (a.getKind() == Arg::Type)
        args.emplace_back(clang::TypeName::getFullyQualifiedType(
            a.getAsType(), ctx, /*WithGlobalNsPrefix=*/true));
      else
        args.push_back(a);
    }
  }
  std::string name;
  llvm::raw_string_ostream out(name);
  def->NamedDecl::getNameForDiagnostic(out, policy, /*Qualified=*/true);
  clang::printTemplateArgumentList(out, args, policy);
  // Accept only new global qualifiers at argument starts. Clang may also
  // expose private defaults or change a pointer-to-member declarator.
  llvm::StringRef original(readable_name), rest(name);
  while (!original.empty()) {
    const char c = original.front();
    original = original.drop_front();
    if (!rest.consume_front(c)) return readable_name;
    if (c != '<' && c != ',') continue;
    for (llvm::StringRef prefix : {" ", "const ", "volatile "})
      if (original.consume_front(prefix) && !rest.consume_front(prefix))
        return readable_name;
    if (!rest.consume_front(" ::")) rest.consume_front("::");
  }
  return rest.empty() ? std::move(name) : readable_name;
}

ProgramBuilder::TuIndex::Symbol& ProgramBuilder::TuIndex::Get(
    const clang::FunctionDecl* func) {
  auto [it, inserted] = names_.try_emplace(func->getCanonicalDecl());
  if (!inserted) return *it->second;
  if (const auto* def = func->getDefinition()) func = def;
  const bool internal = !IsExternalFreeFunction(func);
  std::string key;
  if (func->isFunctionTemplateSpecialization()) {
    if (!mangler_)
      mangler_.reset(
          clang::ItaniumMangleContext::create(ctx, ctx.getDiagnostics()));
    // Vitis renames symbols starting in '_'. The prefixed Itanium name
    // identifies the specialization and seeds its hardware name.
    key = kMangledPrefix;
    llvm::raw_string_ostream os(key);
    mangler_->mangleName(func, os);
  } else {
    // Primary templates can differ only in their template parameters
    // and methods only in their qualifiers. Clang's USR includes both.
    llvm::SmallString<128> usr;
    if ((internal || func->getDescribedFunctionTemplate()) &&
        !clang::index::generateUSRForDecl(func, usr))
      key = usr.str().str();
    else
      key = func->getQualifiedNameAsString() + "(" + CanonicalSignature(func) +
            ")";
  }
  // A local helper may share a task's name and signature in another TU.
  const auto length = key.size();
  if (internal) key += "@" + unit.file;
  auto [entry, fresh] = visible.try_emplace(std::move(key));
  it->second = &*entry;
  if (!fresh) return *it->second;
  auto& source = entry->second;
  source.name_length = length;
  if (!index_) {
    const auto found = builder_.functions_.find(entry->first);
    if (found != builder_.functions_.end()) source.task = &found->second;
  }
  return *it->second;
}

ProgramBuilder::Function& ProgramBuilder::TuIndex::Bind(
    const clang::FunctionDecl* func) {
  auto& [key, source] = Get(func);
  if (!source.task) {
    if (const auto* def = func->getDefinition()) func = def;
    auto [entry, fresh] = builder_.functions_.try_emplace(key, func);
    source.task = &entry->second;
    if (fresh) source.task->key = entry->first;
  }
  return *source.task;
}

}  // namespace tapa::cc
