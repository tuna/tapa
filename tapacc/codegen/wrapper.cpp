#include "wrapper.h"

#include <string>
#include <vector>

#include "clang/AST/Decl.h"
#include "clang/Basic/LangOptions.h"
#include "llvm/ADT/StringExtras.h"

#include "code_sink.h"
#include "emit.h"
#include "frontend/classify.h"
#include "frontend/names.h"

namespace tapa::cc {

std::string GenerateWrapper(const TaskModel& task, const Backend& backend,
                            clang::ASTContext& ctx) {
  // Suppress the tag keyword ("class"/"struct") so the printed parameter types
  // match the header the vendor toolchain sees.
  clang::PrintingPolicy policy = ctx.getPrintingPolicy();
  policy.SuppressTagKeyword = true;

  // The concrete signature, call and interface pragmas follow the same
  // parameter order. An upper task's wrapper is just its interface shell.
  const bool upper = task.level == TaskLevel::kUpper;
  std::vector<std::string> params;
  std::vector<std::string> args;
  CodeSink sink;
  if (upper) backend.EmitShellPragmas(task, sink);
  for (const auto* param : task.def->parameters()) {
    const TapaKind kind = ClassifyTapaType(param);
    if (upper && IsMmapInterface(kind)) {
      for (const auto& offset : ControlPortNames(param, kind)) {
        params.push_back("uint64_t " + offset);
      }
    } else {
      const auto name = TaskPortName(param);
      params.push_back(param->getType().getAsString(policy) + " " + name);
      if (!upper) args.push_back(name);
    }
    backend.EmitPortPreamble(PortContext{param, kind, task.level, false}, sink);
  }

  std::string code =
      "\n\nvoid " + task.name + "(" + llvm::join(params, ", ") + ") {\n";
  for (const auto& line : sink.Lines()) code += "  " + line + "\n";
  if (!upper) {
    code += "  " + task.readable_name + "(" + llvm::join(args, ", ") + ");\n";
  }
  return code + "}\n";
}

}  // namespace tapa::cc
