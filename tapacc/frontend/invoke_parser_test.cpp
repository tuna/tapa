#include "invoke_parser.h"

#include <cstdint>
#include <optional>
#include <set>
#include <string>
#include <utility>

#include "gtest/gtest.h"

#include "nlohmann/json.hpp"

#include "codegen/tree_pipeline.h"
#include "program.h"
#include "program_builder.h"

namespace tapa::cc {
namespace {

constexpr char kProgram[] = R"cpp(
  void Producer(tapa::ostream<float>& out) {}
  void Consumer(tapa::istream<float>& in) {}
  void Adder(tapa::istream<float>& a, tapa::istream<float>& b,
             tapa::ostream<float>& c, unsigned long long n) {}
  void Top() {
    tapa::stream<float, 8> q1;
    tapa::stream<float, 8> q2;
    tapa::stream<float, 16> qc;
    tapa::task()
        .invoke(Producer, q1)
        .invoke(Producer, q2)
        .invoke(Adder, q1, q2, qc, 100)
        .invoke(Consumer, qc);
  }
)cpp";

struct Parsed {
  test_support::TreePipelineRun run;

  const TaskModel& Task(llvm::StringRef name) const {
    const TaskModel* model = run.builder.FindTask(name.str());
    EXPECT_NE(model, nullptr);
    return *model;
  }
};

// Full pipeline over one TU: index, merge, rewrite (which fills ports,
// instances, and streams, with is_top true exactly for the requested top).
Parsed ParseCode(llvm::StringRef code, llvm::StringRef top) {
  auto run = test_support::RunTreePipeline(
      {test_support::VirtualTu{"/proj/invoke.cpp", code.str()}}, top.str(),
      testing::TempDir() + "/invoke_parser", {"-std=c++17"});
  EXPECT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  return Parsed{std::move(run)};
}

test_support::TreePipelineRun RunTop(const std::string& name,
                                     const std::string& code) {
  return test_support::RunTreePipeline({{"/proj/" + name + ".cpp", code}},
                                       "Top", testing::TempDir() + "/" + name,
                                       {"-std=c++17"});
}

Parsed ParseTop() { return ParseCode(kProgram, "Top"); }

TEST(InvokeParser, StreamsWithDepth) {
  auto p = ParseTop();
  const TaskModel& top = p.Task("Top");
  ASSERT_EQ(top.streams.size(), 3u);
  EXPECT_EQ(top.streams.at("q1").depth, 8u);
  EXPECT_EQ(top.streams.at("q2").depth, 8u);
  EXPECT_EQ(top.streams.at("qc").depth, 16u);
}

constexpr char kTopStreamProgram[] = R"cpp(
  void Adder(tapa::istream<float>& a, tapa::istream<float>& b,
             tapa::ostream<float>& c) {}
  void Top(tapa::istream<float>& a, tapa::istream<float>& b,
           tapa::ostream<float>& c) {
    tapa::task().invoke(Adder, a, b, c);
  }
)cpp";

TEST(InvokeParser, TopLevelStreamPortsBecomeExternalFifos) {
  auto p = ParseCode(kTopStreamProgram, "Top");
  const TaskModel& top = p.Task("Top");
  ASSERT_EQ(top.streams.size(), 3u);

  const StreamDecl& a = top.streams.at("a");
  EXPECT_FALSE(a.depth.has_value());  // external FIFO: no depth
  EXPECT_FALSE(a.produced_by.has_value());
  ASSERT_TRUE(a.consumed_by.has_value());
  EXPECT_EQ(a.consumed_by->task->name, "Adder");
  EXPECT_EQ(a.consumed_by->index, 0u);

  const StreamDecl& b = top.streams.at("b");
  ASSERT_TRUE(b.consumed_by.has_value());
  EXPECT_EQ(b.consumed_by->task->name, "Adder");

  const StreamDecl& c = top.streams.at("c");
  EXPECT_FALSE(c.depth.has_value());
  EXPECT_FALSE(c.consumed_by.has_value());
  ASSERT_TRUE(c.produced_by.has_value());
  EXPECT_EQ(c.produced_by->task->name, "Adder");
  EXPECT_EQ(c.produced_by->index, 0u);
}

TEST(InvokeParser, NonTopStreamPortsDoNotBecomeFifos) {
  // The same task below the kernel passes each stream through by name.
  auto p =
      ParseCode(std::string(kTopStreamProgram) + R"cpp(
                  void Kernel(tapa::istream<float>& a, tapa::istream<float>& b,
                              tapa::ostream<float>& c) {
                    tapa::task().invoke(Top, a, b, c);
                  }
                )cpp",
                "Kernel");
  EXPECT_TRUE(p.Task("Top").streams.empty());
}

TEST(InvokeParser, ProducerConsumerEndpoints) {
  auto p = ParseTop();
  const TaskModel& top = p.Task("Top");

  const StreamDecl& q1 = top.streams.at("q1");
  ASSERT_TRUE(q1.produced_by.has_value());
  ASSERT_TRUE(q1.consumed_by.has_value());
  EXPECT_EQ(q1.produced_by->task->name, "Producer");
  EXPECT_EQ(q1.produced_by->index, 0u);
  EXPECT_EQ(q1.consumed_by->task->name, "Adder");
  EXPECT_EQ(q1.consumed_by->index, 0u);

  const StreamDecl& q2 = top.streams.at("q2");
  EXPECT_EQ(q2.produced_by->task->name, "Producer");
  EXPECT_EQ(q2.produced_by->index, 1u);  // second Producer instance

  const StreamDecl& qc = top.streams.at("qc");
  EXPECT_EQ(qc.produced_by->task->name, "Adder");
  EXPECT_EQ(qc.consumed_by->task->name, "Consumer");
}

TEST(InvokeParser, ReplicatedExplicitNameIsUniquePerLane) {
  constexpr char kCode[] = R"cpp(
    constexpr char label[] = "other";
    void Worker(int value) {}
    void Top() {
      constexpr auto& alias = label;
      tapa::task()
          .invoke<-1, 3>(Worker, "worker", 42)
          .invoke<-1, 1>(Worker, "solo", 42)
          .invoke<-1, 1>(Worker, 42)
          .invoke<-1, 1>(Worker, "", 42)
          .invoke<-1, 1>(Worker, alias, 42)
          .invoke<-1, 1>(Worker, "part\0tail", 42)
          .invoke<-1, 1>(Worker, "\0tail", 42);
    }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& instances = p.Task("Top").instances.at("Worker");
  ASSERT_EQ(instances.size(), 9u);
  EXPECT_EQ(instances[0].name, "worker_0");
  EXPECT_EQ(instances[1].name, "worker_1");
  EXPECT_EQ(instances[2].name, "worker_2");
  EXPECT_EQ(instances[3].name, "solo_0");
  EXPECT_FALSE(instances[4].name);
  EXPECT_FALSE(instances[5].name);
  EXPECT_EQ(instances[6].name, "other_0");
  EXPECT_EQ(instances[7].name, "part_0");
  EXPECT_EQ(instances[8].name, "_0");
}

TEST(InvokeParser, OnlyEmittedInstanceNamesNeedUtf8) {
  const auto invalid = RunTop("bad_name", R"cpp(
    void Worker() {}
    void Top() { tapa::task().invoke(Worker, "\xff"); }
  )cpp");
  EXPECT_FALSE(invalid.ok);
  ASSERT_EQ(invalid.diags.size(), 1u);
  EXPECT_NE(invalid.diags.front().find("instance name must be valid UTF-8"),
            std::string::npos);

  const auto parsed = ParseCode(R"cpp(
                                  void Worker() {}
                                  void Top() {
                                    constexpr char opaque[] = "\xff";
                                    tapa::task()
                                        .invoke<0, 0>(Worker, "\xff")
                                        .invoke(Worker, opaque)
                                        .invoke(Worker, "\xce\xbb\0\xff");
                                  }
                                )cpp",
                                "Top");
  const auto& instances = parsed.Task("Top").instances.at("Worker");
  ASSERT_EQ(instances.size(), 2u);
  EXPECT_FALSE(instances[0].name);
  EXPECT_EQ(instances[1].name, "\xce\xbb");
}

TEST(InvokeParser, NonpositiveReplicationCountCreatesNoInstances) {
  constexpr char kCode[] = R"cpp(
    void Worker(int value) {}
    void Top() { tapa::task().invoke<-1, -1>(Worker, 1).invoke<-1, 0>(Worker, 2); }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  EXPECT_TRUE(p.Task("Top").instances.empty());
  EXPECT_NE(p.run.builder.FindTask("Worker"), nullptr);
  EXPECT_TRUE(p.run.warnings.empty());
}

// A host program running an upper task's body finds each invoke by where
// it sits in the chain, so positions follow the source across task names
// and count every lane of a vectorized invoke.
TEST(InvokeParser, PositionsFollowTheInvokeChain) {
  constexpr char kCode[] = R"cpp(
    void Worker(int value) {}
    void Other() {}
    void Top() { tapa::task().invoke(Other).invoke<0, 2>(Worker, 1).invoke(Other); }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& others = p.Task("Top").instances.at("Other");
  const auto& workers = p.Task("Top").instances.at("Worker");
  ASSERT_EQ(others.size(), 2u);
  ASSERT_EQ(workers.size(), 2u);
  EXPECT_EQ(others[0].position, 0u);
  EXPECT_EQ(workers[0].position, 1u);
  EXPECT_EQ(workers[1].position, 2u);
  EXPECT_EQ(others[1].position, 3u);
}

TEST(InvokeParser, NameOnlyInvokeNamesOneInstance) {
  // The name-only overload specializes as [Func, name_size] with an empty
  // Args pack; reading template arguments positionally would misread the
  // name's length as a vector length and spawn one instance per character.
  constexpr char kCode[] = R"cpp(
    void Worker() {}
    void Top() { tapa::task().invoke(Worker, "worker"); }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& instances = p.Task("Top").instances.at("Worker");
  ASSERT_EQ(instances.size(), 1u);
  EXPECT_EQ(instances[0].name, "worker");
}

TEST(InvokeParser, ParenthesesDoNotChangeInvokeBindings) {
  constexpr char kCode[] = R"cpp(
    void Source(tapa::ostream<int>& out, int n) {}
    void Sink(tapa::istream<int>& in, tapa::mmap<int> mem, int n) {}
    void Top(tapa::mmap<int> mem, int n) {
      tapa::streams<int, 1> q;
      tapa::task()
          .invoke((Source), ("source"), (q[0]), (n))
          .invoke((Sink), (q[0]), (mem), (n));
    }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const TaskModel& top = p.Task("Top");
  const Instance& source = top.instances.at("Source").at(0);
  EXPECT_EQ(source.name, "source");
  EXPECT_EQ(source.args.at("out").arg, "q[0]");
  EXPECT_EQ(source.args.at("n").arg, "n");
  const Instance& sink = top.instances.at("Sink").at(0);
  EXPECT_EQ(sink.args.at("in").arg, "q[0]");
  EXPECT_EQ(sink.args.at("mem").arg, "mem");
  EXPECT_EQ(sink.args.at("n").arg, "n");
}

TEST(InvokeParser, ModeWithNameKeepsBoth) {
  constexpr char kCode[] = R"cpp(
    void Worker(int value) {}
    void Top() { tapa::task().invoke<-1>(Worker, "worker", 42); }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& instances = p.Task("Top").instances.at("Worker");
  ASSERT_EQ(instances.size(), 1u);
  EXPECT_EQ(instances[0].name, "worker");
}

// Hardware runs a detached PL leaf whose body can return once per invocation
// of its parent, so analyze warns at its invoke. A body that loops forever,
// itself or through a call that never returns, does not warn; a break or a
// return out of the loop does. The leaf may be defined in another
// translation unit than its invoke.
TEST(InvokeParser, DetachedLeafThatCanReturnWarns) {
  constexpr char kTop[] = R"cpp(
    void Finite(int n);
    void Forever(int n) {
      for (;;) {
      }
    }
    void Spin(int n) {
      while (true) {
      }
    }
    template <typename T>
    void Loop(T n) {
      for (;;) {
      }
    }
    void Delegate(int n) { Loop(n); }
    // MutualB appears to return while MutualA is being analyzed. As a
    // task in its own right, it reaches the endless loop in MutualA.
    void MutualB(int n);
    void MutualA(int n) {
      MutualB(n);
      for (;;) {
      }
    }
    void MutualB(int n) { MutualA(n); }
    [[noreturn]] void Stop();
    void Fail(int n) { Stop(); }
    void Leave(int n) {
      for (;;) {
        if (n == 0) break;
      }
    }
    void Quit(int n) {
      for (;;) {
        if (n == 0) return;
      }
    }
    void Group(int n) { tapa::task().invoke(Finite, n); }
    void Top(int n) {
      tapa::task()
          .invoke<-1>(Finite, n)
          .invoke(Finite, n)
          .invoke<-1>(Forever, n)
          .invoke<-1>(Spin, n)
          .invoke<-1>(Delegate, n)
          .invoke<-1>(MutualA, n)
          .invoke<-1>(MutualB, n)
          .invoke<-1>(Fail, n)
          .invoke<-1>(Leave, n)
          .invoke<-1>(Quit, n)
          .invoke<-1>(Group, n);
    }
  )cpp";
  constexpr char kFinite[] = R"cpp(
    void Finite(int n) {
      for (int i = 0; i < n; ++i) {
      }
    }
  )cpp";
  const test_support::TreePipelineRun run = test_support::RunTreePipeline(
      {test_support::VirtualTu{"/proj/top.cpp", kTop},
       test_support::VirtualTu{"/proj/finite.cpp", kFinite}},
      "Top", testing::TempDir() + "/detach", {"-std=c++17"});
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  std::string warnings;
  for (const std::string& warning : run.warnings) warnings += warning + "\n";
  ASSERT_EQ(run.warnings.size(), 3u) << warnings;
  EXPECT_NE(run.warnings[0].find("detached task 'Finite' can return: in "
                                 "hardware it runs once per invocation of "
                                 "'Top'"),
            std::string::npos)
      << warnings;
  EXPECT_NE(run.warnings[1].find("detached task 'Leave' can return"),
            std::string::npos)
      << warnings;
  EXPECT_NE(run.warnings[2].find("detached task 'Quit' can return"),
            std::string::npos)
      << warnings;
}

TEST(InvokeParser, ConstantUsesChildPortWidth) {
  constexpr char kCode[] = R"cpp(
    void Worker(short value) {}
    void Top() { tapa::task().invoke(Worker, -1); }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& arg = p.Task("Top").instances.at("Worker")[0].args.at("value");
  EXPECT_EQ(arg.width, 16u);
  EXPECT_EQ(arg.value, std::optional<uint64_t>(0xffff));
}

TEST(InvokeParser, ConstantTakesTheLanguageConversionToThePort) {
  // The recorded bits exercise conversions to the child port's type.
  // `invoke` binds `Args&&...`, so nothing in the AST narrows these -- the
  // frontend asks clang to.
  constexpr char kCode[] = R"cpp(
    void Narrow(unsigned char value) {}
    void Signed(signed char value) {}
    void Flag(bool value) {}
    void Wide(long long value) {}
    void UnsignedWide(unsigned long long value) {}
    void Half(_Float16 value) {}
    void BFloat(__bf16 value) {}
    void Float(float value) {}
    void Double(double value) {}
    constexpr unsigned kHigh = 0xffffffffU;
    const int kNegative = -1;
    void Top() {
      constexpr int kRounded = 16777217;
      tapa::task()
          .invoke(Narrow, 300)
          .invoke(Signed, 200)
          .invoke(Flag, 2)
          .invoke(Wide, -1)
          .invoke(UnsignedWide, 0xffffffffffffffffULL)
          .invoke(Half, -1)
          .invoke<0, 2>(BFloat, tapa::seq{})
          .invoke(Float, 16777217)
          .invoke(Float, -1)
          .invoke(Double, -1)
          .invoke(Double, 0xffffffffU)
          .invoke(Float, kRounded)
          .invoke(Double, kHigh)
          .invoke(Float, kNegative);
    }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const auto& insts = p.Task("Top").instances;
  auto value_of = [&](const char* task, unsigned index = 0) {
    return insts.at(task)[index].args.at("value").value;
  };

  // 300 -> 8 bits keeps the low byte; 200 -> signed char is 0xc8 either way.
  EXPECT_EQ(value_of("Narrow"), std::optional<uint64_t>(300 & 0xff));
  EXPECT_EQ(value_of("Signed"), std::optional<uint64_t>(0xc8));
  // A boolean conversion, not a truncation: 2 is `true`, not its low bit.
  EXPECT_EQ(value_of("Flag"), std::optional<uint64_t>(1));
  // No truncation at 64 bits: the full two's-complement pattern survives.
  EXPECT_EQ(value_of("Wide"), std::optional<uint64_t>(0xffffffffffffffffULL));
  // The upper half of an unsigned 64-bit port must survive extraction too.
  EXPECT_EQ(value_of("UnsignedWide"),
            std::optional<uint64_t>(0xffffffffffffffffULL));
  // Both 16-bit formats convert numerically, including replica indices.
  EXPECT_EQ(value_of("Half"), 0xbc00u);
  EXPECT_EQ(value_of("BFloat", 1), 0x3f80u);
  // Float rounds 2^24 + 1 to 2^24 rather than keeping the integer's bits.
  EXPECT_EQ(value_of("Float"), std::optional<uint64_t>(0x4b800000));
  // Signed negative sources must stay negative in each floating format.
  EXPECT_EQ(value_of("Float", 1), std::optional<uint64_t>(0xbf800000));
  EXPECT_EQ(value_of("Double"), std::optional<uint64_t>(0xbff0000000000000ULL));
  // The unsigned source's high bit must stay positive, unlike a signed -1.
  EXPECT_EQ(value_of("Double", 1),
            std::optional<uint64_t>(0x41efffffffe00000ULL));
  // Named compile-time constants use the same conversion as literal sources.
  EXPECT_EQ(value_of("Float", 2), std::optional<uint64_t>(0x4b800000));
  EXPECT_EQ(value_of("Double", 2),
            std::optional<uint64_t>(0x41efffffffe00000ULL));
  EXPECT_EQ(value_of("Float", 3), std::optional<uint64_t>(0xbf800000));
}

TEST(InvokeParser, ConstantWrapsToAnArbitraryPrecisionPortWidth) {
  // tapa::u<W> and tapa::i<W> wrap to W bits. Their object is wider than W,
  // so the 64-bit pattern of -1 used to reach the graph whole, as a
  // constant that does not fit its own width; a port wider than the graph's
  // 64-bit constant form cannot take one at all.
  constexpr char kCode[] = R"cpp(
    namespace tapa {
    template <int W>
    struct u {
      u(long long);
      unsigned short v[(W + 15) / 16];
    };
    template <int W>
    struct i {
      i(long long);
      unsigned short v[(W + 15) / 16];
    };
    }  // namespace tapa
    void Signed(tapa::i<12> value) {}
    void Unsigned(tapa::u<16> value) {}
    void Wide(tapa::u<128> value) {}
    void Top() {
      tapa::task().invoke(Signed, -1).invoke(Unsigned, 70000).invoke(Wide, 1);
    }
  )cpp";
  const auto run = RunTop("wrap", kCode);
  ASSERT_EQ(run.diags.size(), 1u) << run.json;
  EXPECT_NE(run.diags.front().find("128-bit task port 'value' does not fit"),
            std::string::npos)
      << run.diags.front();
  const TaskModel* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  const Arg& wrapped = top->instances.at("Signed").at(0).args.at("value");
  EXPECT_EQ(wrapped.value, std::optional<uint64_t>(0xfff));
  // Sized to the child port, which is the declared 12 bits wide.
  EXPECT_EQ(wrapped.width, 12u);
  EXPECT_EQ(top->instances.at("Unsigned").at(0).args.at("value").value,
            std::optional<uint64_t>(70000 & 0xffff));
}

TEST(InvokeParser, IntegerBindingsUseTheFixedPointFormat) {
  auto p = ParseCode(R"cpp(
                       namespace tapa {
                       template <int W, int I, int Q = 5, int O = 3, int N = 0>
                       struct fixed {
                         unsigned short v;
                       };
                       template <int W, int I, int Q = 5, int O = 3, int N = 0>
                       struct ufixed {
                         unsigned short v;
                       };
                       }  // namespace tapa
                       using Fraction = tapa::fixed<13, 5>;
                       // Round ties to even and saturate.
                       using Rounded = tapa::ufixed<7, 9, 4, 0>;
                       void Leaf(Fraction neg, Fraction lane, Rounded low,
                                 Rounded high, Rounded huge) {}
                       void Top() { tapa::task().invoke<0, 2>(Leaf, -3, tapa::seq{}, 2, 6, ~0ULL); }
                     )cpp",
                     "Top");
  const auto& instances = p.Task("Top").instances.at("Leaf");
  ASSERT_EQ(instances.size(), 2u);
  const auto& args = instances[1].args;
  EXPECT_EQ(args.at("neg").width, 13u);
  EXPECT_EQ(args.at("neg").value, 0x1d00u);
  EXPECT_EQ(args.at("lane").value, 0x100u);
  EXPECT_EQ(args.at("low").value, 0u);
  EXPECT_EQ(args.at("high").value, 2u);
  EXPECT_EQ(args.at("huge").value, 127u);
}

TEST(InvokeParser, InstancesAndArgs) {
  auto p = ParseTop();
  const TaskModel& top = p.Task("Top");

  ASSERT_EQ(top.instances.at("Producer").size(), 2u);
  EXPECT_EQ(top.instances.at("Producer")[0].args.at("out").arg, "q1");
  EXPECT_EQ(top.instances.at("Producer")[1].args.at("out").arg, "q2");

  ASSERT_EQ(top.instances.at("Adder").size(), 1u);
  const Instance& adder = top.instances.at("Adder")[0];
  EXPECT_EQ(adder.step, 0);  // join
  EXPECT_EQ(adder.args.at("a").arg, "q1");
  EXPECT_EQ(adder.args.at("b").arg, "q2");
  EXPECT_EQ(adder.args.at("c").arg, "qc");
  // An integer constant leaves the frontend as a width and a value, not as
  // Verilog text.
  EXPECT_TRUE(adder.args.at("n").arg.empty());
  EXPECT_EQ(adder.args.at("n").value, std::optional<uint64_t>(100));
  EXPECT_EQ(adder.args.at("n").width, 64u);
  EXPECT_EQ(adder.args.at("n").cat, TapaKind::kNotTapa);

  ASSERT_EQ(top.instances.at("Consumer").size(), 1u);
  EXPECT_EQ(top.instances.at("Consumer")[0].args.at("in").arg, "qc");
}

// Parse `code` expecting upper-task diagnostics; returns the error count
// the pipeline collected (the harness fails a run on any error diagnostic,
// so the count is what distinguishes rejected from accepted).
unsigned CountUpperTaskErrors(llvm::StringRef code, llvm::StringRef top) {
  const test_support::TreePipelineRun run = test_support::RunTreePipeline(
      {test_support::VirtualTu{"/proj/invoke_err.cpp", code.str()}}, top.str(),
      testing::TempDir() + "/invoke_parser_err", {"-std=c++17"});
  return static_cast<unsigned>(run.diags.size());
}

TEST(InvokeParser, RuntimeScalarBindingsRequireBitPreservingTypes) {
  constexpr char kForward[] = R"cpp(
    using Scalar = float;
    enum class Mode : unsigned { First };
    void Float(const Scalar value) {}
    void Integer(unsigned value) {}
    void Enum(Mode value) {}
    void Top(const float value, int integer, Mode mode) {
      tapa::task().invoke(Float, value).invoke(Integer, integer).invoke(Enum, mode);
    }
  )cpp";
  auto p = ParseCode(kForward, "Top");
  const auto& insts = p.Task("Top").instances;
  EXPECT_EQ(insts.at("Float")[0].args.at("value").arg, "value");
  EXPECT_EQ(insts.at("Integer")[0].args.at("value").arg, "integer");
  EXPECT_EQ(insts.at("Enum")[0].args.at("value").arg, "mode");

  constexpr char kConvert[] = R"cpp(
    enum class Mode : unsigned { First };
    void Float(float value) {}
    void Double(double value) {}
    void Integer(int value) {}
    void Flag(bool value) {}
    void Wide(long long value) {}
    void Narrow(unsigned short value) {}
    void UnsignedWide(unsigned long long value) {}
    void Enum(Mode value) {}
    void Top(int integer, const int readonly, float fp, double dp,
             unsigned unsigned_value) {
      const int runtime = integer;
      tapa::task()
          .invoke(Float, integer)
          .invoke(Float, readonly)
          .invoke(Float, runtime)
          .invoke(Integer, fp)
          .invoke(Double, fp)
          .invoke(Float, dp)
          .invoke(Flag, integer)
          .invoke(Wide, integer)
          .invoke(Narrow, unsigned_value)
          .invoke(UnsignedWide, unsigned_value)
          .invoke(Enum, unsigned_value);
    }
  )cpp";
  auto run = RunTop("scalar_conversion", kConvert);
  EXPECT_FALSE(run.ok);
  // The local copy `runtime` is reported first: hardware would drop it.
  ASSERT_EQ(run.diags.size(), 12u);
  EXPECT_NE(run.diags.front().find("computes outside its invokes"),
            std::string::npos)
      << run.diags.front();
  for (size_t i = 1; i < run.diags.size(); ++i) {
    EXPECT_NE(run.diags[i].find("unsupported runtime scalar conversion"),
              std::string::npos)
        << run.diags[i];
  }
}

TEST(InvokeParser, ArbitraryPrecisionIntsForwardAtTheirDeclaredWidth) {
  // tapa::u<W> and tapa::i<W> are W-bit integers, so raw forwarding needs
  // only an equal width, as between builtin integers; a real design
  // (tests/regression/serpens-32ch) hands `int` to `tapa::u<32>` and
  // `short` to `tapa::u<16>`.
  constexpr char kCode[] = R"cpp(
    namespace tapa {
    template <int W>
    struct u {
      u(long long);
      unsigned long long v;
    };
    template <int W>
    struct i {
      i(long long);
      long long v;
    };
    }  // namespace tapa
    void Narrow(const tapa::u<16> value) {}
    void Word(tapa::u<32> value) {}
    void Signed(tapa::i<32> value) {}
    void Back(int value) {}
    void Top(short half, int word, tapa::u<32> raw, tapa::i<31> odd) {
      tapa::task()
          .invoke(Narrow, half)
          .invoke(Word, word)
          .invoke(Signed, raw)
          .invoke(Back, raw)
          .invoke(Word, half)
          .invoke(Signed, odd);
    }
  )cpp";
  const auto run = RunTop("arbitrary_int", kCode);
  // Only the two width changes are rejected.
  ASSERT_EQ(run.diags.size(), 2u) << run.diags.front();
  for (const auto& diag : run.diags) {
    EXPECT_NE(diag.find("unsupported runtime scalar conversion"),
              std::string::npos)
        << diag;
  }
  const TaskModel* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  EXPECT_EQ(top->instances.at("Narrow").at(0).args.at("value").arg, "half");
  EXPECT_EQ(top->instances.at("Word").at(0).args.at("value").arg, "word");
  EXPECT_EQ(top->instances.at("Signed").at(0).args.at("value").arg, "raw");
  EXPECT_EQ(top->instances.at("Back").at(0).args.at("value").arg, "raw");
}

TEST(InvokeParser, FloatingConstantsCannotBecomeRuntimeBindings) {
  constexpr char kCode[] = R"cpp(
    using Scalar = float;
    constexpr Scalar kGlobal = 1.5f;
    const double kDouble = 2.5;
    void Float(float value) {}
    void Double(double value) {}
    void Top(const Scalar runtime, const double wide) {
      constexpr Scalar kLocal = 3.5f;
      tapa::task()
          .invoke(Float, kGlobal)
          .invoke(Double, kDouble)
          .invoke(Float, kLocal)
          .invoke(Float, runtime)
          .invoke(Double, wide);
    }
  )cpp";
  const auto run = RunTop("floating_constant", kCode);
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 3u);
  for (const auto& diag : run.diags) {
    EXPECT_NE(diag.find("floating-point constants are unsupported"),
              std::string::npos)
        << diag;
  }
  // Read-only parent formals still have real RTL ports and remain forwardable.
  const TaskModel* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  EXPECT_EQ(top->instances.at("Float").at(2).args.at("value").arg, "runtime");
  EXPECT_EQ(top->instances.at("Double").at(1).args.at("value").arg, "wide");
}

TEST(InvokeParser, RuntimeScalarsMustReferToParentParameters) {
  constexpr char kCode[] = R"cpp(
    namespace cfg {
    int value = 7;
    }
    void Worker(int value) {}
    void Top(const int value) {
      const int runtime = value;
      tapa::task()
          .invoke(Worker, cfg::value)
          .invoke(Worker, runtime)
          .invoke(Worker, value);
    }
  )cpp";
  const auto run = RunTop("scalar_origin", kCode);
  EXPECT_FALSE(run.ok);
  // The local copy `runtime` is reported first: hardware would drop it.
  ASSERT_EQ(run.diags.size(), 3u);
  EXPECT_NE(run.diags.front().find("computes outside its invokes"),
            std::string::npos)
      << run.diags.front();
  for (size_t i = 1; i < run.diags.size(); ++i) {
    EXPECT_NE(run.diags[i].find("must name a parent task parameter"),
              std::string::npos)
        << run.diags[i];
  }
  const TaskModel* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  EXPECT_EQ(top->instances.at("Worker").at(2).args.at("value").arg, "value");
}

TEST(InvokeParser, NestedScopeStreamDeclIsAnErrorNotSilence) {
  // A stream declared inside a scope block is invisible to
  // CollectStreamDecls' direct-children walk; without the diagnostic it
  // would silently drop from the task graph.
  constexpr char kCode[] = R"cpp(
    void Producer(tapa::ostream<float>& out) {}
    void Consumer(tapa::istream<float>& in) {}
    void Top() {
      tapa::stream<float, 8> ok;
      if (true) {
        tapa::stream<float, 8> hidden;
      }
      tapa::task().invoke(Producer, ok).invoke(Consumer, ok);
    }
  )cpp";
  EXPECT_GE(CountUpperTaskErrors(kCode, "Top"), 1u);
}

TEST(InvokeParser, AnUpperTaskHoldsOnlyChannelsConstantsAndInvokes) {
  // Hardware keeps only these, so anything else would silently vanish from
  // the RTL; each computing statement is its own error.
  constexpr char kCode[] = R"cpp(
#define assert(condition) ((void)(condition))
    void Producer(tapa::ostream<int>& out, int n) {}
    void Consumer(tapa::istream<int>& in, int n) {}
    int Twice(int n) { return 2 * n; }
    void Top(int n) {
      using Word = int;
      static_assert(sizeof(Word) == 4, "");
      assert(n > 0);
      constexpr int kDepth = 8;
      const int kCopies = kDepth / 2;
      tapa::stream<Word, kDepth> q;
      ;
      int m = n + kCopies;
      for (int i = 0; i < n; ++i) m += i;
      Twice(m);
      tapa::task().invoke(Producer, q, n).invoke(Consumer, q, n);
      return;
    }
  )cpp";
  const auto run = RunTop("upper_body", kCode);
  ASSERT_EQ(run.diags.size(), 3u);
  for (const std::string& diag : run.diags) {
    EXPECT_NE(diag.find("upper task 'Top' computes outside its invokes"),
              std::string::npos)
        << diag;
  }
}

TEST(InvokeParser, EveryInvokeSitsInTheFirstTaskStatement) {
  // The graph holds only the invokes of the first tapa::task() statement
  // written directly in a body; HLS runs any other invoke as a plain call.
  // Each such invoke is its own error, and one in a leaf is one too. An
  // ignored task's body is its software model and may invoke freely.
  constexpr char kCode[] = R"cpp(
    void Leaf(tapa::mmap<int> m) {}
    [[tapa::target("ignore")]] void Model(tapa::mmap<int> m) {
      tapa::task().invoke(Leaf, m);
    }
    void Nested(tapa::mmap<int> m) {
      {
        tapa::task().invoke(Leaf, m);
      }
    }
    void Looped(tapa::mmap<int> m) {
      for (int i = 0; i < 2; ++i) tapa::task().invoke(Leaf, m);
    }
    void Named(tapa::mmap<int> m, tapa::mmap<int> n) {
      tapa::task t;
      t.invoke(Leaf, m);
      t.invoke(Leaf, n);
    }
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, tapa::mmap<int> c,
             tapa::mmap<int> d, tapa::mmap<int> e, tapa::mmap<int> f) {
      tapa::task().invoke(Model, a).invoke(Nested, b).invoke(Looped, c).invoke(
          Named, d, e);
      tapa::task().invoke(Leaf, f);
    }
  )cpp";
  const auto run = RunTop("stray_invoke", kCode);
  // Each message names the task whose body holds the stray invoke.
  std::multiset<std::string> strays;
  for (const std::string& diag : run.diags) {
    constexpr llvm::StringLiteral kPrefix = "task '";
    if (diag.find("outside the first tapa::task() statement") ==
            std::string::npos ||
        diag.rfind(kPrefix.str(), 0) != 0) {
      continue;
    }
    strays.insert(diag.substr(
        kPrefix.size(), diag.find('\'', kPrefix.size()) - kPrefix.size()));
  }
  EXPECT_EQ(run.diags.size(), strays.size());
  EXPECT_EQ(strays,
            (std::multiset<std::string>{"Looped", "Named", "Nested", "Top"}));
}

TEST(InvokeParser, FatalErrorStopsChannelAndInstanceExpansion) {
  constexpr char kCode[] = R"cpp(
    void Worker(tapa::istreams<int, 8>& inputs) {}
    void Top(tapa::istream<int>& input) {
      tapa::task().invoke<0, 8>(Worker, input);
    }
  )cpp";
  const auto run = test_support::RunTreePipeline(
      {{"/proj/limit.cpp", kCode}}, "Top", testing::TempDir() + "/limit",
      {"-std=c++17", "-ferror-limit=1"});
  ASSERT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 2u);
  EXPECT_NE(run.diags.front().find("consumed more than once"),
            std::string::npos);
  EXPECT_NE(run.diags.back().find("too many errors"), std::string::npos);
  // Inspect the partial graph: suppressing diagnostics alone would leave
  // the entire invalid expansion in memory.
  const auto& rows = run.builder.FindTask("Top")->instances.at("Worker");
  ASSERT_EQ(rows.size(), 1u);
  EXPECT_LT(rows.front().args.size(), 8u);
}

TEST(InvokeParser, AnEmptyArrayCanOnlySupplyZeroChannels) {
  constexpr char kCode[] = R"cpp(
    void Read(tapa::istream<int>& in) {}
    void Store(tapa::mmap<int> out) {}
    void Top(tapa::istreams<int, 0>& q, tapa::mmaps<int, 0> mem) {
      tapa::task()
          .invoke<0, 0>(Read, q)
          .invoke<0, 0>(Store, mem)
          .invoke(Read, q)
          .invoke(Store, mem);
    }
  )cpp";
  const auto run = RunTop("empty_arrays", kCode);
  ASSERT_EQ(run.diags.size(), 2u);
  EXPECT_NE(run.diags[0].find("empty channel array 'q'"), std::string::npos)
      << run.diags[0];
  EXPECT_NE(run.diags[1].find("empty channel array 'mem'"), std::string::npos)
      << run.diags[1];
}

TEST(InvokeParser, AChannelArrayIndexIsAConstantInsideTheArray) {
  // Hardware binds one fixed channel. A runtime index used to fold to
  // channel 0 and an index past the end to name no channel at all.
  constexpr char kCode[] = R"cpp(
    void Src(tapa::ostream<int>& out) {}
    void Snk(tapa::istream<int>& in) {}
    void Top(int k) {
      constexpr int kOne = 1;
      tapa::streams<int, 2> q;
      tapa::task()
          .invoke(Src, q[0])
          .invoke(Src, q[kOne])
          .invoke(Snk, q[k])
          .invoke(Snk, q[2])
          .invoke(Snk, q[0])
          .invoke(Snk, q[1]);
    }
  )cpp";
  const auto run = RunTop("stream_index", kCode);
  ASSERT_EQ(run.diags.size(), 2u) << run.diags.front();
  for (const std::string& diag : run.diags) {
    EXPECT_NE(diag.find("needs an integer constant index inside the array"),
              std::string::npos)
        << diag;
  }
  const TaskModel* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  EXPECT_EQ(top->instances.at("Src").at(1).args.at("out").arg, "q[1]");
}

TEST(InvokeParser, OnlyAChannelSubscriptSelectsALane) {
  constexpr char kCode[] = R"cpp(
    enum class Mode : int { A = 1, B = 2 };
    constexpr int operator|(Mode a, Mode b) { return int(a) | int(b); }
    struct Table {
      constexpr int operator[](int i) const { return 6 - i; }
    };
    tapa::stream<int> operator+(tapa::streams<int, 2>& q, int i) {
      return q[1 - i];
    }
    void Count(int n) {}
    void Snk(tapa::istream<int>& in) {}
    void Top() {
      constexpr Table table{};
      tapa::streams<int, 2> q;
      tapa::task()
          .invoke(Count, Mode::A | Mode::B)
          .invoke(Count, table[1])
          .invoke(Snk, q + 0);
    }
  )cpp";
  const auto run = RunTop("operators", kCode);
  ASSERT_EQ(run.diags.size(), 1u);
  EXPECT_NE(run.diags[0].find("cannot bind"), std::string::npos)
      << run.diags[0];
  const auto* top = run.builder.FindTask("Top");
  ASSERT_NE(top, nullptr);
  const auto& calls = top->instances.at("Count");
  EXPECT_EQ(calls.at(0).args.at("n").value, 3u);
  EXPECT_EQ(calls.at(1).args.at("n").value, 5u);
}

TEST(InvokeParser, AnInvokeNamesItsTaskFunction) {
  // Through a function pointer the callee used to be skipped, so the task
  // silently dropped out of the graph.
  constexpr char kCode[] = R"cpp(
    void Leaf(tapa::mmap<int> m) {}
    constexpr auto kLeaf = &Leaf;
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, tapa::mmap<int> c) {
      tapa::task().invoke(kLeaf, a).invoke(&Leaf, b).invoke(Leaf, c);
    }
  )cpp";
  const auto run = RunTop("callee", kCode);
  ASSERT_EQ(run.diags.size(), 2u) << run.diags.front();
  for (const std::string& diag : run.diags) {
    EXPECT_NE(diag.find("must name its task function directly"),
              std::string::npos)
        << diag;
  }
}

TEST(InvokeParser, AStreamAliasRetainsItsEndpointAndArrayPosition) {
  const auto parsed = ParseCode(R"cpp(
                                  void Send(tapa::ostream<int>& out) {}
                                  void Read(tapa::istream<int>& in) {}
                                  void Top(tapa::istreams<int, 3>& inputs) {
                                    auto& same = inputs;
                                    auto&& last = same[2];
                                    tapa::streams<int, 1> q;
                                    auto local = q[0];
                                    tapa::task()
                                        .invoke(Read, same)
                                        .invoke(Read, inputs)
                                        .invoke(Read, last)
                                        .invoke(Send, q[0])
                                        .invoke(Read, local);
                                  }
                                )cpp",
                                "Top");
  const auto& top = parsed.Task("Top");
  const auto& reads = top.instances.at("Read");
  ASSERT_EQ(reads.size(), 4u);
  for (int i = 0; i < 3; ++i)
    EXPECT_EQ(reads[i].args.at("in").arg, "inputs[" + std::to_string(i) + "]");
  EXPECT_EQ(reads[3].args.at("in").arg, "q[0]");
  EXPECT_EQ(top.streams.size(), 4u);
}

TEST(InvokeParser, SameSpellingDoesNotIdentifyAStream) {
  // The global has no hardware endpoint. A copy of the array handle shares
  // the channels but starts with its own cursor, so both reads select q[0].
  constexpr char kCode[] = R"cpp(
    extern tapa::istreams<int, 2>& q;
    void Read(tapa::istream<int>& in) {}
    void Top(tapa::istreams<int, 2>& q) {
      auto copy = q;
      tapa::task().invoke(Read, ::q[1]).invoke(Read, q).invoke(Read, copy);
    }
  )cpp";
  const auto run = RunTop("stream_identity", kCode);
  ASSERT_EQ(run.diags.size(), 2u);
  EXPECT_NE(run.diags[0].find("a port of the parent task"), std::string::npos)
      << run.diags[0];
  EXPECT_NE(run.diags[1].find("'q[0]' consumed more than once"),
            std::string::npos)
      << run.diags[1];
}

TEST(InvokeParser, AStreamPortGoesToOneTask) {
  // A non-top task's stream port is wired through by name, not as a FIFO,
  // so only the top's were checked: a middle task could pass one stream to
  // two readers.
  constexpr char kCode[] = R"cpp(
    void Src(tapa::ostream<int>& out) {}
    void Snk(tapa::istream<int>& in) {}
    void Mid(tapa::istream<int>& in, tapa::ostream<int>& out) {
      tapa::task().invoke(Snk, in).invoke(Snk, in).invoke(Src, out).invoke(Src,
                                                                           out);
    }
    void Top() {
      tapa::stream<int> a;
      tapa::stream<int> b;
      tapa::task().invoke(Src, a).invoke(Mid, a, b).invoke(Snk, b);
    }
  )cpp";
  const auto run = RunTop("passed_port", kCode);
  ASSERT_EQ(run.diags.size(), 2u) << run.diags.front();
  EXPECT_NE(run.diags[0].find("stream port 'in' is passed to more than one"),
            std::string::npos)
      << run.diags[0];
  EXPECT_NE(run.diags[1].find("stream port 'out' is passed to more than one"),
            std::string::npos)
      << run.diags[1];
}

TEST(InvokeParser, AnInvokeBindsEveryParameter) {
  // A defaulted parameter left unbound used to pass as a port with no
  // argument; `invoke` reaches the task through a function reference, which
  // applies no default. A wide string is forwarded as a port argument
  // through Args&&, not accepted by the const char (&)[N] name overload.
  constexpr char kCode[] = R"cpp(
    void Leaf(tapa::mmap<int> m, int n = 4);
    void Leaf(tapa::mmap<int> m, int n) {}
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, int n) {
      tapa::task()
          .invoke(Leaf, a)
          .invoke(Leaf, L"wide", b, n)
          .invoke(Leaf, "named", b, n);
    }
  )cpp";
  const auto run = RunTop("arity", kCode);
  ASSERT_EQ(run.diags.size(), 2u) << run.json;
  EXPECT_NE(run.diags.front().find(
                "invoke binds 1 port arguments to task 'Leaf', which has 2"),
            std::string::npos)
      << run.diags.front();
  EXPECT_NE(run.diags.back().find(
                "invoke binds 3 port arguments to task 'Leaf', which has 2"),
            std::string::npos)
      << run.diags.back();
}

TEST(InvokeParser, MemoryArgumentsNameParentParameters) {
  // A local copy of the parent's mmap used to bind by its own name, which
  // names no port of the parent.
  constexpr char kCode[] = R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Top(tapa::mmap<int> m, tapa::mmap<int> other, tapa::istreams<int, 1>& q) {
      tapa::mmap<int> copy = m;
      tapa::task().invoke(Fill, copy).invoke(Fill, other).invoke(Fill, q[0]);
    }
  )cpp";
  const auto run = RunTop("memory_origin", kCode);
  ASSERT_EQ(run.diags.size(), 2u) << run.json;
  EXPECT_NE(run.diags.back().find("memory argument 'q[0]' for task port 'm' "
                                  "must name a parent task parameter"),
            std::string::npos)
      << run.diags.back();
  EXPECT_NE(run.diags.front().find("memory argument 'copy' for task port 'm' "
                                   "must name a parent task parameter"),
            std::string::npos)
      << run.diags.front();
}

TEST(InvokeParser, AStreamHoldsAtLeastOneElement) {
  // A FIFO of depth 0 never takes a token (software simulation blocks its
  // writer forever), and used to pass on to the hardware as is.
  constexpr char kCode[] = R"cpp(
    void Src(tapa::ostream<int>& out) {}
    void Snk(tapa::istream<int>& in) {}
    void Top() {
      tapa::stream<int, 0> q;
      tapa::streams<int, 2, 0> qs;
      tapa::streams<int, -1> invalid;
      tapa::stream<int, 1> ok;
      tapa::task()
          .invoke(Src, q)
          .invoke(Snk, q)
          .invoke<0, 2>(Src, qs)
          .invoke<0, 2>(Snk, qs)
          .invoke(Src, ok)
          .invoke(Snk, ok);
    }
  )cpp";
  const auto run = RunTop("depth", kCode);
  ASSERT_EQ(run.diags.size(), 3u) << run.json;
  EXPECT_NE(run.diags[0].find("stream 'q' has depth 0"), std::string::npos)
      << run.diags[0];
  EXPECT_NE(run.diags[1].find("stream 'qs' has depth 0"), std::string::npos)
      << run.diags[1];
  EXPECT_NE(run.diags[2].find("stream 'invalid' has channel count -1"),
            std::string::npos)
      << run.diags[2];
}

TEST(InvokeParser, AnMmapsRegionIsNotBoundByIndex) {
  // `mmaps::operator[]` returns a reference, so an indexed region fell to
  // the generic message, which says an mmap channel is what it wants.
  constexpr char kCode[] = R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Top(tapa::mmaps<int, 2> ms) {
      tapa::task().invoke(Fill, ms[0]).invoke(Fill, ms);
    }
  )cpp";
  const auto run = RunTop("mmaps_index", kCode);
  ASSERT_FALSE(run.diags.empty()) << run.json;
  EXPECT_NE(run.diags.front().find(
                "a region of tapa::mmaps cannot be bound by index"),
            std::string::npos)
      << run.diags.front();
}

TEST(InvokeParser, AnUpperTaskHandsItsMmapsAndHmapToAnother) {
  // Each port of the child binds the parent's port in the same place, even
  // after the parent handed a region to a task of its own: the child hands
  // its regions out afresh from the first.
  constexpr char kCode[] = R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Mid(tapa::mmaps<int, 2> ms, tapa::hmap<int, 2, 1024> hm) {
      tapa::task().invoke<0, 2>(Fill, ms).invoke(Fill, hm);
    }
    void Top(tapa::mmaps<int, 2> a, tapa::hmap<int, 2, 1024> h) {
      tapa::task().invoke(Fill, a).invoke(Mid, a, h);
    }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const Instance& mid = p.Task("Top").instances.at("Mid").at(0);
  ASSERT_EQ(mid.args.size(), 3u);
  const auto ports = nlohmann::json::parse(p.run.json)["tasks"]["Mid"]["ports"];
  ASSERT_EQ(ports.size(), 3u);
  EXPECT_EQ(ports[0]["name"], "ms[0]");
  EXPECT_EQ(ports[1]["name"], "ms[1]");
  EXPECT_EQ(ports[1]["cat"], "mmap");
  EXPECT_FALSE(ports[1].contains("chan_count"));
  EXPECT_EQ(ports[2]["chan_count"], 2u);
  EXPECT_EQ(ports[2]["chan_size"], 1024u);
  for (const auto& [port, arg] :
       {std::pair{"ms[0]", "a[0]"}, {"ms[1]", "a[1]"}, {"hm", "h"}}) {
    EXPECT_EQ(mid.args.at(port).arg, arg) << port;
    EXPECT_EQ(mid.args.at(port).cat, TapaKind::kMmap) << port;
  }
  EXPECT_EQ(p.Task("Top").instances.at("Fill").at(0).args.at("m").arg, "a[0]");
}

TEST(InvokeParser, AnUpperTaskTakesAWholeMemoryOfItsOwnType) {
  constexpr char kCode[] = R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Mid(tapa::mmaps<int, 2> ms) { tapa::task().invoke<0, 2>(Fill, ms); }
    void Map(tapa::hmap<int, 2, 1024> hm) { tapa::task().invoke(Fill, hm); }
    void Top(tapa::mmaps<int, 3> a, tapa::hmap<int, 2, 2048> h,
             tapa::mmaps<int, 2> b) {
      tapa::mmaps<int, 2> copy = b;
      tapa::task().invoke(Mid, a).invoke(Map, h).invoke(Mid, copy).invoke(Mid, b);
    }
  )cpp";
  const auto run = RunTop("whole_memory", kCode);
  ASSERT_EQ(run.diags.size(), 3u) << run.json;
  for (const auto& [diag, expected] :
       {std::pair{run.diags[0],
                  "'a' for task port 'ms' must name a parent "
                  "task parameter of type 'tapa::mmaps<int, 2>'"},
        {run.diags[1],
         "'h' for task port 'hm' must name a parent task "
         "parameter of type 'tapa::hmap<int, 2, 1024>'"},
        {run.diags[2], "'copy' for task port 'ms'"}}) {
    EXPECT_NE(diag.find(expected), std::string::npos) << diag;
  }
}

TEST(InvokeParser, AnUpperTaskIsNotInstantiatedFromATemplate) {
  constexpr char kCode[] = R"cpp(
    template <int N>
    void Fill(tapa::ostream<int>& out) {}
    void Drain(tapa::istream<int>& in) {}
    template <int N>
    void Pipe(tapa::ostream<int>& out) {
      tapa::task().invoke(Fill<N>, out);
    }
    void Top() {
      tapa::stream<int> q;
      tapa::task().invoke(Pipe<4>, q).invoke(Drain, q);
    }
  )cpp";
  const auto run = RunTop("upper_template", kCode);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_NE(run.diags.front().find(
                "upper task 'Pipe' is instantiated from a template"),
            std::string::npos)
      << run.diags.front();

  // An explicit specialization spells its own body, a task like any other:
  // its invokes are its own, next to a primary template that has other
  // ones.
  constexpr char kExplicit[] = R"cpp(
    void Fill(tapa::ostream<int>& out) {}
    void Drain(tapa::istream<int>& in) {}
    template <int N>
    void Pipe(tapa::ostream<int>& out) {
      tapa::task().invoke(Fill, out).invoke(Fill, out);
    }
    template <>
    void Pipe<4>(tapa::ostream<int>& out) {
      tapa::task().invoke(Fill, out);
    }
    void Top() {
      tapa::stream<int> q;
      tapa::task().invoke(Pipe<4>, q).invoke(Drain, q);
    }
  )cpp";
  const test_support::TreePipelineRun spec = test_support::RunTreePipeline(
      {test_support::VirtualTu{"/proj/upper_spec.cpp", kExplicit}}, "Top",
      testing::TempDir() + "/upper_spec", {"-std=c++17"});
  ASSERT_TRUE(spec.ok) << (spec.diags.empty() ? spec.json : spec.diags.front());
  const nlohmann::json graph = nlohmann::json::parse(spec.json);
  std::string pipe;
  for (const auto& [name, task] : graph["tasks"].items()) {
    if (task["readable_name"] == "Pipe<4>") pipe = name;
  }
  ASSERT_FALSE(pipe.empty()) << spec.json;
  EXPECT_EQ(graph["tasks"][pipe]["level"], "upper");
  EXPECT_EQ(graph["tasks"][pipe]["tasks"]["Fill"].size(), 1u) << spec.json;
}

TEST(InvokeParser, AnAsyncMmapGoesToOnePort) {
  // Software simulation would share one set of channels between the two
  // ports, whether of two tasks or of one; hardware gives each its own. A
  // tapa::mmap may go to both.
  constexpr char kCode[] = R"cpp(
    void Worker(tapa::async_mmap<float>& mem) {}
    void Pair(tapa::async_mmap<float>& x, tapa::async_mmap<float>& y) {}
    void Twice(tapa::async_mmap<float>& mem) {
      tapa::task().invoke(Worker, mem).invoke(Worker, mem);
    }
    void Both(tapa::async_mmap<float>& mem) { tapa::task().invoke(Pair, mem, mem); }
    void Shared(tapa::mmap<float> mem) {
      tapa::task().invoke(Worker, mem).invoke(Worker, mem);
    }
    void Top(tapa::mmap<float> a, tapa::mmap<float> b, tapa::mmap<float> c) {
      tapa::task().invoke(Twice, a).invoke(Both, b).invoke(Shared, c);
    }
  )cpp";
  const auto run = RunTop("handed_on", kCode);
  ASSERT_EQ(run.diags.size(), 2u);
  for (const auto& diag : run.diags) {
    EXPECT_NE(diag.find("'mem' is handed on more than once"), std::string::npos)
        << diag;
  }
}

TEST(InvokeParser, MultiDeclaratorStreamDeclCollectsEveryDeclarator) {
  // `tapa::stream<float> a("a"), b("b");` is user-exercised (see
  // tests/functional/multi-file); every declarator must be collected — a
  // first-declarator-only walk would silently drop the rest of the statement.
  constexpr char kCode[] = R"cpp(
    void Producer(tapa::ostream<float>& out) {}
    void Consumer(tapa::istream<float>& in) {}
    void Top() {
      tapa::stream<float, 8> q1, q2;
      tapa::task()
          .invoke(Producer, q1)
          .invoke(Consumer, q1)
          .invoke(Producer, q2)
          .invoke(Consumer, q2);
    }
  )cpp";
  auto p = ParseCode(kCode, "Top");
  const TaskModel& top = p.Task("Top");
  ASSERT_EQ(top.streams.size(), 2u);
  EXPECT_EQ(top.streams.at("q1").depth, 8u);
  EXPECT_EQ(top.streams.at("q2").depth, 8u);
}

}  // namespace
}  // namespace tapa::cc
