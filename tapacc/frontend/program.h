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

#include "clang/AST/Decl.h"

#include "classify.h"

namespace tapa::cc {

// Where a task is in the dataflow hierarchy.
enum class TaskLevel { kUpper, kLower };

// The synthesis target resolved for a task: the tool-wide `--target` unless a
// `[[tapa::target(...)]]` attribute or a `--task-target` mapping overrides
// it. The Xilinx flows have distinct values but share one Vitis backend.
// `kAie` puts the task on the AI Engine array.
enum class SynthTarget {
  kXilinxHls,
  kXilinxVitis,
  kXilinxSlash,
  kIgnore,
  kAie
};

// Facts that travel together by parameter position across declarations.
struct TaskParameter {
  std::string name;
  TapaKind kind;
  uint32_t channels = 1;      // Stream lanes or memory regions, including hmap.
  uint64_t stream_width = 0;  // Payload bits at the task definition.
  std::optional<uint32_t> frame;  // Explicit [[tapa::frame(N)]] stream.
  std::optional<uint32_t> ring;   // Slots on a Vitis top, including defaults.

  bool IsArray() const { return IsMmapArray(kind) || IsStreamArrayPort(kind); }

  // Byte-aligned TDATA width of the Vitis top's QDMA envelope.
  uint64_t AxisDataWidth() const { return (stream_width + 7) / 8 * 8; }
};

// One external port of a task (an entry in the emitted task graph's "ports").
struct Port {
  std::string name;
  TapaKind kind;      // serialized "cat" via TapaKindCat(kind)
  std::string ctype;  // C++ type string, e.g. "const float*", "uint64_t"
  uint32_t width = 0;
  std::optional<uint32_t> chan_count =
      std::nullopt;  // hmap / istreams / ostreams
  std::optional<uint32_t> chan_size = std::nullopt;  // hmap
  std::optional<uint32_t> frame = std::nullopt;      // [[tapa::frame(N)]]
  // An AI Engine task's async_mmap: the PL tasks serving the directions its
  // body uses (see Mover).
  std::optional<std::string> aie_reads = std::nullopt;
  std::optional<std::string> aie_writes = std::nullopt;
  // A Vitis top's stream argument that reaches a frame port: the slots of
  // the device-memory ring that carries it ([[tapa::ring(S)]], default 4).
  std::optional<uint32_t> ring = std::nullopt;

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
  SynthTarget target = SynthTarget::kXilinxHls;

  std::vector<Port> ports;
  // AI Engine leaf tasks only: the bytes of the body's local variables,
  // which the kernel keeps on its stack.
  uint32_t aie_stack_bytes = 0;
  // Stream ports the body closes (`close()`/`try_close()`): an end-of-
  // transmission token must never cross into an AI Engine task.
  std::set<std::string> closed_ports;
  // The definition names the parameters. Other declarations supply
  // annotations by position even when they rename or omit those names.
  std::vector<TaskParameter> parameters;

  bool IsAieKernel() const {
    return target == SynthTarget::kAie && level == TaskLevel::kLower;
  }

  const TaskParameter& Parameter(const clang::ParmVarDecl* param) const {
    return parameters.at(param->getFunctionScopeIndex());
  }

  bool HasFrame() const {
    return std::any_of(parameters.begin(), parameters.end(),
                       [](const auto& p) { return p.frame.has_value(); });
  }

  bool HasPlKernelVariant() const {
    return target == SynthTarget::kAie &&
           std::any_of(parameters.begin(), parameters.end(),
                       [](const auto& p) { return p.ring.has_value(); });
  }

  // Upper tasks only: child instantiations keyed by child task name, and FIFOs
  // keyed by variable name. Ordered maps -> deterministic output (§8.5), never
  // pointer-keyed.
  std::map<std::string, std::vector<Instance>> instances;
  std::map<std::string, StreamDecl> streams;
};

// The port of `task` named `name`, or null when it has none. Port names are
// unique per task — they derive from the parameter names, which are distinct.
inline const Port* FindPort(const TaskModel& task, std::string_view name) {
  for (const Port& port : task.ports) {
    if (port.name == name) return &port;
  }
  return nullptr;
}

inline Port* FindPort(TaskModel& task, std::string_view name) {
  return const_cast<Port*>(FindPort(static_cast<const TaskModel&>(task), name));
}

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
