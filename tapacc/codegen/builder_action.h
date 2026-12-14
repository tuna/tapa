#ifndef TAPA_CODEGEN_BUILDER_ACTION_H_
#define TAPA_CODEGEN_BUILDER_ACTION_H_

#include <memory>
#include <optional>
#include <string>
#include <vector>

#include "clang/AST/ASTConsumer.h"
#include "clang/AST/ASTContext.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Frontend/FrontendActions.h"
#include "llvm/ADT/STLFunctionalExtras.h"

#include "frontend/program_builder.h"
#include "frontend/vendor_scan.h"
#include "macro_splice.h"
#include "tree_writer.h"

namespace tapa::cc {

// The CLI and the virtual-file tests supply different Clang drivers.
// Both must finish every index action before merging, and must stop on
// a failed pass before writing the mirror or publishing the graph.
inline std::optional<std::string> RunBuilder(
    ProgramBuilder& builder, llvm::function_ref<bool(bool index_pass)> run) {
  if (!run(/*index_pass=*/true) || !builder.MergeAndDiscover() ||
      !run(/*index_pass=*/false))
    return std::nullopt;
  return builder.Emit();
}

// One action per TU. Both passes need its include log. Vendor diagnostics
// run only in the index pass, expanded tokens only in the rewrite pass.
class BuilderAction : public clang::ASTFrontendAction {
 public:
  BuilderAction(ProgramBuilder& builder, bool index_pass, bool vendor_scan,
                clang::DiagnosticConsumer* diags = nullptr)
      : builder_(builder),
        index_pass_(index_pass),
        vendor_scan_(vendor_scan),
        diags_(diags) {}

  bool BeginSourceFileAction(clang::CompilerInstance& ci) override {
    if (diags_ != nullptr) {
      ci.getDiagnostics().setClient(diags_, /*OwnsClient=*/false);
    }
    if (index_pass_ && vendor_scan_) AttachVendorScan(ci.getPreprocessor());
    ci.getPreprocessor().addPPCallbacks(std::make_unique<IncludeRecorder>(
        ci.getSourceManager(), &include_log_));
    if (!index_pass_) {
      recorder_ = std::make_unique<TokenRecorder>(ci.getPreprocessor());
      ci.getPreprocessor().addPPCallbacks(
          std::make_unique<SkippedRangeRecorder>(&skipped_));
    }
    return true;
  }

  std::unique_ptr<clang::ASTConsumer> CreateASTConsumer(
      clang::CompilerInstance&, llvm::StringRef) override {
    class Consumer : public clang::ASTConsumer {
     public:
      explicit Consumer(BuilderAction& owner) : owner_(owner) {}
      void HandleTranslationUnit(clang::ASTContext& ctx) override {
        auto& builder = owner_.builder_;
        if (auto& recorder = owner_.recorder_) {
          // The complete token stream is available only after parsing.
          builder.RewriteTreeTu(ctx, owner_.include_log_, &recorder->Consume(),
                                owner_.skipped_, recorder->pragmas());
        } else {
          builder.IndexTu(ctx, owner_.include_log_,
                          owner_.vendor_scan_ ? ScanVendorCall : nullptr);
        }
      }

     private:
      BuilderAction& owner_;
    };
    return std::make_unique<Consumer>(*this);
  }

 private:
  ProgramBuilder& builder_;
  bool index_pass_;
  bool vendor_scan_;
  clang::DiagnosticConsumer* diags_;
  std::vector<IncludeDirective> include_log_;
  std::unique_ptr<TokenRecorder> recorder_;
  std::vector<clang::SourceRange> skipped_;  // the rewrite pass only
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BUILDER_ACTION_H_
