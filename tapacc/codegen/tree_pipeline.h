#ifndef TAPA_CODEGEN_TREE_PIPELINE_H_
#define TAPA_CODEGEN_TREE_PIPELINE_H_

#include <map>
#include <optional>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

#include "gtest/gtest.h"

#include "clang/Tooling/Tooling.h"
#include "nlohmann/json_fwd.hpp"

#include "frontend/program_builder.h"

namespace tapa::cc::test_support {

// One virtual translation unit: a path plus its user code. The TAPA stub
// declarations (frontend/tapa_stub_decls.h) are prepended automatically,
// standing in for `#include <tapa.h>`.
struct VirtualTu {
  std::string path;
  std::string code;
  // TU-local compile flags (a TU-local define is how a shared header's
  // macro can expand differently per TU); empty rides the shared `args`.
  std::vector<std::string> own_args = {};
};

// Inspect typed bindings even when a diagnostic prevented JSON emission.
template <typename T = std::string>
T BoundArg(const Instance& instance, const std::string& name) {
  std::optional<T> result;
  instance.Bindings([&](const std::string& port, TapaKind, auto source) {
    if constexpr (std::is_same_v<T, decltype(source)>)
      if (port == name) result = std::move(source);
  });
  if (result) return std::move(*result);
  throw std::out_of_range("missing argument for '" + name + "'");
}

// The outcome of one pipeline run.
struct TreePipelineRun {
  // The rendered mirrored tree, tree-relative path -> bytes. Empty when the
  // run failed before materialization.
  std::map<std::string, std::string> files;
  // Every error diagnostic of both passes, formatted text in emission
  // order.
  std::vector<std::string> diags;
  // Every warning diagnostic of both passes, likewise.
  std::vector<std::string> warnings;
  // The single graph JSON, as tapa-ir consumes it.
  std::string json;
  // The builder after the run; graph queries (FindTask, errors) stay valid.
  ProgramBuilder builder;
  // True when the merge, every rewrite pass, and the tree materialization
  // all ran clean.
  testing::AssertionResult ok = testing::AssertionFailure();

  explicit TreePipelineRun(ProgramBuilder built) : builder(std::move(built)) {}
  const TaskModel& Task(const std::string& name) const;
  const TaskBody& Upper(const std::string& name) const;
  auto Instances(const std::string& parent, const std::string& child) const {
    const auto& task = Task(child);
    std::vector<Instance> rows;
    for (const auto& call : Upper(parent).calls)
      if (&call.child == &task)
        for (uint64_t i = 0; i < call.count; ++i) rows.push_back(call.At(i));
    if (rows.empty()) throw std::out_of_range(child);
    return rows;
  }
  nlohmann::json GraphTasks() const;
};

// Runs exactly what `tapacc` runs over the virtual TUs: an index action per
// TU (include log recorded, no tokens), the merge, then a rewrite action per
// TU with the token stream recorded, the AI Engine end-of-transmission
// check, then materialization under a fresh test root or `out_root`.
// `task_targets` are the `--task-target` mappings. `virtual_files`
// maps extra virtual paths (shared headers) to content, taken verbatim with no
// stubs.
TreePipelineRun RunTreePipeline(
    const std::vector<VirtualTu>& tus, const std::string& top = "Top",
    const std::string& out_root = {},
    const std::vector<std::string>& args = {"-std=c++17"},
    const clang::tooling::FileContentMappings& virtual_files = {},
    const TaskTargets& task_targets = {},
    FlowTarget flow = FlowTarget::kXilinxHls);

// Analyze one virtual /proj/src/<name>.cpp with the production pipeline.
TreePipelineRun Analyze(const std::string& name, const std::string& code,
                        const std::string& top = "Top",
                        const TaskTargets& targets = {},
                        FlowTarget flow = FlowTarget::kXilinxHls);

// Run one source file and return its entire rewritten text.
std::string Rewrite(const std::string& name, const std::string& code,
                    const std::string& top = "Top");

// Read the same vector-add graph and rewritten text in each assertion.
const TreePipelineRun& VectorAdd();

}  // namespace tapa::cc::test_support

#endif  // TAPA_CODEGEN_TREE_PIPELINE_H_
