#ifndef TAPA_FRONTEND_PROGRAM_H_
#define TAPA_FRONTEND_PROGRAM_H_

#include <algorithm>
#include <array>
#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <utility>
#include <variant>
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
struct AieMemory;

// One port per C++ parameter, indexed by position even across declarations
// with different names. Preserve each mmaps as a unit until emitting its
// individual graph ports and shell arguments.
struct Port {
  std::string name;
  TapaKind kind;
  std::string element;  // Scalar or payload, including qualifiers and aliases.
  uint64_t width = 0;   // Stream payload at index time, all widths at emission.
  uint32_t channels = 1;  // Stream lanes or memory regions, including hmap.
  std::optional<uint32_t> chan_size = std::nullopt;  // hmap
  std::optional<uint32_t> frame = std::nullopt;      // Attribute or frame port.
  std::optional<uint32_t> ring =
      std::nullopt;  // Vitis top, including defaults.
  struct Prototype {
    std::string parameter;
    std::string value;
    std::string element;
  };
  std::optional<Prototype> prototype = std::nullopt;
  AieMemory* aie_memory = nullptr;
  const TaskModel* UsedMover(bool writes) const;
  std::vector<Port> MoverPorts(bool writes, const std::string& payload) const;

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
  std::string GraphType() const {
    return IsMmapInterface(kind) ? element + "*" : element;
  }
};

// Formal parameter position and lane (absent for a single port).
using PortIndex = std::pair<unsigned, std::optional<uint32_t>>;

// A FIFO emits only the child name and instance index. A binding also
// uses the formal position and lane to name its argument.
struct Endpoint {
  const TaskModel* task;
  uint32_t index;
  PortIndex port;
  const Port& Formal() const;
  std::string PortName() const;
};

// A child port binds to a named source in the parent or to the bits
// of an integer constant converted to the child port type.
struct ConstantArg {
  uint64_t value;
  uint32_t width;
};
using Arg = std::variant<std::string, ConstantArg>;

// One instantiation of a child task within an upper task (post vec-expansion).
struct Instance {
  int64_t step = 0;                 // join=0, detach=-1, sequential>=1
  std::optional<std::string> name;  // explicit invoke("name", ...)
  // Formal order, one source per bound lane. The endpoint supplies both
  // the name and the category when the graph is serialized.
  std::vector<std::pair<Endpoint, Arg>> args;
  // Where the invoke sits in the parent's chain of invokes, counting each
  // lane of a vectorized invoke: the order the host program makes them in.
  uint32_t position = 0;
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

// Pair a port with its local declaration. Generated wrappers and movers
// also name the function after which their parameters must be valid.
struct PortDecl {
  const clang::ParmVarDecl* param;
  const Port& formal;
  const clang::FunctionDecl* after = nullptr;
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
  std::map<PortIndex, Endpoint> forwarded;

  // One group per canonical child. JSON orders the groups by hardware name.
  std::map<const TaskModel*, std::vector<Instance>> instances;
  std::map<std::string, StreamDecl> streams;
};

// The graph survives the Clang actions that contributed its definitions.
struct TaskModel : TaskSignature {
  // AI Engine leaf tasks only: the bytes of the body's local variables,
  // which the kernel keeps on its stack.
  uint32_t aie_stack_bytes = 0;
  std::unique_ptr<TaskBody> body;
};

// Reserve read and write names together. An AI Engine kernel's body
// determines which PL tasks and response ports enter the graph.
struct AieMemory {
  std::array<TaskModel, 2> movers;
  struct Channels {
    std::array<bool, 2> active{};
    bool responses = false;
  } channels;
};

inline const TaskModel* Port::UsedMover(bool writes) const {
  if (!aie_memory || !width || !aie_memory->channels.active[writes])
    return nullptr;
  return &aie_memory->movers[writes];
}

// The graph and generated C++ share the same channels. Only the spelling
// of the payload can change when a mover leaves its kernel's namespace.
inline std::vector<Port> Port::MoverPorts(bool writes,
                                          const std::string& payload) const {
  // A write request shares a channel with its data. Each header and
  // each element occupies a whole number of transfers.
  constexpr uint64_t kBurstBits = 128;
  const bool burst = !writes || width > kBurstBits;
  std::vector<Port> ports{
      {"mem", TapaKind::kAsyncMmap, payload, width},
      {"requests", TapaKind::kIStream, burst ? "tapa::burst" : payload,
       burst ? kBurstBits : width}};
  if (!writes) {
    ports.push_back({"data", TapaKind::kOStream, payload, width});
  } else if (aie_memory->channels.responses) {
    ports.push_back({"responses", TapaKind::kOStream, "uint32_t", 32});
  }
  return ports;
}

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
  // A header needs the same mover definitions in every TU that sees
  // their insertion site, in declaration order.
  std::vector<PortDecl> mover_sites;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_H_
