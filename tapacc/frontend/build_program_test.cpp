// The typed program model one TU yields: task set, levels, ports, streams,
// and instances, asserted on the builder after the full pipeline ran.

#include <string>
#include <vector>

#include "gtest/gtest.h"

#include "nlohmann/json.hpp"

#include "classify.h"
#include "codegen/diag_capture.h"
#include "codegen/test_util.h"
#include "codegen/tree_pipeline.h"
#include "codegen/tree_writer.h"
#include "program.h"
#include "program_builder.h"
#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

using test_support::BoundArg;
using test_support::VectorAdd;

TEST(BuildProgram, InvalidGraphPathFailsBeforeWritingFiles) {
  const auto root = testing::TempDir() + "/build_program_path";
  const auto run = test_support::RunTreePipeline(
      {{"/proj/invalid-\xff.cpp", "void Top() {}"}}, "Top", root);
  EXPECT_FALSE(run.ok);
  EXPECT_TRUE(run.json.empty());
  ASSERT_EQ(run.builder.errors().size(), 1u);
  EXPECT_NE(run.builder.errors().front().find("invalid UTF-8"),
            std::string::npos);
  EXPECT_TRUE(test_support::ReadTree(root).empty());
}

TEST(BuildProgram, TopAndTaskSet) {
  const auto& b = VectorAdd();
  EXPECT_EQ(b.GraphTasks().size(), 4u);
  EXPECT_NE(b.builder.FindTask("VecAdd"), nullptr);
  EXPECT_EQ(b.Task("VecAdd").level, TaskLevel::kUpper);
  EXPECT_EQ(b.Task("Add").level, TaskLevel::kLower);
  EXPECT_EQ(b.Task("Mmap2Stream").level, TaskLevel::kLower);
  EXPECT_EQ(b.builder.FindTask("Nope"), nullptr);
  EXPECT_EQ(b.builder.FindTask("UnusedTask"), nullptr);
}

TEST(BuildProgram, RewriteRequiresTheIndexedDefinitionAndCalls) {
  const auto check = [](const std::string& before, const std::string& after,
                        const std::string& error, bool repeated = false) {
    ProgramBuilder builder("probe", FlowTarget::kXilinxHls,
                           {testing::TempDir(), {"input.cc"}});
    CollectingDiagConsumer diags;
    bool index = true;
    const auto run = [&](auto& factory) {
      const auto compile = [&](const std::string& code) {
        clang::tooling::runToolOnCodeWithArgs(
            factory.create(), std::string(kTapaStubDecls) + "\n" + code + "\n",
            {"-std=c++17"}, "input.cc");
      };
      if (repeated) compile(before);
      compile(index ? before : after);
      index = false;
      return diags.errors.empty();
    };
    EXPECT_FALSE(
        builder.Run({}, /*single=*/false, /*vendor_scan=*/false, &diags, run));
    const auto& errors = diags.errors.empty() ? builder.errors() : diags.errors;
    ASSERT_EQ(errors.size(), 1u) << before << after;
    EXPECT_NE(errors.front().find(error), std::string::npos) << errors.front();
  };
  for (const auto* after : {"void probe();", "void probe(int n) {}"})
    check("void probe() {}", after, "task 'probe' lost its definition at ");
  const std::string stream = "void probe(tapa::istream<Word>& in) {}";
  check("struct Word { int value; };" + stream, "struct Word;" + stream,
        "stream parameter 'in' of task 'probe' has width 0 bits");
  const std::string dependent = R"cpp(
    template <class T>
    void Worker(typename T::Port& q) {}
    void Source(tapa::ostream<int>& q) {}
    void probe() {
      tapa::stream<int> q;
      tapa::task().invoke(Source, q).invoke(Worker<Types>, q);
    }
  )cpp";
  check("struct Types { using Port = tapa::istream<int>; };" + dependent,
        "struct Types { using Port = tapa::ostream<int>; };" + dependent,
        "different signature");
  const std::string prefix = "void A() {} void B() {} void probe() {";
  for (const auto* indexed : {"", "tapa::task();", "tapa::task().invoke(B);"})
    check(prefix + indexed + "}", prefix + "tapa::task().invoke(A);}",
          "task 'probe' changed its invokes between compiler passes");
  const auto invoke = prefix + "tapa::task().invoke(A);}";
  const auto ignored = "[[tapa::target(\"ignore\")]] " + invoke;
  check(invoke, ignored,
        "[[tapa::target]] of 'A' changed between compiler passes");
  check(ignored, invoke, "task annotation disappeared between compiler passes");
  // A second command still has to agree after the owner built the graph.
  check(invoke, prefix + "tapa::task().invoke(B);}",
        "task 'probe' changed its invokes between compiler passes", true);
  const std::string call =
      "void Worker(int n) {} void probe() { tapa::task().invoke";
  // An empty name keeps the same bindings but changes the owner's arity.
  for (const auto* after :
       {"<0, 2>(Worker, 1);}", "(Worker, 2);}", R"((Worker, "", 1);})"})
    check(call + "(Worker, 1);}", call + after,
          "task 'probe' changed its invokes between compiler passes");
}

// Stop at the merge. A boundary case reaches the last representable
// position without allocating billions of channel names or instances.
void CheckMerge(const std::string& code, FlowTarget flow,
                const std::string& error = {}) {
  const auto parsed = ParseProbe(code);
  ProgramBuilder builder("probe", flow, {testing::TempDir(), {"input.cc"}});
  builder.ProcessTu(parsed.ast->getASTContext(), SourcePass::kIndex, {});
  EXPECT_EQ(builder.MergeAndDiscover(), error.empty()) << code;
  if (!error.empty()) {
    ASSERT_EQ(builder.errors().size(), 1u);
    EXPECT_NE(builder.errors().front().find(error), std::string::npos)
        << builder.errors().front();
  }
}

TEST(BuildProgram, EveryInvokeInTheChainIsUnconditional) {
  const std::string code = R"cpp(
    using Chain = tapa::task;
    void A() {}
    void B() {}
    [[tapa::target("ignore")]] void Model(bool flag) {
      flag ? Chain().invoke(A) : Chain().invoke(B);
    }
    void probe(bool flag) {
      Chain t;
  )cpp";
  const auto flow = FlowTarget::kXilinxHls;
  for (const auto* body :
       {"flag ? t.invoke(A) : t.invoke(B);",
        "(flag ? t.invoke(A) : t).invoke(B);",
        "(flag && (t.invoke(A), true), t.invoke(B));",
        "([&]{ if (flag) return; t.invoke(A); }(), t.invoke(B));",
        "([&]{ while (flag) t.invoke(A); }(), t.invoke(B));",
        "([&]{ auto f = [&]{ t.invoke(A); }; f(); f(); }(), t.invoke(B));"})
    CheckMerge(code + body + "}", flow, "invokes a child conditionally");
  // The comma evaluates both calls. A choice of receiver still executes
  // the call, and the ignored software model may branch freely.
  CheckMerge(code + "(t.invoke(A), (flag ? t : t).invoke(Model, flag));}",
             flow);
}

TEST(BuildProgram, OnlyExecutedInvokesBuildHardware) {
  const std::string code = R"cpp(
    namespace std {
    class type_info;
    }
    struct Poly {
      virtual void f();
    };
    extern Poly p;
    void A() {}
    void B() {}
    template <class F>
    void Twice(F f) {
      f();
      f();
    }
    void probe(int n) {
      tapa::task t;
  )cpp";
  for (const auto* operand :
       {"sizeof(t.invoke(A))", "noexcept(t.invoke(A))",
        "__alignof__(t.invoke(A))", "typeid(t.invoke(A))",
        "__builtin_constant_p((t.invoke(A), 0))",
        "__builtin_choose_expr(false, t.invoke(A), t)",
        "_Generic(0, int: t, default: t.invoke(A))", "[&]{ t.invoke(A); }",
        "Twice([&]{ t.invoke(A); })", "[&]{ [&]{ t.invoke(A); }; }()",
        "[&]{ auto f = [&]{ t.invoke(A); }; (void)noexcept(f()); }()",
        "[&]{ if constexpr (false) t.invoke(A); }()",
        "(void)(n, [&]{ t.invoke(A); })"}) {
    CheckMerge(code + "(" + operand + ", t.invoke(B));}",
               FlowTarget::kXilinxHls, "has an invoke that never executes");
  }

  CheckMerge(code + "return; t.invoke(A);}", FlowTarget::kXilinxHls,
             "has an invoke that never executes");

  const auto run = test_support::RunTreePipeline(
      {{"/proj/probe.cpp",
        code + "(sizeof(int[(t.invoke(A), n)]), typeid((t.invoke(A), p)),"
               "[&x = t.invoke(A)] {}, ([&]{ t.invoke(A); })(),"
               "({ [&]{ t.invoke(A); }; })(), t.invoke(B));}"}},
      "probe");
  ASSERT_TRUE(run.ok);
  EXPECT_EQ(run.Instances("probe", "A").size(), 5u);
  EXPECT_EQ(run.Instances("probe", "B").size(), 1u);
}

TEST(BuildProgram, LambdaCallsConsumeStreamLanesInExecutionOrder) {
  const auto run = test_support::RunTreePipeline(
      {{"/proj/probe.cpp", R"cpp(
          [[noreturn]] void stop();
#define assert(e) ((e) ? void(0) : stop())
          void P(tapa::istream<int>& in) {}
          void R(tapa::istream<int>& in) {}
          void Done() {}
          void probe(tapa::istreams<int, 2>& q, bool ready) {
            assert(ready);
            tapa::task t;
            (
                [&] {
                  auto p = [&] { t.invoke(P, q); };
                  (void) noexcept((p(), stop()));
                  t.invoke(R, q);
                  auto copy = p;
                  if constexpr (true) copy();
                }(),
                t.invoke(Done));
          }
        )cpp"}},
      "probe");
  ASSERT_TRUE(run.ok);
  EXPECT_EQ(BoundArg(run.Instances("probe", "R").at(0), "in"), "q[0]");
  EXPECT_EQ(BoundArg(run.Instances("probe", "P").at(0), "in"), "q[1]");
}

TEST(BuildProgram, KernelArgumentIdsFitBeforeArrayExpansion) {
  const auto check = [](FlowTarget flow, const std::string& extra, bool fits) {
    CheckMerge(
        "void Read([[tapa::frame(4)]] tapa::istream<int>& in) {}"
        "void probe(tapa::hmap<int, 2147483647, 1> h, "
        "tapa::mmaps<int, 2147483646> m, "
        "tapa::istreams<int, 2>& pair, tapa::istream<int>& in" +
            extra + ") { tapa::task().invoke(Read, in); }",
        flow, fits ? "" : "kernel arguments");
  };
  check(FlowTarget::kXilinxHls, "", true);
  check(FlowTarget::kXilinxHls, ", int n", false);
  check(FlowTarget::kXilinxVitis, "", false);  // The ring appends three IDs.
  check(FlowTarget::kXilinxSlash, ", tapa::mmaps<int, 0> empty", true);
  check(FlowTarget::kXilinxSlash, ", tapa::istreams<int, 0>& empty", true);
}

TEST(BuildProgram, InvokePositionsFitBeforeReplication) {
  const std::string body = R"cpp(
    void Worker() {}
    void Other() {}
    void Mid() {
      tapa::task()
          .invoke<0, 2147483647>(Worker)
          .invoke<0, -1>(Other)
          .invoke<0, 0>(Other)
          .invoke<0, 2147483647>(Other)
          .invoke(Worker)
#line 74 "last.cpp"
          .invoke<0, kLast>(Other);
    }
    void probe() { tapa::task().invoke(Mid); }
  )cpp";
  CheckMerge("constexpr int kLast = 1;" + body, FlowTarget::kXilinxHls);
  CheckMerge("constexpr int kLast = 2;" + body, FlowTarget::kXilinxHls,
             "task 'Mid' needs 4294967297 child instances after invoking "
             "'Other' at last.cpp:74:");
}

TEST(BuildProgram, OnlyIssuedCallsPropagateTaskRequirements) {
  constexpr char kCode[] = R"cpp(
    void Read(tapa::istream<int>& input) {
      (void)input.read();
    }
    void Frame([[tapa::frame(4)]] tapa::istream<int>& input) {}
    void Dormant(tapa::istream<int>& input) { tapa::task().invoke(Read, input); }
    void Top(tapa::istream<int>& input) {
      tapa::task()
          .invoke<0, 0>(Top, input)
          .invoke<0, -1>(Frame, input)
          .invoke<0, 0>(Dormant, input)
          .invoke(Read, input);
    }
  )cpp";
  // An unissued parent on the opposite fabric also names Read. Neither
  // it nor the dormant frame port or self-call affects the hardware.
  constexpr auto pl = SynthTarget::HLS;
  constexpr auto aie = SynthTarget::Aie;
  for (bool on_aie : {false, true}) {
    const auto run = test_support::RunTreePipeline(
        {{"/proj/issued.cpp", kCode}}, "Top", {}, {"-std=c++17"}, {},
        {{"Top", on_aie ? aie : pl}, {"Dormant", on_aie ? pl : aie}},
        FlowTarget::kXilinxVitis);
    ASSERT_TRUE(run.ok);
    const auto tasks = run.GraphTasks();
    const auto& top = tasks.at("Top");
    EXPECT_EQ(top.at("synth"), on_aie ? "aie" : "hls");
    EXPECT_EQ(tasks.at("Read").at("synth"), top.at("synth"));
    EXPECT_EQ(tasks.at("Dormant").at("synth"), on_aie ? "hls" : "aie");
    EXPECT_FALSE(top.at("ports").at(0).contains("ring"));
    EXPECT_EQ(top.at("tasks").size(), 1u);
    EXPECT_EQ(top.at("tasks").at("Read").at(0).at("position"), 0u);
  }
  // A real cycle in a retained definition still violates the graph schema.
  CheckMerge(R"cpp(
               void Dormant() { tapa::task().invoke(Dormant); }
               void probe() { tapa::task().invoke<0, 0>(Dormant); }
             )cpp",
             FlowTarget::kXilinxVitis,
             "task invocation cycle reaches 'Dormant()'");
}

TEST(BuildProgram, TopPorts) {
  const auto& b = VectorAdd();
  const std::vector<Port>& ports = b.Task("VecAdd").ports;
  ASSERT_EQ(ports.size(), 4u);
  EXPECT_EQ(ports[0].name, "a");
  EXPECT_STREQ(TapaKindCat(ports[0].kind), "mmap");
  EXPECT_EQ(ports[0].GraphType(), "const float*");
  EXPECT_EQ(ports[2].name, "c");
  EXPECT_EQ(ports[2].GraphType(), "float*");
  EXPECT_EQ(ports[3].name, "n");
  EXPECT_STREQ(TapaKindCat(ports[3].kind), "scalar");
}

TEST(BuildProgram, UpperStreamsAndInstances) {
  const auto& b = VectorAdd();
  const auto& top = b.Upper("VecAdd");

  ASSERT_EQ(top.streams.size(), 3u);
  EXPECT_EQ(top.streams.at("a_q").depth, 8u);

  EXPECT_EQ(b.Instances("VecAdd", "Mmap2Stream").size(), 2u);
  EXPECT_EQ(b.Instances("VecAdd", "Add").size(), 1u);
  EXPECT_EQ(b.Instances("VecAdd", "Stream2Mmap").size(), 1u);

  const Instance add = b.Instances("VecAdd", "Add")[0];
  EXPECT_EQ(BoundArg(add, "a"), "a_q");
  EXPECT_EQ(BoundArg(add, "b"), "b_q");
  EXPECT_EQ(BoundArg(add, "c"), "c_q");
  EXPECT_EQ(BoundArg(add, "n"), "n");

  // a_q: produced by the first Mmap2Stream, consumed by Add.
  const StreamDecl& a_q = top.streams.at("a_q");
  ASSERT_TRUE(a_q.produced_by.has_value());
  ASSERT_TRUE(a_q.consumed_by.has_value());
  EXPECT_EQ(a_q.produced_by->task->name, "Mmap2Stream");
  EXPECT_EQ(a_q.consumed_by->task->name, "Add");
}

TEST(BuildProgram, LeafPortsPopulated) {
  const auto& b = VectorAdd();
  const std::vector<Port>& add_ports = b.Task("Add").ports;
  ASSERT_EQ(add_ports.size(), 4u);
  EXPECT_STREQ(TapaKindCat(add_ports[0].kind), "istream");
  EXPECT_STREQ(TapaKindCat(add_ports[2].kind), "ostream");
  EXPECT_STREQ(TapaKindCat(add_ports[3].kind), "scalar");
}

}  // namespace
}  // namespace tapa::cc
