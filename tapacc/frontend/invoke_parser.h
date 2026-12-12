#ifndef TAPA_FRONTEND_INVOKE_PARSER_H_
#define TAPA_FRONTEND_INVOKE_PARSER_H_

#include <cstdint>
#include <optional>
#include <string>
#include <variant>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/ExprCXX.h"
#include "llvm/ADT/STLFunctionalExtras.h"

#include "program.h"

namespace tapa::cc {

// Decode the selected overload once. Each port argument's index is the
// position of its parameter, independent of names and host executables.
struct InvokeArguments {
  InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                  const clang::FunctionDecl* caller,
                  const clang::FunctionDecl* callee);

  // Merge on the graph value, independent of spelling. Direct parameters
  // use their position, constants the bits the child port will receive.
  // A local FIFO's name alone cannot identify its storage in a shared
  // upper body. Each TU can select different dimensions for that name.
  struct Named {
    std::string name;
    uint32_t channels;
    int64_t depth;
    bool operator==(const Named& other) const {
      return name == other.name && channels == other.channels &&
             depth == other.depth;
    }
  };
  struct Constant {
    uint64_t width;
    std::optional<uint64_t> bits;  // No fixed value for a seq{}.
    bool operator==(const Constant& other) const {
      return width == other.width && bits == other.bits;
    }
  };
  enum class Error { kUnbound, kBadIndex, kIndexedMmap, kWideConstant };
  using Binding = std::variant<Error, unsigned, Named, Constant>;

  struct PortArg {
    const clang::Expr* expr;
    TapaKind kind;
    Binding binding;
    uint32_t channels = 0;  // Nonzero for an array handed out in order.
  };

  int64_t step = 0;
  // An explicit repeat count names each lane, even the only lane.
  std::optional<int64_t> repeat;
  std::optional<std::string> name;
  const clang::Expr* invalid_name = nullptr;
  std::vector<PortArg> ports;
};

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
