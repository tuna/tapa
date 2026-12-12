#ifndef TAPA_CODEGEN_IGNORE_H_
#define TAPA_CODEGEN_IGNORE_H_

#include "backend.h"

namespace tapa::cc {

// The "ignore" backend: a task marked [[tapa::target("ignore")]] is a black box
// the user supplies RTL for, so tapacc emits only a shell whose ports survive
// dead-code elimination (dummy reads/writes) and whose body is otherwise empty.
class IgnoreBackend final : public Backend {
 public:
  // Ignore never rewrites signatures (no mmap -> offset).
  void RewriteSignature(const TaskModel&, bool, EditSink&) const override {}
  void EmitPortPreamble(const PortContext&, CodeSink&) const override;
  bool RewriteTaskFunc(const TaskModel& task, bool is_top,
                       EditSink& edits) const override;
  void StripOtherTask(const clang::FunctionDecl* func,
                      EditSink& edits) const override;
  bool RewriteHelperFunc(const clang::FunctionDecl* func,
                         EditSink& edits) const override;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_IGNORE_H_
