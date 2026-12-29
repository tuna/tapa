// The per-decl rewrite rules of the guarded rewritten tree: attribute
// lowering, signature rewrites, interface pragmas, and the exact stub/guard
// shape — asserted on the mirrored TU the production pipeline renders, so
// what fails here fails at HLS. Byte-sensitive fixtures use the `tapa`
// raw-string delimiter, not `cpp`: clang-format maps C++ delimiters to the
// C++ language and reflows their content, and no language is mapped to
// `tapa`.

#include <algorithm>
#include <map>
#include <string>
#include <vector>

#include "gmock/gmock-matchers.h"
#include "gtest/gtest.h"

#include "clang/AST/Decl.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/StringRef.h"
#include "nlohmann/json.hpp"

#include "conventions.h"
#include "tree_pipeline.h"

namespace tapa::cc {
namespace {

using ::testing::HasSubstr;
using ::testing::Not;

using test_support::Analyze;
using test_support::Rewrite;
using test_support::TreePipelineRun;

const std::string& RewriteVadd() {
  return test_support::VectorAdd().files.at("vadd.cpp");
}

// The expression forms a deep AST even though it is never evaluated.
// Attribute lowering must still reach the declaration that follows it.
TEST(Rewrite, DeepExpressionBeforePragma) {
  std::string body = "void Top(int x) { (void)sizeof(x";
  for (int i = 0; i < 8192; ++i) body += "+x";
  body += R"tapa(); [[tapa::partition("complete")]] int values[4]; })tapa";
  const auto code = Rewrite("deep", body);
  EXPECT_THAT(code,
              HasSubstr("array_partition variable = values type = complete"));
}

TEST(Rewrite, RepeatedHeadersCombineOnlyCompatibleEdits) {
  constexpr char code[] = R"tapa(
#define NAME First
#include "tasks.inc"
#undef NAME
#define NAME Second
#define ACTIVE
#include "tasks.inc"
void Top(int x) { tapa::task().invoke(First,x).invoke(Second,x); }
)tapa";
  const auto run = [&](const std::string& header) {
    return test_support::RunTreePipeline({{"/proj/src/top.cpp", code}}, "Top",
                                         {}, {"-std=c++17"},
                                         {{"/proj/src/tasks.inc", header}});
  };
  auto distinct = run(R"tapa(
#ifdef ACTIVE
[[tapa::pipeline(2)]] void Second(int x) {}
#else
[[tapa::pipeline(3)]] void First(int x) {}
#endif
)tapa");
  ASSERT_TRUE(distinct.ok);
  const auto& header = distinct.files.at("tasks.inc");
  for (const auto* text : {"TAPA_TASK_DEF_First", "TAPA_TASK_DEF_Second",
                           "HLS pipeline II = 2", "HLS pipeline II = 3"})
    EXPECT_THAT(header, HasSubstr(text));

  auto conflict = run("void NAME(int x) {}\n");
  ASSERT_FALSE(conflict.ok);
  ASSERT_FALSE(conflict.diags.empty());
  EXPECT_THAT(conflict.diags.front(), HasSubstr("different rewrites"));
}

TEST(Rewrite, UserLookupCountsEvenAfterASystemInclude) {
  // The second visit to the same relative include skips the guarded leaf.
  for (const std::string includes :
       {"#include <wrap.h>\n#include \"lib/wrap.h\"\n",
        "#include \"lib/wrap.h\"\n#include <wrap.h>\n"}) {
    SCOPED_TRACE(includes);
    const auto run = [&](const std::string& leaf, const std::string& top) {
      return test_support::RunTreePipeline(
          {{"/proj/top.cpp", "#include <detail.h>\n" + includes + top}}, "Top",
          {}, {"-std=c++17", "-isystem/proj/lib"},
          {{"/proj/lib/wrap.h", "#include \"leaf.h\"\n"},
           {"/proj/lib/leaf.h",
            "#pragma once\n#include \"detail.h\"\n"
            "[[tapa::pipeline(3)]] void Leaf(int x)" +
                leaf},
           {"/proj/lib/detail.h",
            "#pragma once\n#define DETAIL_BASE \"base.h\"\n"
            "#include DETAIL_BASE\n#include <system.h>\n"},
           {"/proj/lib/base.h", ""},
           {"/proj/lib/system.h", ""}});
    };
    const auto task =
        run(" {}\n", "void Top(int x) { tapa::task().invoke(Leaf, x); }\n");
    ASSERT_TRUE(task.ok);
    EXPECT_THAT(task.files.at("top.cpp"), HasSubstr("#include <lib/wrap.h>"));
    // detail.h and its sibling were visited before the user lookup.
    EXPECT_THAT(task.files.at("top.cpp"), HasSubstr("#include <lib/detail.h>"));
    EXPECT_EQ(task.files.count("lib/detail.h"), 1u);
    EXPECT_EQ(task.files.count("lib/base.h"), 1u);
    EXPECT_EQ(task.files.count("lib/system.h"), 0u);
    const auto& header = task.files.at("lib/leaf.h");
    EXPECT_THAT(header, HasSubstr("TAPA_TASK_DEF_Leaf"));
    EXPECT_THAT(header, HasSubstr("HLS pipeline II = 3"));

    const auto decl = run(";\n", "void Top() {}\n");
    ASSERT_FALSE(decl.ok);
    ASSERT_EQ(decl.diags.size(), 1u);
    EXPECT_THAT(decl.diags.front(), HasSubstr("on a function declaration"));
  }
}

TEST(Rewrite, LiteralAndComputedSystemAliasesOfAUserHeader) {
  // Only the first TU sees the user lookup. Both must render shared.h
  // identically, without freezing the macro in select.h to one target.
  const auto run = test_support::RunTreePipeline(
      {{"/proj/top.cpp", R"tapa(
#include "lib/one.h"
#include <shared.h>
#define ITEM <one.h>
#include "select.h"
#undef ITEM
#define ITEM <two.h>
#include "select.h"
void Top() {}
)tapa"},
       {"/proj/other.cpp", "#include <shared.h>\n"}},
      "Top", {}, {"-std=c++17", "-I/proj", "-isystem/proj/lib"},
      {{"/proj/shared.h", "#include <one.h>\n#include_next <one.h>\n"},
       {"/proj/select.h", "#include ITEM\n"},
       {"/proj/lib/one.h",
        "#ifndef ONE_H\n#define ONE_H\nstruct One {};\n#endif\n"},
       {"/proj/lib/two.h", ""}});
  ASSERT_TRUE(run.ok);
  EXPECT_THAT(run.files.at("shared.h"),
              HasSubstr("#include <lib/one.h>\n#include_next <one.h>"));
  EXPECT_THAT(run.files.at("select.h"), HasSubstr("#include ITEM"));
}

TEST(Rewrite, ComputedIncludesUseTheSpelledSite) {
  // The selector consists entirely of preprocessor directives. It can
  // choose differently on each inclusion, but its mirror has one spelling.
  constexpr char code[] = R"tapa(
#include "select.inc"
#define ITEM "first.h"
#include "select.inc"
#undef ITEM
#define ITEM SECOND
#include "select.inc"
void Top(int x) {}
)tapa";
  for (const std::string second : {"first.h", "other.h"}) {
    const auto run = test_support::RunTreePipeline(
        {{"/proj/src/top.cpp", code}}, "Top", {},
        {"-std=c++17", "-I/proj/inc", "-DSECOND=\"" + second + "\""},
        {{"/proj/src/select.inc", "#ifdef ITEM\n#include ITEM\n#endif\n"},
         {"/proj/inc/first.h", "int first();\n"},
         {"/proj/inc/other.h", "int other();\n"}});
    if (second == "first.h") {
      ASSERT_TRUE(run.ok);
      const auto& selector = run.files.at("select.inc");
      EXPECT_THAT(selector, HasSubstr("#include \"_external/"));
      EXPECT_THAT(selector, HasSubstr("/first.h\""));
    } else {
      ASSERT_FALSE(run.ok);
      ASSERT_FALSE(run.diags.empty());
      EXPECT_THAT(run.diags.front(), HasSubstr("different rewrites"));
    }
  }
}

TEST(Rewrite, QuotedTreeKeysDoNotSelectACloserHeader) {
  // Only the second TU brings sub/inc/leaf.h into the mirror. Writing
  // "inc/leaf.h" in sub/entry.h would pick that file before the root.
  // #include_next skips the includer's directory and keeps the tree key.
  const auto run = test_support::RunTreePipeline(
      {{"/proj/src/top.cpp", "#include <sub/entry.h>\nvoid Top() {}\n"},
       {"/proj/src/other.cpp", "#include \"sub/inc/leaf.h\"\n"}},
      "Top", {}, {"-std=c++17", "-I/proj/src", "-I/proj/src/inc"},
      {{"/proj/src/sub/entry.h",
        "#include \"leaf.h\"\n#include_next \"leaf.h\"\n"},
       {"/proj/src/inc/leaf.h", "#pragma once\nconstexpr int bias = 43;\n"},
       {"/proj/src/sub/inc/leaf.h", "constexpr int bias = 11;\n"}});
  ASSERT_TRUE(run.ok);
  EXPECT_EQ(run.files.at("sub/entry.h"),
            "#line 1 \"/proj/src/sub/entry.h\"\n#include \"../inc/leaf.h\"\n"
            "#include_next \"inc/leaf.h\"\n");
}

TEST(Rewrite, ShadowedAngleIncludesUseTheirOriginalHeader) {
  constexpr char code[] = R"tapa(
#include "same.h"
#define HEADER <same.h>
#include "site.h"
#undef HEADER
#define HEADER SECOND
#include "site.h"
void Top() {}
)tapa";
  const auto run = [&](const std::string& second) {
    return test_support::RunTreePipeline(
        {{"/proj/src/top.cpp", code}}, "Top", {},
        {"-std=c++17", "-I/proj/vendor", "-DSECOND=<" + second + ">"},
        {{"/proj/src/same.h", "constexpr int local = 7;\n"},
         {"/proj/src/site.h", "#include HEADER\n"},
         {"/proj/vendor/same.h",
          "#pragma once\nconstexpr int external = 99;\n"},
         {"/proj/vendor/other.h", "constexpr int other = 43;\n"}});
  };
  const auto same = run("same.h");
  ASSERT_TRUE(same.ok);
  const auto dirs = same.GraphTasks()["Top"]["include_dirs"];
  ASSERT_EQ(dirs.size(), 2u);
  EXPECT_EQ(same.files.at("site.h"),
            "#line 1 \"/proj/src/site.h\"\n#include <" +
                dirs[1].get<std::string>() + "/same.h>\n");

  const auto conflict = run("other.h");
  ASSERT_FALSE(conflict.ok);
  ASSERT_FALSE(conflict.diags.empty());
  EXPECT_THAT(conflict.diags.front(), HasSubstr("different rewrites"));
}

void ExpectStreamHeadersBefore(const std::string& code, const char* boundary) {
  const auto pos = code.find(boundary);
  EXPECT_NE(pos, std::string::npos) << boundary << '\n' << code;
  EXPECT_LT(code.find("#include \"ap_axi_sdata.h\""), pos) << code;
  EXPECT_LT(code.find("#include \"hls_stream.h\""), pos) << code;
}

TEST(Rewrite, VitisStreamsUseByteAlignedPayloadForSignatureAndWrites) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {{"/proj/src/stream.cpp", R"cpp(
#include "stream.h"
          void Copy(tapa::istream<Word>& in, tapa::ostream<Word>& out,
                    tapa::ostream<tapa::i<17>>& narrow) {
            out.write(CopyWord(in.read()));
          }
          [[tapa::target("hls")]] void Top(const tapa::istream<Word>& in,
                                           tapa::ostream<Word> const& out,
                                           tapa::ostream<tapa::i<17>>& narrow) {
            tapa::task().invoke(Copy, in, out, narrow);
          }
        )cpp"}},
      "Top", {}, {"-std=c++17"},
      {{"/proj/src/stream.h", R"cpp(
          namespace tapa {
          template <int W>
          struct u {
            char storage[128];
          };
          template <int W>
          struct i {
            char storage[128];
          };
          }  // namespace tapa
          using Word = tapa::u<544>;
          static Word CopyWord(Word word) { return word; }
          void Top(const tapa::istream<Word>& in,
                   tapa::ostream<Word> const& out,
                   tapa::ostream<tapa::i<17>>& narrow);
        )cpp"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("stream.cpp");
  const auto& header = run.files.at("stream.h");
  // The Vitis top and its HLS child share one unguarded helper.
  EXPECT_THAT(header, HasSubstr("noinline)) static Word CopyWord"));
  EXPECT_THAT(header, Not(HasSubstr("#else")));
  EXPECT_THAT(header, HasSubstr("hls::stream<qdma_axis<544, 0, 0, 0> >& in"));
  EXPECT_THAT(header,
              HasSubstr("hls::stream<qdma_axis<24, 0, 0, 0> >& narrow"));
  // Vendor templates must be outside the C linkage block in both files.
  for (const auto* file : {&code, &header}) {
    ExpectStreamHeadersBefore(*file, "extern \"C\" {");
    EXPECT_THAT(*file, Not(HasSubstr("const hls::stream")));
  }
  EXPECT_THAT(code, HasSubstr("hls::stream<qdma_axis<544, 0, 0, 0> >& in"));
  EXPECT_THAT(code, HasSubstr("hls::stream<qdma_axis<544, 0, 0, 0> >& out"));
  EXPECT_THAT(code, HasSubstr("hls::stream<qdma_axis<24, 0, 0, 0> >& narrow"));
  EXPECT_THAT(code, HasSubstr("out.write(qdma_axis<544, 0, 0, 0>());"));
  EXPECT_THAT(code, HasSubstr("narrow.write(qdma_axis<24, 0, 0, 0>());"));
}

TEST(Rewrite, VitisStreamArraysHaveOneAxisPortPerLane) {
  const auto run = Analyze("axes", R"tapa(
    using Out = tapa::ostreams<int, 2>&;
    void Copy(tapa::istream<int>& in, tapa::ostream<int>& out, int n) {}
    void Top(tapa::istreams<int, 1>&, tapa::istream<int>&, Out, int);
    void Top(tapa::istreams<int, 1>& q, tapa::istream<int>& q_0, Out dst,
             int q_0_tapa) {
      tapa::task().invoke(Copy, q[0], dst[0], q_0_tapa)
                  .invoke(Copy, q_0, dst[1], q_0_tapa);
    }
  )tapa",
                           "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("axes.cpp");
  const std::string axis = "hls::stream<qdma_axis<32, 0, 0, 0> >&";
  EXPECT_THAT(code, HasSubstr("Top(" + axis + ", " + axis + ", " + axis + ", " +
                              axis + ", int)"));
  EXPECT_THAT(code, HasSubstr(axis + " q_0_tapa_tapa, " + axis + " q_0"));
  EXPECT_THAT(code, HasSubstr("void(q_0_tapa_tapa.read());"));
  EXPECT_THAT(code, HasSubstr("#pragma HLS interface axis port = dst_1"));
  EXPECT_THAT(code, HasSubstr("dst_1.write(qdma_axis<32, 0, 0, 0>());"));
}

// Included inside a namespace, the vendor headers' own `hls` namespace
// nests in the user's, and Vitis HLS rejects every `hls::stream` after
// it: the includes go at file scope, ahead of the outermost block.
TEST(Rewrite, VitisStreamHeadersGoAtFileScope) {
  const TreePipelineRun run = Analyze("scoped", R"tapa(
          namespace outer {
          namespace inner {
          void Copy(tapa::istream<int>& in, tapa::ostream<int>& out) {
            out.write(in.read());
          }
          void Top(tapa::istream<int>& in, tapa::ostream<int>& out) {
            tapa::task().invoke(Copy, in, out);
          }
          }  // namespace inner
          }  // namespace outer
        )tapa",
                                      "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const std::string& code = run.files.at("scoped.cpp");
  EXPECT_THAT(code, HasSubstr("hls::stream<qdma_axis<32, 0, 0, 0> >& in"));
  ExpectStreamHeadersBefore(code, "namespace outer {");
}

// A Vitis top's stream argument that reaches a frame port, here through an
// upper task, moves through a ring in device memory: the argument becomes
// the ring's base address, and the ring's registers follow the top's last
// parameter so the host's argument indices stay the parameters'.
TEST(Rewrite, TopFrameArgumentsBecomeRings) {
  constexpr char kRing[] = R"cpp(
#include "ring.h"
    void Turn([[tapa::frame(64)]] tapa::istream<float>& in,
              [[tapa::frame(64)]] tapa::ostream<float>& out, int n) {
      for (int i = 0; i < n * 64; ++i) out.write(in.read());
    }
    void Mid(tapa::istream<float>& in, tapa::ostream<float>& out, int n) {
      tapa::task().invoke((Turn), (in), (out), (n));
    }
    void Top(tapa::istream<float>& rows,
             [[tapa::ring(8)]] tapa::ostream<float>& cols, int n) {
      tapa::task().invoke((Mid), (rows), (cols), (n));
    }
  )cpp";
  const TreePipelineRun run = test_support::RunTreePipeline(
      {{"/proj/src/ring.cpp", kRing},
       {"/proj/src/other.cpp", "#include \"ring.h\"\n"}},
      "Top", {}, {"-std=c++17"},
      {{"/proj/src/ring.h",
        "void Top(tapa::istream<float>& input, "
        "tapa::ostream<float>&, int);\n"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto ports = run.GraphTasks()["Top"]["ports"];
  EXPECT_EQ(ports[0]["ring"], 4);
  EXPECT_EQ(ports[1]["ring"], 8);
  EXPECT_FALSE(ports[2].contains("ring"));
  // Both TUs rewrite the renamed and unnamed parameters identically.
  const auto& header = run.files.at("ring.h");
  EXPECT_THAT(
      header,
      HasSubstr(
          "void Top(uint64_t input_offset, uint64_t, int, "
          "uint32_t input_host_frames, uint32_t& input_kernel_frames, "
          "uint64_t& input_ring_shape, uint32_t, uint32_t&, uint64_t&);"));
  const std::string& code = run.files.at("ring.cpp");
  // The rewrite keeps the source's line break between the parameters.
  EXPECT_THAT(code, HasSubstr("void Top(uint64_t rows_offset,\n"));
  EXPECT_THAT(
      code,
      HasSubstr("uint64_t cols_offset, int n, "
                "uint32_t rows_host_frames, uint32_t& rows_kernel_frames, "
                "uint64_t& rows_ring_shape, uint32_t cols_host_frames, "
                "uint32_t& cols_kernel_frames, uint64_t& cols_ring_shape)"));
  EXPECT_THAT(code, HasSubstr("HLS interface s_axilite port = "
                              "cols_kernel_frames bundle = control"));
  EXPECT_THAT(code, Not(HasSubstr("qdma_axis")));
  EXPECT_THAT(code, Not(HasSubstr("tapa::ring")));

  // Only such an argument has a ring.
  constexpr char kStray[] = R"cpp(
    void Copy(tapa::istream<float>& in, tapa::ostream<float>& out) {
      out.write(in.read());
    }
    void Top([[tapa::ring(8)]] tapa::istream<float>& in,
             tapa::ostream<float>& out) {
      tapa::task().invoke(Copy, in, out);
    }
  )cpp";
  const TreePipelineRun stray =
      Analyze("stray", kStray, "Top", {}, FlowTarget::kXilinxVitis);
  EXPECT_FALSE(stray.ok);
  EXPECT_THAT(stray.builder.errors(),
              ::testing::Contains(
                  HasSubstr("only a stream argument of the top task that "
                            "reaches a frame port has a ring")));
}

// The 32-bit frame counts wrap: the host takes slot `count % S` and the
// RTL steps its slots round-robin, which agree across the wrap only when S
// is a power of two. Anything else would lose a frame there.
TEST(Rewrite, RingSlotsArePowersOfTwo) {
  constexpr char kRingOf[] = R"tapa(
void Turn([[tapa::frame(64)]] tapa::istream<float>& in,
          tapa::ostream<float>& out) {
  out.write(in.read());
}
void Top([[tapa::ring(SLOTS)]] tapa::istream<float>& in,
         tapa::ostream<float>& out) {
  tapa::task().invoke(Turn, in, out);
}
)tapa";
  for (const std::string slots : {"0", "3", "12", "1UL << 31"}) {
    std::string code = kRingOf;
    code.replace(code.find("SLOTS"), 5, slots);
    const TreePipelineRun run =
        Analyze("ring_slots", code, "Top", {}, FlowTarget::kXilinxVitis);
    EXPECT_FALSE(run.ok) << slots;
    ASSERT_EQ(run.builder.errors().size(), 1u) << slots;
    EXPECT_THAT(run.builder.errors().front(),
                HasSubstr("a ring holds a power-of-two number of frames"));
  }
}

constexpr char kAttrs[] = R"cpp(
  void Clear([[tapa::partition("complete")]] int values[4]);
  void Clear([[tapa::partition("complete")]] int values[4]) { values[0] = 0; }
  static void Reset([[tapa::partition("complete")]] int data[4]);
  static void Reset(int data[4]) { Clear(data); }
  float DeclFirst(int);
  inline float DeclFirst(int x) { return x + 1; }
  inline int Second(int);
  int Second(int x) { return x + 2; }
  // Function-level pipeline lowers into the body it is written on.
  [[tapa::pipeline(2, "flp")]] float FnPipelined(float x) { return x + 8; }
  inline float Scale(float x) { return x * 2; }
  float Mix(float a, float b) { return a + b; }
  static float StaticHelper(float x) { return x + 3; }
  // Shares a name with the top task: an overload, and still a helper.
  static float Top(float x) { return x + 6; }
  static inline float StaticInlineHelper(float x) { return x + 4; }
  namespace {
  float AnonHelper(float x) { return x + 5; }
  }  // namespace
  template <typename T>
  inline T Twice(T x) {
    return x + x;
  }
  void AttrTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                unsigned long long n) {
    float buf[64];
    [[maybe_unused, tapa::partition("cyclic", 32)]] float a[32];
    [[tapa::partition("complete", -1, 0)]] float stencil[3][3];  // dim 0 = all
    [[tapa::storage("RAM_2P", "URAM")]] static float local_c[128];
    [[tapa::aggregate]] float tmpv[4];
    [[tapa::bind_op("add", "dsp")]] float acc = 0;
    [[tapa::array_map("local_A", 128, "horizontal")]] float local_A_ping[64];
    [[tapa::array_map("local_B")]] float local_B_pong[64];
    // One spelling announcing two declarators: one pragma each, one removal.
    [[tapa::aggregate]] float x0[8], x1[8];
    [[tapa::tripcount(1, 800)]] for (unsigned long long i = 0; i < n; ++i)
      out.write(mem[i]);
    [[tapa::flatten]] for (int i = 0; i < 4; ++i)
      buf[i] = 0;
    [[tapa::latency(2, 2)]] for (int i = 0; i < 8; ++i)
      buf[i] += 1;
    [[tapa::latency(0, 0)]] for (int i = 0; i < 8; ++i)
      buf[i] -= 1;
    [[tapa::flatten(false)]] for (int i = 0; i < 4; ++i)
      buf[i] *= 3;
    [[tapa::dependence("v", "", "inter", "RAW", 1, 6)]] for (int i = 0; i < 4;
                                                             ++i)
      buf[i] += 4;
#define READ_AFTER_WRITE \
    [[using tapa: dependence("buf", "", "inter", "RAW", 1, 3)]]
    READ_AFTER_WRITE for (int i = 3; i < 8; ++i) buf[i] += buf[i - 3];
    [[tapa::dependence("w", "", "intra", "", 1)]] for (int i = 0; i < 4; ++i)
      buf[i] += 5;
    [[tapa::dependence("local_c", "", "inter")]]
    for (int i = 0; i < 8; ++i)
      local_c[i] = buf[i];
    [[tapa::balance]] for (int i = 0; i < 8; ++i)
      buf[i] *= 2;
    // 0 disables pipelining, as flatten(false) disables flattening; the
    // bare spelling still asks for the vendor's default interval.
    [[tapa::pipeline(false)]] for (int i = 0; i < 4; ++i)
      buf[i] -= 2;
    [[tapa::pipeline]] for (int i = 0; i < 4; ++i)
      buf[i] += 7;
    // A region attribute on an `if`: the vendor pragma it migrates from sat
    // inside the braces, so it has to lower there too.
    [[tapa::latency(1, 1)]] if (n > 0) {
      buf[0] += 1;
      buf[1] += 2;
    }
  }
  void Top(tapa::mmap<const float> mem, tapa::ostream<float>& out,
           unsigned long long n) {
    tapa::task().invoke(AttrTask, mem, out, n);
  }
)cpp";

TEST(Rewrite, StmtAttrsLowerToPragmas) {
  const std::string code = Rewrite("attrs", kAttrs);
  // An `if` region takes the pragma INSIDE its braces: before the `if`
  // would hand the constraint to the enclosing region instead. The
  // pragma's synthetic lead line sits between the `{` and the pragma.
  const auto open = code.find("if (n > 0) {");
  ASSERT_NE(open, std::string::npos) << code;
  const auto latency = code.find("#pragma HLS latency min = 1 max = 1");
  const auto close = code.find('}', open);
  EXPECT_LT(open, latency) << code;
  EXPECT_LT(latency, close) << code;
  EXPECT_NE(close, std::string::npos) << code;
  EXPECT_THAT(code, HasSubstr("HLS pipeline off"));
  // The function-level form lowers into the body; leaving the raw
  // attribute would hand `[[tapa::pipeline]]` to the vendor compiler.
  EXPECT_THAT(code, HasSubstr("HLS pipeline style = flp II = 2"));
  EXPECT_THAT(code, Not(HasSubstr("tapa::pipeline")));

  // A one-statement loop takes _Pragma in its body. A compound body
  // takes #pragma instead.
  constexpr const char* kLoopPragmas[] = {
      "pipeline",  // The bare form uses the vendor's default interval.
      "loop_tripcount min = 1 max = 800",
      "loop_flatten",
      "latency min = 2 max = 2",
      // Zero bounds mean combinational logic.
      "latency min = 0 max = 0",
      "loop_flatten off",
      ("dependence variable = v type = inter direction = RAW dependent = true "
       "distance = 6"),
      ("dependence variable = buf type = inter direction = RAW dependent = "
       "true "
       "distance = 3"),
      "dependence variable = w type = intra dependent = true",
      "dependence variable = local_c type = inter dependent = false",
      "expression_balance",
  };
  for (const auto* pragma : kLoopPragmas)
    EXPECT_THAT(code,
                HasSubstr(std::string("_Pragma(\"HLS ") + pragma + "\")"));
  EXPECT_THAT(code, Not(HasSubstr("tapa::tripcount")));
  EXPECT_THAT(code, Not(HasSubstr("tapa::dependence")));
}

TEST(Rewrite, UsingTapaListsLowerWithTheirSharedPrefix) {
  constexpr char kCode[] = R"tapa(
    #define SCOPE(word) word
    [[using tapa: pipeline, target("hls")]]
    void Top(int n) {
      [[maybe_unused]] [[SCOPE(using) tapa: partition("complete"), storage("RAM")]]
      int values[4];
      [[using tapa: pipeline]] for (int i = 0; i < 4; ++i) { values[i] = n; }
    }
  )tapa";
  const auto code = Rewrite("attribute_scope", kCode);
  EXPECT_THAT(code, Not(HasSubstr("using")));
  EXPECT_THAT(code, HasSubstr("[[maybe_unused]]"));
  EXPECT_THAT(code, HasSubstr("HLS array_partition variable = values"));
  EXPECT_THAT(code, HasSubstr("HLS bind_storage variable = values"));
  EXPECT_THAT(code, HasSubstr("HLS pipeline"));
}

TEST(Rewrite, DeclAttrsAndInlineRuleLowerToPragmas) {
  const std::string code = Rewrite("attrs", kAttrs);
  constexpr const char* kDeclarations[] = {
      "#pragma HLS array_partition variable = values type = complete",
      "[[maybe_unused]] float a[32]",
      "#pragma HLS array_partition variable = a type = cyclic factor = 32",
      // A dim-only partition must omit the factor sentinel. Emitting
      // it as a factor would silently partition dimension 1.
      "#pragma HLS array_partition variable = stencil type = complete dim = 0",
      "#pragma HLS bind_storage variable = local_c type = RAM_2P impl = URAM",
      "#pragma HLS aggregate variable = tmpv",
      "#pragma HLS bind_op variable = acc op = add impl = dsp",
      ("#pragma HLS array_map variable = local_A_ping instance = local_A "
       "offset "
       "= 128 horizontal"),
      // The minimal form ends immediately after the instance name.
      "#pragma HLS array_map variable = local_B_pong instance = local_B\n",
      "#pragma HLS aggregate variable = x0",
      "#pragma HLS aggregate variable = x1",
  };
  for (const auto* text : kDeclarations) EXPECT_THAT(code, HasSubstr(text));
  EXPECT_THAT(code, Not(HasSubstr("tapa::partition")));
  EXPECT_THAT(code, Not(HasSubstr("tapa::storage")));

  constexpr const char* kHelpers[] = {
      "__attribute__((always_inline)) inline float Scale",
      // An inline declaration makes the definition inline too, keeping
      // always_inline legal across redeclarations.
      " __attribute__((always_inline)) inline float DeclFirst",
      " __attribute__((always_inline)) inline int Second",
      "#pragma HLS inline\n",
      // Even internal helpers need an explicit inline policy.
      "__attribute__((noinline)) float Mix",
      "__attribute__((noinline)) static float StaticHelper",
      "__attribute__((always_inline)) static inline float StaticInlineHelper",
      "__attribute__((noinline)) float AnonHelper",
      // This overload shares a task name but is still a helper.
      "__attribute__((noinline)) static float Top",
      "#pragma HLS inline off\n",
      // The attribute follows the template header. The inline keyword
      // may stay on a separate line.
      "> __attribute__((always_inline))",
      "inline T Twice",
  };
  for (const auto* text : kHelpers) EXPECT_THAT(code, HasSubstr(text));
}

TEST(Rewrite, WidePragmaStringsAreDiagnosed) {
  for (const std::string attr : {
           R"(pipeline(L"flp"))",
           R"(dependence("v", "", "inter", "RAW", 1, u"DISTANCE"))",
       }) {
    const std::string code = "void Top() { int v[4]; [[tapa::" + attr +
                             "]] for (int i=0; i<4; ++i) v[i] = i; }";
    const auto run = Analyze("wide", code);
    EXPECT_FALSE(run.ok) << attr;
    ASSERT_FALSE(run.diags.empty()) << attr;
    EXPECT_THAT(run.diags.front(), HasSubstr("narrow string literal"));
  }
}

TEST(Rewrite, InvalidPartitionArgumentsAreDiagnosed) {
  const auto reject = [](const std::string& args, const char* diagnostic) {
    const std::string code = "#define PART [[tapa::partition(" + args +
                             ")]]\n"
                             "void Top() { PART int values[16]; }";
    const auto run = Analyze("partition", code);
    EXPECT_FALSE(run.ok) << args;
    ASSERT_FALSE(run.diags.empty()) << args;
    EXPECT_THAT(run.diags.front(), HasSubstr(diagnostic));
  };
  constexpr char kRange[] =
      "requires integer constant between -1 and 2147483647";
  reject(R"("bogus")", "does not accept 'bogus'");
  reject(R"("cyclic", -7)", kRange);
  reject(R"("cyclic", static_cast<__int128>(1) << 100)", kRange);
  // Only -1 skips the factor. Zero selects all dimensions in the next slot.
  reject(R"("complete", 0, 0)", "complete partitioning takes no factor");
}

// A declaration has no body to lower a function-level pipeline into;
// the rewrite rejects it where it is written instead of letting the raw
// text reach the vendor.
TEST(Rewrite, PipelineOnDeclarationIsRejected) {
  const TreePipelineRun run = Analyze("pipedecl", R"tapa(
          [[tapa::pipeline(2)]] void Task(tapa::ostream<float>& out);
          void Task(tapa::ostream<float>& out) { out.write(1.f); }
          void Top(tapa::ostream<float>& out) { tapa::task().invoke(Task, out); }
        )tapa");
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << run.json;
  EXPECT_THAT(run.diags.front(), HasSubstr("on a function declaration"));

  const auto late = Analyze("late", R"cpp(
    void Top() {}
#define PIPELINE [[tapa::pipeline(2)]]
    PIPELINE void Top();
  )cpp");
  EXPECT_FALSE(late.ok);
  EXPECT_THAT(late.diags,
              ::testing::Contains(HasSubstr("on a function declaration")));

  for (const std::string attr :
       {"[[ta\\\npa::pipeline]]", "__attribute__((__tapa_pipeline__))"}) {
    const auto invalid = Analyze(
        "unsupported", "#define BAD " + attr + "\nvoid Top(){ BAD int x; }");
    EXPECT_FALSE(invalid.ok) << attr;
    EXPECT_THAT(invalid.diags, ::testing::Contains(HasSubstr("pipeline")));
  }
}

TEST(Rewrite, LowerTaskGetsFifoPragmas) {
  const auto& code = RewriteVadd();

  // istream ports get ap_fifo interface + peek pragmas and empty() stubs.
  EXPECT_THAT(code, HasSubstr("#pragma HLS interface ap_fifo port = a._"));
  EXPECT_THAT(code, HasSubstr("#pragma HLS interface ap_fifo port = a._peek"));
  EXPECT_THAT(code, HasSubstr("void(a._.empty());"));
  // ostream port gets a full() stub.
  EXPECT_THAT(code, HasSubstr("void(c._.full());"));
  // The pipeline-free loop body stays; the task keeps its computation.
  EXPECT_THAT(code, HasSubstr("a.read()"));
}

TEST(Rewrite, EmitsGuardsAndExactRewrittenStubs) {
  const auto& code = RewriteVadd();

  EXPECT_THAT(code, HasSubstr("#ifdef TAPA_TASK_DEF_Add"));
  EXPECT_THAT(code, HasSubstr("#else\n"
                              "void Add(tapa::istream<float>& a, "
                              "tapa::istream<float>& b,"));
  EXPECT_THAT(code, HasSubstr("#ifdef TAPA_TASK_DEF_VecAdd"));
  // The else-branch stub drops the mmap typedef spelling for the offset
  // form.
  EXPECT_THAT(code, Not(HasSubstr("void VecAdd(tapa::mmap<const float> a")));

  // The upper task's mmap-to-offset rewrite is byte-identical in the full
  // definition and the else-branch declaration: one signature spelling,
  // exactly two occurrences.
  constexpr llvm::StringLiteral kTopSignature(
      "void VecAdd(uint64_t a_offset, uint64_t b_offset,");
  EXPECT_EQ(llvm::StringRef(code).count(kTopSignature), 2u) << code;
}

TEST(Rewrite, UpperTaskBecomesShellWithOffsets) {
  const auto& code = RewriteVadd();

  // mmap parameters are lowered to uint64 offsets in the signature.
  EXPECT_THAT(code, HasSubstr("uint64_t a_offset"));
  // The body is replaced by an interface shell (no task() / invoke left).
  EXPECT_THAT(code, Not(HasSubstr(".invoke(")));
  // Middle-level scalar/offset ports get ap_none register pragmas.
  EXPECT_THAT(code, HasSubstr("#pragma HLS interface ap_none port = a_offset"));
  EXPECT_THAT(code, HasSubstr("#pragma HLS interface ap_none port = n"));

  const std::string forwarded = Rewrite("forward_async", R"tapa(
void Leaf(tapa::async_mmap<int>& mem) {}
void Forward(tapa::async_mmap<int>& addr) { tapa::task().invoke(Leaf, addr); }
)tapa",
                                        "Forward");
  EXPECT_THAT(forwarded, HasSubstr("void Forward(uint64_t addr_offset) {\n"
                                   "#pragma HLS interface ap_none port = "
                                   "addr_offset register\n"));
  EXPECT_THAT(forwarded,
              HasSubstr("reinterpret_cast<volatile uint8_t&>(addr_offset)"));
  // Only the leaf's data FIFOs, including its peek copy, must preserve
  // memory element layout. Control channels retain their bit packing.
  for (const auto* fifo : {"read_data._", "read_data._peek", "write_data._"})
    EXPECT_THAT(forwarded, HasSubstr(std::string("aggregate variable = mem.") +
                                     fifo + " compact=none"));
  EXPECT_EQ(llvm::StringRef(forwarded).count("compact=none"), 3u);
}

TEST(Rewrite, GeneratedControlsPreserveExistingParameterNames) {
  const auto run = Analyze("controls", R"tapa(
void Leaf(tapa::mmap<int> m, [[tapa::frame(4)]] tapa::istream<int>& in) {}
void Top(tapa::mmap<int> a, int a_offset, int, tapa::istreams<int, 1>&, tapa::istream<int>&, int);
void Top([[tapa::aggregate]] tapa::mmap<int> mem, int mem_offset, int mem_offset_tapa,
         tapa::istreams<int, 1>& q_ring_shape,
         tapa::istream<int>& q, int q_kernel_frames) {
  tapa::task().invoke(Leaf, mem, q);
}
)tapa",
                           "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("controls.cpp");
  EXPECT_THAT(code,
              HasSubstr("void Top(uint64_t a_offset_tapa, int a_offset, int, "
                        "hls::stream<qdma_axis<32, 0, 0, 0> >&, "
                        "uint64_t, int, uint32_t, uint32_t&, uint64_t&);"));
  EXPECT_THAT(code, HasSubstr("uint64_t mem_offset_tapa_tapa, int mem_offset, "
                              "int mem_offset_tapa"));
  EXPECT_THAT(
      code,
      HasSubstr(
          "uint64_t q_offset, int q_kernel_frames, uint32_t q_host_frames, "
          "uint32_t& q_kernel_frames_tapa, uint64_t& q_ring_shape)"));
  EXPECT_THAT(code, HasSubstr("aggregate variable = mem_offset_tapa_tapa"));
  EXPECT_THAT(code, HasSubstr("port = q_kernel_frames_tapa bundle = control"));
  EXPECT_THAT(code, HasSubstr("q_kernel_frames_tapa = 0;"));
  EXPECT_THAT(code, HasSubstr("uint8_t&>(mem_offset_tapa_tapa)"));
  EXPECT_EQ(run.GraphTasks()["Top"]["ports"][0]["name"], "mem");
}

TEST(Rewrite, NumberedMemoryChannelsKeepDistinctAddresses) {
  const auto run = Analyze("channels", R"tapa(
using Bank = tapa::mmap<int>;
using Group = tapa::mmaps<int, 1>;
void Copy(Bank x, Bank y) {}
void Sink(Bank x, [[tapa::frame(4)]] tapa::istream<int>& q) {}
void Top(Bank a_0, Bank a_0_tapa, Group a,
         Group b, Bank b_0, Group b_0_tapa,
         Group c, Bank c_0, int c_0_tapa_offset, tapa::mmaps<int, 0> c_0_tapa,
         tapa::hmap<int, 2, 1024> q, tapa::istream<int>& q_1) {
  tapa::task().invoke(Copy, a, a_0).invoke(Copy, a_0_tapa, b)
      .invoke(Copy, b_0, b_0_tapa).invoke(Copy, c, c_0).invoke(Sink, q, q_1);
}
)tapa",
                           "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("channels.cpp");
  EXPECT_THAT(code,
              HasSubstr("void Top(uint64_t a_0_tapa_tapa_offset, "
                        "uint64_t a_0_tapa_offset, uint64_t a_0_offset,"));
  EXPECT_THAT(code,
              HasSubstr("uint64_t b_0_offset, uint64_t b_0_tapa_tapa_offset, "
                        "uint64_t b_0_tapa_0_offset,"));
  EXPECT_THAT(code,
              HasSubstr("uint64_t c_0_offset, uint64_t c_0_tapa_offset_tapa, "
                        "int c_0_tapa_offset"));
  EXPECT_THAT(
      code,
      HasSubstr("uint64_t q_1_offset, uint64_t q_1_tapa_offset, "
                "uint32_t q_1_tapa_host_frames, uint32_t& "
                "q_1_tapa_kernel_frames, uint64_t& q_1_tapa_ring_shape)"));
  const auto args = run.GraphTasks()["Top"]["tasks"]["Copy"][0]["args"];
  EXPECT_EQ(args["x"]["arg"], "a[0]");
  EXPECT_EQ(args["y"]["arg"], "a_0");
}

// A replaced body has no usable source offset inside it. Signature
// pragmas belong in the generated shell, before its dummy accesses.
TEST(Rewrite, UpperSignaturePragmasStayInsideGeneratedBodies) {
  const auto code = Rewrite("shell_attrs", R"tapa(
struct Config { int n; };
void Leaf(Config cfg) {}
void Other([[tapa::aggregate]] Config hidden) { tapa::task().invoke(Leaf, hidden); }
template<int K> void Middle(Config);
template<> [[tapa::pipeline(3)]]
void Middle<1>([[tapa::aggregate]] Config inner) { tapa::task().invoke(Leaf, inner); }
#define FORWARD { tapa::task().invoke(Middle<1>, mid); }
[[tapa::pipeline(2)]] void Forward([[tapa::aggregate]] Config mid) FORWARD
[[tapa::pipeline(1)]] void Top([[tapa::aggregate]] Config outer) {
  tapa::task().invoke(Forward, outer);
}
)tapa",
                            "Top");
  const char* names[] = {"outer", "mid", "inner"};
  for (int ii = 1; ii <= 3; ++ii) {
    const std::string name = names[ii - 1];
    const auto aggregate = code.find("HLS aggregate variable = " + name);
    const auto pipeline = code.find("HLS pipeline II = " + std::to_string(ii));
    const auto access =
        code.find("reinterpret_cast<volatile uint8_t&>(" + name + ")");
    EXPECT_LT(aggregate, pipeline) << code;
    EXPECT_LT(pipeline, access) << code;
    EXPECT_NE(access, std::string::npos) << code;
  }
  EXPECT_THAT(code, Not(HasSubstr("HLS aggregate variable = hidden")));
  EXPECT_THAT(code, Not(HasSubstr("[[tapa::")));
}

// A declaration may leave its parameters unnamed. The offset rename used
// to land on the token after the type, the comma, and rewrite
// `void Mid(tapa::mmap<int>, int);` into `void Mid(uint64_t_offset int);`.
TEST(Rewrite, UnnamedDeclarationParametersStayUnnamed) {
  const std::string code = Rewrite("unnamed", R"tapa(
void Leaf(tapa::mmap<int> m, int n) {}
void Mid(tapa::mmap<int>, tapa::mmaps<int, 2>, int);
void Mid(tapa::mmap<int> m, tapa::mmaps<int, 2> ms, int n) {
  tapa::task().invoke(Leaf, m, n).invoke<0, 2>(Leaf, ms, n);
}
)tapa",
                                   "Mid");
  EXPECT_THAT(code, HasSubstr("void Mid(uint64_t, uint64_t, uint64_t, int);"));
  EXPECT_THAT(code,
              HasSubstr("void Mid(uint64_t m_offset, uint64_t ms_0_offset, "));
}

// Empty arrays pass through whole and never occupy an argument slot.
// The stubs and declarations must consume exactly the same separators.
TEST(Rewrite, EmptyArraysHaveNoPlaceholderArguments) {
  const auto run = Analyze("empty_arrays", R"tapa(
using Empty = tapa::mmaps<int, 0>;
using Inputs = tapa::istreams<int, 0>;
#define NONE(T,x) [[tapa::aggregate]] T x
void Leaf(int n) {}
void Mid(Empty,int,Inputs&,Empty);
void Mid(NONE(Empty,a),int n,NONE(Inputs&,b),NONE(Empty,c)) {
  tapa::task().invoke(Leaf, n);
}
void Top(Empty a, int n, Inputs& b, Empty c) {
  tapa::task().invoke(Mid, a, n, b, c);
}
)tapa",
                           "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("empty_arrays.cpp");
  EXPECT_THAT(code, Not(HasSubstr("#error")));
  EXPECT_THAT(code, Not(HasSubstr("Inputs&")));
  EXPECT_THAT(code, HasSubstr("void Mid(int);"));
  EXPECT_THAT(code, HasSubstr("void Mid(int n) {"));
  EXPECT_THAT(code, HasSubstr("void Mid(int n) ;"));
}

TEST(Rewrite, UnreachableTaskIsStrippedLikeOtherTasks) {
  const auto& code = RewriteVadd();

  // UnusedTask is unreachable from the top, but its body still invokes
  // sub-tasks with mmap args; it must be stripped to its rewritten
  // signature or the uint64_t sub-task signatures no longer type-check.
  EXPECT_THAT(code, HasSubstr("UnusedTask(uint64_t a_offset"));
  EXPECT_THAT(code, Not(HasSubstr(".invoke(")));
}

// A forward declaration is rewritten for itself only. A template task's
// used to be guarded like its definition, and an unreachable upper task's
// signature, renamed once per declaration, ended up `m_offset_offset`.
TEST(Rewrite, ForwardDeclarationsAreRewrittenOnce) {
  const std::string code = Rewrite("forward", R"tapa(
template <int K>
void Scale(tapa::istream<int>& in, tapa::ostream<int>& out);
template <int K>
void Scale(tapa::istream<int>& in, tapa::ostream<int>& out) {
  out.write(in.read() * K);
}
void Fill(tapa::mmap<int> m) {}
void Other(tapa::mmap<int> m);
void Other(tapa::mmap<int> m) { tapa::task().invoke(Fill, m); }
void Top(tapa::istream<int>& in, tapa::ostream<int>& out) {
  tapa::task().invoke(Scale<2>, in, out);
}
)tapa",
                                   "Top");
  EXPECT_THAT(code,
              HasSubstr("\ntemplate <int K>\nvoid Scale(tapa::istream<int>& "
                        "in, tapa::ostream<int>& out);\n"));
  EXPECT_THAT(code, Not(HasSubstr("tapa::ostream<int>& out)\n#else")));
  EXPECT_THAT(code, HasSubstr("void Other(uint64_t m_offset);"));
  EXPECT_THAT(code, Not(HasSubstr("m_offset_offset")));
}

TEST(Rewrite, SharedWrapperDoesNotRequireALaterTypeAlias) {
  const std::string types = R"tapa(
    namespace device {
      class Box {
        struct Hidden { int n; };
       public:
        using Token = Hidden;
      };
      using Token = Box::Token;
    }
  )tapa";
  const std::string leaf = R"tapa(
    namespace device {
      using Value = int;
      template <int N>
      [[tapa::target("ignore")]]
      void Forward(tapa::ostream<Value>& out, Token token) { out.write(N); }
    }
  )tapa";
  const std::string top = R"tapa(
    namespace app {
      using Value = float;
      inline void Top(tapa::ostream<int>& x, device::Token key) {
        tapa::task().invoke(::device::Forward<4>, x, key);
      }
    }
  )tapa";
  const auto run = test_support::RunTreePipeline(
      {{"/proj/first.cpp", types + "#include \"leaf.h\"\n#include \"top.h\"\n"},
       {"/proj/second.cpp", types + R"tapa(
          namespace device {
            using Number = int;
            using PublicToken = Token;
            template <int N> void Forward(tapa::ostream<Number>&, PublicToken);
          }
          #include "top.h"
          #include "leaf.h"
        )tapa"}},
      "Top", {}, {"-std=c++17"},
      {{"/proj/leaf.h", leaf}, {"/proj/top.h", top}});
  ASSERT_TRUE(run.ok);
  // The common alias keeps the private record accessible in both files.
  const auto& code = run.files.at("top.h");
  EXPECT_THAT(code, HasSubstr("ostream<int> & out, ::device::Token token) {"));
  EXPECT_THAT(code, HasSubstr("out.write(::std::remove_reference_t<int>());"));
}

// Clang gives every element of an expanded pack the same source name.
// The graph, invoke bindings and concrete HLS wrapper need distinct ports.
TEST(Rewrite, ExpandedPacksHaveDistinctPorts) {
  const auto run = Analyze("packs", R"tapa(
template <class... T>
void Leaf(int values_1, tapa::istream<T>&... values, int sep,
          tapa::ostream<T>&... rhs, int tail) {}
void Top(tapa::istream<int>& a, tapa::istream<int>& b,
         tapa::ostream<int>& c, tapa::ostream<int>& d) {
  tapa::task().invoke(Leaf<int, int>, 7, a, b, 3, c, d, 4);
}
)tapa");
  ASSERT_TRUE(run.ok);
  const auto& children = run.Upper("Top").instances;
  ASSERT_EQ(children.size(), 1u);
  const auto& [leaf, calls] = *children.begin();
  ASSERT_EQ(calls.size(), 1u);
  const auto tasks = run.GraphTasks();
  const auto& args =
      tasks.at("Top").at("tasks").at(leaf->name).at(0).at("args");
  const auto& ports = leaf->ports;
  ASSERT_EQ(ports.size(), 7u);
  ASSERT_EQ(calls.front().args.size(), ports.size());
  ASSERT_EQ(args.size(), ports.size());
  EXPECT_EQ(args.at(ports[1].name).at("arg"), "a");
  EXPECT_EQ(args.at(ports[2].name).at("arg"), "b");
  EXPECT_EQ(args.at(ports[4].name).at("arg"), "c");
  EXPECT_EQ(args.at(ports[5].name).at("arg"), "d");
  const auto& code = run.files.at("packs.cpp");
  EXPECT_THAT(
      code, HasSubstr("Leaf<int, int>(values_1, tapa_values_1, values_2, sep, "
                      "rhs_4, rhs_5, tail);"));
  EXPECT_THAT(code, HasSubstr("ap_fifo port = tapa_values_1._"));
}

// An explicit specialization of a leaf template task is a task body of
// its own, next to the primary template it specializes: guarded under its
// own define with the task's interface preamble, and reached through the
// same mangled wrapper as an implicit specialization. It used to be
// rejected as a redefinition of the primary, or, without a defined
// primary, rewritten as a non-inlined helper.
TEST(Rewrite, ExplicitlySpecializedLeafIsATaskBody) {
  const TreePipelineRun run = Analyze("explicit_leaf", R"tapa(
template <int K>
void Scale(tapa::istream<int>& in, tapa::ostream<int>& out) {
  out.write(in.read() * K);
}
template <>
void Scale<2>(tapa::istream<int>& in, tapa::ostream<int>& out) {
  out.write(in.read() << 1);
}
void Top(tapa::istream<int>& in, tapa::ostream<int>& out) {
  tapa::stream<int> mid;
  tapa::task().invoke(Scale<2>, in, mid).invoke(Scale<3>, mid, out);
}
)tapa");
  ASSERT_TRUE(run.ok);
  std::map<std::string, std::string> readable;
  const auto tasks = run.GraphTasks();
  for (const auto& [name, task] : tasks.items()) {
    readable[task["readable_name"].get<std::string>()] = name;
  }
  ASSERT_EQ(readable.count("Scale<2>"), 1u) << run.json;
  ASSERT_EQ(readable.count("Scale<3>"), 1u) << run.json;
  const std::string& code = run.files.at("explicit_leaf.cpp");
  const size_t guard =
      code.find("#ifdef " + TaskGuardDefine(readable["Scale<2>"]) + "\n");
  const size_t body = code.find("template <>\nvoid Scale<2>(");
  const size_t preamble = code.find("#pragma HLS interface ap_fifo", body);
  const size_t write = code.find("out.write(in.read() << 1)");
  // A line directive can separate the fallback from its declaration.
  const size_t fallback = code.find("#else", body);
  const size_t stub = code.find(
      "template <>\nvoid Scale<2>(tapa::istream<int>& in, "
      "tapa::ostream<int>& out) ;\n#endif");
  ASSERT_NE(guard, std::string::npos) << code;
  EXPECT_LT(guard, body) << code;
  EXPECT_LT(preamble, write) << code;
  EXPECT_LT(write, fallback) << code;
  EXPECT_LT(fallback, stub) << code;
  EXPECT_NE(stub, std::string::npos) << code;
  EXPECT_THAT(code, Not(HasSubstr("noinline")));
  EXPECT_THAT(code, HasSubstr("void " + readable["Scale<2>"] + "("));
  EXPECT_THAT(code, HasSubstr("  ::Scale<2>(in, out);"));
}

// An explicitly specialized upper task: the specialization keeps its
// signature (rewritten, it would specialize nothing) and gives up its body,
// and its mangled wrapper is the shell every upper task has, memory ports
// as base addresses.
TEST(Rewrite, ExplicitlySpecializedUpperIsAShellWrapper) {
  const TreePipelineRun run = Analyze("explicit_upper", R"tapa(
void Fill(tapa::mmap<int> m, tapa::ostream<int>& out) {}
template <int K>
void Load(tapa::mmap<int> m, tapa::ostream<int>& out);
template <>
void Load<0>(tapa::mmap<int> m, tapa::ostream<int>& out) {
  tapa::task().invoke(Fill, m, out);
}
void Top(tapa::mmap<int> m, tapa::ostream<int>& out) {
  tapa::task().invoke(Load<0>, m, out);
}
)tapa");
  ASSERT_TRUE(run.ok);
  std::string load;
  const auto tasks = run.GraphTasks();
  for (const auto& [name, task] : tasks.items()) {
    if (task["readable_name"] == "Load<0>") load = name;
  }
  ASSERT_FALSE(load.empty()) << run.json;
  const std::string& code = run.files.at("explicit_upper.cpp");
  EXPECT_THAT(code, HasSubstr("template <>\nvoid Load<0>(tapa::mmap<int> m, "
                              "tapa::ostream<int>& out) ;"));
  EXPECT_THAT(code, Not(HasSubstr(".invoke(Fill")));
  const size_t wrapper = code.find(
      "void " + load + "(uint64_t m_offset, tapa::ostream<int> & out)");
  ASSERT_NE(wrapper, std::string::npos) << code;
  EXPECT_LT(code.find("#ifdef " + TaskGuardDefine(load)), wrapper) << code;
  EXPECT_NE(
      code.find("HLS interface ap_none port = m_offset register", wrapper),
      std::string::npos)
      << code;
  EXPECT_EQ(code.find("Load<0>(m", wrapper), std::string::npos) << code;
}

// A macro leaves no literal attribute in the mirror. Clang must diagnose
// an invalid subject before dropping the annotation.
TEST(Rewrite, AttrThatCannotLowerIsAnError) {
  for (const auto* code : {
           R"(#define BAD [[tapa::partition("complete")]]
              BAD void Top() {})",
           R"(#define BAD [[tapa::tripcount(1,4)]]
              void Top(BAD int n) {})"}) {
    const auto run = Analyze("subject", code);
    EXPECT_FALSE(run.ok);
    EXPECT_THAT(run.diags, ::testing::Contains(HasSubstr("only applies to")));
  }
}

// Attribute brackets and namespace separators are token sequences, so
// whitespace may separate them; an attribute list may also put an unrelated
// attribute before the TAPA one. None of those C++ spellings may hide a
// directive that the vendor would ignore.
TEST(Rewrite, AttrWhitespaceAndListsDoNotHideALeak) {
  struct Case {
    const char* name;
    const char* attr;
    unsigned line;
  };
  const std::vector<Case> cases = {
      {"spaced", "[ [ tapa :: partition(\"complete\") ] ]", 1},
      {"splice", "[[ta\\\npa::partition(\"complete\")]]", 1},
      {"gnu", "__attribute__((__tapa_partition__(\"complete\")))", 1},
      {"multiline", R"tapa([
  [
    tapa
    ::
    partition("complete")
  ]
])tapa",
       3},
      {"combined", R"tapa([[maybe_unused,
  tapa :: partition("complete")]])tapa",
       2},
      {"shared", R"tapa([[using
  tapa /* shared */ : partition("complete")]])tapa",
       2},
  };
  unsigned source_prefix_lines = 0;
  for (const Case& test : cases) {
    // A function type has no body to hold a parameter pragma. Reuse the
    // file name so a report in one run cannot silence subsequent runs.
    const auto run = Analyze("leak", std::string("using Callback = void(") +
                                         test.attr + " float*); void Top() {}");
    EXPECT_FALSE(run.ok) << test.name;
    ASSERT_EQ(run.diags.size(), 1u) << test.name << ": " << run.json;
    EXPECT_THAT(run.diags.front(), HasSubstr("[[tapa::partition]]"))
        << test.name << ": " << run.diags.front();
    const size_t line_begin = run.diags.front().find("(line ");
    ASSERT_NE(line_begin, std::string::npos) << test.name;
    const unsigned line = std::stoul(run.diags.front().substr(line_begin + 6));
    ASSERT_GE(line, test.line) << test.name;
    const unsigned prefix = line - test.line;
    if (source_prefix_lines == 0) source_prefix_lines = prefix;
    EXPECT_EQ(prefix, source_prefix_lines) << test.name;
  }
}

// A qualified name inside another attribute's balanced argument tokens is an
// expression, not an attribute-list entry of its own.
TEST(Rewrite, TapaNameInsideAnotherAttrArgumentIsNotALeak) {
  constexpr char kNested[] = R"tapa(
    namespace tapa {
    constexpr int partition = 16;
    constexpr int alignment(int, int value) { return value; }
    }
    [[gnu::aligned(tapa::alignment(0, tapa::partition))]] int aligned_value;
    void Leaf(tapa::istream<int>& in) { in.read(); }
    void Top(tapa::istream<int>& in) { tapa::task().invoke(Leaf, in); }
  )tapa";
  const TreePipelineRun run = Analyze("nested_attr", kNested);
  EXPECT_TRUE(run.ok);
}

// A C++14 digit separator is no character literal: blanking from it to
// the next quote used to hide a leaked attribute in between.
TEST(Rewrite, DigitSeparatorsDoNotHideALeak) {
  const auto run = Analyze("separator", R"tapa(
    constexpr int kLow = 1'000;
    [[tapa::target("ignore")]] void Leaf() = delete;
    constexpr int kHigh = 2'000;
    constexpr char kQuote = u8'q';
    void Top() {}
  )tapa");
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << run.json;
  EXPECT_THAT(run.diags.front(), HasSubstr("[[tapa::target]]"));
}

// `[[tapa::target]]` takes the values `--target TASK:TARGET` does; `hls` builds
// the task in the design's flow, and a retired flow value is an error.
TEST(Rewrite, TargetTakesTheCliMappingValues) {
  constexpr char kHls[] = R"cpp(
    [[tapa::target("hls")]] void Copy(tapa::istream<float>& in,
                                      tapa::ostream<float>& out) {
      out.write(in.read());
    }
    void CopyTop(tapa::istream<float>& in, tapa::ostream<float>& out) {
      tapa::task().invoke(Copy, in, out);
    }
  )cpp";
  const TreePipelineRun hls = Analyze("hls", kHls, "CopyTop");
  EXPECT_TRUE(hls.ok);

  const std::string retired = std::string(kHls).replace(
      std::string(kHls).find("\"hls\""), 5, "\"xilinx_vitis\"");
  const TreePipelineRun run = Analyze("retired_target", retired, "CopyTop");
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_THAT(run.diags.front(),
              HasSubstr("unknown TAPA target 'xilinx_vitis'; use hls, aie or "
                        "ignore"));
}

// `[[tapa::target]]` does not inherit across redeclarations, and a header
// declaring a task is where a multi-file design writes it: written there
// only, it used to be ignored, and the task was synthesized from its
// software model. A Vitis top's declaration must also lose the text, which
// would otherwise precede its `extern "C"`.
TEST(Rewrite, TargetOnADeclarationApplies) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {{"/proj/src/decl.cpp", R"cpp(
#include "decl.h"
          void Model(tapa::istream<float>& in, tapa::ostream<float>& out) {
            out.write(in.read());
          }
          void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {
            tapa::task().invoke(Model, in, out);
          }
        )cpp"}},
      "Top", {}, {"-std=c++17"},
      {{"/proj/src/decl.h", R"cpp(
          [[tapa::target("ignore")]] void Model(tapa::istream<float>& in,
                                                tapa::ostream<float>& out);
          [[tapa::target("hls")]] void Top(tapa::istream<float>& in,
                                           tapa::ostream<float>& out);
        )cpp"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  EXPECT_EQ(run.GraphTasks()["Model"]["synth"], "ignore");
  EXPECT_THAT(run.files.at("decl.h"), Not(HasSubstr("tapa::target")));

  const auto late = Analyze("late", R"cpp(
    void Leaf() {}
    void Top() { tapa::task().invoke(Leaf); }
#define CUSTOM [[tapa::target("ignore")]]
    CUSTOM void Leaf();
  )cpp");
  ASSERT_TRUE(late.ok);
  EXPECT_EQ(late.GraphTasks()["Leaf"]["synth"], "ignore");
}

TEST(Rewrite, ConflictingTargetsOnDeclarationsAreAnError) {
  const TreePipelineRun run = Analyze("conflict", R"tapa(
          [[tapa::target("ignore")]] void Model(tapa::istream<float>& in,
                                                tapa::ostream<float>& out);
          [[tapa::target("hls")]] void Model(tapa::istream<float>& in,
                                             tapa::ostream<float>& out) {
            out.write(in.read());
          }
          void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {
            tapa::task().invoke(Model, in, out);
          }
        )tapa");
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_THAT(run.diags.front(),
              HasSubstr("[[tapa::target]] of 'Model' differs"));
}

// A misspelled or retired TAPA attribute is an error even through a macro,
// whose body the leaked-attribute scan leaves alone.
TEST(Rewrite, UnknownTapaAttributeIsAnError) {
  constexpr char kRetired[] = R"cpp(
#define FRAME [[tapa::aie_frame(4)]]
    void Copy(FRAME tapa::istream<float>& in, tapa::ostream<float>& out) {
      out.write(in.read());
    }
    void CopyTop(tapa::istream<float>& in, tapa::ostream<float>& out) {
      tapa::task().invoke(Copy, in, out);
    }
  )cpp";
  const TreePipelineRun run = Analyze("retired", kRetired, "CopyTop");
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_THAT(run.diags.front(),
              HasSubstr("unknown TAPA attribute '[[tapa::aie_frame]]'"));
}

// A comment or string literal QUOTING an attribute spelling is not a leaked
// attribute: the guard would otherwise fail a kernel for prose.
TEST(Rewrite, AttrSpellingInCommentIsNotALeak) {
  constexpr char kCommentedAttr[] = R"cpp(
    // TODO: this loop wants [[tapa::pipeline]], not a pragma.
    const char* doc = "[[tapa::unroll(2)]] also works";
    /* and a block comment naming [[tapa::flatten]] */
    void QuotedTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                    unsigned long long n) {
      for (unsigned long long i = 0; i < n; ++i) out.write(mem[i]);
    }
    void QuotedTop(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                   unsigned long long n) {
      tapa::task().invoke(QuotedTask, mem, out, n);
    }
  )cpp";
  const std::string code = Rewrite("quoted", kCommentedAttr, "QuotedTop");
  EXPECT_THAT(code, HasSubstr("[[tapa::pipeline"));
}

// tapacc never parses a branch the preprocessor skips, so it cannot lower an
// attribute there; it removes it rather than hand it to a vendor that
// compiles the branch (chess defines TAPA_TARGET_AIE_, tapacc does not).
TEST(Rewrite, AttrInSkippedCodeIsRemoved) {
  constexpr char kGuarded[] = R"tapa(
    void GuardedTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                     unsigned long long n) {
#if defined(TAPA_TARGET_AIE_)
      [[tapa::partition("complete"),maybe_unused]] int first[4];
      [ [maybe_unused, tapa :: partition("complete"), gnu::aligned(16)] ] int second[4];
      [[using tapa: partition("complete"), storage("RAM")]]
      [[using gnu: aligned(16)]] int third[4];
      __attribute__((unused,tapa_storage("RAM"))) int fourth[4];
      [[tapa::pipeline(1)]] for (unsigned long long i = 0; i < n; ++i)
        out.write(mem[i] * 2);  // keeps [[tapa::unroll]] in a comment
#else
      [[tapa::pipeline(1)]] for (unsigned long long i = 0; i < n; ++i)
        out.write(mem[i]);
#endif
    }
    void GuardedTop(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                    unsigned long long n) {
      tapa::task().invoke(GuardedTask, mem, out, n);
    }
  )tapa";
  const std::string code = Rewrite("guarded", kGuarded, "GuardedTop");
  EXPECT_THAT(code, HasSubstr("[[maybe_unused]] int first[4]"));
  EXPECT_THAT(code,
              HasSubstr("[ [maybe_unused, gnu::aligned(16)] ] int second[4]"));
  EXPECT_THAT(code, HasSubstr("[[using gnu: aligned(16)]] int third[4]"));
  EXPECT_THAT(code, HasSubstr("__attribute__((unused)) int fourth[4]"));
  EXPECT_THAT(code, Not(HasSubstr("using tapa:")));
  EXPECT_THAT(code, Not(HasSubstr("storage(")));
  EXPECT_THAT(code, HasSubstr("HLS pipeline II = 1"));
  EXPECT_THAT(code, Not(HasSubstr("[[tapa::pipeline")));
  EXPECT_THAT(code, HasSubstr("keeps [[tapa::unroll]] in a comment"));
}

// A forward declaration shares the definition's body through the
// redeclaration chain, so rewriting it too would insert every stream
// pragma a second time at the same point.
TEST(Rewrite, ForwardDeclaredHelperGetsOneStreamPragma) {
  constexpr char kFwdHelper[] = R"cpp(
    float FwdHelper(int x);
    float FwdHelper(int x) {
      tapa::stream<float, 4> s;
      auto nested = [] {
        tapa::stream<float, 8> inner;
        inner.write(1.0f);
        return inner.read();
      };
      s.write(nested());
      return s.read() + x;
    }
    void FwdTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                 unsigned long long n) {
      for (unsigned long long i = 0; i < n; ++i) out.write(FwdHelper(mem[i]));
    }
    void FwdTop(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                unsigned long long n) {
      tapa::task().invoke(FwdTask, mem, out, n);
    }
  )cpp";
  const std::string code = Rewrite("fwd", kFwdHelper, "FwdTop");

  // The depth walk must also reach declarations inside initializers.
  EXPECT_THAT(code, HasSubstr("HLS stream variable = inner._ depth = 8"));
  EXPECT_EQ(llvm::StringRef(code).count("HLS stream variable = s"), 1u) << code;
}

// Declaration-only TUs close the wrapper at the semicolon, without
// consuming either an adjacent declaration or a following blank line.
TEST(Rewrite, VitisDeclarationOnlyTuClosesExternCAtSemicolon) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {{"/proj/src/def.cpp",
        "#include \"top.h\"\n"
        "void inline Top(tapa::mmap<const float> mem) { tapa::task(); }\n"},
       {"/proj/src/decls.cpp", "#include \"top.h\"\n"},
       {"/proj/src/adjacent.cpp",
        "void Top(tapa::mmap<const float> mem);\n"
        "int Next();\n"},
       {"/proj/src/blank.cpp",
        "void Top(tapa::mmap<const float> mem);\n\n"
        "int Next();\n"}},
      "Top", {}, {"-std=c++17"},
      {{"/proj/src/top.h",
        "inline void Top(tapa::mmap<const float> mem);\n"
        "void inline Top(tapa::mmap<const float> mem);\n"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  // Both TUs must emit both declarations, each once with C linkage.
  const auto& header = run.files.at("top.h");
  EXPECT_THAT(header, Not(HasSubstr("inline")));
  const auto first = header.find("extern \"C\" {");
  ASSERT_NE(first, std::string::npos) << header;
  EXPECT_NE(header.find("extern \"C\" {", first + 1), std::string::npos)
      << header;
  EXPECT_EQ(std::count(header.begin(), header.end(), ';'), 2) << header;
  const auto suffix = [](const std::string& code) {
    const size_t begin = code.find("extern \"C\" {");
    EXPECT_NE(begin, std::string::npos) << code;
    return begin == std::string::npos ? std::string() : code.substr(begin);
  };
  EXPECT_EQ(suffix(run.files.at("adjacent.cpp")),
            R"tapa(extern "C" {


#line 72 "/proj/src/adjacent.cpp"
void Top(uint64_t mem_offset);
#line 72 "tapa:/proj/src/adjacent.cpp"


}  // extern "C"


#line 73 "/proj/src/adjacent.cpp"
int Next();
)tapa");
  EXPECT_EQ(suffix(run.files.at("blank.cpp")),
            R"tapa(extern "C" {


#line 72 "/proj/src/blank.cpp"
void Top(uint64_t mem_offset);
#line 72 "tapa:/proj/src/blank.cpp"


}  // extern "C"


#line 73 "/proj/src/blank.cpp"

int Next();
)tapa");
}

TEST(Rewrite, FramedSpecializationKeepsItsNamespaceInsideTheGuard) {
  const auto run = Analyze("frame_scope", R"cpp(
    namespace dsp {
    template <typename T>
    void Read(tapa::istream<T>&);
    }
    template <>
    [[tapa::target("aie")]]
    void dsp::Read<int>([[tapa::frame(8)]] tapa::istream<int>& in) {
      in.read();
    }
    void Top(tapa::istream<int>& in) { tapa::task().invoke(dsp::Read<int>, in); }
  )cpp");
  ASSERT_TRUE(run.ok);
  // The portable declaration doesn't reopen dsp. Its branch must parse
  // without the braces of the renamed, framed definition.
  const auto unit = clang::tooling::buildASTFromCodeWithArgs(
      run.files.at("frame_scope.cpp"), {"-std=c++17"});
  ASSERT_TRUE(unit);
  EXPECT_FALSE(unit->getDiagnostics().hasErrorOccurred());
}

// Adjacent endings and starts use the same Clang insertion offset. Check
// every emitted branch with the source and task orders in disagreement.
TEST(Rewrite, AdjacentTaskGuardsSelectOneBody) {
  const auto run =
      Analyze("adjacent",
              "#define TARGET tapa::target(\"hls\")\n"
              "#line 42 \"header.hpp\"\n"
              "void Z(){}void A(){}[[maybe_unused]] void Top();"
              "[[TARGET]]void Top(){tapa::task().invoke(A).invoke(Z);}"
              "void Top();static int Helper(){return 0;}"
              "static_assert(__LINE__ == 42);\n",
              "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const std::string tasks[] = {"A", "Top", "Z"};
  for (const auto& selected : tasks) {
    auto unit = clang::tooling::buildASTFromCodeWithArgs(
        run.files.at("adjacent.cpp"),
        {"-std=c++17", "-D" + TaskGuardDefine(selected)});
    ASSERT_TRUE(unit);
    ASSERT_FALSE(unit->getDiagnostics().hasErrorOccurred()) << selected;
    auto& ctx = unit->getASTContext();
    for (const auto& name : tasks) {
      const auto decls =
          ctx.getTranslationUnitDecl()->lookup(&ctx.Idents.get(name));
      ASSERT_FALSE(decls.empty()) << name;
      EXPECT_EQ(llvm::cast<clang::FunctionDecl>(*decls.begin())->hasBody(),
                name == selected)
          << name << " under " << selected;
    }
  }
}

// Drop a consumed target before inserting the Vitis top's `extern "C"`.
constexpr char kTargetAttr[] = R"tapa(
  static void Fill(float x, tapa::ostream<float>& out) {
    [[tapa::pipeline]] for (int i = 0; i < 2; ++i)
      out.write(x);
  }
  [[
    tapa::target("ignore")
  ]] void TargetTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                     unsigned long long n) {
#if defined(TAPA_TARGET_AIE_)
    [[tapa::pipeline(2)]] for (unsigned long long i = 0; i < n; ++i)
      out.write(mem[i]);
#else
    [[tapa::pipeline]] for (unsigned long long i = 0; i < n; ++i)
      Fill(mem[i], out);
#endif
  }
  void TargetTop(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                 unsigned long long n) {
    tapa::task().invoke(TargetTask, mem, out, n);
  }
)tapa";

TEST(Rewrite, TargetAttrIsDroppedOnceConsumed) {
  const std::string code = Rewrite("target", kTargetAttr, "TargetTop");
  ASSERT_THAT(code, HasSubstr("#ifdef TAPA_TASK_DEF_TargetTask"));
  // The ignored task keeps its mmap parameter, unlike its upper caller.
  EXPECT_THAT(code, HasSubstr("reinterpret_cast<volatile uint8_t&>(mem)"));
  EXPECT_THAT(code, Not(HasSubstr("tapa::target")));
  EXPECT_THAT(code, Not(HasSubstr("[[")));
  // Only the HLS helper still has its loop. Its ignored variant and
  // TargetTask both have shells, with no loop left to lower.
  const auto pipeline = code.find("HLS pipeline");
  ASSERT_NE(pipeline, std::string::npos) << code;
  EXPECT_EQ(code.find("HLS pipeline", pipeline + 1), std::string::npos) << code;
  EXPECT_THAT(code, Not(HasSubstr("[[tapa::pipeline")));
}

}  // namespace
}  // namespace tapa::cc
