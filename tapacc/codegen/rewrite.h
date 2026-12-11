#ifndef TAPA_CODEGEN_REWRITE_H_
#define TAPA_CODEGEN_REWRITE_H_

#include <set>
#include <string>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/Basic/SourceLocation.h"
#include "llvm/ADT/StringRef.h"

#include "backend.h"
#include "frontend/program.h"

namespace tapa::cc {

class EditSink;
class TreeSession;

// One backend per synthesis target.
struct Backends {
  const Backend& hls;
  const Backend& vitis;
  const Backend& ignore;
  const Backend& aie;
};

// Apply the per-decl rewrite rules once across the mirrored files of one
// TU: each task definition is wrapped in its sanitized guard with an exact
// rewritten-signature stub in the else branch. Helpers follow the targets
// of the whole program so shared headers carry identical variants.
// Strip TAPA attributes the preprocessor skips before any definition is
// copied or replaced. Each skipped attribute takes no effect and gets a
// remark, even when another compiler activates the branch.
void RewriteTreeFiles(const Program& program, SynthTarget default_target,
                      const Backends& backends, clang::ASTContext& ctx,
                      TreeSession& session,
                      const std::vector<clang::SourceRange>& skipped = {});

// Reports any lowered attribute text left in one final emitted file. The
// same file renders in every TU that sights it, so the same leak reaches
// this scan once per TU; `reported` dedupes per file and spelling across
// the run (the caller owns the set, one per pipeline run).
void ReportLeakedAttrs(llvm::StringRef code, llvm::StringRef file,
                       clang::ASTContext& ctx, std::set<std::string>& reported);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_REWRITE_H_
