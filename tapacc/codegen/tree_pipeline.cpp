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

constexpr char kVadd[] = R"cpp(
  void Mmap2Stream(tapa::mmap<const float> mem, unsigned long long n,
                   tapa::ostream<float>& out) {
    for (unsigned long long i = 0; i < n; ++i) out.write(mem[i]);
  }
  void Add(tapa::istream<float>& a, tapa::istream<float>& b,
           tapa::ostream<float>& c, unsigned long long n) {
    for (unsigned long long i = 0; i < n; ++i) c.write(a.read() + b.read());
  }
  void Stream2Mmap(tapa::istream<float>& in, tapa::mmap<float> mem,
                   unsigned long long n) {
    for (unsigned long long i = 0; i < n; ++i) mem[i] = in.read();
  }
  void VecAdd(tapa::mmap<const float> a, tapa::mmap<const float> b,
              tapa::mmap<float> c, unsigned long long n) {
    tapa::stream<float, 8> a_q;
    tapa::stream<float, 8> b_q;
    tapa::stream<float, 8> c_q;
    tapa::task()
        .invoke(Mmap2Stream, a, n, a_q)
        .invoke(Mmap2Stream, b, n, b_q)
        .invoke(Add, a_q, b_q, c_q, n)
        .invoke(Stream2Mmap, c_q, c, n);
  }
  void UnusedTask(tapa::mmap<const float> a, tapa::mmap<const float> b,
                  tapa::mmap<float> c, unsigned long long n) {
    tapa::stream<float, 8> a_q;
    tapa::stream<float, 8> b_q;
    tapa::stream<float, 8> c_q;
    tapa::task()
        .invoke(Mmap2Stream, a, n, a_q)
        .invoke(Mmap2Stream, b, n, b_q)
        .invoke(Add, a_q, b_q, c_q, n)
        .invoke(Stream2Mmap, c_q, c, n);
  }
)cpp";

TreePipelineRun Analyze(const std::string& name, const std::string& code,
                        const std::string& top, const TaskTargets& targets,
                        FlowTarget flow) {
  return RunTreePipeline({{"/proj/src/" + name + ".cpp", code}}, top, {},
                         {"-std=c++17"}, {}, targets, flow);
}

std::string Rewrite(const std::string& name, const std::string& code,
                    const std::string& top) {
  SCOPED_TRACE(name);
  auto run = Analyze(name, code, top);
  EXPECT_TRUE(run.ok);
  EXPECT_TRUE(run.diags.empty()) << run.diags.front();
  EXPECT_EQ(run.files.size(), 1u) << "one TU, no includes";
  return std::move(run.files.at(name + ".cpp"));
}

const TreePipelineRun& VectorAdd() {
  static const auto run = Analyze("vadd", kVadd, "VecAdd");
  EXPECT_TRUE(run.ok);
  EXPECT_EQ(run.files.size(), 1u);
  return run;
}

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

nlohmann::json TreePipelineRun::GraphTasks() const {
  return std::move(nlohmann::json::parse(json).at("tasks"));
}

TreePipelineRun RunTreePipeline(
    const std::vector<VirtualTu>& tus, const std::string& top,
    const std::string& out_root, const std::vector<std::string>& args,
    const clang::tooling::FileContentMappings& virtual_files,
    const TaskTargets& task_targets, FlowTarget flow) {
  std::vector<std::string> main_files;
  main_files.reserve(tus.size());
  for (const VirtualTu& tu : tus) main_files.push_back(tu.path);
  CollectingDiagConsumer diags;
  const auto root = TempRoot(out_root);
  ProgramBuilder builder(top, flow, {root, std::move(main_files)});

  // The stub declarations ride in front of each TU's own text; virtual
  // header files stand alone so several TUs can sight one shared header.
  // Exercise the CLI's default scan when replaying spliced HLS pragmas.
  BuilderAction action(builder, /*vendor_scan=*/true, &diags);
  auto graph = action.Run(task_targets, tus.size() == 1, [&](auto& factory) {
    for (const VirtualTu& tu : tus) {
      clang::tooling::runToolOnCodeWithArgs(
          factory.create(), std::string(kTapaStubDecls) + "\n" + tu.code,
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
