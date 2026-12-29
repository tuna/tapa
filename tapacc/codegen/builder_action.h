#ifndef TAPA_CODEGEN_BUILDER_ACTION_H_
#define TAPA_CODEGEN_BUILDER_ACTION_H_

#include <memory>
#include <optional>
#include <string>
#include <utility>

#include "clang/AST/ASTConsumer.h"
#include "clang/AST/ASTContext.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/STLFunctionalExtras.h"

#include "frontend/program_builder.h"
#include "tree_writer.h"

namespace tapa::cc {

// Merge only after indexing every unit. With one compilation, rewrite
// from the same AST. Otherwise reparse one unit at a time so Clang's
// live state stays bounded. Emit only after the driver reports success.
class BuilderAction : public clang::tooling::SourceFileCallbacks {
 public:
  BuilderAction(ProgramBuilder& builder, bool vendor_scan,
                clang::DiagnosticConsumer* diags = nullptr)
      : builder_(builder),
        phase_(vendor_scan ? SourcePass::kVendorIndex : SourcePass::kIndex),
        diags_(diags) {}

  std::optional<std::string> Run(
      const TaskTargets& targets, bool single,
      llvm::function_ref<bool(clang::tooling::FrontendActionFactory&)> run) {
    auto factory = clang::tooling::newFrontendActionFactory(this, this);
    if (single) merge_ = &targets;
    if (!run(*factory)) return std::nullopt;
    if (!single) {
      if (!builder_.MergeAndDiscover(targets)) return std::nullopt;
      phase_ = SourcePass::kRewrite;
      if (!run(*factory)) return std::nullopt;
    }
    return rewritten_ ? builder_.Emit() : std::nullopt;
  }

  // Install callbacks before preprocessing, then hand Clang this TU's
  // consumer when it creates the AST context.
  bool handleBeginSource(clang::CompilerInstance& ci) override {
    if (diags_) ci.getDiagnostics().setClient(diags_, /*OwnsClient=*/false);
    consumer_ = std::make_unique<Consumer>(
        *this, SourceRecorder::Attach(ci.getPreprocessor(), phase_,
                                      merge_ != nullptr));
    return true;
  }

  std::unique_ptr<clang::ASTConsumer> newASTConsumer() {
    return std::move(consumer_);
  }

 private:
  struct Consumer final : clang::ASTConsumer {
    Consumer(BuilderAction& action, SourceRecorder& source)
        : action(action), source(source) {}
    void HandleTranslationUnit(clang::ASTContext& ctx) override {
      auto& builder = action.builder_;
      const auto* recording = source.Consume();
      if (!recording || action.merge_) {
        builder.IndexTu(ctx, source.includes(), source.call_check());
        if (!action.merge_ || ctx.getDiagnostics().hasErrorOccurred() ||
            !builder.MergeAndDiscover(*action.merge_))
          return;
      }
      builder.RewriteTreeTu(ctx, source.includes(), recording);
      action.rewritten_ = true;
    }
    BuilderAction& action;
    SourceRecorder& source;
  };
  bool rewritten_ = false;
  ProgramBuilder& builder_;
  SourcePass phase_;
  const TaskTargets* merge_ = nullptr;
  clang::DiagnosticConsumer* diags_;
  std::unique_ptr<Consumer> consumer_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BUILDER_ACTION_H_
