#ifndef TAPA_FRONTEND_PROGRAM_H_
#define TAPA_FRONTEND_PROGRAM_H_

#include <algorithm>
#include <cstdint>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <string_view>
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

// One port per C++ parameter, indexed by position even across declarations
// with different names. Only the wire format expands an mmaps into regions.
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
  std::optional<std::string> aie_reads = std::nullopt;
  std::optional<std::string> aie_writes = std::nullopt;

  bool IsArray() const { return IsMmapArray(kind) || IsStreamArrayPort(kind); }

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

// A producer/consumer reference: the child instance that drives or drains a
// FIFO, identified by task name and its index within that task's instance list
// (serialized as the `[task, index]` endpoint pair).
struct Endpoint {
  std::string task;
  uint32_t index = 0;
};

// A FIFO inside an upper task: either a declared `tapa::stream`/`tapa::streams`
// (depth set) or a top-level stream port bound to a child (no depth) whose
// other endpoint is the kernel boundary. A local FIFO's declaration is
// available during analysis for diagnostics in its translation unit.
struct StreamDecl {
  std::optional<uint64_t> depth;
  const clang::VarDecl* decl = nullptr;
  std::optional<Endpoint> produced_by = std::nullopt;
  std::optional<Endpoint> consumed_by = std::nullopt;
};

// The typed model of one TAPA task. Built by the frontend with no source
// rewriting; consumed by codegen and the JSON serializer. Every field is
// computed once here, so level/target/name are never recomputed downstream.
struct TaskModel {
  const clang::FunctionDecl* def = nullptr;  // the definition
  // The function whose body instantiates this task; the mangled wrapper for a
  // template specialization is emitted right after it. Null for non-specialized
  // tasks.
  const clang::FunctionDecl* invoker = nullptr;
  bool is_template_spec = false;

  std::string name;           // task key (mangled for template specializations)
  std::string readable_name;  // Qualified C++ spelling.
  // Framed templates use a concrete entry so their original declarations
  // remain available to other specializations.
  std::string aie_entry;
  TaskLevel level = TaskLevel::kLower;
  SynthTarget target = SynthTarget::HLS;

  std::vector<Port> ports;
  // AI Engine leaf tasks only: the bytes of the body's local variables,
  // which the kernel keeps on its stack.
  uint32_t aie_stack_bytes = 0;
  // Stream ports the body closes (`close()`/`try_close()`): an end-of-
  // transmission token must never cross into an AI Engine task.
  std::set<std::string> closed_ports;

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

  // Upper tasks only: child instantiations keyed by child task name, and FIFOs
  // keyed by variable name. Ordered maps -> deterministic output (§8.5), never
  // pointer-keyed.
  std::map<std::string, std::vector<Instance>> instances;
  std::map<std::string, StreamDecl> streams;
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
  TaskModel task;
  bool writes = false;
  const clang::FunctionDecl* after = nullptr;
};

// One TU's view of the reachable tasks and the functions to rewrite.
struct Program {
  std::string top;
  // Every written function in the mirror, including forward declarations,
  // methods and internal-linkage helpers. Template instantiations have no
  // spelling of their own.
  std::vector<const clang::FunctionDecl*> file_funcs;
  // Linked helper definitions without a body spelling of their own.
  std::vector<const clang::FunctionDecl*> instantiated;
  std::map<std::string, TaskModel> tasks;
  // The signature written in the source can serve many instantiations.
  // A primary template has one body per backend. Unselected uppers
  // need the same signature in each TU but no hardware guard.
  struct Definition {
    TaskModel signature;
    std::map<SynthTarget, std::vector<std::string>> guards;
  };
  std::map<const clang::FunctionDecl*, Definition> definitions;
  // Helpers can live in a TU that cannot see the tasks that call them.
  // One guard set per backend in the graph. An empty set denotes the
  // fallback backend, including generated movers and a top's PL variant.
  std::map<SynthTarget, std::vector<std::string>> helper_guards;
  // The movers of the AI Engine tasks this TU defines.
  std::vector<Mover> movers;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_H_
