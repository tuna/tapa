#ifndef TAPA_FRONTEND_PROGRAM_H_
#define TAPA_FRONTEND_PROGRAM_H_

#include <algorithm>
#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"

#include "classify.h"

namespace tapa::cc {

// Where a task is in the dataflow hierarchy.
enum class TaskLevel { kUpper, kLower };

// The flow applies to the entire graph. Each task chooses how it is built
// within that flow. Use the same vocabulary as [[tapa::target(...)]] for
// annotations, command-line overrides and the emitted task graph.
enum class FlowTarget { kXilinxHls, kXilinxVitis, kXilinxSlash };
using SynthTarget = clang::TapaTargetAttr::TargetType;

struct TaskModel;

// One port per C++ parameter, indexed by position even across declarations
// with different names. Preserve each mmaps as a unit until emitting its
// individual graph ports and shell arguments.
struct Port {
  std::string name;
  TapaKind kind;
  std::string ctype;   // Graph spelling, e.g. "const float*" or "uint64_t".
  uint64_t width = 0;  // Stream payload at index time, all widths at emission.
  uint32_t channels = 1;  // Stream lanes or memory regions, including hmap.
  std::optional<uint32_t> chan_size = std::nullopt;  // hmap
  std::optional<uint32_t> frame = std::nullopt;      // Attribute or frame port.
  std::optional<uint32_t> ring =
      std::nullopt;  // Vitis top, including defaults.
  // PL tasks serving the directions used by an AI Engine async_mmap.
  const TaskModel* aie_reads = nullptr;
  const TaskModel* aie_writes = nullptr;

  bool IsArray() const { return IsMmapArray(kind) || IsStreamArrayPort(kind); }
  bool HasBaseAddress() const { return ring || IsMmapInterface(kind); }

  // A frame port already spells its frame type. Only [[tapa::frame(N)]]
  // asks the AI Engine backend to change the signature.
  std::optional<uint32_t> FrameAttribute() const {
    return IsFramesPort(kind) ? std::nullopt : frame;
  }

  // Byte-aligned TDATA width of the Vitis top's QDMA envelope.
  uint64_t AxisDataWidth() const { return (width + 7) / 8 * 8; }

  // The graph spells memory ports as pointers to their element.
  std::string ElementType() const {
    return IsMmapInterface(kind) ? ctype.substr(0, ctype.size() - 1) : ctype;
  }
};

// One argument of a child invocation: what the child port binds to in the
// parent's scope, plus the category of that child port. A binding is either a
// name (port / FIFO) or an integer constant converted to the child port type.
// The constant's bits are reported as a width and a value; spelling them as a
// Verilog literal is the RTL backend's job, not the frontend's.
struct Arg {
  std::string arg;                // empty when `value` is set
  std::optional<uint64_t> value;  // converted constant bits
  uint32_t width = 0;             // bit width of `value`
  TapaKind cat;

  static Arg Named(std::string name, TapaKind cat) {
    return Arg{std::move(name), std::nullopt, 0, cat};
  }
  static Arg Constant(uint64_t value, uint32_t width, TapaKind cat) {
    return Arg{"", value, width, cat};
  }
};

// One instantiation of a child task within an upper task (post vec-expansion).
struct Instance {
  int64_t step = 0;                 // join=0, detach=-1, sequential>=1
  std::optional<std::string> name;  // explicit invoke("name", ...)
  std::map<std::string, Arg> args;  // child-port name -> binding
  // Where the invoke sits in the parent's chain of invokes, counting each
  // lane of a vectorized invoke: the order the host program makes them in.
  uint32_t position = 0;
};

// Formal parameter position and lane (absent on a single stream).
using StreamPort = std::pair<unsigned, std::optional<uint32_t>>;

// Only the child task's name and its instance index travel on the wire.
struct Endpoint {
  const TaskModel* task;
  uint32_t index;
  StreamPort port;
  const Port& Formal() const;
  std::string PortName() const;
};

// A FIFO inside an upper task: either a declared `tapa::stream`/`tapa::streams`
// (depth set) or a top-level stream port bound to a child (no depth) whose
// other endpoint is the kernel boundary.
struct StreamDecl {
  std::optional<uint64_t> depth;
  std::optional<Endpoint> produced_by = std::nullopt;
  std::optional<Endpoint> consumed_by = std::nullopt;
};

// Port order, spelling and target are shared by the task graph, the
// declaration rewriter and template wrappers.
struct TaskSignature {
  bool is_template_spec = false;

  std::string name;           // task key (mangled for template specializations)
  std::string readable_name;  // Qualified C++ spelling.
  // Framed templates use a concrete entry so their original declarations
  // remain available to other specializations.
  std::string aie_entry;
  TaskLevel level = TaskLevel::kLower;
  SynthTarget target = SynthTarget::HLS;

  std::vector<Port> ports;
  bool IsAieKernel() const {
    return target == SynthTarget::Aie && level == TaskLevel::kLower;
  }

  const Port& Parameter(const clang::ParmVarDecl* param) const {
    return ports.at(param->getFunctionScopeIndex());
  }

  bool HasFrame() const {
    return std::any_of(ports.begin(), ports.end(), [](const auto& p) {
      return p.FrameAttribute().has_value();
    });
  }

  bool HasPlKernelVariant() const {
    return target == SynthTarget::Aie &&
           std::any_of(ports.begin(), ports.end(),
                       [](const auto& p) { return p.ring.has_value(); });
  }
};

// Bind a graph signature to this translation unit. A shared definition
// can select a different target per variant without changing the graph.
struct TaskDecl {
  const TaskSignature& signature;
  const clang::FunctionDecl* def;
  const clang::FunctionDecl* invoker = nullptr;
  SynthTarget target = signature.target;

  bool operator<(const TaskDecl& other) const {
    return signature.name < other.signature.name;
  }
};

// Only an upper task has a graph of child instances and FIFOs.
struct TaskBody {
  // A middle task hands each stream port on to a single child.
  std::map<StreamPort, Endpoint> forwarded;

  // Hardware names determine serialization order.
  std::map<std::string, std::vector<Instance>> instances;
  std::map<std::string, StreamDecl> streams;
};

// The graph survives the Clang actions that contributed its definitions.
struct TaskModel : TaskSignature {
  // AI Engine leaf tasks only: the bytes of the body's local variables,
  // which the kernel keeps on its stack.
  uint32_t aie_stack_bytes = 0;
  std::unique_ptr<TaskBody> body;
};

// The base name behind a possibly array-subscripted spelling ("q[2]" -> "q");
// the name itself when it carries no subscript.
inline std::string ArrayBaseName(std::string_view name) {
  return std::string(name.substr(0, name.find('[')));
}

// A PL task tapacc adds to serve one direction of an AI Engine task's
// async_mmap port: a variant calling `tapa::internal::serve_reads` or
// `serve_writes` (tapa/base/mover.h), spliced right after the AI Engine
// task's definition under its own guard.
struct Mover {
  const TaskModel& task;
  bool writes = false;
  const clang::FunctionDecl* after = nullptr;
};

using TargetGuards = std::map<SynthTarget, std::vector<std::string>>;

// One TU's view of the reachable tasks and the functions to rewrite.
struct Program {
  Program(const std::string& top, const TargetGuards& helpers)
      : top(top), helper_guards(helpers) {}
  const std::string& top;
  // Even a TU that sees no tasks must agree on the shared helpers.
  const TargetGuards& helper_guards;
  // Every written function in the mirror, including forward declarations,
  // methods and internal-linkage helpers. Template instantiations have no
  // spelling of their own.
  std::vector<const clang::FunctionDecl*> file_funcs;
  // Linked helper definitions without a body spelling of their own.
  std::vector<const clang::FunctionDecl*> instantiated;
  // Both lists follow hardware-name order. A concrete specialization
  // needs an AST binding only in a TU that emits its wrapper.
  std::set<TaskDecl> ordinary;
  std::set<TaskDecl> wrappers;
  // The signature written in the source can serve many instantiations.
  // A primary template has one body per backend. Unselected uppers
  // need the same signature in each TU but no hardware guard.
  struct Definition {
    TaskSignature signature;
    const clang::FunctionDecl* def;
    const TargetGuards* guards = nullptr;
  };
  std::map<const clang::FunctionDecl*, Definition> definitions;
  // The movers of the AI Engine tasks this TU defines.
  std::vector<Mover> movers;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_H_
