#ifndef TAPA_FRONTEND_PROGRAM_H_
#define TAPA_FRONTEND_PROGRAM_H_

#include <algorithm>
#include <array>
#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/Basic/SourceLocation.h"

#include "classify.h"
#include "codegen/conventions.h"

namespace tapa::cc {

// Where a task is in the dataflow hierarchy.
enum class TaskLevel { kUpper, kLower };

// The flow applies to the entire graph. Each task chooses how it is built
// within that flow. Use the same vocabulary as [[tapa::target(...)]] for
// annotations, command-line overrides and the emitted task graph.
enum class FlowTarget { kXilinxHls, kXilinxVitis, kXilinxSlash };
// The CLI accepts exactly the flow names carried by the task graph.
constexpr const char* FlowName(FlowTarget target) {
  constexpr std::array names{"xilinx-hls", "xilinx-vitis", "xilinx-slash"};
  return names.at(static_cast<unsigned>(target));
}

using SynthTarget = clang::TapaTargetAttr::TargetType;

struct TaskModel;
struct InvokeArguments;
struct Instance;
struct AieMemory;

// One port per C++ parameter, indexed by position even across declarations
// with different names. Preserve each mmaps as a unit until emitting its
// individual graph ports and shell arguments.
struct Port {
  std::string name;
  TapaKind kind;
  std::string element;  // Scalar or payload, including qualifiers and aliases.
  uint64_t width = 0;   // Payload or scalar width in bits.
  uint32_t channels = 1;  // Stream lanes or memory regions, including hmap.
  std::optional<uint32_t> chan_size = std::nullopt;  // hmap
  std::optional<uint32_t> frame = std::nullopt;      // Attribute or frame port.
  std::optional<uint32_t> ring =
      std::nullopt;  // Vitis top, including defaults.
  // The primary template parameter whose annotations this port inherits.
  unsigned primary_index = 0;
  struct Prototype {
    std::string parameter;
    std::string value;
    std::string element;
  };
  const Prototype* prototype = nullptr;
  AieMemory* aie_memory = nullptr;
  const TaskModel* UsedMover(bool writes) const;
  std::vector<Port> MoverPorts(bool writes) const;

  // Only mmaps expand into individual graph ports. Even an empty stream
  // array has one graph declaration.
  bool ExpandsInGraph() const { return kind == TapaKind::kMmaps; }
  uint32_t GraphPortCount() const { return ExpandsInGraph() ? channels : 1; }

  // Only mmaps and stream arrays bind once per lane. An hmap exposes
  // several base addresses but remains one unsuffixed argument.
  uint32_t ArgumentCount() const { return IsChannelArray(kind) ? channels : 1; }
  std::string NameAt(uint32_t lane) const {
    return IsChannelArray(kind) ? ArrayNameAt(name, lane) : name;
  }
  bool IsArray() const { return IsMmapArray(kind) || IsStreamArrayPort(kind); }
  bool HasBaseAddress() const { return ring || IsMmapInterface(kind); }

  // A frame port already spells its frame type. Only [[tapa::frame(N)]]
  // asks the AI Engine backend to change the signature.
  std::optional<uint32_t> FrameAttribute() const {
    return IsFramesPort(kind) ? std::nullopt : frame;
  }

  // The graph spells memory ports as pointers to their element.
  std::string GraphType() const {
    return IsMmapInterface(kind) ? element + "*" : element;
  }
};

// Formal parameter position and lane (absent for a single port).
using PortIndex = std::pair<unsigned, std::optional<uint32_t>>;

// A FIFO emits only the child name and instance index. Follow its port
// through nested calls when checking for an AI Engine consumer.
struct Endpoint {
  const TaskModel* task;
  uint32_t index;
  PortIndex port;
  const Port& Formal() const;
};

// A FIFO inside an upper task: either a declared `tapa::stream`/`tapa::streams`
// or a top-level stream port with one endpoint at the kernel boundary.
struct StreamDecl {
  uint32_t depth = 0;                 // A boundary FIFO has no local storage.
  clang::SourceLocation declaration;  // Cleared at FIFO validation.
  std::optional<Endpoint> produced_by = std::nullopt;
  std::optional<Endpoint> consumed_by = std::nullopt;
};

// Only an upper task has a graph of child instances and FIFOs.
struct TaskBody {
  // A middle task hands each stream port on to a single child.
  std::map<PortIndex, Endpoint> forwarded;

  // A call borrows the indexed bindings. Count only the checked replicas.
  // A fatal error can leave a prefix of the last replica's ports.
  struct Invocation {
    const TaskModel& child;
    const InvokeArguments& args;
    uint64_t count;
    unsigned last_ports;
    uint32_t position;
    Instance At(uint64_t lane) const;
  };
  std::vector<Invocation> calls;
  std::map<std::string, StreamDecl> streams;
};

// The graph and the source rewriter use one ordered set of ports.
struct TaskModel {
  std::string name;           // task key (mangled for template specializations)
  std::string readable_name;  // Qualified C++ spelling.
  std::string call_name;      // C++ callee for a template leaf wrapper.
  TaskLevel level = TaskLevel::kLower;
  SynthTarget target = SynthTarget::HLS;

  std::vector<Port> ports;
  bool host_kernel = false;  // PL control registers and C linkage.
  // AI Engine leaf tasks only: the bytes of the body's local variables,
  // which the kernel keeps on its stack.
  uint32_t aie_stack_bytes = 0;
  std::unique_ptr<TaskBody> body;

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

  bool IsFramedKernel() const { return IsAieKernel() && HasFrame(); }

  bool HasPlKernelVariant() const {
    return host_kernel && target == SynthTarget::Aie;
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
  const TaskModel& signature;
  const clang::FunctionDecl* def;
  const clang::FunctionDecl* invoker = nullptr;
  SynthTarget target = signature.target;

  bool IsUpper() const { return signature.level == TaskLevel::kUpper; }
  // An empty array still belongs to the C++ task. Only its PL shell
  // has no parameter for it.
  bool Omits(const clang::ParmVarDecl* param) const {
    return IsUpper() && target == SynthTarget::HLS &&
           !signature.Parameter(param).channels;
  }
};

// Reserve read and write names together. An AI Engine kernel's body
// determines which PL tasks and response ports enter the graph.
struct AieMemory {
  std::array<TaskModel, 2> movers;
  struct Channels {
    std::array<bool, 2> active{};
    bool responses = false;
  } channels;
  bool observed = false;  // An idle port still has a known interface.
};

inline const TaskModel* Port::UsedMover(bool writes) const {
  if (!aie_memory || !width || !aie_memory->channels.active[writes])
    return nullptr;
  return &aie_memory->movers[writes];
}

inline std::vector<Port> Port::MoverPorts(bool writes) const {
  // A write request shares a channel with its data. Each header and
  // each element occupies a whole number of transfers.
  constexpr uint64_t kBurstBits = 128;
  const bool burst = !writes || width > kBurstBits;
  std::vector<Port> ports{
      {"mem", TapaKind::kAsyncMmap, element, width},
      {"requests", TapaKind::kIStream, burst ? "tapa::burst" : element,
       burst ? kBurstBits : width}};
  if (!writes) {
    ports.push_back({"data", TapaKind::kOStream, element, width});
  } else if (aie_memory->channels.responses) {
    ports.push_back({"responses", TapaKind::kOStream, "uint32_t", 32});
  }
  return ports;
}

using TargetGuards = std::map<SynthTarget, std::vector<std::string>>;

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_H_
