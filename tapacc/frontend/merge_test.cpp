// Multi-TU merge rules (frontend/program_builder.h): each rule gets a
// synthetic program driven through the full index -> merge -> rewrite ->
// tree-materialization pipeline, the way `tapacc` drives the builder over
// original sources. Two-TU fixtures share a real virtual header where the
// contract needs one (one definition site shared by several TUs);
// otherwise the TUs are independent virtual files. The pipeline harness is
// codegen/tree_pipeline.h.

#include <initializer_list>
#include <optional>
#include <string>
#include <vector>

#include "gmock/gmock-matchers.h"
#include "gtest/gtest.h"

#include "nlohmann/json.hpp"

#include "codegen/tree_pipeline.h"

namespace tapa::cc {
namespace {

using ::testing::HasSubstr;
using ::testing::Not;

using test_support::BoundArg;
using test_support::TreePipelineRun;

// Index both translation units before merging, with one shared header
// when the definition site must be identical in both.
TreePipelineRun RunTwoTus(const std::string& code_a, const std::string& code_b,
                          const std::string& top = "Top",
                          const std::optional<std::string>& header = {}) {
  const std::vector<test_support::VirtualTu> tus = {{"/proj/a.cpp", code_a},
                                                    {"/proj/b.cpp", code_b}};
  if (!header) return test_support::RunTreePipeline(tus, top);
  return test_support::RunTreePipeline(tus, top, {}, {"-std=c++17", "-I/proj"},
                                       {{"/proj/shared.h", *header}});
}

std::string OneError(const ProgramBuilder& builder) {
  EXPECT_EQ(builder.errors().size(), 1u);
  return builder.errors().empty() ? std::string() : builder.errors().front();
}

void ExpectMergeError(const TreePipelineRun& run,
                      std::initializer_list<const char*> fragments) {
  EXPECT_FALSE(run.ok);
  const auto error = OneError(run.builder);
  for (const auto* text : fragments) EXPECT_THAT(error, HasSubstr(text));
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
  const TreePipelineRun m = RunTwoTus(kCrossCaller, kCrossCallee);
  ASSERT_TRUE(m.ok);

  ASSERT_NE(m.builder.FindTask("Top"), nullptr);
  ASSERT_NE(m.builder.FindTask("Worker"), nullptr);
  EXPECT_EQ(m.Task("Top").level, TaskLevel::kUpper);
  EXPECT_EQ(m.Task("Worker").level, TaskLevel::kLower);

  // The invoking TU still parses the instances: Worker runs twice, wired
  // through the local FIFO.
  const auto& top = m.Upper("Top");
  const auto& workers = m.Instances("Top", "Worker");
  ASSERT_EQ(workers.size(), 2u);
  ASSERT_EQ(top.streams.count("q"), 1u);
  // By-value top-level qualifiers need not match across TUs. Calls are
  // positional, so declarations may also rename or omit parameters' names.
  // Preserve both unnamed scalar arguments before creating the name-keyed map.
  ASSERT_EQ(workers[0].ports.size(), 5u);
  ASSERT_EQ(workers[1].ports.size(), 5u);
  EXPECT_EQ(BoundArg(workers[0], "in"), "x");
  EXPECT_EQ(BoundArg(workers[0], "out"), "q");
  EXPECT_EQ(BoundArg(workers[0], "count"), "n");
  EXPECT_EQ(BoundArg<ConstantArg>(workers[0], "offset").value, 7u);
  EXPECT_EQ(BoundArg<ConstantArg>(workers[0], "flags").value, 9u);
  EXPECT_EQ(BoundArg(workers[1], "in"), "q");
  EXPECT_EQ(BoundArg(workers[1], "out"), "y");
  EXPECT_EQ(BoundArg<ConstantArg>(workers[1], "count").value, 42u);
  EXPECT_EQ(BoundArg(workers[1], "offset"), "n");
  EXPECT_EQ(BoundArg<ConstantArg>(workers[1], "flags").value, 11u);

  // The definition renders once, in the owning TU's mirror, under its own
  // guard; the invoking TU carries only the declaration.
  ASSERT_EQ(m.files.count("a.cpp"), 1u);
  ASSERT_EQ(m.files.count("b.cpp"), 1u);
  EXPECT_THAT(m.files.at("b.cpp"), HasSubstr("out.write(in.read())"));
  EXPECT_THAT(m.files.at("a.cpp"), Not(HasSubstr("out.write(in.read())")));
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
      "Top", {}, {"-std=c++17"}, {{"/proj/work.h", header}});
  ASSERT_TRUE(run.ok);
  const auto& out = run.files.at("work.h");
  EXPECT_THAT(
      out,
      HasSubstr(
          "unused { void Work(uint64_t ms_0_offset, uint64_t ms_1_offset);"));
  EXPECT_THAT(out, HasSubstr("helper { void Work(tapa::mmaps<int, 2> ms);"));
  EXPECT_EQ(run.builder.FindTask("Work"), nullptr);
}

TEST(Merge, AieKernelIncludesTheTuThatSeesItsDefinition) {
  // The first source mentions the guard but never includes the header.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {{"/proj/a.cpp", std::string("// TAPA_TASK_DEF_Worker\n") + kCrossCaller},
       {"/proj/sub/b.cpp", "#include \"worker.h\"\n"}},
      "Top", {}, {"-std=c++17"}, {{"/proj/sub/worker.h", kCrossCallee}},
      {{"Worker", SynthTarget::Aie}});
  ASSERT_TRUE(m.ok);
  const auto tasks = m.GraphTasks();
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
    const auto run =
        RunTwoTus(reverse ? callee : caller, reverse ? caller : callee);
    ASSERT_TRUE(run.ok);
    ASSERT_NE(run.builder.FindTask("Leaf"), nullptr);
    EXPECT_EQ(run.Task("Leaf").target, SynthTarget::Ignore);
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
        "Top", {}, {"-std=c++17"},
        {{"/proj/stream.h",
          "struct Word; using In = tapa::istream<Word>&; void Top(In);"}},
        {}, FlowTarget::kXilinxVitis);
  };
  const auto valid = run("");
  ASSERT_TRUE(valid.ok);
  EXPECT_THAT(valid.files.at("stream.h"), HasSubstr("qdma_axis<64, 0, 0, 0>"));
  EXPECT_EQ(valid.Task("Top").ports.at(0).width, 64u);

  const auto conflict = run("struct Word { int a; };");
  ASSERT_FALSE(conflict.ok);
  ASSERT_FALSE(conflict.diags.empty());
  EXPECT_THAT(conflict.diags.front(), HasSubstr("has width 32 bits"));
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
      {{"/proj/defs.cpp", defs}, {"/proj/decls.cpp", decls}}, "Top", {},
      {"-std=c++17"}, {}, {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  EXPECT_EQ(tasks.at("Leaf").at("ports").at(0).at("frame"), 4);
  EXPECT_EQ(tasks.at("Top").at("ports").at(0).at("ring"), 8);
  EXPECT_THAT(run.files.at("defs.cpp"),
              HasSubstr("tapa::aie::frame_t<tapa::istream<int>, 4>& x"));
  EXPECT_THAT(run.files.at("decls.cpp"), HasSubstr("uint64_t"));
  for (const char* conflict :
       {"void Leaf([[tapa::frame(8)]] tapa::istream<int>&);",
        "void Top([[tapa::ring(4)]] tapa::istream<int>&);"}) {
    const auto bad = RunTwoTus(decls, conflict + defs);
    EXPECT_FALSE(bad.ok);
    ASSERT_FALSE(bad.diags.empty());
    EXPECT_THAT(bad.diags.front(),
                HasSubstr("differs from the one at /proj/a.cpp"));
  }
}

TEST(Merge, UnmirroredTaskHasARewriteDiagnostic) {
  // Both passes must follow this invoke. The declaration collector skips
  // system headers, but a task defined there still needs a guard.
  const auto m = test_support::RunTreePipeline(
      {{"/proj/top.cpp",
        "#include <leaf.h>\n"
        "void Top(int n) { tapa::task().invoke(Leaf, n); }\n"}},
      "Top", {}, {"-std=c++17", "-isystem/sys"},
      {{"/sys/leaf.h", "void Leaf(int n) {}\n"}});
  EXPECT_FALSE(m.ok);
  ASSERT_FALSE(m.diags.empty());
  EXPECT_THAT(m.diags.front(), HasSubstr("non-mirrored file '/sys/leaf.h'"));
}

TEST(Merge, InvokedTaskWithoutDefinitionAnywhereIsAnError) {
  const TreePipelineRun m = RunTwoTus(kCrossCaller, "");
  ExpectMergeError(
      m, {"'Worker' is invoked by 'Top'", "/proj/a.cpp", "/proj/b.cpp"});
}

TEST(Merge, DeclDefSignatureMismatchNamesTheOtherDefinition) {
  // Same FQN, different parameter signature: the decl/def mismatch case.
  const TreePipelineRun m =
      RunTwoTus(kCrossCaller,
                "void Worker(tapa::ostream<float>& out) {\n"
                "  out.write(1.f);\n"
                "}\n");
  ExpectMergeError(m, {"'Worker' is invoked by 'Top'", "different signature",
                       "/proj/b.cpp"});
}

// ── Rule 2: one task, one definition site ──────────────────────────────

// A header task: several TUs include one definition.
constexpr char kHeaderH[] = R"cpp(
  void H(tapa::istream<float>& in, tapa::ostream<float>& out) {
    out.write(in.read());
  }
)cpp";

std::string ForwardStreams(const std::string& child,
                           const std::string& parent = "Top") {
  const auto signature =
      "void " + parent + "(tapa::istream<float>& x, tapa::ostream<float>& y)";
  return signature + " {\n  tapa::task().invoke(" + child + ", x, y);\n}\n";
}

TEST(Merge, HeaderTaskSightedByBothTusMerges) {
  // Both TUs include the same header definition of H (TU B sights it
  // without defining anything of its own): one merged task, and the header
  // mirrors once with its body intact under H's guard.
  const std::string include = "#include \"shared.h\"\n";
  const TreePipelineRun m =
      RunTwoTus(include + ForwardStreams("H"), include, "Top", kHeaderH);
  EXPECT_TRUE(m.ok);
  EXPECT_EQ(m.builder.errors().size(), 0u);
  EXPECT_EQ(m.GraphTasks().size(), 2u);
  ASSERT_EQ(m.files.count("shared.h"), 1u);
  EXPECT_THAT(m.files.at("shared.h"), HasSubstr("out.write(in.read())"));
  EXPECT_THAT(m.files.at("shared.h"), HasSubstr("defined(TAPA_TASK_OWNER_H)"));

  // Identical source text can expand to a different port. The HLS body
  // must refer to the same parameter in every translation unit.
  const auto renamed =
      RunTwoTus(include + ForwardStreams("H"), "#define in other\n" + include,
                "Top", kHeaderH);
  EXPECT_FALSE(renamed.ok);
  EXPECT_THAT(renamed.diags, ::testing::Contains(HasSubstr(
                                 "port 'other' of task 'H' was named 'in'")));
}

TEST(Merge, ConflictingSightingsAreAnError) {
  // Same key (FQN + signature), different shape: TU A's H is a leaf, TU B's
  // H builds a tapa::task.
  const std::string upper_h =
      "void Leaf(tapa::ostream<float>& out) {}\n"
      "void H(tapa::istream<float>& in, tapa::ostream<float>& out) {\n"
      "  tapa::task().invoke(Leaf, out);\n"
      "}\n";
  const TreePipelineRun m = RunTwoTus(kHeaderH + ForwardStreams("H"), upper_h);
  ExpectMergeError(
      m, {"'H' is defined differently", "/proj/a.cpp", "/proj/b.cpp"});
}

TEST(Merge, SecondDefinitionSiteIsAnError) {
  // Same identity, two definition sites: one mirror cannot honor both.
  // LeafB must be discovered (Top invokes it) for the site rule to fire.
  const std::string leaf_b =
      "void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out) {\n"
      "  out.write(in.read());\n"
      "}\n";
  const std::string top_a =
      "void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out);\n" +
      ForwardStreams("LeafB");
  const TreePipelineRun m = RunTwoTus(top_a + leaf_b, leaf_b);
  ExpectMergeError(
      m, {"'LeafB' is defined at two locations", "/proj/a.cpp", "/proj/b.cpp"});
}

// ── Rule 2, graph half: sightings must agree on the invoke structure ──

// Each TU selects a call in the same shared upper definition. Its
// rewritten shell is identical even when the selected hardware differs.
TreePipelineRun RunConsumerTus(const std::string& first,
                               const std::string& second) {
  constexpr char kHeader[] = R"cpp(
    void ConsumeA(tapa::istream<float>& in, int n);
    void ConsumeB(tapa::istream<float>& in, int n);
    void Shared(tapa::istream<float>& in, int a, int b) { tapa::task().CALL; }
  )cpp";
  const auto include = [](const std::string& invoke) {
    return "#define CALL " + invoke + "\n#include \"shared.h\"\n";
  };
  return RunTwoTus(
      include(first) + R"tapa(
          void ConsumeA(tapa::istream<float>& in, int n) {}
          void Top(tapa::istream<float>& x) { tapa::task().invoke(Shared, x, 1, 2); }
        )tapa",
      include(second) + "void ConsumeB(tapa::istream<float>& in, int n) {}\n",
      "Top", kHeader);
}

TEST(Merge, DivergentSharedUpperInvokeIsAnError) {
  constexpr auto direct = "invoke(ConsumeA, in, a)";
  const auto m = RunConsumerTus(direct, "invoke(ConsumeB, in, a)");
  ExpectMergeError(m, {"'Shared' builds a different task graph", "'ConsumeA'",
                       "'ConsumeB'", "/proj/a.cpp", "/proj/b.cpp"});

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
    const auto mismatch = RunConsumerTus(first, second);
    EXPECT_FALSE(mismatch.ok) << second;
    EXPECT_THAT(OneError(mismatch.builder),
                HasSubstr("'Shared' builds a different task graph"))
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
    const auto run = RunConsumerTus(direct, direct + extra);
    EXPECT_FALSE(run.ok) << extra;
    ASSERT_FALSE(run.diags.empty()) << extra;
    EXPECT_THAT(run.diags.front(), HasSubstr(diagnostic));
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
    return RunTwoTus(include(lhs), include(rhs), "Shared", kHeader);
  };
  for (const auto& mismatch :
       {run("stream<int,2>", "stream<int,4>"),
        run("streams<int,1>", "streams<int,2>"),
        run("streams<int,2,2>", "streams<int,2,4>", "q[1]")}) {
    ExpectMergeError(mismatch, {"'Shared' builds a different task graph"});
  }
  EXPECT_TRUE(run("stream<int>", "stream<int,1+1>").ok);
}

TEST(Merge, IdenticalSharedUpperInvokesMerge) {
  constexpr auto call = "invoke(ConsumeA, in, a)";
  // An empty name changes the C++ argument positions in the owning TU
  // while keeping exactly the same hardware bindings.
  for (const auto* first : {call, R"(invoke(ConsumeA, "", in, a))"}) {
    const auto m = RunConsumerTus(first, call);
    ASSERT_TRUE(m.ok);
    EXPECT_TRUE(m.builder.errors().empty());
    EXPECT_EQ(m.GraphTasks().size(), 3u) << "Top, Shared, ConsumeA";
    const auto& uses = m.Instances("Shared", "ConsumeA");
    EXPECT_EQ(BoundArg(uses.at(0), "n"), "a");
  }
  const auto converted = RunConsumerTus("invoke(ConsumeA, in, -1)",
                                        "invoke(ConsumeA, in, 0xffffffffu)");
  EXPECT_TRUE(converted.ok);
}

// ── Rule 3: template specializations merge by mangled key ──────────────

TEST(Merge, SharedSpecializationsAgreeOnTheSubstitutedInterface) {
  // The Itanium name retains T::Port, even when the files disagree on
  // what that member means. The caller sees only a declaration.
  const std::string decl =
      "template <class T> void Worker(typename T::Port& data);";
  const auto call = [&](const std::string& direction) {
    return RunTwoTus(
        "struct Types { using Port = tapa::istream<int>; };" + decl +
            "void Top(Types::Port& q) { tapa::task().invoke(Worker<Types>, q); "
            "}",
        "using Word = int; struct Types { using Port = tapa::" + direction +
            "<Word>; };" + decl +
            "template <> void Worker<Types>(Types::Port& data) {}");
  };
  EXPECT_TRUE(call("istream").ok);
  const auto reversed = call("ostream");
  ASSERT_FALSE(reversed.ok);
  EXPECT_THAT(reversed.diags,
              ::testing::Contains(HasSubstr("different signature")));

  // The declaration binds a constant. The definition cannot interpret
  // that binding as a stream after reporting the signature conflict.
  const std::string by_value =
      "template <class T> void Worker(typename T::Port data);";
  const auto literal = RunTwoTus(
      "struct Types { using Port = int; };" + by_value +
          "void Top() { tapa::task().invoke(Worker<Types>, 42); }",
      "struct Types { using Port = tapa::istream<int>&; };" + by_value +
          "template <> void Worker<Types>(Types::Port data) {}");
  ASSERT_FALSE(literal.ok);
  EXPECT_THAT(literal.diags,
              ::testing::Contains(HasSubstr("different signature")));

  // An instantiation without an invoke can expose a different layout
  // even when the canonical parameter names match.
  const auto wide = RunTwoTus(
      R"cpp(
        struct Packet {
          int x;
        };
#include "shared.h"
        void Top(tapa::mmap<Packet> q) { tapa::task().invoke(Leaf<Packet>, q); }
      )cpp",
      R"cpp(
        struct Packet {
          long long x;
        };
#include "shared.h"
        template void Leaf<Packet>(tapa::mmap<Packet> data);
      )cpp",
      "Top", "template <class T> void Leaf(tapa::mmap<T> data) {}");
  ASSERT_FALSE(wide.ok);
  EXPECT_THAT(wide.diags, ::testing::Contains(HasSubstr("has width 64 bits")));
}

// Each invoking TU has only a declaration of the specialization. The
// wrapper it emits must name the ports of the definition in the other TU.
TEST(Merge, SpecializationWrappersUseTheDefinitionsPortNames) {
  const std::string declarations = R"cpp(
    template <typename T>
    void Route(tapa::mmaps<T, 2>, tapa::ostream<T>&);
    template <typename T>
    void Read(tapa::mmap<T>, tapa::ostream<T>&);
  )cpp";
  const auto run =
      RunTwoTus(declarations + R"cpp(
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
      )cpp");
  ASSERT_TRUE(run.ok);
  const auto& upper = run.files.at("a.cpp");
  EXPECT_THAT(upper, HasSubstr("uint64_t src_0_offset, uint64_t src_1_offset"));
  EXPECT_THAT(upper, HasSubstr("ap_fifo port = dst._"));
  const auto& lower = run.files.at("b.cpp");
  EXPECT_THAT(lower, HasSubstr("Read<int>(mem, out);"));
  EXPECT_THAT(lower, HasSubstr("ap_fifo port = out._"));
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
  const auto run = RunTwoTus(decls + R"cpp(
                               void Feed(int n, tapa::ostream<int>& a,
                                         tapa::ostream<float>& b) {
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
  )cpp");
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  ASSERT_EQ(tasks.size(), 4u);
  for (const auto& [name, task] : tasks.items()) {
    if (name == "Top" || name == "Feed") continue;
    EXPECT_EQ(task.at("synth"), "aie");
    EXPECT_EQ(task.at("srcs"), nlohmann::json::array({"b.cpp"}));
    if (task.at("readable_name") == "kernels::Read<int>") {
      EXPECT_EQ(task.at("aie_entry"), "kernels::" + name);
      EXPECT_THAT(run.files.at("b.cpp"), HasSubstr("void " + name + "("));
      EXPECT_THAT(run.files.at("a.cpp"), Not(HasSubstr("void " + name + "(")));
    } else {
      EXPECT_EQ(task.at("readable_name"), "kernels::Read<float>");
      EXPECT_FALSE(task.contains("aie_entry"));
    }
  }
}

constexpr char kPassTemplate[] = R"cpp(
  template <typename T>
  void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {
    out.write(in.read());
  }
)cpp";

TEST(Merge, PrimaryAnnotationsFollowEachExpandedParameter) {
  const auto run =
      RunTwoTus(R"cpp(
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
                )cpp");
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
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
  const TreePipelineRun m =
      RunTwoTus(kPassTemplate + ForwardStreams("Pass<float>"),
                kPassTemplate + ForwardStreams("Pass<float>", "Unused"));
  ASSERT_TRUE(m.ok);

  const auto tasks = m.GraphTasks();
  ASSERT_EQ(tasks.size(), 2u);
  std::string spec_name;
  for (const auto& [name, task] : tasks.items()) {
    if (name != "Top") spec_name = name;
  }
  EXPECT_EQ(spec_name.rfind("tapa_mangled", 0), 0u);
  EXPECT_EQ(tasks.at(spec_name)["readable_name"], "Pass<float>");
  // The wrapper for the mangled entry point sits after the invoking top,
  // inside the specialization's own guard.
  EXPECT_THAT(m.files.at("a.cpp"), HasSubstr("void " + spec_name + "("));
}

// ── Rule 4: internal-linkage tasks are a hard error ────────────────────

TEST(Merge, AStaticHelperDoesNotAliasAnExternalTask) {
  const std::string task = "void Worker(int x) {}\n";
  const std::string helper = "static " + task;
  const std::string top = "void Top(int x) { tapa::task().invoke(Worker, x); }";
  const auto good = RunTwoTus(task + top, helper);
  ASSERT_TRUE(good.ok);
  EXPECT_THAT(good.files.at("b.cpp"), Not(HasSubstr("TAPA_TASK_DEF_Worker")));

  // Moving the caller into the helper's TU invokes the static function.
  const auto bad = RunTwoTus(task, helper + top);
  ExpectMergeError(bad, {"not an externally linked"});
}

TEST(Merge, InternalLinkageUpperTaskIsAnError) {
  const std::string source =
      "template <typename T>\n"
      "void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {}\n"
      "static void Hidden(tapa::istream<float>& in) {\n"
      "  tapa::ostream<float> out;\n"
      "  tapa::task().invoke(Pass<float>, in, out);\n"
      "}\n" +
      ForwardStreams("Pass<float>");
  const auto m = test_support::RunTreePipeline({{"/proj/a.cpp", source}});
  ExpectMergeError(m, {"'Hidden'", "external linkage"});

  const auto overload =
      RunTwoTus("void Top() {}",
                "struct C { void f() {} void f() const { tapa::task(); } };");
  ExpectMergeError(overload, {"'C::f'"});
}

TEST(Merge, InternalLinkageInvokedTaskIsAnError) {
  const std::string source =
      "namespace {\n"
      "void SLeaf(tapa::istream<float>& in, "
      "tapa::ostream<float>& out) {}\n"
      "}\n" +
      ForwardStreams("SLeaf");
  const auto m = test_support::RunTreePipeline({{"/proj/a.cpp", source}});
  ExpectMergeError(m, {"'SLeaf' invoked by 'Top'",
                       "not an externally linked free function"});
}

TEST(Merge, StaticMemberFunctionTaskIsAnError) {
  // isGlobal() holds for a static member function, which used to pass as a
  // task although tasks must be free functions.
  const std::string source =
      "struct Kernels {\n"
      "  static void Leaf(tapa::istream<float>& in,\n"
      "                   tapa::ostream<float>& out) {}\n"
      "};\n" +
      ForwardStreams("Kernels::Leaf");
  const auto m = test_support::RunTreePipeline({{"/proj/a.cpp", source}});
  ExpectMergeError(m, {"'Leaf' invoked by 'Top'", "a member function"});
}

// ── Rule 5: the top ────────────────────────────────────────────────────

TEST(Merge, TopNotFoundListsEveryTu) {
  const TreePipelineRun m =
      RunTwoTus(kCrossCaller, kCrossCallee, "DoesNotExist");
  ExpectMergeError(m, {"top-level task 'DoesNotExist' not found", "/proj/a.cpp",
                       "/proj/b.cpp"});
}

TEST(Merge, HeaderTopSightedBySeveralTusIsOneDefinition) {
  // HLS links both sources. The top and the wrapper emitted after it
  // each need a single definition even though both see the same header.
  const auto header =
      std::string(kPassTemplate) + "inline " + ForwardStreams("Pass<float>");
  const std::string tu = "#include \"shared.h\"\n";
  const auto m = RunTwoTus(tu, tu, "Top", header);
  ASSERT_TRUE(m.ok);
  EXPECT_EQ(m.GraphTasks().size(), 2u);
  constexpr char owner[] = "TAPA_TASK_OWNER_Top";
  EXPECT_THAT(m.files.at("a.cpp"), HasSubstr(owner));
  EXPECT_THAT(m.files.at("b.cpp"), Not(HasSubstr(owner)));
  const auto& shared = m.files.at("shared.h");
  EXPECT_NE(shared.find(owner), shared.rfind(owner));
  EXPECT_THAT(shared, Not(HasSubstr("inline void Top")));
}

TEST(Merge, DistinctTopDefinitionsAreAnError) {
  // Same plain name, different signatures: two definitions of the top.
  const TreePipelineRun m = RunTwoTus(
      "void Top(tapa::istream<float>& x, tapa::ostream<float>& y) {\n"
      "  tapa::task();\n"
      "}\n",
      "void Top(tapa::istream<float>& x) {\n"
      "  tapa::task();\n"
      "}\n");
  ExpectMergeError(m, {"'Top' has multiple definitions"});
}

TEST(Merge, TemplateTopIsAnError) {
  // A top found by its plain name is the template pattern, whose ports
  // have dependent types: building them aborted on a Clang assertion.
  const TreePipelineRun m =
      test_support::RunTreePipeline({{"/proj/template_top.cpp", R"cpp(
                                        template <typename T>
                                        void Leaf(tapa::istream<T>& in) {}
                                        template <typename T>
                                        void Top(tapa::istream<T>& x) {
                                          tapa::task().invoke(Leaf<T>, x);
                                        }
                                        template void Top<float>(tapa::istream<float>& x);
                                      )cpp"}});
  EXPECT_FALSE(m.ok);
  EXPECT_THAT(OneError(m.builder),
              HasSubstr("top-level task 'Top' (defined at "));
  EXPECT_THAT(OneError(m.builder), HasSubstr("is a template"));

  // The kernel goes by the top's own name, which a specialization lacks.
  const TreePipelineRun spec = test_support::RunTreePipeline(
      {{"/proj/spec_top.cpp", R"cpp(
          void Leaf(tapa::istream<float>& in) {}
          template <typename T>
          void Top(tapa::istream<T>& x);
          template <>
          void Top<float>(tapa::istream<float>& x) {
            tapa::task().invoke(Leaf, x);
          }
        )cpp"}});
  ExpectMergeError(spec, {"is a template"});
}

TEST(Merge, HlsTaskNameDoesNotBeginWithAnUnderscore) {
  // Vitis HLS names the module of `_Fill` `p_Fill`, so synthesis used to
  // fail looking for `_Fill.csynth.xml`.
  const TreePipelineRun m = test_support::RunTreePipeline(
      {{"/proj/underscore.cpp",
        "void _Fill(tapa::ostream<float>& out) {}\n"
        "void Top(tapa::ostream<float>& y) {\n"
        "  tapa::task().invoke(_Fill, y);\n"
        "}\n"}});
  ExpectMergeError(m, {"task '_Fill' (defined at "});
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

const TreePipelineRun& BuildSingle() {
  static const auto run =
      test_support::RunTreePipeline({{"/proj/single.cpp", kProgram}});
  EXPECT_TRUE(run.ok);
  return run;
}

TEST(Merge, SingleTuReachableSetAndLevels) {
  const auto& b = BuildSingle();

  // Top, Mid, Leaf, LeafIgn, TLeaf<float> — Unreached stays out and the
  // ignored upper's children stay out with it.
  EXPECT_EQ(b.GraphTasks().size(), 5u);
  EXPECT_NE(b.builder.FindTask("Top"), nullptr);
  EXPECT_NE(b.builder.FindTask("Mid"), nullptr);
  EXPECT_NE(b.builder.FindTask("Leaf"), nullptr);
  EXPECT_NE(b.builder.FindTask("LeafIgn"), nullptr);
  EXPECT_EQ(b.builder.FindTask("Unreached"), nullptr);
  EXPECT_EQ(b.Task("Top").level, TaskLevel::kUpper);
  EXPECT_EQ(b.Task("Mid").level, TaskLevel::kUpper);
  EXPECT_EQ(b.Task("Leaf").level, TaskLevel::kLower);
  // Ignored tasks are lower-level (their children are user-supplied RTL).
  EXPECT_EQ(b.Task("LeafIgn").level, TaskLevel::kLower);
  EXPECT_EQ(b.Task("LeafIgn").target, SynthTarget::Ignore);
  EXPECT_EQ(b.Task("Leaf").target, SynthTarget::HLS);
}

TEST(Merge, SingleTuSrcsNameTheTuUnderOneIncludeRoot) {
  // Every task compiles the same mirrored TU; one define selects its
  // definition.
  const auto tasks = BuildSingle().GraphTasks();
  ASSERT_FALSE(tasks.empty());
  for (const auto& [name, task] : tasks.items()) {
    EXPECT_EQ(task["srcs"], nlohmann::json::array({"single.cpp"})) << name;
    EXPECT_EQ(task["include_dirs"], nlohmann::json::array({""})) << name;
  }
}

TEST(Merge, SingleTuTemplateSpecialization) {
  const auto tasks = BuildSingle().GraphTasks();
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
// spelling and the compact wrapper name for Foo<int> are user task names.
TEST(Merge, GeneratedTasksKeepDistinctBindingsAndGuards) {
  const test_support::VirtualTu a{
      "/proj/a.cpp",
      R"cpp(
        [[tapa::target("aie")]] void X(tapa::async_mmap<int>& Y_src) {
          int data[4];
          Y_src.read_addr.write({0, 4});
          Y_src.read_data.read(data, 4);
        }
        void X_Y(tapa::async_mmap<float>&);
        void tapa_mover_X_Y_src_reads(int n) {}
        void tapa_mangled_h51fb9dbba34fee95(int y) {}
        void Foo(int) {}
        void Foo(long) {}
        template <class T>
        void Foo(T x) {}
        void Top(tapa::mmap<int> a, tapa::mmap<float> b) {
          tapa::task()
              .invoke(X, a)
              .invoke(X_Y, b)
              .invoke(tapa_mover_X_Y_src_reads, 1)
              .invoke(tapa_mangled_h51fb9dbba34fee95, VALUE)
              .invoke(Foo<int>, 3);
        }
      )cpp",
      {"-std=c++17", "-DVALUE=2"}};
  const test_support::VirtualTu b{
      "/proj/b.cpp",
      R"cpp(
        [[tapa::target("aie")]] void X_Y(tapa::async_mmap<float>& src) {
          float data[4];
          src.read_addr.write({0, 4});
          src.read_data.read(data, 4);
        }
      )cpp"};
  const auto run = test_support::RunTreePipeline({a, b}, "Top");
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  const auto& calls = tasks.at("Top").at("tasks");
  EXPECT_EQ(calls.size(), 5u);
  EXPECT_TRUE(
      calls.at("tapa_mangled_h51fb9dbba34fee95")[0]["args"].contains("y"));
  EXPECT_TRUE(
      calls.at("tapa_tapa_mangled_h51fb9dbba34fee95")[0]["args"].contains("x"));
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
    EXPECT_THAT(code, HasSubstr("#ifdef " + guard + "\n")) << guard;
  }

  // Another command for the same source must agree without adding
  // instances or changing which sources compile the movers.
  const auto repeated = test_support::RunTreePipeline({a, b, a}, "Top");
  ASSERT_TRUE(repeated.ok);
  EXPECT_EQ(repeated.json, run.json);
  EXPECT_EQ(repeated.files, run.files);
  auto other = a;
  other.own_args.back() = "-DVALUE=3";
  ExpectMergeError(test_support::RunTreePipeline({a, b, other}, "Top"),
                   {"'Top' builds a different task graph"});
}

// ── The mirrored tree of a multi-TU composition ────────────────────────

// The composition under test: a shared header declaring every task and
// defining a template task, TU A owning the top and the helper TU B calls,
// TU B owning one leaf. Mirrors the shape of the multi-file functional test.
constexpr char kDeclarations[] = R"tapa(
  void LeafA(tapa::istream<float>& in, tapa::ostream<float>& out);
  void LeafB(tapa::istream<float>& in, tapa::ostream<float>& out);
  void Top(tapa::istream<float>& in, tapa::ostream<float>& out);
  float Half(float v);)tapa";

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

const TreePipelineRun& RunComposition() {
  static const auto run =
      RunTwoTus(kTuA, kTuB, "Top", std::string(kDeclarations) + kPassTemplate);
  return run;
}

TEST(TreeMerge, TwoTusMergeIntoOneGuardedTree) {
  const auto& run = RunComposition();
  ASSERT_TRUE(run.ok);

  // The merge itself: one task per definition, no diagnostics.
  ASSERT_TRUE(run.builder.errors().empty());
  const auto tasks = run.GraphTasks();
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
  EXPECT_THAT(header, HasSubstr("#ifdef TAPA_TASK_DEF_"));
  EXPECT_THAT(header, HasSubstr("void Top(tapa::istream<float>& in"));
  EXPECT_THAT(header, HasSubstr("float Half(float v);"));
}

TEST(TreeMerge, TaskSrcsNameEveryTuIdentically) {
  const auto& run = RunComposition();
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  ASSERT_FALSE(tasks.empty());
  for (const auto& [name, task] : tasks.items()) {
    EXPECT_EQ(task["srcs"], nlohmann::json::array({"a.cpp", "b.cpp"}))
        << "task " << name;
    EXPECT_EQ(task["include_dirs"], nlohmann::json::array({""}))
        << "task " << name;
    const std::string define = task["defines"].at(0);
    EXPECT_THAT(define, HasSubstr("TAPA_TASK_DEF_")) << name;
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
  const TreePipelineRun run =
      RunTwoTus("#define DEPTH 2\n" + top,
                "#define DEPTH 3\n#include \"shared.h\"\n", "Top", header);
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << "the divergence must fail the rewrite";
  EXPECT_THAT(run.diags.front(), HasSubstr("rewritten differently"));
  EXPECT_TRUE(run.files.empty()) << "a failed rewrite writes no tree";
}

}  // namespace
}  // namespace tapa::cc
