#include "wrapper.h"

#include <string>
#include <vector>

#include "clang/AST/Decl.h"

#include "code_sink.h"
#include "emit.h"
#include "frontend/classify.h"

namespace tapa::cc {

std::string GenerateWrapper(const TaskModel& task, const Backend& backend) {
  // The concrete signature, call and interface pragmas follow the same
  // parameter order. An upper task's wrapper is just its interface shell.
  const bool upper = task.level == TaskLevel::kUpper;
  std::vector<std::string> params;
  std::vector<std::string> args;
  CodeSink sink;
  if (upper) backend.EmitShellPragmas(task, sink);
  for (const auto* param : task.def->parameters()) {
    const auto& formal = task.Parameter(param);
    if (upper && IsMmapInterface(formal.kind)) {
      for (const auto& offset : ControlPortNames(formal)) {
        params.push_back("uint64_t " + offset);
      }
    } else {
      const auto& name = formal.name;
      const auto frame =
          task.IsAieKernel() ? formal.FrameAttribute() : std::nullopt;
      params.push_back(ParameterType(param, frame) + " " + name);
      if (!upper) args.push_back(name);
    }
    backend.EmitPortPreamble({param, formal, task.level, false}, sink);
  }

  // A helper or parameter at the insertion site can shadow the task.
  return sink.Wrapper(task.name, params, upper ? "" : "::" + task.readable_name,
                      args, task.aie_entry.empty() ? "" : "TAPA_AIE_INLINE ");
}

}  // namespace tapa::cc
