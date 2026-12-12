#ifndef TAPA_FRONTEND_INVOKE_PARSER_H_
#define TAPA_FRONTEND_INVOKE_PARSER_H_

#include <algorithm>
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

// The host loops over [0, n) for both named and unnamed replicas.
inline int64_t InvokeCount(std::optional<int64_t> repeat) {
  return std::max<int64_t>(0, repeat.value_or(1));
}

// Decode the selected overload once while indexing. Store only the
// argument positions needed to recover expressions from the owner's
// fresh AST, never pointers into the first translation unit.
struct InvokeArguments {
  InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                  const clang::FunctionDecl* caller,
                  const clang::FunctionDecl* callee);

  // A parent parameter is identified by position, a local channel by its
  // declaration in the upper body. A fixed lane belongs to that endpoint.
  // Only a whole array handed out in order needs a cursor. References share
  // the original cursor, while a copied handle advances independently.
  struct Named {
    std::variant<unsigned, std::string> declaration;
    std::optional<uint32_t> lane;
    std::string cursor;
    std::optional<uint32_t>
        channels;  // Present for arrays, including empty ones.
    int64_t depth = 0;
    const unsigned* parameter() const {
      return std::get_if<unsigned>(&declaration);
    }
    bool operator==(const Named& other) const {
      return declaration == other.declaration && lane == other.lane &&
             cursor == other.cursor && channels == other.channels &&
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
  enum class Error {
    kUnbound,
    kBadIndex,
    kIndexedMmap,
    kWideConstant,
    kNoStream
  };
  using Binding = std::variant<Error, Named, Constant>;

  struct PortArg {
    unsigned index;
    TapaKind kind;
    Binding binding;
    // Names and host executables may shift the C++ argument position.
    bool operator==(const PortArg& other) const {
      return binding == other.binding;
    }
  };

  unsigned arity;
  int64_t step = 0;
  // An explicit repeat count names each lane, even the only lane.
  std::optional<int64_t> repeat;
  std::optional<std::string> name;
  bool invalid_name = false;
  std::vector<PortArg> ports;
  bool operator==(const InvokeArguments& other) const {
    return step == other.step && repeat == other.repeat && name == other.name &&
           ports == other.ports;
  }
};

// Borrow the definition's facts for the duration of an invoke. Its
// declaration in the caller can rename or omit every parameter name.
struct InvokeTarget {
  const TaskModel& task;
  const InvokeArguments& arguments;
  bool returning_pl_leaf;
};
using ResolveInvoke = llvm::function_ref<std::optional<InvokeTarget>(
    const clang::FunctionDecl*, unsigned)>;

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
