#ifndef TAPA_FRONTEND_NAMES_H_
#define TAPA_FRONTEND_NAMES_H_

#include <map>
#include <memory>
#include <string>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Mangle.h"

namespace tapa::cc {

struct FunctionName {
  std::string key;
  std::string fqn;
  std::string plain;
  std::string mangled;  // Only for specializations, before guard allocation.
  bool internal;
};

// One identity per canonical declaration for the lifetime of this AST.
// Discovery and replay use the same lookup, including for a forward reference.
class FunctionNames {
 public:
  explicit FunctionNames(clang::ASTContext& ctx);
  const FunctionName& Get(const clang::FunctionDecl* func);

  clang::ASTContext& ctx;
  std::string main_file;

 private:
  std::unique_ptr<clang::MangleContext> mangler_;
  std::map<const clang::FunctionDecl*, FunctionName> names_;
};

std::string CanonicalSignature(const clang::FunctionDecl* func);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_NAMES_H_
