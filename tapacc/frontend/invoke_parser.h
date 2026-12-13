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

// Store call semantics without AST pointers. The owner's fresh parse
// must agree before its argument positions can feed the graph.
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
  // Empty and omitted names agree. An unsupported expression is distinct.
  bool invalid_name = false;
  std::vector<PortArg> ports;
  bool operator==(const InvokeArguments& other) const {
    return step == other.step && repeat == other.repeat && name == other.name &&
           invalid_name == other.invalid_name && ports == other.ports;
  }
};

// Borrow the definition's facts for the duration of an invoke. Its
// declaration in the caller can rename or omit every parameter name.
struct InvokeTarget {
  const TaskModel& task;
  bool returning_pl_leaf;
};
using ResolveInvoke = llvm::function_ref<std::optional<InvokeTarget>(
    const clang::FunctionDecl*, const InvokeArguments&)>;

struct InvokeList;
// Only the first direct tapa::task statement describes hardware. Check
// every definition, including those whose bodies become identical shells.
void DiagnoseTaskBody(const clang::FunctionDecl* func, const clang::Expr* first,
                      const InvokeList& invokes);

// Bind the owner's instances and check FIFO endpoints and detached calls.
// Return false when replay disagrees with the indexed call structure.
bool ParseTaskBody(const clang::FunctionDecl* func, TaskModel& task,
                   bool is_top, ResolveInvoke resolve);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_INVOKE_PARSER_H_
