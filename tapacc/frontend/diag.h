#ifndef TAPA_FRONTEND_DIAG_H_
#define TAPA_FRONTEND_DIAG_H_

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Basic/SourceLocation.h"
#include "llvm/ADT/StringRef.h"

namespace tapa::cc {

// Register literal formats in the current AST, including diagnostics
// deferred from the index pass. The builder accepts Clang format arguments.
inline clang::DiagnosticBuilder ReportCustomDiag(
    const clang::ASTContext& ctx, clang::DiagnosticsEngine::Level level,
    clang::SourceLocation loc, llvm::StringLiteral fmt) {
  auto& diags = ctx.getDiagnostics();
  return diags.Report(
      loc, diags.getDiagnosticIDs()->getCustomDiagID(
               static_cast<clang::DiagnosticIDs::Level>(level), fmt));
}

inline clang::DiagnosticBuilder ErrorAt(const clang::ASTContext& ctx,
                                        clang::SourceLocation loc,
                                        llvm::StringLiteral format) {
  return ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, loc, format);
}

inline clang::DiagnosticBuilder DeclError(const clang::Decl* decl,
                                          llvm::StringLiteral format) {
  return ErrorAt(decl->getASTContext(), decl->getLocation(), format);
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_DIAG_H_
