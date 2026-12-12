#ifndef TAPA_FRONTEND_INVOKE_PARSER_H_
#define TAPA_FRONTEND_INVOKE_PARSER_H_

#include <string>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "llvm/ADT/STLFunctionalExtras.h"

#include "program.h"

namespace tapa::cc {

// Borrow the definition's facts for the duration of an invoke. Its
// declaration in the caller can rename or omit every parameter name.
struct InvokeTarget {
  const std::string& name;
  const std::vector<TaskParameter>& parameters;
  bool returning_pl_leaf;
};
using ResolveInvoke =
    llvm::function_ref<InvokeTarget(const clang::FunctionDecl*)>;

// Parse an upper task's `tapa::stream` declarations and `tapa::task::invoke`
// calls into `task.streams` (depth + producer/consumer endpoints) and
// `task.instances` (per child-task-name instantiation lists with resolved
// arguments). Handles vectorized invokes, array (streams/mmaps) element
// mapping, `seq`, `executable`, integer literals, and explicit instance names.
// When `is_top` is set, stream-typed arguments that name the task's own ports
// (rather than a local FIFO) are recorded as depth-less external FIFOs with a
// single endpoint, so the kernel-boundary streams appear in the task graph.
// Reports stream wiring errors (double produce/consume, half-connected) and
// prunes unused streams via `ctx` diagnostics. A no-op for a leaf task.
// Warn on returning PL leaves invoked detached: hardware runs them once
// per invocation of the parent, so they do not keep running.
void ParseUpperTask(clang::ASTContext& ctx, TaskModel& task, bool is_top,
                    ResolveInvoke resolve);

// Report every `tapa::task::invoke` in a task's body that the task graph
// would not hold: one outside the first `tapa::task()` statement written
// directly in the body (a second such statement, a nested block, a loop, a
// declaration's initializer), which in a leaf means any invoke at all.
// Hardware keeps only that first statement's invokes and HLS runs any other
// as a sequential call, so each would silently change the program.
void DiagnoseStrayInvokes(clang::ASTContext& ctx,
                          const clang::FunctionDecl* func);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_INVOKE_PARSER_H_
