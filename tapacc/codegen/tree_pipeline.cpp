#include "tree_pipeline.h"

#include <memory>
#include <stdexcept>

#include "clang/Tooling/Tooling.h"
#include "nlohmann/json.hpp"

#include "builder_action.h"
#include "diag_capture.h"
#include "frontend/tapa_stub_decls.h"
#include "test_util.h"

namespace tapa::cc::test_support {

const TaskModel& TreePipelineRun::Task(const std::string& name) const {
  const auto* task = builder.FindTask(name);
  if (!task) throw std::out_of_range("missing task '" + name + "'");
  return *task;
}

const TaskBody& TreePipelineRun::Upper(const std::string& name) const {
  const auto& body = Task(name).body;
  if (!body) throw std::out_of_range("task '" + name + "' is a leaf");
  return *body;
}

nlohmann::json TreePipelineRun::Graph() const {
  return nlohmann::json::parse(json);
}

TreePipelineRun RunTreePipeline(
    const std::vector<VirtualTu>& tus, const std::string& top,
    const std::string& out_root, const std::vector<std::string>& args,
    const clang::tooling::FileContentMappings& virtual_files,
    std::map<std::string, SynthTarget> task_targets, FlowTarget flow) {
  std::vector<std::string> main_files;
  main_files.reserve(tus.size());
  for (const VirtualTu& tu : tus) main_files.push_back(tu.path);
  CollectingDiagConsumer diags;
  const auto root = TempRoot(out_root);
  ProgramBuilder builder(top, flow, TreeConfig{root, std::move(main_files)});
  builder.SetTaskTargets(std::move(task_targets));

  // The stub declarations ride in front of each TU's own text; virtual
  // header files stand alone so several TUs can sight one shared header.
  auto graph = RunBuilder(builder, [&](bool index_pass) {
    for (const VirtualTu& tu : tus) {
      clang::tooling::runToolOnCodeWithArgs(
          std::make_unique<BuilderAction>(builder, index_pass,
                                          /*vendor_scan=*/false, &diags),
          std::string(kTapaStubDecls) + "\n" + tu.code,
          tu.own_args.empty() ? args : tu.own_args, tu.path, "tree_pipeline",
          std::make_shared<clang::PCHContainerOperations>(), virtual_files);
    }
    return diags.errors.empty();
  });

  TreePipelineRun run{std::move(builder)};
  run.diags = std::move(diags.errors);
  run.warnings = std::move(diags.warnings);
  if (graph) {
    run.ok = testing::AssertionSuccess();
    run.json = std::move(*graph);
    run.files = ReadTree(root);
  } else {
    for (const auto& diag : run.diags) run.ok << "\n" << diag;
    for (const auto& error : run.builder.errors()) run.ok << "\n" << error;
  }
  return run;
}

}  // namespace tapa::cc::test_support
