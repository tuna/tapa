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

// Strip references, template-parameter substitutions, and alias templates,
// so that `tapa::mmap<T>&`, `const tapa::mmap<T>&&`, and a substituted `T` all
// reduce to the underlying type. This is the one definition of "normalize a
// QualType before inspecting it"; classification and template-argument lookup
// must agree on it or they disagree about what a port is.
clang::QualType PeelType(clang::QualType type);

// The `idx`-th template argument of a (reference/substitution-peeled) type, or
// nullptr if there is none; never asserts on absence.
const clang::TemplateArgument* GetTemplateArg(clang::QualType type,
                                              unsigned idx);

// Print a template argument as its C++ spelling (e.g. "const float"); the
// spelling is the element-type string port metadata carries.
std::string TemplateArgName(const clang::TemplateArgument& arg);

// The `idx`-th template argument as a compile-time integer, resolved via the
// canonical class-template specialization so as-written non-type arguments are
// evaluated (channel counts, FIFO depths, hmap sizes). nullopt if absent or
// non-integral. Prefer this over GetTemplateArg + TemplateArgAsInt for ints.
std::optional<int64_t> IntTemplateArg(clang::QualType type, unsigned idx);

// Keep Clang's full width until the port owner checks it against the graph.
// An incomplete object has no layout and returns 0.
uint64_t BitWidth(const clang::ASTContext& ctx, clang::QualType type);

// The element (0th template arg) type of a stream/mmap port, printed as its
// C++ spelling (e.g. "const float" for `tapa::mmap<const float>`). Empty if
// absent. Shared by the frontend port model and the codegen backends.
std::string ElementTypeName(const clang::ParmVarDecl* param);

// Object-layout width of the element, or 0 if absent or incomplete.
uint64_t ElementWidth(const clang::ParmVarDecl* param);

// A scalar port or stream payload uses the declared precision for non-bool
// integers and fixed-point numbers and the object layout otherwise. Memory
// keeps its object stride. Constants and runtime bindings use the same
// distinction.
class ScalarType {
 public:
  ScalarType(const clang::ASTContext& ctx, clang::QualType type);

  bool HasDeclaredWidth() const { return kind_ != Kind::kObject; }
  uint64_t Width() const;
  bool CanForwardFrom(clang::QualType source) const;

  // Convert an integer to this port's bits. Both must fit the graph's
  // 64-bit constant form.
  uint64_t Convert(const llvm::APSInt& value) const;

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
inline uint32_t ArraySize(const clang::ValueDecl* decl) {
  return GraphSizeArg(decl, 1).value_or(0);
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_TYPE_ARGS_H_
