#ifndef TAPA_CODEGEN_AIE_H_
#define TAPA_CODEGEN_AIE_H_

#include "backend.h"

namespace tapa::cc {

// AI Engine headers supply the stream and vector types. This backend
// lowers loop attributes to chess keywords and frame parameters to their
// concrete types, giving a changed explicit specialization its own entry.
class AieBackend final : public Backend {
 public:
  bool RewriteTaskFunc(const TaskModel& task, bool is_top,
                       EditSink& edits) const override;
  bool RewriteHelperFunc(const clang::FunctionDecl*, EditSink&) const override {
    return true;
  }
  void LowerRegionAttr(const clang::Attr& attr, const clang::Stmt& body,
                       PragmaRegion region, EditSink& edits) const override;
  void LowerVarAttr(const clang::Attr& attr, const clang::VarDecl& var,
                    const clang::Stmt& site, EditSink& edits) const override;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_AIE_H_
