// Multi-TU merge rules (frontend/program_builder.h): each rule gets a
// synthetic program driven through the full index -> merge -> rewrite ->
// tree-materialization pipeline, the way `tapacc` drives the builder over
// original sources. Two-TU fixtures share a real virtual header where the
// contract needs one (one definition site shared by several TUs);
// otherwise the TUs are independent virtual files. The pipeline harness is
// codegen/tree_pipeline.h.

#include <cstdint>
#include <optional>
#include <string>
#include <vector>

#include "gtest/gtest.h"

#include "nlohmann/json.hpp"

#include "codegen/test_util.h"
#include "codegen/tree_pipeline.h"

namespace tapa::cc {
namespace {

using test_support::Contains;
using test_support::TempRoot;
using test_support::TreePipelineRun;
using test_support::VirtualTu;

// A two-TU run over independent files, both indexed before the merge.
TreePipelineRun RunTwoTus(const std::string& name, const std::string& code_a,
                          const std::string& code_b, const std::string& top) {
  return test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", code_a}, VirtualTu{"/proj/b.cpp", code_b}}, top,
      TempRoot("merge", name), {"-std=c++17"});
}

std::string OneError(const ProgramBuilder& builder) {
  EXPECT_EQ(builder.errors().size(), 1u);
  return builder.errors().empty() ? std::string() : builder.errors().front();
}

// ── Rule 1: defined in one TU, invoked from another ────────────────────

// The top (TU A) sees only Worker's declaration; TU B owns the definition.
constexpr char kCrossCaller[] = R"cpp(
  void Worker(tapa::istream<float>& input, tapa::ostream<float>&,
              int advertised_count, const int, unsigned);

  void Top(tapa::istream<float>& x, tapa::ostream<float>& y, int n) {
    tapa::stream<float> q;
    tapa::task().invoke(Worker, x, q, n, 7, 9u).invoke(Worker, q, y, 42, n, 11u);
  }
)cpp";

constexpr char kCrossCallee[] = R"cpp(
  void Worker(tapa::istream<float>& in, tapa::ostream<float>& out,
              const int count, int offset, unsigned flags) {
    for (int i = 0; i < 3; ++i) out.write(in.read());
  }
)cpp";

TEST(Merge, CrossTuInvokeTakesBodyFromOwningTu) {
  const TreePipelineRun m =
      RunTwoTus("cross", kCrossCaller, kCrossCallee, "Top");
  ASSERT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());

  ASSERT_NE(m.builder.FindTask("Top"), nullptr);
  ASSERT_NE(m.builder.FindTask("Worker"), nullptr);
  EXPECT_EQ(m.builder.FindTask("Top")->level, TaskLevel::kUpper);
  EXPECT_EQ(m.builder.FindTask("Worker")->level, TaskLevel::kLower);

  // The invoking TU still parses the instances: Worker runs twice, wired
  // through the local FIFO.
  const TaskModel& top = *m.builder.FindTask("Top");
  const auto& workers = top.instances.at("Worker");
  ASSERT_EQ(workers.size(), 2u);
  ASSERT_EQ(top.streams.count("q"), 1u);
  // By-value top-level qualifiers need not match across TUs. Calls are
  // positional, so declarations may also rename or omit parameters' names.
  // Preserve both unnamed scalar arguments before creating the name-keyed map.
  ASSERT_EQ(workers[0].args.size(), 5u);
  ASSERT_EQ(workers[1].args.size(), 5u);
  EXPECT_EQ(workers[0].args.at("in").arg, "x");
  EXPECT_EQ(workers[0].args.at("out").arg, "q");
  EXPECT_EQ(workers[0].args.at("count").arg, "n");
  EXPECT_EQ(workers[0].args.at("offset").value, std::optional<uint64_t>(7));
  EXPECT_EQ(workers[0].args.at("flags").value, std::optional<uint64_t>(9));
  EXPECT_EQ(workers[1].args.at("in").arg, "q");
  EXPECT_EQ(workers[1].args.at("out").arg, "y");
  EXPECT_EQ(workers[1].args.at("count").value, std::optional<uint64_t>(42));
  EXPECT_EQ(workers[1].args.at("offset").arg, "n");
  EXPECT_EQ(workers[1].args.at("flags").value, std::optional<uint64_t>(11));

  // The definition renders once, in the owning TU's mirror, under its own
  // guard; the invoking TU carries only the declaration.
  ASSERT_EQ(m.files.count("a.cpp"), 1u);
  ASSERT_EQ(m.files.count("b.cpp"), 1u);
  EXPECT_TRUE(Contains(m.files.at("b.cpp"), "out.write(in.read())"));
  EXPECT_FALSE(Contains(m.files.at("a.cpp"), "out.write(in.read())"));
}

// The task-shaped definition is outside the selected graph. Every TU
// still writes the same header, including the unrelated helper.
TEST(Merge, UnreachableUpperDeclarationsUseTheOwningSignature) {
  constexpr char header[] = R"tapa(
namespace unused { void Work(tapa::mmaps<int, 2> ms); }
namespace helper { void Work(tapa::mmaps<int, 2> ms); }
)tapa";
  const auto run = test_support::RunTreePipeline(
      {{"/proj/a.cpp", "#include \"work.h\"\nvoid Top() {}"},
       {"/proj/b.cpp", R"tapa(
#include "work.h"
void Leaf(tapa::mmap<int> mem) {}
void unused::Work(tapa::mmaps<int, 2> data) {
  tapa::task().invoke<0, 2>(Leaf, data);
}
void helper::Work(tapa::mmaps<int, 2> data) {}
)tapa"}},
      "Top", TempRoot("merge", "other_upper"), {"-std=c++17"},
      {{"/proj/work.h", header}});
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto& out = run.files.at("work.h");
  EXPECT_TRUE(Contains(
      out, "unused { void Work(uint64_t ms_0_offset, uint64_t ms_1_offset);"))
      << out;
  EXPECT_TRUE(Contains(out, "helper { void Work(tapa::mmaps<int, 2> ms);"))
      << out;
  EXPECT_EQ(run.builder.FindTask("Work"), nullptr);
}

TEST(Merge, AieKernelIncludesTheTuThatSeesItsDefinition) {
  // The first source mentions the guard but never includes the header.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp",
                 std::string("// TAPA_TASK_DEF_Worker\n") + kCrossCaller},
       VirtualTu{"/proj/sub/b.cpp", "#include \"worker.h\"\n"}},
      "Top", TempRoot("merge", "aie_owner"), {"-std=c++17"},
      {{"/proj/sub/worker.h", kCrossCallee}}, {{"Worker", SynthTarget::Aie}});
  ASSERT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());
  const auto tasks = nlohmann::json::parse(m.json).at("tasks");
  EXPECT_EQ(tasks.at("Top").at("srcs"),
            nlohmann::json::array({"a.cpp", "sub/b.cpp"}));
  EXPECT_EQ(tasks.at("Worker").at("srcs"),
            nlohmann::json::array({"sub/b.cpp"}));
}

// An annotation may be visible only to a caller. The definition uses
// different parameter names and equivalent spellings of the same types.
TEST(Merge, TargetFromAnotherTranslationUnit) {
  const std::string caller = R"cpp(
    using Word = unsigned;
    [[tapa::target("ignore")]]
    void Leaf(tapa::istream<signed int>& old, const Word);
    void Top(tapa::istream<int>& x, unsigned n) { tapa::task().invoke(Leaf, x, n); }
  )cpp";
  const std::string callee =
      "void Leaf(tapa::istream<int>& x, unsigned int count) {}";
  for (bool reverse : {false, true}) {
    const auto run = RunTwoTus("target_decl", reverse ? callee : caller,
                               reverse ? caller : callee, "Top");
    ASSERT_TRUE(run.ok) << (run.diags.empty() ? "" : run.diags.front());
    ASSERT_NE(run.builder.FindTask("Leaf"), nullptr);
    EXPECT_EQ(run.builder.FindTask("Leaf")->target, SynthTarget::Ignore);
  }
}

// A TU that merely includes the header need not know the payload's layout.
// Its AXIS signature must still match the defining TU's and the graph.
TEST(Merge, StreamWidthsComeFromTheOwningDefinition) {
  const auto run = [](const std::string& layout) {
    return test_support::RunTreePipeline(
        {{"/proj/decl.cpp", "#include \"stream.h\"\n" + layout},
         {"/proj/def.cpp", R"tapa(
#include "stream.h"
struct Word { int a, b; };
void Leaf(tapa::istream<Word>& x) {}
void Top(tapa::istream<Word>& x) { tapa::task().invoke(Leaf, x); }
)tapa"}},
        "Top", TempRoot("merge", "stream_width"), {"-std=c++17"},
        {{"/proj/stream.h",
          "struct Word; using In = tapa::istream<Word>&; void Top(In);"}},
        {}, FlowTarget::kXilinxVitis);
  };
  const auto valid = run("");
  ASSERT_TRUE(valid.ok) << (valid.diags.empty() ? valid.json
                                                : valid.diags.front());
  EXPECT_TRUE(Contains(valid.files.at("stream.h"), "qdma_axis<64, 0, 0, 0>"));
  EXPECT_EQ(valid.builder.FindTask("Top")->ports.at(0).width, 64u);

  const auto conflict = run("struct Word { int a; };");
  ASSERT_FALSE(conflict.ok);
  ASSERT_FALSE(conflict.diags.empty());
  EXPECT_TRUE(Contains(conflict.diags.front(), "has width 32 bits"));
}

TEST(Merge, CrossTuFramesAndRingsAgreeByParameterPosition) {
  const std::string decls = R"cpp(
    using In = tapa::istream<signed int>&;
    void Leaf([[tapa::frame(4)]] In old);
    void Top([[tapa::ring(8)]] In);
  )cpp";
  const std::string defs = R"cpp(
    [[tapa::target("aie")]] void Leaf(tapa::istream<int>& x) {
      x.read();
    }
    void Top(tapa::istream<int>& input) { tapa::task().invoke(Leaf, input); }
  )cpp";
  const auto run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/defs.cpp", defs}, VirtualTu{"/proj/decls.cpp", decls}},
      "Top", TempRoot("merge", "frame_decl"), {"-std=c++17"}, {}, {},
      FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? "" : run.diags.front());
  const auto tasks = nlohmann::json::parse(run.json).at("tasks");
  EXPECT_EQ(tasks.at("Leaf").at("ports").at(0).at("frame"), 4);
  EXPECT_EQ(tasks.at("Top").at("ports").at(0).at("ring"), 8);
  EXPECT_TRUE(Contains(run.files.at("defs.cpp"),
                       "tapa::aie::frame_t<tapa::istream<int>, 4>& x"));
  EXPECT_TRUE(Contains(run.files.at("decls.cpp"), "uint64_t"));
  for (const char* conflict :
       {"void Leaf([[tapa::frame(8)]] tapa::istream<int>&);",
        "void Top([[tapa::ring(4)]] tapa::istream<int>&);"}) {
    const auto bad = RunTwoTus("port_conflict", decls, conflict + defs, "Top");
    EXPECT_FALSE(bad.ok);
    ASSERT_FALSE(bad.diags.empty());
    EXPECT_TRUE(
        Contains(bad.diags.front(), "differs from the one at /proj/a.cpp"))
        << bad.diags.front();
  }
}

TEST(Merge, UnmirroredTaskHasARewriteDiagnostic) {
  // Both passes must follow this invoke. The declaration collector skips
  // system headers, but a task defined there still needs a guard.
  const auto m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/top.cpp",
                 "#include <leaf.h>\n"
                 "void Top(int n) { tapa::task().invoke(Leaf, n); }\n"}},
      "Top", TempRoot("merge", "system_task"), {"-std=c++17", "-isystem/sys"},
      {{"/sys/leaf.h", "void Leaf(int n) {}\n"}});
  EXPECT_FALSE(m.ok);
  ASSERT_FALSE(m.diags.empty());
  EXPECT_TRUE(Contains(m.diags.front(), "non-mirrored file '/sys/leaf.h'"))
      << m.diags.front();
}

TEST(Merge, InvokedTaskWithoutDefinitionAnywhereIsAnError) {
  const TreePipelineRun m = RunTwoTus("nodef", kCrossCaller, "", "Top");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Worker' is invoked by 'Top'"));
  EXPECT_TRUE(Contains(error, "/proj/a.cpp"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));
}

TEST(Merge, DeclDefSignatureMismatchNamesTheOtherDefinition) {
  // Same FQN, different parameter signature: the decl/def mismatch case.
  const TreePipelineRun m =
      RunTwoTus("mismatch", kCrossCaller,
                "void Worker(tapa::ostream<float>& out) {\n"
                "  out.write(1.f);\n"
                "}\n",
                "Top");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Worker' is invoked by 'Top'"));
  EXPECT_TRUE(Contains(error, "different signature"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));
}

// ── Rule 2: one task, one definition site ──────────────────────────────

// A header task: several TUs include one definition.
constexpr char kHeaderH[] = R"cpp(
  void H(tapa::istream<float>& in, tapa::ostream<float>& out) {
    out.write(in.read());
  }
)cpp";

constexpr char kHeaderTop[] =
    "#include \"shared.h\"\n"
    "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
    "  tapa::task().invoke(H, x, y);\n"
    "}\n";

TEST(Merge, HeaderTaskSightedByBothTusMerges) {
  // Both TUs include the same header definition of H (TU B sights it
  // without defining anything of its own): one merged task, and the header
  // mirrors once with its body intact under H's guard.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", kHeaderTop},
       VirtualTu{"/proj/b.cpp", "#include \"shared.h\"\n"}},
      "Top", TempRoot("merge", "header"), {"-std=c++17", "-I/proj"},
      {{"/proj/shared.h", kHeaderH}});
  EXPECT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());
  EXPECT_EQ(m.builder.errors().size(), 0u);
  EXPECT_EQ(nlohmann::json::parse(m.json)["tasks"].size(), 2u);
  ASSERT_EQ(m.files.count("shared.h"), 1u);
  EXPECT_TRUE(Contains(m.files.at("shared.h"), "out.write(in.read())"));
}

TEST(Merge, ConflictingSightingsAreAnError) {
  // Same key (FQN + signature), different shape: TU A's H is a leaf, TU B's
  // H builds a tapa::task.
  const std::string top =
      "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
      "  tapa::task().invoke(H, x, y);\n"
      "}\n";
  const std::string upper_h =
      "void Leaf(tapa::ostream<float>& out) {}\n"
      "void H(tapa::istream<float>& in, tapa::ostream<float>& out) {\n"
      "  tapa::task().invoke(Leaf, out);\n"
      "}\n";
  const TreePipelineRun m =
      RunTwoTus("conflict", std::string(kHeaderH) + top, upper_h, "Top");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'H' is defined differently"));
  EXPECT_TRUE(Contains(error, "/proj/a.cpp"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));
}

TEST(Merge, SecondDefinitionSiteIsAnError) {
  // Same identity, two definition sites: one mirror cannot honor both.
  // LeafB must be discovered (Top invokes it) for the site rule to fire.
  const std::string leaf_b =
      "void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out) {\n"
      "  out.write(in.read());\n"
      "}\n";
  const std::string top_a =
      "void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out);\n"
      "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
      "  tapa::task().invoke(LeafB, x, y);\n"
      "}\n";
  const TreePipelineRun m =
      RunTwoTus("twosites", top_a + leaf_b, leaf_b, "Top");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'LeafB' is defined at two locations"));
  EXPECT_TRUE(Contains(error, "/proj/a.cpp"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));
}

// ── Rule 2, graph half: sightings must agree on the invoke structure ──

// Each TU selects a call in the same shared upper definition. Its
// rewritten shell is identical even when the selected hardware differs.
TreePipelineRun RunConsumerTus(const std::string& name,
                               const std::string& first,
                               const std::string& second) {
  constexpr char kHeader[] = R"cpp(
    void ConsumeA(tapa::istream<float>& in, int n);
    void ConsumeB(tapa::istream<float>& in, int n);
    void Shared(tapa::istream<float>& in, int a, int b) { tapa::task().CALL; }
  )cpp";
  const auto include = [](const std::string& invoke) {
    return "#define CALL " + invoke + "\n#include \"shared.h\"\n";
  };
  return test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", include(first) + R"cpp(
                   void ConsumeA(tapa::istream<float>& in, int n) {}
                   void Top(tapa::istream<float>& x) { tapa::task().invoke(Shared, x, 1, 2); }
                 )cpp"},
       VirtualTu{"/proj/b.cpp",
                 include(second) +
                     "void ConsumeB(tapa::istream<float>& in, int n) {}\n"}},
      "Top", TempRoot("merge", name), {"-std=c++17", "-I/proj"},
      {{"/proj/shared.h", kHeader}});
}

TEST(Merge, DivergentSharedUpperInvokeIsAnError) {
  constexpr auto direct = "invoke(ConsumeA, in, a)";
  const auto m =
      RunConsumerTus("divergent_graph", direct, "invoke(ConsumeB, in, a)");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Shared' builds a different task graph"));
  EXPECT_TRUE(Contains(error, "'ConsumeA'"));
  EXPECT_TRUE(Contains(error, "'ConsumeB'"));
  EXPECT_TRUE(Contains(error, "/proj/a.cpp"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));

  const char* cases[][2] = {
      {direct, "invoke<-1>(ConsumeA, in, a)"},
      {direct, "invoke<0, 2>(ConsumeA, in, a)"},
      {direct, "invoke(ConsumeA, in, b)"},
      {R"(invoke(ConsumeA, "", in, a))",
       R"(invoke(ConsumeA, (a ? "one" : "two"), in, a))"},
      {R"(invoke(ConsumeA, "worker", in, a))",
       R"(invoke(ConsumeA, "reader", in, a))"},
      {"invoke(ConsumeA, in, 1)", "invoke(ConsumeA, in, 2)"},
      {"invoke(ConsumeA, in, 1)", "invoke(ConsumeA, in, tapa::seq{})"},
  };
  for (const auto& [first, second] : cases) {
    const auto mismatch = RunConsumerTus("divergent_bindings", first, second);
    EXPECT_FALSE(mismatch.ok) << second;
    EXPECT_TRUE(Contains(OneError(mismatch.builder),
                         "'Shared' builds a different task graph"))
        << second;
  }
}

TEST(Merge, SharedUpperChecksTheNonOwningBodyBeforeReplacingIt) {
  const std::string direct = "invoke(ConsumeA, in, a)";
  const char* cases[][2] = {
      {".invoke(&ConsumeA, in, b)", "must name its task function directly"},
      {"; int x = a + b", "computes outside its invokes"},
      {"; tapa::task().invoke(ConsumeA, in, b)",
       "outside the first tapa::task()"},
  };
  for (const auto& [extra, diagnostic] : cases) {
    const auto run = RunConsumerTus("shared_body", direct, direct + extra);
    EXPECT_FALSE(run.ok) << extra;
    ASSERT_FALSE(run.diags.empty()) << extra;
    EXPECT_TRUE(Contains(run.diags.front(), diagnostic)) << run.diags.front();
  }
}

TEST(Merge, SharedUpperBindingsIncludeFifoDimensions) {
  constexpr char kHeader[] = R"cpp(
    void Send(tapa::ostream<int>& out) {}
    void Read(tapa::istream<int>& in) {}
    void Shared() {
      tapa::FIFO q;
      tapa::task().invoke(Send, ARG).invoke(Read, ARG);
    }
  )cpp";
  const auto run = [&](const std::string& lhs, const std::string& rhs,
                       const std::string& arg = "q") {
    const auto include = [&](const std::string& type) {
      return "#define FIFO " + type + "\n#define ARG " + arg +
             "\n#include \"shared.h\"\n";
    };
    return test_support::RunTreePipeline(
        {VirtualTu{"/proj/a.cpp", include(lhs)},
         VirtualTu{"/proj/b.cpp", include(rhs)}},
        "Shared", TempRoot("merge", "fifo"), {"-std=c++17", "-I/proj"},
        {{"/proj/shared.h", kHeader}});
  };
  for (const auto& mismatch :
       {run("stream<int,2>", "stream<int,4>"),
        run("streams<int,1>", "streams<int,2>"),
        run("streams<int,2,2>", "streams<int,2,4>", "q[1]")}) {
    EXPECT_FALSE(mismatch.ok);
    EXPECT_TRUE(Contains(OneError(mismatch.builder),
                         "'Shared' builds a different task graph"));
  }
  EXPECT_TRUE(run("stream<int>", "stream<int,1+1>").ok);
}

TEST(Merge, IdenticalSharedUpperInvokesMerge) {
  constexpr auto call = "invoke(ConsumeA, in, a)";
  // An empty name changes the C++ argument positions in the owning TU
  // while keeping exactly the same hardware bindings.
  for (const auto* first : {call, R"(invoke(ConsumeA, "", in, a))"}) {
    const auto m = RunConsumerTus("identical_graph", first, call);
    ASSERT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());
    EXPECT_TRUE(m.builder.errors().empty());
    EXPECT_EQ(nlohmann::json::parse(m.json)["tasks"].size(), 3u)
        << "Top, Shared, ConsumeA";
    const auto& uses = m.builder.FindTask("Shared")->instances.at("ConsumeA");
    EXPECT_EQ(uses.at(0).args.at("n").arg, "a");
  }
  const auto converted = RunConsumerTus("same_bits", "invoke(ConsumeA, in, -1)",
                                        "invoke(ConsumeA, in, 0xffffffffu)");
  EXPECT_TRUE(converted.ok)
      << (converted.diags.empty() ? "" : converted.diags.front());
}

// ── Rule 3: template specializations merge by mangled key ──────────────

// Each invoking TU has only a declaration of the specialization. The
// wrapper it emits must name the ports of the definition in the other TU.
TEST(Merge, SpecializationWrappersUseTheDefinitionsPortNames) {
  const std::string declarations = R"cpp(
    template <typename T>
    void Route(tapa::mmaps<T, 2>, tapa::ostream<T>&);
    template <typename T>
    void Read(tapa::mmap<T>, tapa::ostream<T>&);
  )cpp";
  const auto run = RunTwoTus(
      "wrapper_ports", declarations + R"cpp(
        template <>
        void Route<int>(tapa::mmaps<int, 2>, tapa::ostream<int>& dec);
        template <>
        void Read<int>(tapa::mmap<int> mem, tapa::ostream<int>& out) {
          out.write(mem[0]);
        }
        void Top(tapa::mmaps<int, 2> input, tapa::ostream<int>& output) {
          tapa::task().invoke(Route<int>, input, output);
        }
      )cpp",
      declarations + R"cpp(
        template <>
        void Read<int>(tapa::mmap<int>, tapa::ostream<int>& dec);
        template <>
        void Route<int>(tapa::mmaps<int, 2> src, tapa::ostream<int>& dst) {
          tapa::task().invoke(Read<int>, src, dst);
        }
      )cpp",
      "Top");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto& upper = run.files.at("a.cpp");
  EXPECT_TRUE(Contains(upper, "uint64_t src_0_offset, uint64_t src_1_offset"));
  EXPECT_TRUE(Contains(upper, "ap_fifo port = dst._"));
  const auto& lower = run.files.at("b.cpp");
  EXPECT_TRUE(Contains(lower, "Read<int>(mem, out);"));
  EXPECT_TRUE(Contains(lower, "ap_fifo port = out._"));
}

TEST(Merge, ExplicitAieSpecializationsUseTheirDefiningTranslationUnit) {
  const std::string decls = R"cpp(
    namespace kernels {
    template <class T>
    void Read(tapa::istream<T>&);
    template <>
    void Read<int>(tapa::istream<int>&);
    template <>
    void Read<float>(tapa::istream<float>&);
    }  // namespace kernels
  )cpp";
  const auto run = RunTwoTus(
      "aie_explicit", decls + R"cpp(
        void Feed(int n, tapa::ostream<int>& a, tapa::ostream<float>& b) {
          for (int i = 0; i < 8; ++i) a.write(n);
          b.write(n);
        }
        void Top(int n) {
          tapa::stream<int, 8> a;
          tapa::stream<float> b;
          tapa::task()
              .invoke(Feed, n, a, b)
              .invoke(kernels::Read<int>, a)
              .invoke(kernels::Read<float>, b);
        }
      )cpp",
      decls + R"cpp(
        template <>
        [[tapa::target("aie")]]
        void kernels::Read<int>([[tapa::frame(8)]] tapa::istream<int>& in) {
          for (int i = 0; i < 8; ++i) in.read();
        }
        template <>
        [[tapa::target("aie")]]
        void kernels::Read<float>(tapa::istream<float>& in) {
          in.read();
        }
      )cpp",
      "Top");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto tasks = nlohmann::json::parse(run.json).at("tasks");
  ASSERT_EQ(tasks.size(), 4u);
  for (const auto& [name, task] : tasks.items()) {
    if (name == "Top" || name == "Feed") continue;
    EXPECT_EQ(task.at("synth"), "aie");
    EXPECT_EQ(task.at("srcs"), nlohmann::json::array({"b.cpp"}));
    if (task.at("readable_name") == "kernels::Read<int>") {
      EXPECT_EQ(task.at("aie_entry"), "kernels::" + name);
      EXPECT_TRUE(Contains(run.files.at("b.cpp"), "void " + name + "("));
      EXPECT_FALSE(Contains(run.files.at("a.cpp"), "void " + name + "("));
    } else {
      EXPECT_EQ(task.at("readable_name"), "kernels::Read<float>");
      EXPECT_FALSE(task.contains("aie_entry"));
    }
  }
}

constexpr char kTemplate[] = R"cpp(
  template <typename T>
  void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {
    out.write(in.read());
  }
)cpp";

TEST(Merge, PrimaryAnnotationsFollowEachExpandedParameter) {
  const auto run =
      RunTwoTus("primary_annotations", R"cpp(
                  void Feed(int n, tapa::ostream<int>& out) {
                    for (int i = 0; i < 8; ++i) out.write(n);
                  }
                  template <class... T>
                  void Read(tapa::istream<T>&... inputs, int n) {
                    for (int i = 0; i < n; ++i) (inputs.read(), ...);
                  }
                  void Top(int n) {
                    tapa::stream<int, 8> a, b;
                    tapa::task()
                        .invoke(Feed, n, a)
                        .invoke(Feed, n, b)
                        .invoke(Read<int, int>, a, b, 8);
                  }
                )cpp",
                R"cpp(
                  template <class... U>
                  [[tapa::target("aie")]]
                  void Read([[tapa::frame(8)]] tapa::istream<U>&..., int);
                )cpp",
                "Top");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto tasks = nlohmann::json::parse(run.json).at("tasks");
  ASSERT_EQ(tasks.size(), 3u);
  for (const auto& [name, task] : tasks.items()) {
    if (name == "Top" || name == "Feed") continue;
    EXPECT_EQ(task.at("synth"), "aie");
    const auto& ports = task.at("ports");
    ASSERT_EQ(ports.size(), 3u);
    EXPECT_EQ(ports.at(0).at("frame"), 8);
    EXPECT_EQ(ports.at(1).at("frame"), 8);
    EXPECT_FALSE(ports.at(2).contains("frame"));
  }
}

TEST(Merge, TemplateSpecializationSightedInBothTusMerges) {
  // TU A's top instantiates Pass<float>; TU B's (unreached) upper task
  // instantiates it too. One merged task under its mangled key, whose
  // wrapper sits in the owning TU's mirror after the invoking top.
  const std::string tu_a = std::string(kTemplate) +
                           "void Top(tapa::istream<float>& x, "
                           "tapa::ostream<float>& y) {\n"
                           "  tapa::task().invoke(Pass<float>, x, y);\n"
                           "}\n";
  const std::string tu_b = std::string(kTemplate) +
                           "void Unused(tapa::istream<float>& x, "
                           "tapa::ostream<float>& y) {\n"
                           "  tapa::task().invoke(Pass<float>, x, y);\n"
                           "}\n";
  const TreePipelineRun m = RunTwoTus("template", tu_a, tu_b, "Top");
  ASSERT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());

  const nlohmann::json tasks = nlohmann::json::parse(m.json)["tasks"];
  ASSERT_EQ(tasks.size(), 2u);
  std::string spec_name;
  for (const auto& [name, task] : tasks.items()) {
    if (name != "Top") spec_name = name;
  }
  EXPECT_EQ(spec_name.rfind("tapa_mangled", 0), 0u);
  EXPECT_EQ(tasks.at(spec_name)["readable_name"], "Pass<float>");
  // The wrapper for the mangled entry point sits after the invoking top,
  // inside the specialization's own guard.
  EXPECT_TRUE(Contains(m.files.at("a.cpp"), "void " + spec_name + "("))
      << m.files.at("a.cpp");
}

// ── Rule 4: internal-linkage tasks are a hard error ────────────────────

TEST(Merge, AStaticHelperDoesNotAliasAnExternalTask) {
  const std::string task = "void Worker(int x) {}\n";
  const std::string helper = "static " + task;
  const std::string top = "void Top(int x) { tapa::task().invoke(Worker, x); }";
  const auto good = RunTwoTus("local_helper", task + top, helper, "Top");
  ASSERT_TRUE(good.ok);
  EXPECT_FALSE(Contains(good.files.at("b.cpp"), "TAPA_TASK_DEF_Worker"));

  // Moving the caller into the helper's TU invokes the static function.
  const auto bad = RunTwoTus("local_task", task, helper + top, "Top");
  EXPECT_FALSE(bad.ok);
  EXPECT_TRUE(Contains(OneError(bad.builder), "not an externally linked"));
}

TEST(Merge, InternalLinkageUpperTaskIsAnError) {
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{
          "/proj/a.cpp",
          "template <typename T>\n"
          "void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {}\n"
          "static void Hidden(tapa::istream<float>& in) {\n"
          "  tapa::ostream<float> out;\n"
          "  tapa::task().invoke(Pass<float>, in, out);\n"
          "}\n"
          "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
          "  tapa::task().invoke(Pass<float>, x, y);\n"
          "}\n"}},
      "Top", TempRoot("merge", "internal_upper"), {"-std=c++17"});
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Hidden'"));
  EXPECT_TRUE(Contains(error, "external linkage"));

  const auto overload = RunTwoTus(
      "member_overload", "void Top() {}",
      "struct C { void f() {} void f() const { tapa::task(); } };", "Top");
  EXPECT_FALSE(overload.ok);
  EXPECT_TRUE(Contains(OneError(overload.builder), "'C::f'"));
}

TEST(Merge, InternalLinkageInvokedTaskIsAnError) {
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{
          "/proj/a.cpp",
          "namespace {\n"
          "void SLeaf(tapa::istream<float>& in, "
          "tapa::ostream<float>& out) {}\n"
          "}\n"
          "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
          "  tapa::task().invoke(SLeaf, x, y);\n"
          "}\n"}},
      "Top", TempRoot("merge", "internal_invoked"), {"-std=c++17"});
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'SLeaf' invoked by 'Top'"));
  EXPECT_TRUE(Contains(error, "not an externally linked free function"));
}

TEST(Merge, StaticMemberFunctionTaskIsAnError) {
  // isGlobal() holds for a static member function, which used to pass as a
  // task although tasks must be free functions.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{
          "/proj/a.cpp",
          "struct Kernels {\n"
          "  static void Leaf(tapa::istream<float>& in,\n"
          "                   tapa::ostream<float>& out) {}\n"
          "};\n"
          "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
          "  tapa::task().invoke(Kernels::Leaf, x, y);\n"
          "}\n"}},
      "Top", TempRoot("merge", "static_member"), {"-std=c++17"});
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Leaf' invoked by 'Top'")) << error;
  EXPECT_TRUE(Contains(error, "a member function")) << error;
}

// ── Rule 5: the top ────────────────────────────────────────────────────

TEST(Merge, TopNotFoundListsEveryTu) {
  const TreePipelineRun m =
      RunTwoTus("notop", kCrossCaller, kCrossCallee, "DoesNotExist");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "top-level task 'DoesNotExist' not found"));
  EXPECT_TRUE(Contains(error, "/proj/a.cpp"));
  EXPECT_TRUE(Contains(error, "/proj/b.cpp"));
}

TEST(Merge, HeaderTopSightedBySeveralTusIsOneDefinition) {
  // The top defined in a header both TUs include: one definition site, one
  // merged task (the header dedupe case applied to the top).
  const std::string header =
      "void Leaf(tapa::istream<float>& in, tapa::ostream<float>& out) {}\n"
      "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
      "  tapa::task().invoke(Leaf, x, y);\n"
      "}\n";
  const std::string tu = "#include \"shared.h\"\n";
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", tu}, VirtualTu{"/proj/b.cpp", tu}}, "Top",
      TempRoot("merge", "headertop"), {"-std=c++17", "-I/proj"},
      {{"/proj/shared.h", header}});
  EXPECT_TRUE(m.ok) << (m.diags.empty() ? "" : m.diags.front());
  EXPECT_TRUE(m.builder.errors().empty());
  EXPECT_EQ(nlohmann::json::parse(m.json)["tasks"].size(), 2u);
}

TEST(Merge, DistinctTopDefinitionsAreAnError) {
  // Same plain name, different signatures: two definitions of the top.
  const TreePipelineRun m =
      RunTwoTus("twotops",
                "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
                "  tapa::task();\n"
                "}\n",
                "void Top(tapa::istream<float>& x) {\n"
                "  tapa::task();\n"
                "}\n",
                "Top");
  EXPECT_FALSE(m.ok);
  const std::string error = OneError(m.builder);
  EXPECT_TRUE(Contains(error, "'Top' has multiple definitions"));
}

TEST(Merge, TemplateTopIsAnError) {
  // A top found by its plain name is the template pattern, whose ports
  // have dependent types: building them aborted on a Clang assertion.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/template_top.cpp", R"cpp(
                   template <typename T>
                   void Leaf(tapa::istream<T>& in) {}
                   template <typename T>
                   void Top(tapa::istream<T>& x) {
                     tapa::task().invoke(Leaf<T>, x);
                   }
                   template void Top<float>(tapa::istream<float>& x);
                 )cpp"}},
      "Top", TempRoot("merge", "template_top"), {"-std=c++17"});
  EXPECT_FALSE(m.ok);
  EXPECT_TRUE(
      Contains(OneError(m.builder), "top-level task 'Top' (defined at "))
      << OneError(m.builder);
  EXPECT_TRUE(Contains(OneError(m.builder), "is a template"))
      << OneError(m.builder);

  // The kernel goes by the top's own name, which a specialization lacks.
  const TreePipelineRun spec = test_support::RunTreePipeline(
      {VirtualTu{"/proj/spec_top.cpp", R"cpp(
                   void Leaf(tapa::istream<float>& in) {}
                   template <typename T>
                   void Top(tapa::istream<T>& x);
                   template <>
                   void Top<float>(tapa::istream<float>& x) {
                     tapa::task().invoke(Leaf, x);
                   }
                 )cpp"}},
      "Top", TempRoot("merge", "spec_top"), {"-std=c++17"});
  EXPECT_FALSE(spec.ok);
  EXPECT_TRUE(Contains(OneError(spec.builder), "is a template"))
      << OneError(spec.builder);
}

TEST(Merge, HlsTaskNameDoesNotBeginWithAnUnderscore) {
  // Vitis HLS names the module of `_Fill` `p_Fill`, so synthesis used to
  // fail looking for `_Fill.csynth.xml`.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {VirtualTu{"/proj/underscore.cpp",
                 "void _Fill(tapa::ostream<float>& out) {}\n"
                 "void Top(tapa::ostream<float>& y) {\n"
                 "  tapa::task().invoke(_Fill, y);\n"
                 "}\n"}},
      "Top", TempRoot("merge", "underscore"), {"-std=c++17"});
  EXPECT_FALSE(m.ok);
  EXPECT_TRUE(Contains(OneError(m.builder), "task '_Fill' (defined at "))
      << OneError(m.builder);
}

// ── Single-TU discovery semantics carried over unchanged ───────────────

constexpr char kProgram[] = R"cpp(
  void Leaf(tapa::istream<float>& in, tapa::ostream<float>& out) {}
  [[tapa::target("ignore")]] void LeafIgn(tapa::istream<float>& in) {}
  [[tapa::target("ignore")]] void Unreached(tapa::istream<float>& in) {}
  template <typename T>
  void TLeaf(tapa::istream<T>& in) {}
  void Mid(tapa::istream<float>& a, tapa::ostream<float>& b) {
    tapa::task().invoke(Leaf, a, b);
  }
  void Top(tapa::istream<float>& x, tapa::istream<float>& w,
           tapa::istream<float>& z, tapa::ostream<float>& y) {
    tapa::stream<float> q;
    tapa::task()
        .invoke(Mid, x, q)
        .invoke(Leaf, q, y)
        .invoke(LeafIgn, w)
        .invoke(TLeaf<float>, z);
  }
)cpp";

TreePipelineRun BuildSingle() {
  auto run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/single.cpp", kProgram}}, "Top",
      TempRoot("merge", "single"), {"-std=c++17"});
  EXPECT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  return run;
}

TEST(Merge, SingleTuReachableSetAndLevels) {
  const TreePipelineRun b = BuildSingle();

  // Top, Mid, Leaf, LeafIgn, TLeaf<float> — Unreached stays out and the
  // ignored upper's children stay out with it.
  EXPECT_EQ(nlohmann::json::parse(b.json)["tasks"].size(), 5u);
  EXPECT_NE(b.builder.FindTask("Top"), nullptr);
  EXPECT_NE(b.builder.FindTask("Mid"), nullptr);
  EXPECT_NE(b.builder.FindTask("Leaf"), nullptr);
  EXPECT_NE(b.builder.FindTask("LeafIgn"), nullptr);
  EXPECT_EQ(b.builder.FindTask("Unreached"), nullptr);
  EXPECT_EQ(b.builder.FindTask("Top")->level, TaskLevel::kUpper);
  EXPECT_EQ(b.builder.FindTask("Mid")->level, TaskLevel::kUpper);
  EXPECT_EQ(b.builder.FindTask("Leaf")->level, TaskLevel::kLower);
  // Ignored tasks are lower-level (their children are user-supplied RTL).
  EXPECT_EQ(b.builder.FindTask("LeafIgn")->level, TaskLevel::kLower);
  EXPECT_EQ(b.builder.FindTask("LeafIgn")->target, SynthTarget::Ignore);
  EXPECT_EQ(b.builder.FindTask("Leaf")->target, SynthTarget::HLS);
}

TEST(Merge, SingleTuSrcsNameTheTuUnderOneIncludeRoot) {
  // Every task compiles the same mirrored TU; one define selects its
  // definition.
  const TreePipelineRun b = BuildSingle();
  const nlohmann::json tasks = nlohmann::json::parse(b.json)["tasks"];
  ASSERT_FALSE(tasks.empty());
  for (const auto& [name, task] : tasks.items()) {
    EXPECT_EQ(task["srcs"], nlohmann::json::array({"single.cpp"})) << name;
    EXPECT_EQ(task["include_dirs"], nlohmann::json::array({""})) << name;
  }
}

TEST(Merge, SingleTuTemplateSpecialization) {
  const TreePipelineRun b = BuildSingle();
  const nlohmann::json tasks = nlohmann::json::parse(b.json)["tasks"];
  for (const auto& [name, task] : tasks.items()) {
    if (name.rfind("tapa_mangled", 0) == 0) {
      EXPECT_EQ(task["readable_name"], "TLeaf<float>");
      EXPECT_EQ(task["level"], "lower");
      return;
    }
  }
  FAIL() << "no mangled template-specialization task in " << tasks.dump();
}

// The two movers have the same flattened task/port spelling. Both that
// spelling and Foo<int>'s ordinary wrapper name are also user task names.
TEST(Merge, GeneratedTasksKeepDistinctBindingsAndGuards) {
  const auto run = RunTwoTus(
      "generated_names", R"cpp(
        [[tapa::target("aie")]] void X(tapa::async_mmap<int>& Y_src) {
          int data[4];
          Y_src.read_addr.write({0, 4});
          Y_src.read_data.read(data, 4);
        }
        void X_Y(tapa::async_mmap<float>&);
        void tapa_mover_X_Y_src_reads(int n) {}
        void tapa_mangled_Z3FooIiEvT_(int y) {}
        template <class T>
        void Foo(T x) {}
        void Top(tapa::mmap<int> a, tapa::mmap<float> b) {
          tapa::task()
              .invoke(X, a)
              .invoke(X_Y, b)
              .invoke(tapa_mover_X_Y_src_reads, 1)
              .invoke(tapa_mangled_Z3FooIiEvT_, 2)
              .invoke(Foo<int>, 3);
        }
      )cpp",
      R"cpp(
        [[tapa::target("aie")]] void X_Y(tapa::async_mmap<float>& src) {
          float data[4];
          src.read_addr.write({0, 4});
          src.read_data.read(data, 4);
        }
      )cpp",
      "Top");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? "" : run.diags.front());
  const auto tasks = nlohmann::json::parse(run.json).at("tasks");
  const auto& calls = tasks.at("Top").at("tasks");
  EXPECT_EQ(calls.size(), 5u);
  EXPECT_TRUE(calls.at("tapa_mangled_Z3FooIiEvT_")[0]["args"].contains("y"));
  EXPECT_TRUE(
      calls.at("tapa_tapa_mangled_Z3FooIiEvT_")[0]["args"].contains("x"));
  EXPECT_EQ(tasks.at("tapa_mover_X_Y_src_reads")["ports"][0]["name"], "n");
  const auto mover = [&](const std::string& name) {
    return tasks.at(name)["ports"][0]["aie_movers"]["reads"].get<std::string>();
  };
  EXPECT_EQ(tasks.at(mover("X"))["ports"][0]["type"], "int*");
  EXPECT_EQ(tasks.at(mover("X_Y"))["ports"][0]["type"], "float*");
  const auto code = run.files.at("a.cpp") + run.files.at("b.cpp");
  for (const auto& [name, task] : tasks.items()) {
    const auto guard = "TAPA_TASK_DEF_" + name;
    EXPECT_EQ(task["defines"][0], guard);
    EXPECT_TRUE(Contains(code, "#ifdef " + guard + "\n")) << guard;
  }
}

// ── The mirrored tree of a multi-TU composition ────────────────────────

// The composition under test: a shared header declaring every task and
// defining a template task, TU A owning the top and the helper TU B calls,
// TU B owning one leaf. Mirrors the shape of the multi-file functional test.
constexpr char kSharedHeader[] = R"cpp(
  void LeafA(tapa::istream<float>& in, tapa::ostream<float>& out);
  void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out);
  void Top(tapa::istream<float>& in, tapa::ostream<float>& out);
  float Half(float v);
  template <typename T>
  void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {
    out.write(in.read());
  }
)cpp";

constexpr char kTuA[] = R"cpp(
#include "shared.h"
  float Half(float v) { return v / 2.f; }
  void LeafA(tapa::istream<float>& in, tapa::ostream<float>& out) {
    out.write(Half(in.read()));
  }
  void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {
    tapa::stream<float> q, r;
    tapa::task()
        .invoke(LeafA, in, q)
        .invoke(LeafB, q, r)
        .invoke(Pass<float>, r, out);
  }
)cpp";

constexpr char kTuB[] = R"cpp(
#include "shared.h"
  void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out) {
    out.write(Half(in.read()));
  }
)cpp";

TreePipelineRun RunComposition(const std::string& name) {
  return test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", kTuA}, VirtualTu{"/proj/b.cpp", kTuB}}, "Top",
      TempRoot("merge", name), {"-std=c++17", "-I/proj"},
      {{"/proj/shared.h", kSharedHeader}});
}

TEST(TreeMerge, TwoTusMergeIntoOneGuardedTree) {
  const TreePipelineRun run = RunComposition("twotu");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? "" : run.diags.front());

  // The merge itself: one task per definition, no diagnostics.
  ASSERT_TRUE(run.builder.errors().empty());
  const nlohmann::json tasks = nlohmann::json::parse(run.json)["tasks"];
  ASSERT_EQ(tasks.size(), 4u) << "Top, LeafA, LeafB and the Pass<float> spec";
  std::size_t specs = 0;
  for (const auto& [name, task] : tasks.items()) {
    specs += task["readable_name"] == "Pass<float>" ? 1 : 0;
  }
  EXPECT_EQ(specs, 1u);

  // The tree: both TUs and the shared header, each mirrored once.
  ASSERT_EQ(run.files.size(), 3u);
  for (const char* key : {"a.cpp", "b.cpp", "shared.h"}) {
    EXPECT_NE(run.files.find(key), run.files.end())
        << "missing mirror of " << key;
  }

  // The shared header rewrote identically in both TUs: the template
  // primary carries the task guard even though only TU A instantiates it,
  // and the cross-TU declarations survive untouched.
  const std::string& header = run.files.at("shared.h");
  EXPECT_TRUE(Contains(header, "#ifdef TAPA_TASK_DEF_"));
  EXPECT_TRUE(Contains(header, "void Top(tapa::istream<float>& in"));
  EXPECT_TRUE(Contains(header, "float Half(float v);"));
}

TEST(TreeMerge, TaskSrcsNameEveryTuIdentically) {
  const TreePipelineRun run = RunComposition("srcs");
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? "" : run.diags.front());
  const nlohmann::json tasks = nlohmann::json::parse(run.json)["tasks"];
  ASSERT_FALSE(tasks.empty());
  for (const auto& [name, task] : tasks.items()) {
    EXPECT_EQ(task["srcs"], nlohmann::json::array({"a.cpp", "b.cpp"}))
        << "task " << name;
    EXPECT_EQ(task["include_dirs"], nlohmann::json::array({""}))
        << "task " << name;
    const std::string define = task["defines"].at(0);
    EXPECT_NE(define.find("TAPA_TASK_DEF_"), std::string::npos) << name;
  }
}

TEST(TreeMerge, DivergentHeaderRewriteFailsTheRewritePass) {
  // A header whose rewrite is context-dependent: the helper's stream depth
  // comes from a macro each TU defines differently, so the two TUs compute
  // different bytes for the one shared mirror. The second TU's rewrite
  // pass reports the hard divergence diagnostic and no tree is written.
  const std::string header =
      "void Top(tapa::istream<float>& in, tapa::ostream<float>& out);\n"
      "void Fill(tapa::ostream<float>& out) {\n"
      "  tapa::stream<float, DEPTH> s;\n"
      "  out.write(1.f);\n"
      "}\n";
  const std::string top =
      "#include \"shared.h\"\n"
      "void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {\n"
      "  tapa::task().invoke(Fill, out);\n"
      "}\n";
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/a.cpp", "#define DEPTH 2\n" + top},
       VirtualTu{"/proj/b.cpp", "#define DEPTH 3\n#include \"shared.h\"\n"}},
      "Top", TempRoot("merge", "diverge"), {"-std=c++17", "-I/proj"},
      {{"/proj/shared.h", header}});
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << "the divergence must fail the rewrite";
  EXPECT_TRUE(Contains(run.diags.front(), "rewritten differently"))
      << run.diags.front();
  EXPECT_TRUE(run.files.empty()) << "a failed rewrite writes no tree";
}

}  // namespace
}  // namespace tapa::cc
