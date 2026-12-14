// tapacc builds one merged task graph and guarded source tree from the
// user's translation units. The flow (--target) selects the vendor ABI.
// A --task-target override selects HLS, AI Engine or a black box for one
// task. ProgramBuilder owns the wire format consumed by tapa-ir and
// checked by //tapa-core:tapacc_conformance_test.

#include <iostream>
#include <map>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include "clang/Tooling/CommonOptionsParser.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/Support/CommandLine.h"
#include "llvm/Support/FileSystem.h"
#include "llvm/Support/raw_ostream.h"

#include "codegen/builder_action.h"
#include "frontend/program_builder.h"

namespace {

using namespace tapa::cc;

llvm::cl::OptionCategory g_category("tapacc options");

llvm::cl::opt<std::string> g_top("top", llvm::cl::Required,
                                 llvm::cl::desc("Top-level task name"),
                                 llvm::cl::cat(g_category));

llvm::cl::opt<bool> g_no_vendor_scan(
    "no-vendor-scan", llvm::cl::init(false),
    llvm::cl::desc("Disable the vendor-usage soft warnings"),
    llvm::cl::cat(g_category));

// Where the mirrored guarded source tree is materialized. The caller
// creates the directory; tapacc refuses to run if it is missing.
llvm::cl::opt<std::string> g_emit_dir(
    "emit-dir", llvm::cl::Required,
    llvm::cl::desc("Directory to write rewritten sources to"),
    llvm::cl::value_desc("dir"), llvm::cl::cat(g_category));

llvm::cl::opt<FlowTarget> g_target(
    "target", llvm::cl::desc("Target flow (default xilinx-hls)"),
    llvm::cl::init(FlowTarget::kXilinxHls), llvm::cl::cat(g_category),
    llvm::cl::values(
        clEnumValN(FlowTarget::kXilinxHls, "xilinx-hls",
                   "Xilinx HLS (default)"),
        clEnumValN(FlowTarget::kXilinxVitis, "xilinx-vitis", "Xilinx Vitis"),
        clEnumValN(FlowTarget::kXilinxSlash, "xilinx-slash", "Xilinx SLASH")));

// Per-task target mappings from `tapa analyze --target TASK:T`; they win
// over the source attribute so one source builds both PL-only and PL+AIE.
llvm::cl::list<std::string> g_task_targets(
    "task-target",
    llvm::cl::desc("Map one task to a target, TASK:TARGET with TARGET one of "
                   "aie, hls, ignore; overrides [[tapa::target]]"),
    llvm::cl::value_desc("task:target"), llvm::cl::cat(g_category));

class BuilderActionFactory : public clang::tooling::FrontendActionFactory {
 public:
  BuilderActionFactory(ProgramBuilder& builder, bool index_pass)
      : builder_(builder), index_pass_(index_pass) {}

  std::unique_ptr<clang::FrontendAction> create() override {
    return std::make_unique<BuilderAction>(builder_, index_pass_,
                                           /*vendor_scan=*/!g_no_vendor_scan);
  }

 private:
  ProgramBuilder& builder_;
  bool index_pass_;
};

}  // namespace

int main(int argc, const char** argv) {
  auto parser =
      clang::tooling::CommonOptionsParser::create(argc, argv, g_category);
  if (!parser) {
    llvm::errs() << llvm::toString(parser.takeError()) << "\n";
    return 1;
  }
  if (!llvm::sys::fs::is_directory(g_emit_dir.getValue())) {
    llvm::errs() << "error: -emit-dir " << g_emit_dir.getValue()
                 << " is not a directory; create it first (tapa analyze "
                    "creates <work_dir>/rewritten)\n";
    return 1;
  }
  const std::vector<std::string>& sources = parser->getSourcePathList();

  std::map<std::string, SynthTarget> task_targets;
  for (const std::string& mapping : g_task_targets) {
    const size_t colon = mapping.rfind(':');
    const std::string task = mapping.substr(0, colon);
    const std::string target =
        colon == std::string::npos ? "" : mapping.substr(colon + 1);
    SynthTarget policy;
    if (task.empty() ||
        !clang::TapaTargetAttr::ConvertStrToTargetType(target, policy)) {
      llvm::errs() << "error: -task-target " << mapping
                   << " is not TASK:TARGET with TARGET one of aie, hls, "
                      "ignore\n";
      return 1;
    }
    task_targets[task] = policy;
  }
  ProgramBuilder builder(g_top.getValue(), g_target.getValue(),
                         {g_emit_dir.getValue(), sources});
  builder.SetTaskTargets(std::move(task_targets));
  int status = 0;
  const auto graph = RunBuilder(builder, [&](bool index_pass) {
    clang::tooling::ClangTool tool(parser->getCompilations(), sources);
    BuilderActionFactory factory(builder, index_pass);
    status = tool.run(&factory);
    return status == 0;
  });
  if (status != 0) return status;
  if (!graph) {
    for (const auto& error : builder.errors())
      llvm::errs() << "error: " << error << "\n";
    return 1;
  }
  std::cout << *graph;
  return 0;
}
