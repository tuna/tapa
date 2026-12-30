#include "invoke_parser.h"

#include <cstdint>
#include <optional>
#include <string>
#include <utility>

#include "gmock/gmock-matchers.h"
#include "gtest/gtest.h"

#include "nlohmann/json.hpp"

#include "codegen/tree_pipeline.h"
#include "program.h"
#include "program_builder.h"

namespace tapa::cc {
namespace {

using ::testing::Each;
using ::testing::HasSubstr;
using ::testing::SizeIs;

// Match one substring per compiler message, in emission order.
template <typename... Text>
auto MessageSubstrings(Text... text) {
  return ::testing::ElementsAre(HasSubstr(text)...);
}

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

using test_support::Analyze;
using test_support::BoundArg;
using test_support::TreePipelineRun;

TreePipelineRun ParseCode(const std::string& code,
                          const std::string& top = "Top") {
  auto run = Analyze("invoke", code, top);
  EXPECT_TRUE(run.ok);
  return run;
}

const TreePipelineRun& ProducerConsumer() {
  static const auto run = Analyze("invoke", kProgram);
  EXPECT_TRUE(run.ok);
  return run;
}

TEST(InvokeParser, StreamsWithDepth) {
  const auto& p = ProducerConsumer();
  const auto& top = p.Upper("Top");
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

// Match both the FIFO end and the exact single-stream port it binds.
auto StreamEnd(const std::string& task, unsigned port, unsigned instance = 0) {
  return ::testing::Optional(::testing::FieldsAre(
      ::testing::Pointee(::testing::Field(&TaskModel::name, task)), instance,
      PortIndex{port, std::nullopt}));
}

TEST(InvokeParser, TopLevelStreamPortsBecomeExternalFifos) {
  auto p = ParseCode(kTopStreamProgram);
  const auto& streams = p.Upper("Top").streams;
  ASSERT_EQ(streams.size(), 3u);
  for (const auto& [name, stream] : streams) EXPECT_FALSE(stream.depth) << name;
  EXPECT_FALSE(streams.at("a").produced_by);
  EXPECT_FALSE(streams.at("b").produced_by);
  EXPECT_FALSE(streams.at("c").consumed_by);
  EXPECT_THAT(streams.at("a").consumed_by, StreamEnd("Adder", 0));
  EXPECT_THAT(streams.at("b").consumed_by, StreamEnd("Adder", 1));
  EXPECT_THAT(streams.at("c").produced_by, StreamEnd("Adder", 2));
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
  EXPECT_TRUE(p.Upper("Top").streams.empty());
}

TEST(InvokeParser, ProducerConsumerEndpoints) {
  const auto& p = ProducerConsumer();
  const auto& streams = p.Upper("Top").streams;
  EXPECT_THAT(streams.at("q1").produced_by, StreamEnd("Producer", 0));
  EXPECT_THAT(streams.at("q2").produced_by, StreamEnd("Producer", 0, 1));
  EXPECT_THAT(streams.at("q1").consumed_by, StreamEnd("Adder", 0));
  EXPECT_THAT(streams.at("q2").consumed_by, StreamEnd("Adder", 1));
  EXPECT_THAT(streams.at("qc").produced_by, StreamEnd("Adder", 2));
  EXPECT_THAT(streams.at("qc").consumed_by, StreamEnd("Consumer", 0));
}

// A named overload must preserve both the selected mode and every lane.
template <typename... Names>
auto WorkerInstances(int64_t step, Names... names) {
  using ::testing::Property;
  return ::testing::AllOf(
      Each(Property(&Instance::Step, step)),
      ::testing::ElementsAre(Property(&Instance::Name, names)...));
}

TEST(InvokeParser, ReplicatedExplicitNameIsUniquePerLane) {
  auto p = ParseCode(R"cpp(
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
  )cpp");
  EXPECT_THAT(
      p.Instances("Top", "Worker"),
      WorkerInstances(-1, "worker_0", "worker_1", "worker_2", "solo_0",
                      std::nullopt, std::nullopt, "other_0", "part_0", "_0"));
}

TEST(InvokeParser, OnlyEmittedInstanceNamesNeedUtf8) {
  const auto invalid = Analyze("bad_name", R"cpp(
    void Worker() {}
    void Top() { tapa::task().invoke(Worker, "\xff"); }
  )cpp");
  EXPECT_FALSE(invalid.ok);
  ASSERT_THAT(invalid.diags,
              MessageSubstrings("instance name must be valid UTF-8"));

  const auto parsed = ParseCode(R"cpp(
    void Worker() {}
    void Top() {
      constexpr char opaque[] = "\xff";
      tapa::task()
          .invoke<0, 0>(Worker, "\xff")
          .invoke(Worker, opaque)
          .invoke(Worker, "\xce\xbb\0\xff");
    }
  )cpp");
  EXPECT_THAT(parsed.Instances("Top", "Worker"),
              WorkerInstances(0, std::nullopt, "\xce\xbb"));
}

TEST(InvokeParser, NonpositiveReplicationCountCreatesNoInstances) {
  auto p = ParseCode(R"cpp(
    void Worker(int value) {}
    void Top() { tapa::task().invoke<-1, -1>(Worker, 1).invoke<-1, 0>(Worker, 2); }
  )cpp");
  EXPECT_TRUE(p.Upper("Top").calls.empty());
  EXPECT_NE(p.builder.FindTask("Worker"), nullptr);
  EXPECT_TRUE(p.warnings.empty());
}

// A host program running an upper task's body finds each invoke by where
// it sits in the chain, so positions follow the source across task names
// and count every lane of a vectorized invoke.
TEST(InvokeParser, PositionsFollowTheInvokeChain) {
  auto p = ParseCode(R"cpp(
    void Worker(int value) {}
    void Other() {}
    void Top() { tapa::task().invoke(Other).invoke<0, 2>(Worker, 1).invoke(Other); }
  )cpp");
  const auto& others = p.Instances("Top", "Other");
  const auto& workers = p.Instances("Top", "Worker");
  ASSERT_EQ(others.size(), 2u);
  ASSERT_EQ(workers.size(), 2u);
  EXPECT_EQ(others[0].position, 0u);
  EXPECT_EQ(workers[0].position, 1u);
  EXPECT_EQ(workers[1].position, 2u);
  EXPECT_EQ(others[1].position, 3u);
}

TEST(InvokeParser, SequencesAdvanceInBindingOrderAcrossInvokes) {
  constexpr char kHeader[] = R"cpp(
    namespace std {
    template <typename T>
    T&& move(T&);
    template <typename T>
    T&& forward(T&);
    template <typename T>
    struct reference_wrapper {
      reference_wrapper(T&);
      operator T&() const;
      T& get() const;
    };
    template <typename T>
    reference_wrapper<T> ref(T&);
    }  // namespace std
    using Ref = std::reference_wrapper<tapa::seq>;
    void Worker(unsigned char left, unsigned char right) {}
    void Top() {
      tapa::seq next{START}, spare{true ? 17 : ++next.pos};
      tapa::seq& alias{next};
      constexpr bool positive = START > 0;
      auto& selected = positive ? std::forward<tapa::seq&>(*(&alias)) : spare;
      tapa::seq& wrapped = Ref(selected);
      auto& last = static_cast<Ref&&>(Ref{std::ref(next)}).get();
      tapa::task()
          .invoke<0, 0>(Worker, std::move(next), tapa::seq{})
          .invoke<0, 2>(Worker, std::move(wrapped),
                        std::move(!positive ? spare : next))
          .invoke(Worker, static_cast<tapa::seq&&>(last), tapa::seq{-2});
    }
  )cpp";
  const auto inspect = [&](int other) {
    const auto source = [](int start) {
      return "#define START " + std::to_string(start) +
             "\n#include \"shared.h\"\n";
    };
    // Builtin recognition must not change which sequence an alias selects.
    return test_support::RunTreePipeline(
        {{"/proj/a.cpp", source(3)},
         {"/proj/b.cpp",
          source(other),
          {"-std=c++17", "-I/proj", "-fno-builtin"}}},
        "Top", {}, {"-std=c++17", "-I/proj"}, {{"/proj/shared.h", kHeader}});
  };
  // Distinct starts agree after conversion to the worker's port type.
  const auto run = inspect(259);
  ASSERT_TRUE(run.ok);
  const auto& workers = run.Instances("Top", "Worker");
  ASSERT_EQ(workers.size(), 3u);
  for (unsigned i = 0; i < workers.size(); ++i) {
    EXPECT_EQ(BoundArg<ConstantArg>(workers[i], "left").value, 3 + 2 * i);
    EXPECT_EQ(BoundArg<ConstantArg>(workers[i], "right").value,
              i == 2 ? 254 : 4 + 2 * i);
  }
  // -253 has the same low byte as 3, but selects the other sequence.
  for (int other : {4, -253}) {
    const auto mismatch = inspect(other);
    ASSERT_FALSE(mismatch.ok);
    ASSERT_FALSE(mismatch.diags.empty());
    EXPECT_THAT(mismatch.diags.front(), HasSubstr("different sequence values"));
  }
}

TEST(InvokeParser, SequencesNeedKnownPositionsBeforeNarrowing) {
  const auto run = Analyze("sequence_bounds", R"cpp(
    void Work(unsigned char i) {}
    void Top(int n) {
      tapa::seq a{4}, b{17};
      tapa::task()
          .invoke<0, 0>(Work, tapa::seq{n})
          .invoke<0, 2>(Work, tapa::seq{2147483646})
          .invoke(Work, static_cast<tapa::seq&&>(n ? a : b))
          .invoke(Work, tapa::seq{n})
          .invoke(Work, a);
    }
  )cpp");
  EXPECT_THAT(run.diags,
              MessageSubstrings(
                  "tapa::seq overflows after task port 'i' in replica 1",
                  "cannot bind this tapa::seq", "cannot bind this tapa::seq",
                  "cannot bind this tapa::seq"));
}

TEST(InvokeParser, NameOnlyInvokeNamesOneInstance) {
  // The name-only overload specializes as [Func, name_size] with an empty
  // Args pack; reading template arguments positionally would misread the
  // name's length as a vector length and spawn one instance per character.
  auto p = ParseCode(R"cpp(
    void Worker() {}
    void Top() { tapa::task().invoke(Worker, "worker"); }
  )cpp");
  EXPECT_THAT(p.Instances("Top", "Worker"), WorkerInstances(0, "worker"));
}

TEST(InvokeParser, ParenthesesDoNotChangeInvokeBindings) {
  auto p = ParseCode(R"cpp(
    void Source(tapa::ostream<int>& out, int n) {}
    void Sink(tapa::istream<int>& in, tapa::mmap<int> mem, int n) {}
    void Top(tapa::mmap<int> mem, int n) {
      tapa::streams<int, 1> q;
      tapa::task()
          .invoke((Source), ("source"), (q[0]), (n))
          .invoke((Sink), (q[0]), (mem), (n));
    }
  )cpp");
  const Instance source = p.Instances("Top", "Source").at(0);
  EXPECT_EQ(source.Name(), "source");
  EXPECT_EQ(BoundArg(source, "out"), "q[0]");
  EXPECT_EQ(BoundArg(source, "n"), "n");
  const Instance sink = p.Instances("Top", "Sink").at(0);
  EXPECT_EQ(BoundArg(sink, "in"), "q[0]");
  EXPECT_EQ(BoundArg(sink, "mem"), "mem");
  EXPECT_EQ(BoundArg(sink, "n"), "n");
}

TEST(InvokeParser, ModeWithNameKeepsBoth) {
  auto p = ParseCode(R"cpp(
    void Worker(int value) {}
    void Top() { tapa::task().invoke<-1>(Worker, "worker", 42); }
  )cpp");
  EXPECT_THAT(p.Instances("Top", "Worker"), WorkerInstances(-1, "worker"));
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
    // Neither branch of either task can return. The order in which
    // the CFG reaches A and B cannot change that conclusion.
    void Either(int n) { n ? MutualA(n) : MutualB(n); }
    void Reversed(int n) { n ? MutualB(n) : MutualA(n); }
    void Unknown(int);
    void Recursive(int n) { n ? Recursive(n - 1) : Unknown(n); }
    [[noreturn]] void Stop();
    void Fail(int n) { Stop(); }
    void Leave(int n) {
      for (;;) {
        if (n == 0) break;
      }
    }
    void Quit(int n) {
      (void)__builtin_constant_p((Stop(), 0));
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
          .invoke<-1>(Either, n)
          .invoke<-1>(Reversed, n)
          .invoke<-1>(Fail, n)
          .invoke<-1>(Leave, n)
          .invoke<-1>(Quit, n)
          .invoke<-1>(Group, n)
          .invoke<-1>(Recursive, n);
    }
  )cpp";
  constexpr char kFinite[] = R"cpp(
    void Finite(int n) {
#ifdef CONTINUOUS
      for (;;) {
      }
#else
      for (int i = 0; i < n; ++i) {
      }
#endif
    }
  )cpp";
  const test_support::TreePipelineRun run = test_support::RunTreePipeline(
      {{"/proj/top.cpp", kTop}, {"/proj/finite.cpp", kFinite}});
  ASSERT_TRUE(run.ok);
  ASSERT_THAT(run.warnings,
              MessageSubstrings("detached task 'Finite' can return: in "
                                "hardware it runs once per invocation of "
                                "'Top'",
                                "detached task 'Leave' can return",
                                "detached task 'Quit' can return",
                                "detached task 'Recursive' can return"));

  // Repeated compile commands must not let the last body decide.
  const auto conflict = test_support::RunTreePipeline(
      {{"/proj/top.cpp", kTop},
       {"/proj/finite.cpp", kFinite},
       {"/proj/finite.cpp", kFinite, {"-std=c++17", "-DCONTINUOUS"}}});
  EXPECT_FALSE(conflict.ok);
  EXPECT_THAT(conflict.builder.errors(),
              MessageSubstrings("can return in one translation unit but has no "
                                "exit path in another"));
}

TEST(InvokeParser, ConstantUsesChildPortWidth) {
  auto p = ParseCode(R"cpp(
    void Worker(short value) {}
    void Top() { tapa::task().invoke(Worker, -1); }
  )cpp");
  const auto& arg =
      BoundArg<ConstantArg>(p.Instances("Top", "Worker")[0], "value");
  EXPECT_EQ(arg.width, 16u);
  EXPECT_EQ(arg.value, 0xffffu);
}

TEST(InvokeParser, BooleanScalarsUseOneControlBitAcrossTargets) {
  constexpr char kCode[] = R"cpp(
    enum class Enable : bool { Off, On };
    using Mode = Enable;
    void Leaf(Mode low, Enable high, bool gate, Mode mode) {}
    void Top(bool gate, Enable mode) {
      tapa::task().invoke(Leaf, Enable::Off, Enable::On, gate, mode);
    }
  )cpp";
  for (const auto target :
       {SynthTarget::HLS, SynthTarget::Ignore, SynthTarget::Aie}) {
    const auto run = test_support::RunTreePipeline(
        {{"/proj/bool.cpp", kCode}}, "Top", {}, {"-std=c++17"}, {},
        {{"Leaf", target}}, FlowTarget::kXilinxVitis);
    ASSERT_TRUE(run.ok);
    for (const auto& port : run.Task("Top").ports) EXPECT_EQ(port.width, 1u);
    for (const auto& port : run.Task("Leaf").ports) EXPECT_EQ(port.width, 1u);
    const auto instance = run.Instances("Top", "Leaf").at(0);
    for (const auto* name : {"low", "high"})
      EXPECT_EQ(BoundArg<ConstantArg>(instance, name).width, 1u);
    EXPECT_EQ(BoundArg<ConstantArg>(instance, "low").value, 0u);
    EXPECT_EQ(BoundArg<ConstantArg>(instance, "high").value, 1u);
    for (const auto* name : {"gate", "mode"})
      EXPECT_EQ(BoundArg(instance, name), name);
  }
}

TEST(InvokeParser, AieRuntimeParametersIdentifyTheUnderlyingArithmeticType) {
  const auto run = ParseCode(R"cpp(
    using double_count = unsigned long long;
    using Count = double;
    [[tapa::target("aie")]] void Leaf(double_count x, const Count y) {}
    void Top(double_count x, Count y) { tapa::task().invoke(Leaf, x, y); }
  )cpp");
  const auto tasks = run.GraphTasks();
  const auto& leaf = tasks.at("Leaf").at("ports");
  EXPECT_EQ(leaf.at(0).at("type"), "unsigned long long");
  EXPECT_EQ(leaf.at(1).at("type"), "double");
  EXPECT_EQ(tasks.at("Top").at("ports").at(0).at("type"), "double_count");
}

TEST(InvokeParser, ConstantTakesTheLanguageConversionToThePort) {
  // The recorded bits exercise conversions to the child port's type.
  // `invoke` binds `Args&&...`, so nothing in the AST narrows these -- the
  // frontend asks clang to.
  auto p = ParseCode(R"cpp(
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
  )cpp");
  auto value_of = [&](const char* task, unsigned index = 0) {
    return BoundArg<ConstantArg>(p.Instances("Top", task)[index], "value")
        .value;
  };

  // 300 -> 8 bits keeps the low byte; 200 -> signed char is 0xc8 either way.
  EXPECT_EQ(value_of("Narrow"), 300u & 0xffu);
  EXPECT_EQ(value_of("Signed"), 0xc8u);
  // A boolean conversion, not a truncation: 2 is `true`, not its low bit.
  EXPECT_EQ(value_of("Flag"), 1u);
  // No truncation at 64 bits: the full two's-complement pattern survives.
  EXPECT_EQ(value_of("Wide"), 0xffffffffffffffffULL);
  // The upper half of an unsigned 64-bit port must survive extraction too.
  EXPECT_EQ(value_of("UnsignedWide"), 0xffffffffffffffffULL);
  // Both 16-bit formats convert numerically, including replica indices.
  EXPECT_EQ(value_of("Half"), 0xbc00u);
  EXPECT_EQ(value_of("BFloat", 1), 0x3f80u);
  // Float rounds 2^24 + 1 to 2^24 rather than keeping the integer's bits.
  EXPECT_EQ(value_of("Float"), 0x4b800000u);
  // Signed negative sources must stay negative in each floating format.
  EXPECT_EQ(value_of("Float", 1), 0xbf800000u);
  EXPECT_EQ(value_of("Double"), 0xbff0000000000000ULL);
  // The unsigned source's high bit must stay positive, unlike a signed -1.
  EXPECT_EQ(value_of("Double", 1), 0x41efffffffe00000ULL);
  // Named compile-time constants use the same conversion as literal sources.
  EXPECT_EQ(value_of("Float", 2), 0x4b800000u);
  EXPECT_EQ(value_of("Double", 2), 0x41efffffffe00000ULL);
  EXPECT_EQ(value_of("Float", 3), 0xbf800000u);
}

TEST(InvokeParser, ConstantWrapsToAnArbitraryPrecisionPortWidth) {
  // tapa::u<W> and tapa::i<W> wrap to W bits. Their object is wider than W,
  // so the 64-bit pattern of -1 used to reach the graph whole, as a
  // constant that does not fit its own width; a port wider than the graph's
  // 64-bit constant form cannot take one at all.
  const auto run = Analyze("wrap", R"cpp(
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
  )cpp");
  ASSERT_THAT(run.diags,
              MessageSubstrings("128-bit task port 'value' does not fit"))
      << run.json;
  const auto& wrapped =
      BoundArg<ConstantArg>(run.Instances("Top", "Signed").at(0), "value");
  EXPECT_EQ(wrapped.value, 0xfffu);
  // Sized to the child port, which is the declared 12 bits wide.
  EXPECT_EQ(wrapped.width, 12u);
  EXPECT_EQ(
      BoundArg<ConstantArg>(run.Instances("Top", "Unsigned").at(0), "value")
          .value,
      70000u & 0xffffu);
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
    void Leaf(Fraction neg, Fraction lane, Rounded low, Rounded high,
              Rounded huge) {}
    void Top() { tapa::task().invoke<0, 2>(Leaf, -3, tapa::seq{}, 2, 6, ~0ULL); }
  )cpp");
  const auto& instances = p.Instances("Top", "Leaf");
  ASSERT_EQ(instances.size(), 2u);
  const auto constant = [&](const char* name) {
    return BoundArg<ConstantArg>(instances[1], name);
  };
  EXPECT_EQ(constant("neg").width, 13u);
  EXPECT_EQ(constant("neg").value, 0x1d00u);
  EXPECT_EQ(constant("lane").value, 0x100u);
  EXPECT_EQ(constant("low").value, 0u);
  EXPECT_EQ(constant("high").value, 2u);
  EXPECT_EQ(constant("huge").value, 127u);
}

TEST(InvokeParser, InstancesAndArgs) {
  const auto& p = ProducerConsumer();

  ASSERT_EQ(p.Instances("Top", "Producer").size(), 2u);
  EXPECT_EQ(BoundArg(p.Instances("Top", "Producer")[0], "out"), "q1");
  EXPECT_EQ(BoundArg(p.Instances("Top", "Producer")[1], "out"), "q2");

  ASSERT_EQ(p.Instances("Top", "Adder").size(), 1u);
  const Instance adder = p.Instances("Top", "Adder")[0];
  EXPECT_EQ(adder.Step(), 0);  // join
  EXPECT_EQ(BoundArg(adder, "a"), "q1");
  EXPECT_EQ(BoundArg(adder, "b"), "q2");
  EXPECT_EQ(BoundArg(adder, "c"), "qc");
  // Constants have a scalar category and a structured width and value.
  const auto& n = BoundArg<ConstantArg>(adder, "n");
  EXPECT_EQ(n.value, 100u);
  EXPECT_EQ(n.width, 64u);
  const auto wire = p.GraphTasks()["Top"]["tasks"]["Adder"][0]["args"]["n"];
  EXPECT_EQ(wire.at("cat"), "scalar");
  EXPECT_TRUE(wire.at("arg").is_object());

  ASSERT_EQ(p.Instances("Top", "Consumer").size(), 1u);
  EXPECT_EQ(BoundArg(p.Instances("Top", "Consumer")[0], "in"), "qc");
}

TEST(InvokeParser, IntegerBindingsCannotBypassAConstructor) {
  auto run = Analyze("scalar_constructor", R"tapa(
    struct Box {
      int value;
      constexpr Box(int n) : value(3 * n + 5) {}
    };
    enum class Mode : unsigned { First };
    void Leaf(Box literal, Box lane, Mode mode, Box forwarded) {}
    void Top(Box original) {
      tapa::task().invoke(Leaf, 7, tapa::seq{2}, 0, original);
    }
  )tapa");
  EXPECT_THAT(run.diags, MessageSubstrings("type 'Box' for task port 'literal'",
                                           "type 'Box' for task port 'lane'",
                                           "type 'Mode' for task port 'mode'"));
  EXPECT_EQ(BoundArg(run.Instances("Top", "Leaf").at(0), "forwarded"),
            "original");
}

TEST(InvokeParser, RuntimeScalarBindingsRequireBitPreservingTypes) {
  auto p = ParseCode(R"cpp(
    using Scalar = float;
    enum class Mode : unsigned { First };
    void Float(const Scalar value) {}
    void Integer(unsigned value) {}
    void Enum(Mode value) {}
    void Top(const float value, int integer, Mode mode) {
      tapa::task().invoke(Float, value).invoke(Integer, integer).invoke(Enum, mode);
    }
  )cpp");
  EXPECT_EQ(BoundArg(p.Instances("Top", "Float")[0], "value"), "value");
  EXPECT_EQ(BoundArg(p.Instances("Top", "Integer")[0], "value"), "integer");
  EXPECT_EQ(BoundArg(p.Instances("Top", "Enum")[0], "value"), "mode");

  auto run = Analyze("scalar_conversion", R"tapa(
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
  )tapa");
  EXPECT_FALSE(run.ok);
  // The local copy `runtime` is reported first: hardware would drop it.
  ASSERT_EQ(run.diags.size(), 12u);
  EXPECT_THAT(run.diags.front(), HasSubstr("computes outside its invokes"));
  for (size_t i = 1; i < run.diags.size(); ++i) {
    EXPECT_THAT(run.diags[i],
                HasSubstr("unsupported runtime scalar conversion"));
  }
}

TEST(InvokeParser, ArbitraryPrecisionIntsForwardAtTheirDeclaredWidth) {
  // tapa::u<W> and tapa::i<W> are W-bit integers, so raw forwarding needs
  // only an equal width, as between builtin integers; a real design
  // (tests/regression/serpens-32ch) hands `int` to `tapa::u<32>` and
  // `short` to `tapa::u<16>`.
  const auto run = Analyze("arbitrary_int", R"cpp(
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
  )cpp");
  // Only the two width changes are rejected.
  ASSERT_THAT(run.diags, SizeIs(2));
  EXPECT_THAT(run.diags,
              Each(HasSubstr("unsupported runtime scalar conversion")));
  EXPECT_EQ(BoundArg(run.Instances("Top", "Narrow").at(0), "value"), "half");
  EXPECT_EQ(BoundArg(run.Instances("Top", "Word").at(0), "value"), "word");
  EXPECT_EQ(BoundArg(run.Instances("Top", "Signed").at(0), "value"), "raw");
  EXPECT_EQ(BoundArg(run.Instances("Top", "Back").at(0), "value"), "raw");
}

TEST(InvokeParser, FloatingConstantsCannotBecomeRuntimeBindings) {
  const auto run = Analyze("floating_constant", R"cpp(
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
  )cpp");
  EXPECT_FALSE(run.ok);
  ASSERT_THAT(run.diags, SizeIs(3));
  EXPECT_THAT(run.diags,
              Each(HasSubstr("floating-point constants are unsupported")));
  // Read-only parent formals still have real RTL ports and remain forwardable.
  EXPECT_EQ(BoundArg(run.Instances("Top", "Float").at(2), "value"), "runtime");
  EXPECT_EQ(BoundArg(run.Instances("Top", "Double").at(1), "value"), "wide");
}

TEST(InvokeParser, RuntimeScalarsMustReferToParentParameters) {
  const auto run = Analyze("scalar_origin", R"cpp(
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
  )cpp");
  EXPECT_FALSE(run.ok);
  // The local copy `runtime` is reported first: hardware would drop it.
  ASSERT_EQ(run.diags.size(), 3u);
  EXPECT_THAT(run.diags.front(), HasSubstr("computes outside its invokes"));
  for (size_t i = 1; i < run.diags.size(); ++i) {
    EXPECT_THAT(run.diags[i], HasSubstr("must name a parent task parameter"));
  }
  EXPECT_EQ(BoundArg(run.Instances("Top", "Worker").at(2), "value"), "value");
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
  EXPECT_FALSE(Analyze("invoke_err", kCode).diags.empty());
}

TEST(InvokeParser, AnUpperTaskHoldsOnlyChannelsConstantsAndInvokes) {
  // Hardware keeps only these, so anything else would silently vanish from
  // the RTL; each computing statement is its own error.
  const auto run = Analyze("upper_body", R"cpp(
#define assert(condition) ((void)(condition))
#define CHECK_VALUE(value) Positive(value)
    bool Positive(int& value) {
      return value > 0;
    }
    void Producer(tapa::ostream<int>& out, int n) {}
    struct Counter {
      struct Bit {
        int& value;
      };
      int value;
      Bit operator[](int) { return {value}; }
      int operator++() { return ++value; }
      int operator++(int) const { return value; }
    };
    int operator+=(Counter::Bit bit, int n) { return bit.value += n; }
    void Consumer(tapa::istream<int>& in, int n, Counter count) {}
    void External(int* n);
    struct Enter {
      explicit Enter(int& n);
    };
    struct Leave {
      int& n;
      ~Leave();
    };
    int Twice(int n) { return 2 * n; }
    void Hidden(int n) {}
    constexpr auto launch = [](int n) {
      tapa::task().invoke(Hidden, n);
      return 0;
    };
    void Top(int n, Counter count) {
      using Word = int;
      static_assert(sizeof(Word) == 4, "");
      assert(n > 0);
      assert(CHECK_VALUE(n));
      assert(true || ++n);
      assert(count++ > 0);
      assert(++Counter(count) > 0);
      assert(++count > 0);
      assert((count[0] += 1) > 0);
      assert([n]() mutable { return [&] { return ++n > 0; }(); }());
      assert(++n > 0);
      assert([&] { return ++n > 0; }());
      constexpr int kDepth = 8;
      const int kCopies = kDepth / 2;
      tapa::stream<Word, kDepth> q;
      assert([q]() mutable {
        q.write(1);
        return true;
      }());
      ;
      int m = n + kCopies;
      for (int i = 0; i < n; ++i) m += i;
      Twice(m);
      tapa::seq other{(External(&n), 0)};
      constexpr auto step = [](int& x, bool add) { return add ? ++x : 0; };
      tapa::seq unchanged{step(n, false)};
      tapa::seq changed{step(n, true)};
      tapa::seq nested{launch(n)};
      struct Defaults {
        int value = (throw 5, 0);
      };
      constexpr auto read = [](int value = (throw 6, 0)) { return value; };
      tapa::seq explicit_values{read(Defaults{2}.value)};
      tapa::seq missing_argument{read()};
      tapa::seq missing_member{read(Defaults{}.value)};
      tapa::seq before{(Enter(n), 0)};
      tapa::seq after{(Leave{n}, 0)};
      tapa::seq skipped{({
        if (n) return;
        0;
      })};
      tapa::seq interrupted{[&] {
        if (n) throw 5;
        return 0;
      }()};
      (
          [n, &q]() mutable {
            assert((++n, true));
            tapa::task().invoke(Producer, q, n);
          }(),
          tapa::task().invoke(Consumer, q, n, count));
      return;
    }
  )cpp");
  ASSERT_THAT(run.diags, SizeIs(18));
  EXPECT_THAT(run.diags,
              Each(HasSubstr("upper task 'Top' computes outside its invokes")));
  EXPECT_THAT(run.diags,
              ::testing::Contains(HasSubstr("skip a child")).Times(2));
}

TEST(InvokeParser, UpperStatementsCannotChangeLaterBindings) {
  // Simulation passes 4 and 22 and uses the same queue twice. Dropping the
  // writes would bind 3, the original input and two separate FIFOs.
  const auto run = Analyze("initializer_writes", R"cpp(
#define ADVANCE(counter) ++(counter).pos
    constexpr int Advance(int& n) {
      return __builtin_is_constant_evaluated() ? 3 : ++n;
    }
    template <class F>
    void Twice(F f) {
      f();
      f();
    }
    void Send(tapa::ostream<int>& out, int value) {}
    void Read(tapa::istream<int>& in) {}
    void Top(int n) {
      const int start = Advance(n);
      tapa::seq next{start};
      tapa::seq first{ADVANCE(next)};
      tapa::seq second{n = 17};
      tapa::seq third{[&] { return ++n; }()};
      tapa::seq fourth{Advance(n)};
      tapa::seq fifth{(Twice([&] { ++n; }), 0)};
      tapa::seq inert{false ? Advance(n) : 0};
      tapa::stream<int> q, r;
      const int ignored = (q = r, 0);
      (++n, tapa::task())
          .invoke(Send, q, static_cast<tapa::seq&&>(next))
          .invoke(Read, q)
          .invoke(Send, r, n)
          .invoke(Read, r);
    }
  )cpp");
  ASSERT_THAT(run.diags, SizeIs(7));
  EXPECT_THAT(run.diags, Each(HasSubstr("computes outside its invokes")));
}

TEST(InvokeParser, EveryInvokeSitsInTheFirstTaskStatement) {
  // The graph holds only the invokes of the first tapa::task() statement
  // written directly in a body; HLS runs any other invoke as a plain call.
  // Each such invoke is its own error, and one in a leaf is one too. An
  // ignored task's body is its software model and may invoke freely.
  const auto run = Analyze("stray_invoke", R"cpp(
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
      tapa::seq first{noexcept(t.invoke(Leaf, m)) ? 0 : throw 1};
      t.invoke(Leaf, m);
      t.invoke(Leaf, n);
    }
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, tapa::mmap<int> c,
             tapa::mmap<int> d, tapa::mmap<int> e, tapa::mmap<int> f) {
      tapa::task().invoke(Model, a).invoke(Nested, b).invoke(Looped, c).invoke(
          Named, d, e);
      tapa::task().invoke(Leaf, f);
    }
  )cpp");
  // A stray invoke must not hide a separate throw in the same initializer.
  const auto stray = [](std::string task) {
    return ::testing::StartsWith(
        "task '" + task +
        "' invokes a task outside the first tapa::task() statement");
  };
  EXPECT_THAT(run.diags,
              ::testing::UnorderedElementsAre(
                  stray("Looped"), stray("Named"), stray("Named"),
                  stray("Nested"), stray("Top"), HasSubstr("skip a child")));
}

TEST(InvokeParser, FatalErrorStopsChannelAndInstanceExpansion) {
  constexpr char kCode[] = R"cpp(
    void Worker(tapa::istreams<int, 8>& inputs) {}
    void Top(tapa::istreams<int, 1>& input) {
      tapa::task().invoke<0, 8>(Worker, input);
    }
  )cpp";
  const auto run =
      test_support::RunTreePipeline({{"/proj/limit.cpp", kCode}}, "Top", {},
                                    {"-std=c++17", "-ferror-limit=1"});
  ASSERT_FALSE(run.ok);
  ASSERT_THAT(run.diags,
              MessageSubstrings("consumed more than once", "too many errors"));
  // Inspect the partial graph: suppressing diagnostics alone would leave
  // the entire invalid expansion in memory.
  const auto& rows = run.Instances("Top", "Worker");
  ASSERT_EQ(rows.size(), 1u);
  EXPECT_TRUE(rows.front().ports.empty());
}

TEST(InvokeParser, AnEmptyArrayCanOnlySupplyZeroChannels) {
  const auto run = Analyze("empty_arrays", R"cpp(
    void Read(tapa::istream<int>& in) {}
    void Store(tapa::mmap<int> out) {}
    void Top(tapa::istreams<int, 0>& q, tapa::mmaps<int, 0> mem) {
      tapa::task()
          .invoke<0, 0>(Read, q)
          .invoke<0, 0>(Store, mem)
          .invoke(Read, q)
          .invoke(Store, mem);
    }
  )cpp");
  ASSERT_THAT(run.diags, MessageSubstrings("empty channel array 'q'",
                                           "empty channel array 'mem'"));
}

TEST(InvokeParser, AChannelArrayIndexIsAConstantInsideTheArray) {
  // Hardware binds one fixed channel. A runtime index used to fold to
  // channel 0 and an index past the end to name no channel at all.
  const auto run = Analyze("stream_index", R"cpp(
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
  )cpp");
  ASSERT_THAT(run.diags, SizeIs(2));
  EXPECT_THAT(
      run.diags,
      Each(HasSubstr("needs an integer constant index inside the array")));
  EXPECT_EQ(BoundArg(run.Instances("Top", "Src").at(1), "out"), "q[1]");
}

TEST(InvokeParser, OnlyAChannelSubscriptSelectsALane) {
  const auto run = Analyze("operators", R"tapa(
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
  )tapa");
  ASSERT_THAT(run.diags, MessageSubstrings("cannot run calls", "cannot bind"));
  const auto& calls = run.Instances("Top", "Count");
  EXPECT_EQ(BoundArg<ConstantArg>(calls.at(0), "n").value, 3u);
  EXPECT_EQ(BoundArg<ConstantArg>(calls.at(1), "n").value, 5u);
}

TEST(InvokeParser, AnInvokeNamesItsTaskFunction) {
  // Through a function pointer the callee used to be skipped, so the task
  // silently dropped out of the graph.
  const auto run = Analyze("callee", R"cpp(
    void Leaf(tapa::mmap<int> m) {}
    constexpr auto kLeaf = &Leaf;
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, tapa::mmap<int> c) {
      tapa::task().invoke(kLeaf, a).invoke(&Leaf, b).invoke(Leaf, c);
    }
  )cpp");
  ASSERT_THAT(run.diags, SizeIs(2));
  EXPECT_THAT(run.diags,
              Each(HasSubstr("must name its task function directly")));
}

TEST(InvokeParser, StreamBindingsUseTheSuppliedViewAndExactElement) {
  const auto run = Analyze("stream_types", R"cpp(
    void Read(tapa::istream<int>& in) {}
    void Write(tapa::ostream<int>& out) {}
    void Group(tapa::istreams<int, 1>& lanes) {}
    void Top(tapa::istream<int>& one, const tapa::istreams<int, 2>& array) {
      tapa::stream<float> wrong;
      tapa::stream<int> q;
      tapa::ostream<int>& writer = q;
      tapa::task()
          .invoke(Write, wrong)
          .invoke(Read, wrong)
          .invoke(Read, writer)
          .invoke(Write, q)
          .invoke(Read, q)
          .invoke(Group, one)
          .invoke(Read, array)
          .invoke(Read, array[0]);
    }
  )cpp");
  // The two int ports agree with each other, but neither can bind a
  // float channel. Recovering q must not grant its writer read access.
  EXPECT_THAT(
      run.diags,
      MessageSubstrings("cannot bind to task port 'out'",
                        "cannot bind to task port 'in'",
                        "type 'tapa::ostream<int>' cannot bind",
                        "cannot bind to task port 'lanes'",
                        "type 'const tapa::istreams<int, 2>' cannot bind"));
}

TEST(InvokeParser, AStreamAliasRetainsItsEndpointAndArrayPosition) {
  const auto parsed = ParseCode(R"cpp(
    void Send(tapa::ostream<int>& out) {}
    void Read(tapa::istream<int>& in) {}
    void Top(tapa::istreams<int, 3>& inputs) {
      auto& direct = inputs;
      tapa::istreams<int, 3>& same{direct};
      auto&& last = same[2];
      tapa::streams<int, 1> q;
      auto local = q[0];
      tapa::task()
          .invoke(Read, same)
          .invoke(Read, inputs)
          .invoke(Read, true ? last : inputs[0])
          .invoke(Send, decltype(q){q}[0])
          .invoke(Read, static_cast<tapa::istream<int>&&>(local));
    }
  )cpp");
  const auto& top = parsed.Upper("Top");
  const auto& reads = parsed.Instances("Top", "Read");
  ASSERT_EQ(reads.size(), 4u);
  for (int i = 0; i < 3; ++i)
    EXPECT_EQ(BoundArg(reads[i], "in"), "inputs[" + std::to_string(i) + "]");
  EXPECT_EQ(BoundArg(reads[3], "in"), "q[0]");
  EXPECT_EQ(top.streams.size(), 4u);
}

TEST(InvokeParser, AStreamArrayCopyStartsBeforeTheFirstPortIsBound) {
  const auto run = Analyze("temporary_view", R"cpp(
    using View = tapa::istreams<int, 4>;
    void Read(tapa::istream<int>& in) {}
    void Pair(tapa::istream<int>& a, tapa::istream<int>& b) {}
    void Top(View& q, View& r, View& s) {
      ([s](tapa::task& t) mutable { t.invoke(Read, s); }(
           tapa::task().invoke(Read, s)),
       tapa::task()
           .invoke(Pair, q, q)
           .invoke(Pair, q, View{q})
           .invoke<0, 2>(Read, View(r))
           .invoke(Read, r));
    }
  )cpp");
  EXPECT_THAT(run.diags, MessageSubstrings("'s[0]' consumed more than once",
                                           "'q[2]' consumed more than once",
                                           "'r[0]' consumed more than once"));
}

TEST(InvokeParser, AReferenceCannotCreateASecondFifo) {
  const auto run = Analyze("fifo_ref", R"cpp(
    void Send(tapa::ostream<int>& out) {}
    void Read(tapa::istream<int>& in) {}
    void Top() {
      using Q = tapa::stream<int>;
      Q q;
      Q& alias{q};
      auto& same = static_cast<Q&>(alias);
      auto copy = true ? Q{same} : Q{};
      tapa::task()
          .invoke(Send, q)
          .invoke(Read, q)
          .invoke(Send, copy)
          .invoke(Read, alias);
    }
  )cpp");
  EXPECT_THAT(run.diags, MessageSubstrings("'q' produced more than once",
                                           "'q' consumed more than once"));
}

TEST(InvokeParser, AnUnknownHandleCannotCreateAFifo) {
  // Both pairs used to wire up as independent FIFOs even when the
  // helper and the run-time choice handed back the same queue.
  const auto run = Analyze("stream_source", R"cpp(
    using Q = tapa::stream<int>;
    Q Copy(Q& q) { return q; }
    void Send(tapa::ostream<int>& out) {}
    void Read(tapa::istream<int>& in) {}
    void Top(bool select) {
      Q q, r;
      auto a = Copy(q);
      auto b = select ? q : r;
      tapa::task().invoke(Send, a).invoke(Read, a).invoke(Send, b).invoke(Read, b);
    }
  )cpp");
  constexpr auto kUnknown = "cannot determine which stream";
  EXPECT_THAT(run.diags, MessageSubstrings("cannot run calls", kUnknown,
                                           kUnknown, kUnknown, kUnknown));
}

TEST(InvokeParser, SameSpellingDoesNotIdentifyAStream) {
  // The global has no hardware endpoint. A copy of the array handle shares
  // the channels but starts with its own cursor, so both reads select q[0].
  const auto run = Analyze("stream_identity", R"cpp(
    extern tapa::istreams<int, 2>& q;
    void Read(tapa::istream<int>& in) {}
    void Top(tapa::istreams<int, 2>& q) {
      auto copy = true ? q : ::q;
      tapa::task().invoke(Read, ::q[1]).invoke(Read, q).invoke(Read, copy);
    }
  )cpp");
  ASSERT_THAT(run.diags, MessageSubstrings("a port of the parent task",
                                           "'q[0]' consumed more than once"));
}

TEST(InvokeParser, AStreamPortGoesToOneTask) {
  // A non-top task's stream port is wired through by name, not as a FIFO,
  // so only the top's were checked: a middle task could pass one stream to
  // two readers.
  const auto run = Analyze("passed_port", R"cpp(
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
  )cpp");
  ASSERT_THAT(run.diags, MessageSubstrings(
                             "stream port 'in' is passed to more than one",
                             "stream port 'out' is passed to more than one"));
}

TEST(InvokeParser, AnInvokeBindsEveryParameter) {
  // A defaulted parameter left unbound used to pass as a port with no
  // argument; `invoke` reaches the task through a function reference, which
  // applies no default. A wide string is forwarded as a port argument
  // through Args&&, not accepted by the const char (&)[N] name overload.
  const auto run = Analyze("arity", R"cpp(
    const tapa::executable Override();
    void Leaf(tapa::mmap<int> m, int n = 4);
    void Leaf(tapa::mmap<int> m, int n) {}
    void Top(tapa::mmap<int> a, tapa::mmap<int> b, int n) {
      tapa::task()
          .invoke(Leaf, a)
          .invoke(Leaf, L"wide", b, n)
          .invoke(Leaf, "named", b, n)
          .invoke(Leaf, Override(), b, n)
          .invoke(Leaf, b, Override(), n)
          .invoke<0>(Leaf, Override(), b, n);
    }
  )cpp");
  constexpr auto kExtra =
      "invoke binds 3 port arguments to task 'Leaf', which has 2";
  ASSERT_THAT(run.diags,
              MessageSubstrings(
                  "invoke binds 1 port arguments to task 'Leaf', which has 2",
                  kExtra, kExtra, kExtra))
      << run.json;
}

TEST(InvokeParser, MemoryArgumentsNameParentParameters) {
  // A local copy of the parent's mmap used to bind by its own name, which
  // names no port of the parent.
  const auto run = Analyze("memory_origin", R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Top(tapa::mmap<int> m, tapa::mmap<int> other, tapa::istreams<int, 1>& q) {
      tapa::mmap<int> copy = m;
      tapa::task().invoke(Fill, copy).invoke(Fill, other).invoke(Fill, q[0]);
    }
  )cpp");
  ASSERT_THAT(run.diags,
              MessageSubstrings("memory argument 'copy' for task port 'm' "
                                "must name a parent task parameter",
                                "memory argument 'q[0]' for task port 'm' "
                                "must name a parent task parameter"))
      << run.json;
}

TEST(InvokeParser, AStreamHoldsAtLeastOneElement) {
  // A FIFO of depth 0 never takes a token (software simulation blocks its
  // writer forever), and used to pass on to the hardware as is.
  const auto run = Analyze("depth", R"cpp(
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
  )cpp");
  ASSERT_THAT(
      run.diags,
      MessageSubstrings("stream 'q' has depth 0", "stream 'qs' has depth 0",
                        "stream 'invalid' has channel count -1"))
      << run.json;
}

TEST(InvokeParser, AnMmapsRegionIsNotBoundByIndex) {
  // `mmaps::operator[]` returns a reference, so an indexed region fell to
  // the generic message, which says an mmap channel is what it wants.
  const auto run = Analyze("mmaps_index", R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Top(tapa::mmaps<int, 2> ms) {
      tapa::task().invoke(Fill, ms[0]).invoke(Fill, ms);
    }
  )cpp");
  ASSERT_FALSE(run.diags.empty()) << run.json;
  EXPECT_THAT(run.diags.front(),
              HasSubstr("a region of tapa::mmaps cannot be bound by index"));
}

TEST(InvokeParser, AnUpperTaskHandsItsMmapsAndHmapToAnother) {
  // Each port of the child binds the parent's port in the same place, even
  // after the parent handed a region to a task of its own: the child hands
  // its regions out afresh from the first.
  auto p = ParseCode(R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Mid(tapa::mmaps<int, 2> ms, tapa::hmap<int, 2, 1024> hm) {
      tapa::task().invoke<0, 2>(Fill, ms).invoke(Fill, hm);
    }
    void Top(tapa::mmaps<int, 2> a, tapa::hmap<int, 2, 1024> h) {
      (
          tapa::task().invoke(Fill, a).invoke(Mid, a, h),
          [a]() mutable { tapa::task().invoke(Fill, a); }(),
          tapa::task().invoke(Fill, a));
    }
  )cpp");
  const Instance mid = p.Instances("Top", "Mid").at(0);
  ASSERT_EQ(mid.ports.size(), 2u);
  const auto tasks = p.GraphTasks();
  const auto& ports = tasks.at("Mid").at("ports");
  const auto& args = tasks.at("Top").at("tasks").at("Mid").at(0).at("args");
  ASSERT_EQ(args.size(), 3u);
  ASSERT_EQ(ports.size(), 3u);
  EXPECT_EQ(ports[0]["name"], "ms[0]");
  EXPECT_EQ(ports[1]["name"], "ms[1]");
  EXPECT_EQ(ports[1]["cat"], "mmap");
  EXPECT_FALSE(ports[1].contains("chan_count"));
  EXPECT_EQ(ports[2]["chan_count"], 2u);
  EXPECT_EQ(ports[2]["chan_size"], 1024u);
  for (const auto& [port, arg] :
       {std::pair{"ms[0]", "a[0]"}, {"ms[1]", "a[1]"}, {"hm", "h"}}) {
    EXPECT_EQ(args.at(port).at("arg"), arg) << port;
    EXPECT_EQ(args.at(port).at("cat"), "mmap") << port;
  }
  const auto& fills = p.Instances("Top", "Fill");
  EXPECT_EQ(BoundArg(fills.at(0), "m"), "a[0]");
  EXPECT_EQ(BoundArg(fills.at(1), "m"), "a[1]");
  EXPECT_EQ(BoundArg(fills.at(2), "m"), "a[1]");
}

TEST(InvokeParser, MemoryRegionsKeepTheirElementTypeAndAccess) {
  const auto run = Analyze("memory_type", R"cpp(
    using Word = int;
    void Copy(tapa::mmap<const Word> in, tapa::mmap<int> out) {}
    void Other(tapa::mmap<float> bits, tapa::mmap<long long> wide,
               tapa::async_mmap<Word>& async) {}
    void Observe(const tapa::async_mmap<int>& mem) {}
    void Channels(tapa::async_mmap<const int>& read_only,
                  tapa::async_mmap<volatile int>& mapped,
                  const tapa::async_mmap<int>& view,
                  volatile tapa::async_mmap<int>& handle,
                  tapa::mmap<const volatile int> status) {
      tapa::task().invoke(Observe, view);
    }
    void Top(tapa::mmap<const int> src, tapa::mmap<Word> dst,
             tapa::mmaps<int, 2> regions, tapa::mmap<volatile int> io) {
      tapa::task()
          .invoke(Copy, dst, dst)
          .invoke(Copy, regions, src)
          .invoke(Other, dst, regions, src)
          .invoke(Channels, src, io, dst, regions, io);
    }
  )cpp");
  EXPECT_THAT(run.diags,
              MessageSubstrings("cannot bind to task port 'out'",
                                "cannot bind to task port 'bits'",
                                "cannot bind to task port 'wide'",
                                "cannot bind to task port 'async'",
                                "cannot bind to task port 'read_only'",
                                "cannot bind to task port 'mapped'",
                                "cannot bind to task port 'view'",
                                "cannot bind to task port 'handle'"));
}

TEST(InvokeParser, AnUpperTaskTakesAWholeMemoryOfItsOwnType) {
  const auto run = Analyze("whole_memory", R"cpp(
    void Fill(tapa::mmap<int> m) {}
    void Mid(tapa::mmaps<int, 2> ms) { tapa::task().invoke<0, 2>(Fill, ms); }
    void Map(tapa::hmap<int, 2, 1024> hm) { tapa::task().invoke(Fill, hm); }
    void Top(tapa::mmaps<int, 3> a, tapa::hmap<int, 2, 2048> h,
             tapa::mmaps<int, 2> b, volatile tapa::mmaps<int, 2> banks,
             volatile tapa::hmap<int, 2, 1024> split) {
      tapa::mmaps<int, 2> copy = b;
      tapa::task()
          .invoke(Mid, a)
          .invoke(Map, h)
          .invoke(Mid, copy)
          .invoke(Mid, b)
          .invoke(Mid, banks)
          .invoke(Map, split);
    }
  )cpp");
  ASSERT_THAT(run.diags,
              MessageSubstrings(
                  "'a' for task port 'ms' must name a parent task "
                  "parameter of type 'tapa::mmaps<int, 2>'",
                  "'h' for task port 'hm' must name a parent task "
                  "parameter of type 'tapa::hmap<int, 2, 1024>'",
                  "'copy' for task port 'ms'", "'banks' for task port 'ms'",
                  "'split' for task port 'hm'"))
      << run.json;
}

TEST(InvokeParser, AnUpperTaskIsNotInstantiatedFromATemplate) {
  const auto run = Analyze("upper_template", R"cpp(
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
  )cpp");
  ASSERT_FALSE(run.diags.empty());
  EXPECT_THAT(run.diags.front(),
              HasSubstr("upper task 'Pipe' is instantiated from a template"));

  // An explicit specialization spells its own body, a task like any other:
  // its invokes are its own, next to a primary template that has other
  // ones.
  const auto spec = Analyze("upper_spec", R"cpp(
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
  )cpp");
  ASSERT_TRUE(spec.ok);
  const auto tasks = spec.GraphTasks();
  std::string pipe;
  for (const auto& [name, task] : tasks.items()) {
    if (task["readable_name"] == "Pipe<4>") pipe = name;
  }
  ASSERT_FALSE(pipe.empty()) << spec.json;
  EXPECT_EQ(tasks[pipe]["level"], "upper");
  EXPECT_EQ(tasks[pipe]["tasks"]["Fill"].size(), 1u) << spec.json;
}

TEST(InvokeParser, AnAsyncMmapGoesToOnePort) {
  // Software simulation would share one set of channels between the two
  // ports, whether of two tasks or of one; hardware gives each its own. A
  // tapa::mmap may go to both.
  const auto run = Analyze("handed_on", R"cpp(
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
  )cpp");
  ASSERT_THAT(run.diags, SizeIs(2));
  EXPECT_THAT(run.diags, Each(HasSubstr("'mem' is handed on more than once")));
}

TEST(InvokeParser, MultiDeclaratorStreamDeclCollectsEveryDeclarator) {
  // `tapa::stream<float> a("a"), b("b");` is user-exercised (see
  // tests/functional/multi-file); every declarator must be collected — a
  // first-declarator-only walk would silently drop the rest of the statement.
  auto p = ParseCode(R"cpp(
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
  )cpp");
  const auto& top = p.Upper("Top");
  ASSERT_EQ(top.streams.size(), 2u);
  EXPECT_EQ(top.streams.at("q1").depth, 8u);
  EXPECT_EQ(top.streams.at("q2").depth, 8u);
}

}  // namespace
}  // namespace tapa::cc
