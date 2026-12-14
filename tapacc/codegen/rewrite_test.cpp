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

#include "gtest/gtest.h"

#include "llvm/ADT/StringRef.h"
#include "nlohmann/json.hpp"

#include "conventions.h"
#include "test_util.h"
#include "tree_pipeline.h"

namespace tapa::cc {
namespace {

using test_support::Contains;
using test_support::TempRoot;
using test_support::TreePipelineRun;
using test_support::VirtualTu;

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

// One clean single-TU run over `code`, top `top`: the mirrored TU the way
// tapacc writes it.
std::string Rewrite(const std::string& name, const std::string& code,
                    const std::string& top) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/" + name + ".cpp", code}}, top,
      TempRoot("rewrite", name), {"-std=c++17"});
  EXPECT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  EXPECT_EQ(run.files.size(), 1u) << "one TU, no includes";
  return run.files.at(name + ".cpp");
}

std::string RewriteVadd() { return Rewrite("vadd", kVadd, "VecAdd"); }

// The expression forms a deep AST even though it is never evaluated.
// Attribute lowering must still reach the declaration that follows it.
TEST(Rewrite, DeepExpressionBeforePragma) {
  std::string body = "void Top(int x) { (void)sizeof(x";
  for (int i = 0; i < 8192; ++i) body += "+x";
  body += R"tapa(); [[tapa::partition("complete")]] int values[4]; })tapa";
  const auto code = Rewrite("deep", body, "Top");
  EXPECT_TRUE(
      Contains(code, "array_partition variable = values type = complete"));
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
    return test_support::RunTreePipeline({VirtualTu{"/proj/src/top.cpp", code}},
                                         "Top", TempRoot("rewrite", "repeated"),
                                         {"-std=c++17"},
                                         {{"/proj/src/tasks.inc", header}});
  };
  auto distinct = run(R"tapa(
#ifdef ACTIVE
[[tapa::pipeline(2)]] void Second(int x) {}
#else
[[tapa::pipeline(3)]] void First(int x) {}
#endif
)tapa");
  ASSERT_TRUE(distinct.ok) << (distinct.diags.empty() ? distinct.json
                                                      : distinct.diags.front());
  const auto& header = distinct.files.at("tasks.inc");
  for (const auto* text : {"TAPA_TASK_DEF_First", "TAPA_TASK_DEF_Second",
                           "HLS pipeline II = 2", "HLS pipeline II = 3"})
    EXPECT_TRUE(Contains(header, text)) << header;

  auto conflict = run("void NAME(int x) {}\n");
  ASSERT_FALSE(conflict.ok);
  ASSERT_FALSE(conflict.diags.empty());
  EXPECT_TRUE(Contains(conflict.diags.front(), "different rewrites"))
      << conflict.diags.front();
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
        {VirtualTu{"/proj/src/top.cpp", code}}, "Top",
        TempRoot("rewrite", "include_" + second),
        {"-std=c++17", "-I/proj/inc", "-DSECOND=\"" + second + "\""},
        {{"/proj/src/select.inc", "#ifdef ITEM\n#include ITEM\n#endif\n"},
         {"/proj/inc/first.h", "int first();\n"},
         {"/proj/inc/other.h", "int other();\n"}});
    if (second == "first.h") {
      ASSERT_TRUE(run.ok);
      const auto& selector = run.files.at("select.inc");
      EXPECT_TRUE(Contains(selector, "#include \"_external/")) << selector;
      EXPECT_TRUE(Contains(selector, "/first.h\"")) << selector;
    } else {
      ASSERT_FALSE(run.ok);
      ASSERT_FALSE(run.diags.empty());
      EXPECT_TRUE(Contains(run.diags.front(), "different rewrites"))
          << run.diags.front();
    }
  }
}

TEST(Rewrite, VitisStreamsUseByteAlignedPayloadForSignatureAndWrites) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/stream.cpp", R"cpp(
#include "stream.h"
                   void Copy(tapa::istream<Word>& in, tapa::ostream<Word>& out,
                             tapa::ostream<tapa::i<17>>& narrow) {
                     out.write(CopyWord(in.read()));
                   }
                   void Top(tapa::istream<Word>& in, tapa::ostream<Word>& out,
                            tapa::ostream<tapa::i<17>>& narrow) {
                     tapa::task().invoke(Copy, in, out, narrow);
                   }
                 )cpp"}},
      "Top", TempRoot("rewrite", "stream"), {"-std=c++17"},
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
          void Top(tapa::istream<Word>& in, tapa::ostream<Word>& out,
                   tapa::ostream<tapa::i<17>>& narrow);
        )cpp"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto& code = run.files.at("stream.cpp");
  const auto& header = run.files.at("stream.h");
  // The Vitis top and its HLS child share one unguarded helper.
  EXPECT_TRUE(Contains(header, "noinline)) static Word CopyWord")) << header;
  EXPECT_FALSE(Contains(header, "#else")) << header;
  EXPECT_TRUE(Contains(header, "hls::stream<qdma_axis<544, 0, 0, 0> >& in"));
  EXPECT_TRUE(Contains(header, "hls::stream<qdma_axis<24, 0, 0, 0> >& narrow"));
  for (const auto* file : {&code, &header}) {
    // Vendor templates must be declared before the rewritten signature and
    // outside its C linkage block, including for declarations in headers.
    EXPECT_LT(file->find("#include \"ap_axi_sdata.h\""),
              file->find("extern \"C\""));
    EXPECT_LT(file->find("#include \"hls_stream.h\""),
              file->find("extern \"C\""));
  }
  EXPECT_TRUE(Contains(code, "hls::stream<qdma_axis<544, 0, 0, 0> >& in"));
  EXPECT_TRUE(Contains(code, "hls::stream<qdma_axis<544, 0, 0, 0> >& out"));
  EXPECT_TRUE(Contains(code, "hls::stream<qdma_axis<24, 0, 0, 0> >& narrow"));
  EXPECT_TRUE(Contains(code, "out.write(qdma_axis<544, 0, 0, 0>());"));
  EXPECT_TRUE(Contains(code, "narrow.write(qdma_axis<24, 0, 0, 0>());"));
}

// Included inside a namespace, the vendor headers' own `hls` namespace
// nests in the user's, and Vitis HLS rejects every `hls::stream` after
// it: the includes go at file scope, ahead of the outermost block.
TEST(Rewrite, VitisStreamHeadersGoAtFileScope) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/scoped.cpp", R"cpp(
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
                 )cpp"}},
      "Top", TempRoot("rewrite", "scoped"), {"-std=c++17"}, {}, {},
      FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const std::string& code = run.files.at("scoped.cpp");
  EXPECT_TRUE(Contains(code, "hls::stream<qdma_axis<32, 0, 0, 0> >& in"));
  EXPECT_LT(code.find("#include \"ap_axi_sdata.h\""),
            code.find("namespace outer"));
  EXPECT_LT(code.find("#include \"hls_stream.h\""),
            code.find("namespace outer"));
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
      {VirtualTu{"/proj/src/ring.cpp", kRing},
       VirtualTu{"/proj/src/other.cpp", "#include \"ring.h\"\n"}},
      "Top", TempRoot("rewrite", "ring"), {"-std=c++17"},
      {{"/proj/src/ring.h",
        "void Top(tapa::istream<float>& input, "
        "tapa::ostream<float>&, int);\n"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const nlohmann::json ports =
      nlohmann::json::parse(run.json)["tasks"]["Top"]["ports"];
  EXPECT_EQ(ports[0]["ring"], 4);
  EXPECT_EQ(ports[1]["ring"], 8);
  EXPECT_FALSE(ports[2].contains("ring"));
  // Both TUs rewrite the renamed and unnamed parameters identically.
  const auto& header = run.files.at("ring.h");
  EXPECT_TRUE(
      Contains(header,
               "void Top(uint64_t input_offset, uint64_t, int, "
               "uint32_t input_host_frames, uint32_t& input_kernel_frames, "
               "uint64_t& input_ring_shape, uint32_t, uint32_t&, uint64_t&);"))
      << header;
  const std::string& code = run.files.at("ring.cpp");
  // The rewrite keeps the source's line break between the parameters.
  EXPECT_TRUE(Contains(code, "void Top(uint64_t rows_offset,\n")) << code;
  EXPECT_TRUE(
      Contains(code,
               "uint64_t cols_offset, int n, "
               "uint32_t rows_host_frames, uint32_t& rows_kernel_frames, "
               "uint64_t& rows_ring_shape, uint32_t cols_host_frames, "
               "uint32_t& cols_kernel_frames, uint64_t& cols_ring_shape)"))
      << code;
  EXPECT_TRUE(Contains(
      code,
      "HLS interface s_axilite port = cols_kernel_frames bundle = control"))
      << code;
  EXPECT_FALSE(Contains(code, "qdma_axis")) << code;
  EXPECT_FALSE(Contains(code, "tapa::ring")) << code;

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
  const TreePipelineRun stray = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/stray.cpp", kStray}}, "Top",
      TempRoot("rewrite", "stray"), {"-std=c++17"}, {}, {},
      FlowTarget::kXilinxVitis);
  EXPECT_FALSE(stray.ok);
  bool reported = false;
  for (const std::string& error : stray.builder.errors()) {
    reported |= Contains(error,
                         "only a stream argument of the top task that "
                         "reaches a frame port has a ring");
  }
  EXPECT_TRUE(reported);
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
    const TreePipelineRun run = test_support::RunTreePipeline(
        {VirtualTu{"/proj/src/ring_slots.cpp", code}}, "Top",
        TempRoot("rewrite", "ring_slots"), {"-std=c++17"}, {}, {},
        FlowTarget::kXilinxVitis);
    EXPECT_FALSE(run.ok) << slots;
    ASSERT_EQ(run.builder.errors().size(), 1u) << slots;
    EXPECT_TRUE(Contains(run.builder.errors().front(),
                         "a ring holds a power-of-two number of frames"))
        << run.builder.errors().front();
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
    [[tapa::storage("RAM_2P", "URAM")]] float local_c[128];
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
  const std::string code = Rewrite("attrs", kAttrs, "Top");
  // An `if` region takes the pragma INSIDE its braces: before the `if`
  // would hand the constraint to the enclosing region instead. The
  // pragma's synthetic lead line sits between the `{` and the pragma.
  ASSERT_NE(code.find("if (n > 0) {"), std::string::npos);
  EXPECT_GT(code.find("#pragma HLS latency min = 1 max = 1"),
            code.find("if (n > 0) {"));
  EXPECT_TRUE(Contains(code, "HLS pipeline off"));
  // The function-level form lowers into the body; leaving the raw
  // attribute would hand `[[tapa::pipeline]]` to the vendor compiler.
  EXPECT_TRUE(Contains(code, "HLS pipeline style = flp II = 2"));
  EXPECT_FALSE(Contains(code, "tapa::pipeline"));
  // Bare `[[tapa::pipeline]]` still means "pipeline, vendor's II", not off.
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS pipeline\")"));
  // Single-statement loop bodies lower to _Pragma, compound bodies to
  // #pragma (same as pipeline/unroll).
  EXPECT_TRUE(
      Contains(code, "_Pragma(\"HLS loop_tripcount min = 1 max = 800\")"));
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS loop_flatten\")"));
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS latency min = 2 max = 2\")"));
  // Zero bounds are meaningful (combinational), not "absent".
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS latency min = 0 max = 0\")"));
  // Flatten-off and the vendor dependence-true forms round-trip.
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS loop_flatten off\")"));
  EXPECT_TRUE(Contains(code,
                       "_Pragma(\"HLS dependence variable = v type = inter "
                       "direction = RAW dependent = true distance = 6\")"));
  EXPECT_TRUE(Contains(code,
                       "_Pragma(\"HLS dependence variable = w type = intra "
                       "dependent = true\")"));
  EXPECT_TRUE(Contains(code,
                       "_Pragma(\"HLS dependence variable = local_c type = "
                       "inter dependent = false\")"));
  EXPECT_TRUE(Contains(code, "_Pragma(\"HLS expression_balance\")"));
  // The attribute spellings themselves are removed from the source.
  EXPECT_FALSE(Contains(code, "tapa::tripcount"));
  EXPECT_FALSE(Contains(code, "tapa::dependence"));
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
  const auto code = Rewrite("attribute_scope", kCode, "Top");
  EXPECT_FALSE(Contains(code, "using")) << code;
  EXPECT_TRUE(Contains(code, "[[maybe_unused]]"));
  EXPECT_TRUE(Contains(code, "HLS array_partition variable = values"));
  EXPECT_TRUE(Contains(code, "HLS bind_storage variable = values"));
  EXPECT_TRUE(Contains(code, "HLS pipeline"));
}

TEST(Rewrite, DeclAttrsAndInlineRuleLowerToPragmas) {
  const std::string code = Rewrite("attrs", kAttrs, "Top");
  EXPECT_TRUE(Contains(
      code, "#pragma HLS array_partition variable = values type = complete"));
  EXPECT_TRUE(Contains(code, "[[maybe_unused]] float a[32]")) << code;
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS array_partition variable = a type = cyclic "
                       "factor = 32"));
  // A dim-only partition: the -1 factor sentinel is omitted from the
  // pragma, and the dim survives. Emitting `factor = ...` here instead
  // would silently partition dimension 1.
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS array_partition variable = stencil type = "
                       "complete dim = 0"));
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS bind_storage variable = local_c type = "
                       "RAM_2P impl = URAM"));
  EXPECT_TRUE(Contains(code, "#pragma HLS aggregate variable = tmpv"));
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS bind_op variable = acc op = add impl = "
                       "dsp"));
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS array_map variable = local_A_ping instance "
                       "= local_A offset = 128 horizontal"));
  // Minimal form: only the instance name; offset/orient keywords omitted.
  EXPECT_TRUE(Contains(code,
                       "#pragma HLS array_map variable = local_B_pong instance "
                       "= local_B\n"));
  EXPECT_TRUE(Contains(code, "#pragma HLS aggregate variable = x0"));
  EXPECT_TRUE(Contains(code, "#pragma HLS aggregate variable = x1"));
  EXPECT_FALSE(Contains(code, "tapa::partition"));
  EXPECT_FALSE(Contains(code, "tapa::storage"));
  // `inline` present -> always_inline + inline pragma.
  EXPECT_TRUE(
      Contains(code, "__attribute__((always_inline)) inline float Scale"));
  // Redeclaration chains: the definition is rewritten once with the chain's
  // policy; `inline` on any declaration means inline (the keyword is added
  // to the definition for always_inline's legality).
  EXPECT_TRUE(
      Contains(code, " __attribute__((always_inline)) inline float DeclFirst"));
  EXPECT_TRUE(
      Contains(code, " __attribute__((always_inline)) inline int Second"));
  EXPECT_TRUE(Contains(code, "#pragma HLS inline\n"));
  // No keyword -> never inline.
  EXPECT_TRUE(Contains(code, "__attribute__((noinline)) float Mix"));
  // Internal linkage is not an exemption from the inline policy: without a
  // control the vendor picks the hierarchy itself.
  EXPECT_TRUE(
      Contains(code, "__attribute__((noinline)) static float StaticHelper"));
  EXPECT_TRUE(Contains(code,
                       "__attribute__((always_inline)) static inline float "
                       "StaticInlineHelper"));
  EXPECT_TRUE(Contains(code, "__attribute__((noinline)) float AnonHelper"));
  // Sharing a name with a task is not a reason to skip a helper: tasks are
  // discovered from the global-function list, so this overload cannot be one.
  EXPECT_TRUE(Contains(code, "__attribute__((noinline)) static float Top"));
  EXPECT_TRUE(Contains(code, "#pragma HLS inline off\n"));
  // Template helper: the attribute follows the template header (and the
  // `inline` keyword may stay on its own line).
  EXPECT_TRUE(Contains(code, "> __attribute__((always_inline))"));
  EXPECT_TRUE(Contains(code, "inline T Twice"));
}

TEST(Rewrite, WidePragmaStringsAreDiagnosed) {
  for (const std::string attr : {
           R"(pipeline(L"flp"))",
           R"(dependence("v", "", "inter", "RAW", 1, u"DISTANCE"))",
       }) {
    const std::string code = "void Top() { int v[4]; [[tapa::" + attr +
                             "]] for (int i=0; i<4; ++i) v[i] = i; }";
    const auto run = test_support::RunTreePipeline(
        {VirtualTu{"/proj/src/wide.cpp", code}}, "Top",
        TempRoot("rewrite", "wide"), {"-std=c++17"});
    EXPECT_FALSE(run.ok) << attr;
    ASSERT_FALSE(run.diags.empty()) << attr;
    EXPECT_TRUE(Contains(run.diags.front(), "narrow string literal"))
        << run.diags.front();
  }
}

TEST(Rewrite, InvalidPartitionFactorsAreDiagnosed) {
  const auto reject = [](const std::string& args, const char* diagnostic) {
    const std::string code =
        "void Top() { [[tapa::partition(" + args + ")]] int values[16]; }";
    const auto run = test_support::RunTreePipeline(
        {VirtualTu{"/proj/src/partition.cpp", code}}, "Top",
        TempRoot("rewrite", "partition"), {"-std=c++17"});
    EXPECT_FALSE(run.ok) << args;
    ASSERT_FALSE(run.diags.empty()) << args;
    EXPECT_TRUE(Contains(run.diags.front(), diagnostic)) << run.diags.front();
  };
  constexpr char kRange[] =
      "requires integer constant between -1 and 2147483647";
  reject(R"("cyclic", -7)", kRange);
  reject(R"("cyclic", static_cast<__int128>(1) << 100)", kRange);
  // Only -1 skips the factor. Zero selects all dimensions in the next slot.
  reject(R"("complete", 0, 0)", "complete partitioning takes no factor");
}

// A declaration has no body to lower a function-level pipeline into;
// the rewrite rejects it where it is written instead of letting the raw
// text reach the vendor.
TEST(Rewrite, PipelineOnDeclarationIsRejected) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/pipedecl.cpp", R"cpp(
                   [[tapa::pipeline(2)]] void Task(tapa::ostream<float>& out);
                   void Task(tapa::ostream<float>& out) { out.write(1.f); }
                   void Top(tapa::ostream<float>& out) { tapa::task().invoke(Task, out); }
                 )cpp"}},
      "Top", TempRoot("rewrite", "pipedecl"), {"-std=c++17"});
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << run.json;
  EXPECT_TRUE(Contains(run.diags.front(), "on a function declaration"))
      << run.diags.front();
}

TEST(Rewrite, LowerTaskGetsFifoPragmas) {
  const std::string code = RewriteVadd();

  // istream ports get ap_fifo interface + peek pragmas and empty() stubs.
  EXPECT_TRUE(Contains(code, "#pragma HLS interface ap_fifo port = a._"));
  EXPECT_TRUE(Contains(code, "#pragma HLS interface ap_fifo port = a._peek"));
  EXPECT_TRUE(Contains(code, "void(a._.empty());"));
  // ostream port gets a full() stub.
  EXPECT_TRUE(Contains(code, "void(c._.full());"));
  // The pipeline-free loop body stays; the task keeps its computation.
  EXPECT_TRUE(Contains(code, "a.read()"));
}

TEST(Rewrite, EmitsGuardsAndExactRewrittenStubs) {
  const std::string code = RewriteVadd();

  EXPECT_TRUE(Contains(code, "#ifdef TAPA_TASK_DEF_Add"));
  EXPECT_TRUE(Contains(code,
                       "#else\n"
                       "void Add(tapa::istream<float>& a, "
                       "tapa::istream<float>& b,"))
      << code;
  EXPECT_TRUE(Contains(code, "#ifdef TAPA_TASK_DEF_VecAdd"));
  // The else-branch stub drops the mmap typedef spelling for the offset
  // form.
  EXPECT_FALSE(Contains(code, "void VecAdd(tapa::mmap<const float> a"));

  // The upper task's mmap-to-offset rewrite is byte-identical in the full
  // definition and the else-branch declaration: one signature spelling,
  // exactly two occurrences.
  constexpr llvm::StringLiteral kTopSignature(
      "void VecAdd(uint64_t a_offset, uint64_t b_offset,");
  size_t count = 0;
  for (size_t pos = code.find(kTopSignature); pos != std::string::npos;
       pos = code.find(kTopSignature, pos + kTopSignature.size())) {
    ++count;
  }
  EXPECT_EQ(count, 2u) << code;
}

TEST(Rewrite, UpperTaskBecomesShellWithOffsets) {
  const std::string code = RewriteVadd();

  // mmap parameters are lowered to uint64 offsets in the signature.
  EXPECT_TRUE(Contains(code, "uint64_t a_offset"));
  // The body is replaced by an interface shell (no task() / invoke left).
  EXPECT_FALSE(Contains(code, ".invoke("));
  // Middle-level scalar/offset ports get ap_none register pragmas.
  EXPECT_TRUE(Contains(code, "#pragma HLS interface ap_none port = a_offset"));
  EXPECT_TRUE(Contains(code, "#pragma HLS interface ap_none port = n"));

  const std::string forwarded = Rewrite("forward_async", R"tapa(
void Leaf(tapa::async_mmap<int>& mem) {}
void Forward(tapa::async_mmap<int>& addr) { tapa::task().invoke(Leaf, addr); }
)tapa",
                                        "Forward");
  EXPECT_TRUE(Contains(forwarded, "void Forward(uint64_t addr_offset)"));
  EXPECT_TRUE(Contains(
      forwarded, "#pragma HLS interface ap_none port = addr_offset register"));
  EXPECT_TRUE(
      Contains(forwarded, "reinterpret_cast<volatile uint8_t&>(addr_offset)"));
}

TEST(Rewrite, GeneratedControlsPreserveExistingParameterNames) {
  const auto run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/controls.cpp", R"tapa(
void Leaf(tapa::mmap<int> m, [[tapa::frame(4)]] tapa::istream<int>& in) {}
void Top(tapa::mmap<int> a, int a_offset, int, tapa::istream<int>&, int);
void Top([[tapa::aggregate]] tapa::mmap<int> mem, int mem_offset, int mem_offset_tapa,
         tapa::istream<int>& q, int q_kernel_frames) {
  tapa::task().invoke(Leaf, mem, q);
}
)tapa"}},
      "Top", TempRoot("rewrite", "controls"), {"-std=c++17"}, {}, {},
      FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto& code = run.files.at("controls.cpp");
  EXPECT_TRUE(Contains(code,
                       "void Top(uint64_t a_offset_tapa, int a_offset, int, "
                       "uint64_t, int, uint32_t, uint32_t&, uint64_t&);"))
      << code;
  EXPECT_TRUE(Contains(code,
                       "uint64_t mem_offset_tapa_tapa, int mem_offset, "
                       "int mem_offset_tapa"))
      << code;
  EXPECT_TRUE(Contains(
      code,
      "uint64_t q_offset, int q_kernel_frames, uint32_t q_host_frames, "
      "uint32_t& q_kernel_frames_tapa, uint64_t& q_ring_shape)"))
      << code;
  EXPECT_TRUE(Contains(code, "aggregate variable = mem_offset_tapa_tapa"));
  EXPECT_TRUE(Contains(code, "port = q_kernel_frames_tapa bundle = control"));
  EXPECT_TRUE(Contains(code, "q_kernel_frames_tapa = 0;"));
  EXPECT_TRUE(Contains(code, "uint8_t&>(mem_offset_tapa_tapa)"));
  EXPECT_EQ(nlohmann::json::parse(run.json)["tasks"]["Top"]["ports"][0]["name"],
            "mem");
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
  EXPECT_FALSE(Contains(code, "HLS aggregate variable = hidden")) << code;
  EXPECT_FALSE(Contains(code, "[[tapa::")) << code;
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
  EXPECT_TRUE(Contains(code, "void Mid(uint64_t, uint64_t, uint64_t, int);"))
      << code;
  EXPECT_TRUE(
      Contains(code, "void Mid(uint64_t m_offset, uint64_t ms_0_offset, "));
}

// Empty arrays pass through whole and never occupy an address slot.
// The stubs and declarations must consume exactly the same separators.
TEST(Rewrite, EmptyMmapsHaveNoPlaceholderArguments) {
  const auto code = Rewrite("empty_mmaps", R"tapa(
using Empty = tapa::mmaps<int, 0>;
#define NONE(x) [[tapa::aggregate]] Empty x
void Leaf(int n) {}
void Mid(Empty,int,Empty,Empty);
void Mid(NONE(a),int n,NONE(b),NONE(c)) {
  tapa::task().invoke(Leaf, n);
}
void Top(Empty a, int n, Empty b, Empty c) {
  tapa::task().invoke(Mid, a, n, b, c);
}
)tapa",
                            "Top");
  EXPECT_TRUE(Contains(code, "void Mid(int);")) << code;
  EXPECT_TRUE(Contains(code, "void Mid(int n) {")) << code;
  EXPECT_TRUE(Contains(code, "void Mid(int n) ;")) << code;
}

TEST(Rewrite, UnreachableTaskIsStrippedLikeOtherTasks) {
  const std::string code = RewriteVadd();

  // UnusedTask is unreachable from the top, but its body still invokes
  // sub-tasks with mmap args; it must be stripped to its rewritten
  // signature or the uint64_t sub-task signatures no longer type-check.
  EXPECT_TRUE(Contains(code, "UnusedTask(uint64_t a_offset"));
  EXPECT_FALSE(Contains(code, ".invoke("));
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
  EXPECT_TRUE(Contains(code,
                       "\ntemplate <int K>\nvoid Scale(tapa::istream<int>& "
                       "in, tapa::ostream<int>& out);\n"))
      << code;
  EXPECT_EQ(code.find("tapa::ostream<int>& out)\n#else"), std::string::npos)
      << code;
  EXPECT_TRUE(Contains(code, "void Other(uint64_t m_offset);")) << code;
  EXPECT_FALSE(Contains(code, "m_offset_offset")) << code;
}

// Clang gives every element of an expanded pack the same source name.
// The graph, invoke bindings and concrete HLS wrapper need distinct ports.
TEST(Rewrite, ExpandedPacksHaveDistinctPorts) {
  const auto run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/packs.cpp", R"tapa(
template <class... T>
void Leaf(int values_1, tapa::istream<T>&... values, int sep,
          tapa::ostream<T>&... rhs, int tail) {}
void Top(tapa::istream<int>& a, tapa::istream<int>& b,
         tapa::ostream<int>& c, tapa::ostream<int>& d) {
  tapa::task().invoke(Leaf<int, int>, 7, a, b, 3, c, d, 4);
}
)tapa"}},
      "Top", TempRoot("rewrite", "packs"), {"-std=c++17"});
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const auto& children = run.builder.FindTask("Top")->instances;
  ASSERT_EQ(children.size(), 1u);
  const auto& [leaf, calls] = *children.begin();
  ASSERT_EQ(calls.size(), 1u);
  const auto& args = calls.front().args;
  const auto& ports = run.builder.FindTask(leaf)->ports;
  ASSERT_EQ(ports.size(), 7u);
  ASSERT_EQ(args.size(), ports.size());
  EXPECT_EQ(args.at(ports[1].name).arg, "a");
  EXPECT_EQ(args.at(ports[2].name).arg, "b");
  EXPECT_EQ(args.at(ports[4].name).arg, "c");
  EXPECT_EQ(args.at(ports[5].name).arg, "d");
  const auto& code = run.files.at("packs.cpp");
  EXPECT_TRUE(Contains(code,
                       "Leaf<int, int>(values_1, tapa_values_1, values_2, sep, "
                       "rhs_4, rhs_5, tail);"));
  EXPECT_TRUE(Contains(code, "ap_fifo port = tapa_values_1._"));
}

// An explicit specialization of a leaf template task is a task body of
// its own, next to the primary template it specializes: guarded under its
// own define with the task's interface preamble, and reached through the
// same mangled wrapper as an implicit specialization. It used to be
// rejected as a redefinition of the primary, or, without a defined
// primary, rewritten as a non-inlined helper.
TEST(Rewrite, ExplicitlySpecializedLeafIsATaskBody) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/explicit_leaf.cpp", R"tapa(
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
)tapa"}},
      "Top", TempRoot("rewrite", "explicit_leaf"), {"-std=c++17"});
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  std::map<std::string, std::string> readable;
  const nlohmann::json graph = nlohmann::json::parse(run.json);
  for (const auto& [name, task] : graph["tasks"].items()) {
    readable[task["readable_name"].get<std::string>()] = name;
  }
  ASSERT_EQ(readable.count("Scale<2>"), 1u) << run.json;
  ASSERT_EQ(readable.count("Scale<3>"), 1u) << run.json;
  const std::string& code = run.files.at("explicit_leaf.cpp");
  const size_t guard =
      code.find("#ifdef " + TaskGuardDefine(readable["Scale<2>"]) + "\n");
  const size_t body = code.find("template <>\nvoid Scale<2>(");
  const size_t preamble = code.find("#pragma HLS interface ap_fifo", body);
  const size_t stub = code.find(
      "#else\ntemplate <>\nvoid Scale<2>(tapa::istream<int>& in, "
      "tapa::ostream<int>& out) ;\n#endif");
  ASSERT_NE(guard, std::string::npos) << code;
  EXPECT_LT(guard, body) << code;
  EXPECT_LT(preamble, code.find("out.write(in.read() << 1)")) << code;
  EXPECT_LT(body, stub) << code;
  EXPECT_FALSE(Contains(code, "noinline")) << code;
  EXPECT_TRUE(Contains(code, "void " + readable["Scale<2>"] + "(")) << code;
  EXPECT_TRUE(Contains(code, "  ::Scale<2>(in, out);")) << code;
}

// An explicitly specialized upper task: the specialization keeps its
// signature (rewritten, it would specialize nothing) and gives up its body,
// and its mangled wrapper is the shell every upper task has, memory ports
// as base addresses.
TEST(Rewrite, ExplicitlySpecializedUpperIsAShellWrapper) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/explicit_upper.cpp", R"tapa(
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
)tapa"}},
      "Top", TempRoot("rewrite", "explicit_upper"), {"-std=c++17"});
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  std::string load;
  const nlohmann::json graph = nlohmann::json::parse(run.json);
  for (const auto& [name, task] : graph["tasks"].items()) {
    if (task["readable_name"] == "Load<0>") load = name;
  }
  ASSERT_FALSE(load.empty()) << run.json;
  const std::string& code = run.files.at("explicit_upper.cpp");
  EXPECT_TRUE(Contains(code,
                       "template <>\nvoid Load<0>(tapa::mmap<int> m, "
                       "tapa::ostream<int>& out) ;"))
      << code;
  EXPECT_FALSE(Contains(code, ".invoke(Fill")) << code;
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

// An attribute Clang itself drops: [[tapa::partition]] applies to variables,
// so on a function it never reaches the AST -- and no removal pass can see
// what is not there. Its text stays in the mirror the tree writer renders,
// and the vendor, for which an unknown attribute is not an error, ignores a
// directive the user wrote. The emitted tree is checked for exactly this.
constexpr char kLeakedAttr[] = R"cpp(
  [[tapa::partition("complete")]] void Helper(float a[4]) {
    a[0] = 1;
  }
  void LeakTask(tapa::mmap<const float> mem, tapa::ostream<float>& out,
                unsigned long long n) {
    float buf[4];
    Helper(buf);
    for (unsigned long long i = 0; i < n; ++i) out.write(mem[i]);
  }
  void LeakTop(tapa::mmap<const float> mem, tapa::ostream<float>& out,
               unsigned long long n) {
    tapa::task().invoke(LeakTask, mem, out, n);
  }
)cpp";

// Run twice in one process: each run reports its own leaks, so the second
// must not be silenced by what the first already reported.
TEST(Rewrite, AttrThatCannotLowerIsAnError) {
  for (int pass = 0; pass < 2; ++pass) {
    const TreePipelineRun run = test_support::RunTreePipeline(
        {VirtualTu{"/proj/src/leak.cpp", kLeakedAttr}}, "LeakTop",
        TempRoot("rewrite", "leak"), {"-std=c++17"});
    EXPECT_FALSE(run.ok) << "pass " << pass;
    ASSERT_EQ(run.diags.size(), 1u) << "pass " << pass;
    EXPECT_TRUE(Contains(run.diags.front(), "[[tapa::partition]]"))
        << run.diags.front();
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
  };
  unsigned source_prefix_lines = 0;
  for (const Case& test : cases) {
    std::string code = test.attr;
    code += R"tapa( void Helper(float a[4]) { a[0] = 1; }
      void Leaf(tapa::istream<int>& in) {
        float buf[4];
        Helper(buf);
        in.read();
      }
      void Top(tapa::istream<int>& in) { tapa::task().invoke(Leaf, in); }
    )tapa";
    const std::string filename = std::string(test.name) + ".cpp";
    const TreePipelineRun run = test_support::RunTreePipeline(
        {VirtualTu{"/proj/src/" + filename, code}}, "Top",
        TempRoot("rewrite", test.name), {"-std=c++17"});
    EXPECT_FALSE(run.ok) << test.name;
    ASSERT_EQ(run.diags.size(), 1u) << test.name << ": " << run.json;
    EXPECT_TRUE(Contains(run.diags.front(), "[[tapa::partition]]"))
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
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/nested_attr.cpp", kNested}}, "Top",
      TempRoot("rewrite", "nested_attr"), {"-std=c++17"});
  EXPECT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
}

// A C++14 digit separator is no character literal: blanking from it to
// the next quote used to hide a leaked attribute in between.
TEST(Rewrite, DigitSeparatorsDoNotHideALeak) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/separator.cpp", R"cpp(
                   constexpr int kLow = 1'000;
                   [[tapa::partition("complete")]] void Leaf(tapa::istream<int>& in) { in.read(); }
                   constexpr int kHigh = 2'000;
                   constexpr char kQuote = u8'q';
                   void Top(tapa::istream<int>& in) { tapa::task().invoke(Leaf, in); }
                 )cpp"}},
      "Top", TempRoot("rewrite", "separator"), {"-std=c++17"});
  EXPECT_FALSE(run.ok);
  ASSERT_EQ(run.diags.size(), 1u) << run.json;
  EXPECT_TRUE(Contains(run.diags.front(), "[[tapa::partition]]"))
      << run.diags.front();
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
  const TreePipelineRun hls = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/hls.cpp", kHls}}, "CopyTop",
      TempRoot("rewrite", "target_hls"), {"-std=c++17"});
  EXPECT_TRUE(hls.ok) << (hls.diags.empty() ? hls.json : hls.diags.front());

  const std::string retired = std::string(kHls).replace(
      std::string(kHls).find("\"hls\""), 5, "\"xilinx_vitis\"");
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/retired_target.cpp", retired}}, "CopyTop",
      TempRoot("rewrite", "target_retired"), {"-std=c++17"});
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_TRUE(Contains(run.diags.front(),
                       "unknown TAPA target 'xilinx_vitis'; use hls, aie or "
                       "ignore"))
      << run.diags.front();
}

// `[[tapa::target]]` does not inherit across redeclarations, and a header
// declaring a task is where a multi-file design writes it: written there
// only, it used to be ignored, and the task was synthesized from its
// software model. A Vitis top's declaration must also lose the text, which
// would otherwise precede its `extern "C"`.
TEST(Rewrite, TargetOnADeclarationApplies) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/decl.cpp", R"cpp(
#include "decl.h"
                   void Model(tapa::istream<float>& in,
                              tapa::ostream<float>& out) {
                     out.write(in.read());
                   }
                   void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {
                     tapa::task().invoke(Model, in, out);
                   }
                 )cpp"}},
      "Top", TempRoot("rewrite", "decl_target"), {"-std=c++17"},
      {{"/proj/src/decl.h", R"cpp(
          [[tapa::target("ignore")]] void Model(tapa::istream<float>& in,
                                                tapa::ostream<float>& out);
          [[tapa::target("hls")]] void Top(tapa::istream<float>& in,
                                           tapa::ostream<float>& out);
        )cpp"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  const nlohmann::json graph = nlohmann::json::parse(run.json);
  EXPECT_EQ(graph["tasks"]["Model"]["synth"], "ignore");
  EXPECT_FALSE(Contains(run.files.at("decl.h"), "tapa::target"))
      << run.files.at("decl.h");
}

TEST(Rewrite, ConflictingTargetsOnDeclarationsAreAnError) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{
          "/proj/src/conflict.cpp", R"cpp(
            [[tapa::target("ignore")]] void Model(tapa::istream<float>& in,
                                                  tapa::ostream<float>& out);
            [[tapa::target("hls")]] void Model(tapa::istream<float>& in,
                                               tapa::ostream<float>& out) {
              out.write(in.read());
            }
            void Top(tapa::istream<float>& in, tapa::ostream<float>& out) {
              tapa::task().invoke(Model, in, out);
            }
          )cpp"}},
      "Top", TempRoot("rewrite", "conflict_target"), {"-std=c++17"});
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_TRUE(
      Contains(run.diags.front(), "[[tapa::target]] of 'Model' differs"))
      << run.diags.front();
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
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{"/proj/src/retired.cpp", kRetired}}, "CopyTop",
      TempRoot("rewrite", "retired"), {"-std=c++17"});
  EXPECT_FALSE(run.ok);
  ASSERT_FALSE(run.diags.empty());
  EXPECT_TRUE(Contains(run.diags.front(),
                       "unknown TAPA attribute '[[tapa::aie_frame]]'"))
      << run.diags.front();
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
  EXPECT_TRUE(Contains(code, "[[tapa::pipeline")) << code;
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
  EXPECT_TRUE(Contains(code, "[[maybe_unused]] int first[4]")) << code;
  EXPECT_TRUE(
      Contains(code, "[ [maybe_unused, gnu::aligned(16)] ] int second[4]"))
      << code;
  EXPECT_TRUE(Contains(code, "HLS pipeline II = 1")) << code;
  EXPECT_FALSE(Contains(code, "[[tapa::pipeline")) << code;
  EXPECT_TRUE(Contains(code, "keeps [[tapa::unroll]] in a comment")) << code;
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
  EXPECT_TRUE(Contains(code, "HLS stream variable = inner._ depth = 8"))
      << code;
  const std::string pragma = "HLS stream variable = s";
  size_t count = 0;
  for (size_t pos = code.find(pragma); pos != std::string::npos;
       pos = code.find(pragma, pos + pragma.size())) {
    ++count;
  }
  EXPECT_EQ(count, 1u) << code;
}

// Declaration-only TUs close the wrapper at the semicolon, without
// consuming either an adjacent declaration or a following blank line.
TEST(Rewrite, VitisDeclarationOnlyTuClosesExternCAtSemicolon) {
  const TreePipelineRun run = test_support::RunTreePipeline(
      {VirtualTu{
           "/proj/src/def.cpp",
           "#include \"top.h\"\n"
           "void inline Top(tapa::mmap<const float> mem) { tapa::task(); }\n"},
       VirtualTu{"/proj/src/decls.cpp", "#include \"top.h\"\n"},
       VirtualTu{"/proj/src/adjacent.cpp",
                 "void Top(tapa::mmap<const float> mem);\n"
                 "int Next();\n"},
       VirtualTu{"/proj/src/blank.cpp",
                 "void Top(tapa::mmap<const float> mem);\n\n"
                 "int Next();\n"}},
      "Top", TempRoot("rewrite", "decl_only_extern_c"), {"-std=c++17"},
      {{"/proj/src/top.h",
        "inline void Top(tapa::mmap<const float> mem);\n"
        "void inline Top(tapa::mmap<const float> mem);\n"}},
      {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok) << (run.diags.empty() ? run.json : run.diags.front());
  // Both TUs must emit both declarations, each once with C linkage.
  const auto& header = run.files.at("top.h");
  EXPECT_FALSE(Contains(header, "inline")) << header;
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

// `[[tapa::target]]` picks the backend, which discovery has already acted
// on, so the mirror drops its text like any consumed attribute, and it is
// never reported as a leak. Left in place it would precede the
// `extern "C"` a Vitis top's definition gains, which does not parse.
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
  ASSERT_NE(code.find("#ifdef TAPA_TASK_DEF_TargetTask"), std::string::npos)
      << code;
  // The ignored task keeps its mmap parameter, unlike its upper caller.
  EXPECT_TRUE(Contains(code, "reinterpret_cast<volatile uint8_t&>(mem)"))
      << code;
  EXPECT_FALSE(Contains(code, "tapa::target")) << code;
  EXPECT_FALSE(Contains(code, "[[")) << code;
  // Only the HLS helper still has its loop. Its ignored variant and
  // TargetTask both have shells, with no loop left to lower.
  const auto pipeline = code.find("HLS pipeline");
  ASSERT_NE(pipeline, std::string::npos) << code;
  EXPECT_EQ(code.find("HLS pipeline", pipeline + 1), std::string::npos) << code;
  EXPECT_FALSE(Contains(code, "[[tapa::pipeline")) << code;
}

}  // namespace
}  // namespace tapa::cc
