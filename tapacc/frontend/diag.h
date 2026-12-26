#ifndef TAPA_FRONTEND_DIAG_H_
#define TAPA_FRONTEND_DIAG_H_

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Basic/SourceLocation.h"
#include "llvm/ADT/StringRef.h"

namespace tapa::cc {

// Keep each ID in the diagnostics engine that reports it. The source
// can be an AST context, a preprocessor or a source manager.
struct DiagnosticAt {
  clang::DiagnosticIDs::Level level;
  template <typename Source>
  clang::DiagnosticBuilder operator()(const Source& source,
                                      clang::SourceLocation loc,
                                      llvm::StringLiteral format) const {
    auto& diags = source.getDiagnostics();
    return diags.Report(
        loc, diags.getDiagnosticIDs()->getCustomDiagID(level, format));
  }
};
inline constexpr DiagnosticAt ErrorAt{clang::DiagnosticIDs::Error};
inline constexpr DiagnosticAt WarningAt{clang::DiagnosticIDs::Warning};
inline constexpr DiagnosticAt RemarkAt{clang::DiagnosticIDs::Remark};

inline clang::DiagnosticBuilder DeclError(const clang::Decl* decl,
                                          llvm::StringLiteral format) {
  return ErrorAt(decl->getASTContext(), decl->getLocation(), format);
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DIAG_H_
