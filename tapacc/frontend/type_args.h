#ifndef TAPA_FRONTEND_TYPE_ARGS_H_
#define TAPA_FRONTEND_TYPE_ARGS_H_

#include <cstdint>
#include <optional>
#include <string>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/AST/TemplateBase.h"
#include "clang/AST/Type.h"
#include "llvm/ADT/APSInt.h"

namespace tapa::cc {

// Source-spelled element argument of a stream or memory port. The same
// argument supplies the type spelling and the canonical object layout.
const clang::TemplateArgument* ElementArgument(clang::QualType type);
inline const clang::TemplateArgument* ElementArgument(
    const clang::ParmVarDecl* param) {
  return ElementArgument(param->getType());
}
inline clang::QualType TemplateArgType(const clang::TemplateArgument* arg) {
  return arg && arg->getKind() == clang::TemplateArgument::Type
             ? arg->getAsType()
             : clang::QualType{};
}
std::string TemplateArgName(const clang::TemplateArgument* arg);

// The `idx`-th template argument as a compile-time integer, resolved via the
// canonical class-template specialization so as-written non-type arguments are
// evaluated (channel counts, FIFO depths, hmap sizes). nullopt if absent or
// non-integral.
std::optional<int64_t> IntTemplateArg(clang::QualType type, unsigned idx);

// Keep Clang's full width until the port owner checks it against the graph.
// An incomplete object has no layout and returns 0.
uint64_t BitWidth(const clang::ASTContext& ctx, clang::QualType type);

// Control ports and their constants use scalar precision. Streams pack
// only declared integer and fixed-point lanes, so bool and enum payloads
// keep their object layout. Memory always uses the object stride.
class ScalarType {
 public:
  ScalarType(const clang::ASTContext& ctx, clang::QualType type);

  bool HasDeclaredWidth() const { return kind_ != Kind::kObject; }
  uint64_t Width() const;
  bool CanForwardFrom(clang::QualType source) const;

  // An integer argument and its port must each fit 64 bits. An opaque
  // destination can still require a user-defined conversion.
  std::optional<uint64_t> Convert(const llvm::APSInt& value,
                                  clang::QualType source) const;

 private:
  enum class Kind { kObject, kInteger, kFixed, kUFixed };
  const clang::ASTContext& ctx_;
  clang::QualType type_;
  Kind kind_ = Kind::kObject;
  uint32_t width_ = 0;
};

// A vector of bit-precise lanes is packed only on a stream interface.
uint64_t StreamElementWidth(const clang::ParmVarDecl* param);

// A dimension in the task graph's unsigned 32-bit range. Its owner names
// the field to diagnose an overflow. Later expansion sites skip invalid
// dimensions even when processing another translation unit first.
std::optional<uint32_t> GraphSizeArg(const clang::ValueDecl* decl, unsigned idx,
                                     const char* what = nullptr);

// Channel count of an array-interface port or channel declaration, or 0.
inline uint32_t ArraySize(const clang::ValueDecl* decl,
                          const char* what = nullptr) {
  return GraphSizeArg(decl, 1, what).value_or(0);
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_TYPE_ARGS_H_
