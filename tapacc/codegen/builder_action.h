#ifndef TAPA_CODEGEN_BUILDER_ACTION_H_
#define TAPA_CODEGEN_BUILDER_ACTION_H_

#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/ASTConsumer.h"
#include "clang/AST/ASTContext.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/STLFunctionalExtras.h"

#include "frontend/program_builder.h"
#include "frontend/vendor_scan.h"
#include "macro_splice.h"
#include "tree_writer.h"

namespace tapa::cc {

// Both drivers complete every index action before merging. A failed pass
// must not write the mirror or publish the graph.
class BuilderAction : public clang::tooling::SourceFileCallbacks {
 public:
  BuilderAction(ProgramBuilder& builder, bool vendor_scan,
                clang::DiagnosticConsumer* diags = nullptr)
      : builder_(builder),
        phase_(vendor_scan ? kVendorIndex : kIndex),
        diags_(diags) {}

  std::optional<std::string> Run(
      llvm::function_ref<bool(clang::tooling::FrontendActionFactory&)> run) {
    auto factory = clang::tooling::newFrontendActionFactory(this, this);
    if (!run(*factory) || !builder_.MergeAndDiscover()) return std::nullopt;
    phase_ = kRewrite;
    if (!run(*factory)) return std::nullopt;
    return builder_.Emit();
  }

  // Install callbacks before preprocessing, then hand Clang this TU's
  // consumer when it creates the AST context.
  bool handleBeginSource(clang::CompilerInstance& ci) override {
    if (diags_) ci.getDiagnostics().setClient(diags_, /*OwnsClient=*/false);
    consumer_ = std::make_unique<Consumer>(*this);
    auto& pp = ci.getPreprocessor();
    if (phase_ == kVendorIndex) AttachVendorScan(pp);
    pp.addPPCallbacks(std::make_unique<IncludeRecorder>(ci.getSourceManager(),
                                                        &consumer_->log));
    if (phase_ == kRewrite) consumer_->recorder.emplace(pp);
    return true;
  }

  std::unique_ptr<clang::ASTConsumer> newASTConsumer() {
    return std::move(consumer_);
  }

 private:
  struct Consumer : clang::ASTConsumer {
    explicit Consumer(BuilderAction& owner) : pass(owner) {}
    void HandleTranslationUnit(clang::ASTContext& ctx) override {
      if (recorder)
        pass.builder_.RewriteTreeTu(ctx, log, &recorder->Consume());
      else
        pass.builder_.IndexTu(
            ctx, log, pass.phase_ == kVendorIndex ? ScanVendorCall : nullptr);
    }

    BuilderAction& pass;
    std::vector<IncludeDirective> log;
    std::optional<TokenRecorder> recorder;
  };
  ProgramBuilder& builder_;
  enum { kIndex, kVendorIndex, kRewrite } phase_;
  clang::DiagnosticConsumer* diags_;
  std::unique_ptr<Consumer> consumer_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BUILDER_ACTION_H_
