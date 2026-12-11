#include "classify.h"

#include <utility>

#include "clang/AST/DeclTemplate.h"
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
  type = PeelType(type);
  if (const clang::RecordDecl* record = type->getAsRecordDecl()) {
    return ClassifyByQualifiedName(record->getQualifiedNameAsString());
  }
  // A dependent specialization (e.g. `tapa::mmap<mmap_type>` inside a template)
  // has no record decl; classify by the template name instead. A bare template
  // parameter type (e.g. `tapa_mmap_type`) has neither and stays kNotTapa.
  if (const auto* spec = type->getAs<clang::TemplateSpecializationType>()) {
    if (const clang::TemplateDecl* decl =
            spec->getTemplateName().getAsTemplateDecl()) {
      return ClassifyByQualifiedName(decl->getQualifiedNameAsString());
    }
  }
  return TapaKind::kNotTapa;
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
