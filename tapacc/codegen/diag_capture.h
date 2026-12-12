#ifndef TAPA_CODEGEN_DIAG_CAPTURE_H_
#define TAPA_CODEGEN_DIAG_CAPTURE_H_

#include <string>
#include <vector>

#include "clang/Basic/Diagnostic.h"
#include "llvm/ADT/SmallVector.h"

namespace tapa::cc {

// Collects remarks, warnings and errors as plain text for in-process tests.
// The consumer must outlive the CompilerInstance whose diagnostics point at
// it.
class CollectingDiagConsumer : public clang::DiagnosticConsumer {
 public:
  std::vector<std::string> remarks;
  std::vector<std::string> errors;
  std::vector<std::string> warnings;

  void HandleDiagnostic(clang::DiagnosticsEngine::Level level,
                        const clang::Diagnostic& info) override {
    if (level < clang::DiagnosticsEngine::Remark) return;
    llvm::SmallVector<char, 128> msg;
    info.FormatDiagnostic(msg);
    auto& messages = level == clang::DiagnosticsEngine::Remark    ? remarks
                     : level == clang::DiagnosticsEngine::Warning ? warnings
                                                                  : errors;
    messages.emplace_back(msg.data(), msg.size());
  }
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_DIAG_CAPTURE_H_
