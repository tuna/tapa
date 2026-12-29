// The AI Engine half of the frontend contract: which tasks land on the AI
// Engine (attribute, `--task-target` mapping, upper-task propagation), the
// eligibility rules, the knobs on the wire, and the task's own variant of
// the rewritten tree that the AI Engine compiler builds.

#include <algorithm>
#include <string>
#include <vector>

#include "gmock/gmock-matchers.h"
#include "gtest/gtest.h"

#include "llvm/ADT/StringRef.h"
#include "nlohmann/json.hpp"

#include "tree_pipeline.h"

namespace tapa::cc {
namespace {

using ::testing::HasSubstr;
using ::testing::Not;

using test_support::Analyze;
using test_support::Rewrite;
using test_support::TreePipelineRun;
using test_support::VirtualTu;

bool AnyDiagContains(const TreePipelineRun& run, const std::string& needle) {
  const auto contains =
      ::testing::Matches(::testing::Contains(HasSubstr(needle)));
  return contains(run.diags) || contains(run.builder.errors());
}

// A PL loader and store around the supplied Add kernel.
std::string Design(const std::string& add, const std::string& load = R"cpp(
  void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
    for (int i = 0; i < n; ++i) out.write(mem[i]);
  }
)cpp") {
  return load + add + R"cpp(
    void Store(tapa::istream<float>& in, tapa::mmap<float> mem, int n) {
      for (int i = 0; i < n; ++i) mem[i] = in.read();
    }
    void Top(tapa::mmap<const float> a, tapa::mmap<float> c, int n) {
      tapa::stream<float> a_q;
      tapa::stream<float> c_q;
      tapa::task()
          .invoke(Load, a, n, a_q)
          .invoke(Add, a_q, c_q, n)
          .invoke(Store, c_q, c, n);
    }
  )cpp";
}

std::string WithAieAdd(const std::string& body) {
  return Design(R"tapa(
        [[tapa::target("aie")]]
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {)tapa" +
                body + R"tapa(
        }
      )tapa");
}

// A constructor is a function the task calls: its locals share the
// kernel's stack, and an AI Engine stack sized without them overflows.
TEST(AieTest, StackCountsConstructorAndLambdaLocalsOnce) {
  const TreePipelineRun run = Analyze(
      "ctor_stack", Design(R"cpp(
        struct Table {
          float t;
          Table() {
            float scratch[64] = {};
            t = [](float x) {
              float bias[2048] = {};
              return x + bias[0];
            }(scratch[0]);
          }
        };
        [[tapa::target("aie")]]
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          Table table;
          for (int i = 0; i < n; ++i) {
            c.write([](auto x) {
              float offsets[2048] = {};
              return x + offsets[0];
            }(a.read()) +
                    table.t);
          }
        }
      )cpp"));
  ASSERT_TRUE(run.ok);
  // Counting either lambda through its call operator and again through
  // its enclosing body would overstate the stack. Counting both twice
  // would exceed the tile's 32 KiB of data memory.
  EXPECT_EQ(run.GraphTasks()["Add"]["aie_stack_bytes"],
            4 + 4 + (64 + 2048 + 2048) * 4);
}

TEST(AieTest, LeafFrameReachesTheGraphAndItsOwnVariant) {
  const TreePipelineRun run =
      Analyze("leaf", Design(R"cpp(
                inline float Scale(float x) {
                  float k[4] = {};
                  return x * k[0];
                }
                [[tapa::target("aie")]]
                void Add([[tapa::frame(64)]] tapa::istream<float>& a,
                         tapa::ostream<float>& c, int n) {
                  float bias[8] = {};
                  [[tapa::pipeline]] for (int i = 0; i < n; ++i)
                    c.write(Scale(Scale(a.read())) + bias[i % 8]);
                }
              )cpp"));
  ASSERT_TRUE(run.ok);
  const auto add = run.GraphTasks()["Add"];
  EXPECT_EQ(add["synth"], "aie");
  EXPECT_EQ(add["ports"][0]["frame"], 64);
  // The kernel's stack holds `bias`, the loop counter, and `k` of the
  // inlined `Scale`, once however often it is called.
  EXPECT_EQ(add["aie_stack_bytes"], 8 * 4 + 4 + 4 * 4);

  // The full definition takes the frame type and the chess keyword; the
  // stub every other variant sees keeps the portable signature.
  const std::string& tu = run.files.at("leaf.cpp");
  const size_t guard = tu.find("#ifdef TAPA_TASK_DEF_Add");
  const size_t stub = tu.find("#else", guard);
  ASSERT_NE(guard, std::string::npos);
  const std::string full = tu.substr(guard, stub - guard);
  const std::string other = tu.substr(stub, tu.find("#endif", stub) - stub);
  EXPECT_THAT(full, HasSubstr("TAPA_AIE_INLINE void Add("));
  EXPECT_THAT(full,
              HasSubstr("tapa::aie::frame_t<tapa::istream<float>, 64>& a"));
  EXPECT_THAT(full, HasSubstr("chess_prepare_for_pipelining c.write"));
  EXPECT_THAT(other, HasSubstr("tapa::istream<float>& a"));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::frame"))) << "attribute lowered";
  EXPECT_THAT(full, Not(HasSubstr("#pragma HLS")))
      << "no HLS interface pragmas in the AI Engine variant: " << full;
}

TEST(AieTest, FramedTemplateAndWrapperShareTheStreamType) {
  const auto run = Analyze("frame_alias", R"cpp(
    template <class T>
    using In = tapa::istream<T>&;
    template <class T, int N>
    void Read(In<T> pl) {
      pl.read();
    }
    template <class T>
    void Read(In<T>);
    template <>
    void Read<float>(In<float>);
    template <class T>
    [[tapa::target("aie")]]
    void Read([[tapa::frame(8)]] In<T> in) {
      in.read();
    }
    namespace design {
    template <class T, class U>
    void Read(U&) {}
    void Top(tapa::istream<int>& src, tapa::istream<int>& other) {
      tapa::task().invoke(::Read<int>, src).invoke(::Read<int, 2>, other);
    }
    }  // namespace design
  )cpp");
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("frame_alias.cpp");
  // The sibling needs the original primary. The kernel calls the concrete
  // wrapper in its invoker's namespace to select the framed overload.
  const auto sibling = code.find("void Read<float>");
  ASSERT_NE(sibling, std::string::npos);
  EXPECT_LT(code.find("void Read(In<T>);"), sibling);
  const auto tasks = run.GraphTasks();
  const auto task = std::find_if(tasks.begin(), tasks.end(), [](const auto& t) {
    return t.at("readable_name") == "Read<int>";
  });
  ASSERT_NE(task, tasks.end());
  EXPECT_EQ(task->at("aie_entry"), "design::" + task.key());
  EXPECT_THAT(code, HasSubstr("TAPA_AIE_INLINE void " + task.key()));
  EXPECT_THAT(code, HasSubstr("::Read<int>(in);"));
  EXPECT_EQ(
      llvm::StringRef(code).count("tapa::aie::frame_t<tapa::istream<T>, 8>&"),
      2u)
      << code;
  EXPECT_THAT(code, HasSubstr("tapa::aie::frame_t<tapa::istream<T>, 8>& in"));
  EXPECT_THAT(code, HasSubstr("tapa::aie::frame_t<tapa::istream<int>, 8>& in"));
  EXPECT_THAT(code, HasSubstr("In<T> in) ;"));
}

// A name imported by an anonymous namespace can hide a template argument
// even when the call itself starts with ::.
TEST(AieTest, TemplateCallsQualifyTypesWithoutChangingDeclarators) {
  const auto run = Analyze("lookup", R"cpp(
    struct Tag {};
    namespace {
    struct Tag {};
    }  // namespace
    struct Item {};
    struct Slot {
      Item item;
    };
    struct Owner {
     private:
      struct Secret {};

     public:
      template <class T, class U = Secret>
      struct Pair {};
    };
    namespace device {
    template <class T, int N>
    struct Box {};
    template <class... Ts>
    [[tapa::target("aie")]]
    void Read(tapa::istream<int>& in) {
      in.read();
    }
    template <>
    [[tapa::target("aie")]]
    void Read<::Tag>(tapa::istream<int>& in) {
      in.read();
    }
    }  // namespace device
    void Feed(tapa::istream<int>& src, tapa::ostream<int>& dst) {
      dst.write(src.read());
    }
    void Top(tapa::istreams<int, 4>& input) {
      tapa::streams<int, 4, 2> src;
      tapa::task()
          .invoke<0, 4>(Feed, input, src)
          .invoke(device::Read<::Tag>, src)
          .invoke(device::Read<int, device::Box<::Tag, 2>>, src)
          .invoke(device::Read<Item Slot::*>, src)
          .invoke(device::Read<Owner::Pair<int>>, src);
    }
  )cpp");
  ASSERT_TRUE(run.ok);
  nlohmann::json calls;
  for (const auto& task : run.GraphTasks()) {
    if (task.contains("aie_entry"))
      calls[task.at("readable_name").get<std::string>()] = task.at("aie_entry");
  }
  EXPECT_EQ(calls, nlohmann::json({
                       {"device::Read<Tag>", "device::Read< ::Tag>"},
                       {"device::Read<int, device::Box<Tag, 2>>",
                        "device::Read<int, ::device::Box< ::Tag, 2>>"},
                   }));
  const auto& code = run.files.at("lookup.cpp");
  EXPECT_THAT(code, HasSubstr("void Read<::Tag>"));
  EXPECT_THAT(code,
              HasSubstr("::device::Read<int, ::device::Box< ::Tag, 2>>(in);"));
  EXPECT_THAT(code, HasSubstr("::device::Read<Item Slot::*>(in);"));
  EXPECT_THAT(code, HasSubstr("::device::Read<Owner::Pair<int>>(in);"));
}

TEST(AieTest, AnAsyncMmapGetsAMoverPerDirectionItsBodyUses) {
  const TreePipelineRun run = Analyze("memory", R"cpp(
    [[tapa::target("aie")]]
    void Scale(tapa::async_mmap<float>& src, tapa::async_mmap<float>& dst,
               int n) {
      float tile[16];
      (src).read_addr.write({0, n});
      (src).read_data.read(tile, 16);
      if constexpr (false) {
        float scratch[8192] = {};
        src.write_addr.write({0, 16});
        src.write_data.write(scratch, 16);
      }
      (dst).write_addr.write({0, 16});
      (dst).write_data.write(tile, 16);
    }
    void Top(tapa::mmap<float> a, tapa::mmap<float> c, int n) {
      tapa::task().invoke(Scale, a, c, n);
    }
  )cpp");
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  EXPECT_EQ(tasks["Scale"]["aie_stack_bytes"], 16 * 4);
  EXPECT_EQ(tasks["Scale"]["ports"][0]["aie_movers"],
            nlohmann::json({{"reads", "tapa_mover_Scale_src_reads"}}));
  EXPECT_EQ(tasks["Scale"]["ports"][1]["aie_movers"],
            nlohmann::json({{"writes", "tapa_mover_Scale_dst_writes"}}));
  // The retained links still point at the generated tasks after the
  // translation unit and its temporary rewriter view have gone away.
  const auto* scale = run.builder.FindTask("Scale");
  ASSERT_NE(scale, nullptr);
  EXPECT_EQ(scale->ports.at(0).UsedMover(/*writes=*/false),
            run.builder.FindTask("tapa_mover_Scale_src_reads"));
  EXPECT_EQ(scale->ports.at(1).UsedMover(/*writes=*/true),
            run.builder.FindTask("tapa_mover_Scale_dst_writes"));
  const nlohmann::json& writes = tasks["tapa_mover_Scale_dst_writes"];
  EXPECT_EQ(writes["synth"], tasks["Top"]["synth"]);
  // The body never reads `write_resp`, so the mover has no response port,
  // and a write request shares its channel with the data.
  ASSERT_EQ(writes["ports"].size(), 2u) << writes;
  EXPECT_EQ(writes["ports"][1]["type"], "float");

  const std::string& tu = run.files.at("memory.cpp");
  const size_t guard =
      tu.find("#ifdef TAPA_TASK_DEF_tapa_mover_Scale_src_reads");
  ASSERT_NE(guard, std::string::npos) << tu;
  const std::string mover = tu.substr(guard, tu.find("#endif", guard) - guard);
  EXPECT_THAT(mover,
              HasSubstr("tapa::internal::serve_reads(mem, requests, data);"));
  EXPECT_THAT(mover,
              HasSubstr("#pragma HLS interface ap_fifo port = requests._"));
}

TEST(AieTest, SharedKernelsEmitEachMoverInOneHlsSource) {
  const std::string header = R"tapa(
    template <typename T>
    [[tapa::target("aie")]]
    inline void Load(tapa::async_mmap<T>& src) {
    #ifndef IDLE_LOAD
      src.read_addr.write(0);
      src.read_data.read();
      if constexpr (sizeof(tapa::istream<int>) == sizeof(void*))
        src.write_addr.write(0);
    #endif
    }
    #ifdef IDLE_LOAD
    template void Load<int>(tapa::async_mmap<int>&);
    #endif
    [[tapa::target("aie")]]
    inline void Store(tapa::async_mmap<int>& dst) {
    #ifndef IDLE_STORE
      dst.write_addr.write(0);
      dst.write_data.write(1);
    #ifdef ACK
      dst.write_resp.read();
    #endif
    #endif
    }
  )tapa";
  const auto build = [&](bool ack, std::string owner = "") {
    return test_support::RunTreePipeline(
        {{"/proj/owner.cpp", owner + "#include \"store.h\"\n"},
         {"/proj/top.cpp",
          R"tapa(
            #include "store.h"
            void Top(tapa::mmap<int> src, tapa::mmap<int> dst) {
              tapa::task().invoke(Load<int>, src).invoke(Store, dst);
            }
          )tapa",
          {"-std=c++17", ack ? "-DACK" : "-UACK"}}},
        "Top", {}, {"-std=c++17"}, {{"/proj/store.h", header}});
  };
  const auto run = build(false);
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  const auto& mover = tasks["tapa_mover_Store_dst_writes"];
  EXPECT_EQ(mover["srcs"], nlohmann::json::array({"owner.cpp"}));
  EXPECT_EQ(tasks["Top"]["srcs"],
            nlohmann::json::array({"owner.cpp", "top.cpp"}));
  EXPECT_EQ(llvm::StringRef(run.files.at("store.h"))
                .count("void tapa_mover_Store_dst_writes("),
            1u);
  // The device must not execute the arm absent from the specialization.
  EXPECT_THAT(run.files.at("store.h"),
              HasSubstr("{ src.write_addr.write(0); "
                        "::tapa::internal::discarded_branch<>(); }"));
  // Only the top instantiates Load. The mover follows its wrapper.
  EXPECT_THAT(run.files.at("top.cpp"),
              HasSubstr("tapa::internal::serve_reads("));
  EXPECT_TRUE(AnyDiagContains(build(true), "rewrite identically"));
  EXPECT_TRUE(AnyDiagContains(build(false, "#define IDLE_STORE\n"),
                              "different channels of 'dst'"));
  EXPECT_TRUE(AnyDiagContains(build(false, "#define IDLE_LOAD\n"),
                              "different channels of 'src'"));
}

TEST(AieTest, SharedTemplateAndMoversKeepTheirPayloadAcrossNamespaces) {
  const auto run = test_support::RunTreePipeline(
      {{"/proj/other.cpp", "#include \"shared.h\"\n"}, {"/proj/top.cpp", R"tapa(
         #include "shared.h"
         namespace app {
           namespace device { using Word = float; }
           void Top(tapa::mmap<::device::Word> memory) {
             tapa::task().invoke(::device::Copy<4>, memory);
           }
         }
       )tapa"}},
      "Top", {}, {"-std=c++17"}, {{"/proj/shared.h", R"tapa(
        namespace device {
          using Word = int;
          template <int N>
          [[tapa::target("aie")]]
          inline void Copy(tapa::async_mmap<Word>& mem) {
            mem.read_addr.write(N);
            mem.write_addr.write(0);
            mem.write_data.write(mem.read_data.read());
          }
        }
      )tapa"}});
  ASSERT_TRUE(run.ok);
  const auto& code = run.files.at("top.cpp");
  // One memory on the wrapper, plus a memory and a payload on each mover.
  EXPECT_EQ(llvm::StringRef(code).count("::device::Word>"), 5u);
  EXPECT_THAT(
      code,
      HasSubstr("ostream<tapa::internal::memory_beat<::device::Word>>& data"));
  EXPECT_THAT(
      code,
      HasSubstr(
          "istream<tapa::internal::write_beat<::device::Word>>& requests"));
}

// An AI Engine top keeps its graph's definition, and also gets the HLS stub
// of the PL kernel that carries its frame arguments through rings where
// only PL drives the graph (a VCK5000); synth picks one per platform.
TEST(AieTest, AnAieTopAlsoGetsItsPlKernelStub) {
  const TreePipelineRun run = Analyze("pl_kernel", R"tapa(
          void Turn([[tapa::frame(64)]] tapa::istream<float>& in,
                    [[tapa::frame(64)]] tapa::ostream<float>& out, int n) {
            for (int i = 0; i < n * 64; ++i) out.write(in.read());
          }
          [[tapa::target("aie")]]
          void Top(tapa::istreams<float, 2>& rows,
                   [[tapa::ring(8)]] tapa::ostreams<float, 2>& cols, int n) {
            tapa::task().invoke<0, 2>(Turn, rows, cols, n);
          }
        )tapa",
                                      "Top", {}, FlowTarget::kXilinxVitis);
  ASSERT_TRUE(run.ok);
  const auto top = run.GraphTasks()["Top"];
  EXPECT_EQ(top["synth"], "aie");
  EXPECT_EQ(top["ports"][0]["ring"], 4);
  EXPECT_EQ(top["ports"][1]["ring"], 8);
  EXPECT_FALSE(top["ports"][2].contains("ring"));
  EXPECT_EQ(top["defines"], nlohmann::json::array({"TAPA_TASK_DEF_Top"}));
  EXPECT_EQ(top["pl_kernel_defines"],
            nlohmann::json::array({"TAPA_PL_KERNEL_Top"}));

  const std::string& tu = run.files.at("pl_kernel.cpp");
  const size_t graph = tu.find("#ifdef TAPA_TASK_DEF_Top");
  const size_t kernel = tu.find("#elif defined(TAPA_PL_KERNEL_Top)", graph);
  const size_t stub = tu.find("#else", kernel);
  ASSERT_NE(graph, std::string::npos) << tu;
  ASSERT_NE(kernel, std::string::npos) << tu;
  ASSERT_NE(stub, std::string::npos) << tu;
  const std::string aie = tu.substr(graph, kernel - graph);
  const std::string pl = tu.substr(kernel, stub - kernel);
  const std::string other = tu.substr(stub, tu.find("#endif", stub) - stub);
  EXPECT_THAT(aie, HasSubstr("TAPA_AIE_INLINE void Top("));
  EXPECT_THAT(aie, HasSubstr(".invoke<0, 2>(Turn"));
  EXPECT_THAT(pl, HasSubstr("extern \"C\""));
  EXPECT_THAT(pl,
              HasSubstr("Top(uint64_t rows_0_offset, uint64_t rows_1_offset"));
  EXPECT_THAT(
      pl,
      HasSubstr("uint32_t rows_1_host_frames, uint32_t& rows_1_kernel_frames, "
                "uint64_t& rows_1_ring_shape, uint32_t cols_0_host_frames"));
  EXPECT_THAT(pl,
              HasSubstr("HLS interface s_axilite port = cols_1_kernel_frames"));
  EXPECT_THAT(pl, Not(HasSubstr(".invoke")));
  EXPECT_THAT(other, HasSubstr("void Top(tapa::istreams<float, 2>& rows"));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::")));
}

TEST(AieTest, PipelineUnrollsNestedLoops) {
  const auto automatic_tu = Rewrite("nested_pipeline", WithAieAdd(R"tapa(
          [[tapa::pipeline]] for (int i = 0; i < n; ++i) {
            for (int j = 0; j < 4; ++j) c.write(a.read());
          })tapa"));
  EXPECT_THAT(automatic_tu, HasSubstr("chess_prepare_for_pipelining"));
  EXPECT_EQ(llvm::StringRef(automatic_tu).count("chess_flatten_loop"), 1);

  const auto disabled = Rewrite("pipeline_off", WithAieAdd(R"tapa(
          [[tapa::pipeline(false)]] for (int i = 0; i < n; ++i) {
            for (int j = 0; j < 4; ++j) c.write(a.read());
          })tapa"));
  EXPECT_THAT(disabled, HasSubstr("chess_no_prepare_for_pipelining"));
  EXPECT_THAT(disabled, Not(HasSubstr("chess_flatten_loop")));

  const auto explicit_unroll =
      Rewrite("nested_explicit_unroll", WithAieAdd(R"tapa(
          [[tapa::pipeline]] for (int i = 0; i < n; ++i) {
            [[tapa::unroll]] for (int j = 0; j < 4; ++j)
              c.write(a.read());
          })tapa"));
  EXPECT_EQ(llvm::StringRef(explicit_unroll).count("chess_flatten_loop"), 1);

  // The unbraced j loop is itself the pipeline body. Only the nearest
  // pipeline should unroll the innermost loop, even below a partial unroll.
  const auto loops = Rewrite("nested_pipelines", WithAieAdd(R"tapa(
          [[tapa::pipeline]] for (int i = 0; i < n; ++i)
            for (int j = 0; j < 4; ++j) {
              [[tapa::pipeline]] for (int k = 0; k < 4; ++k) {
                [[tapa::pipeline(false), tapa::unroll(2)]]
                for (int l = 0; l < 4; ++l) {
                  for (int m = 0; m < 4; ++m) c.write(a.read());
                }
              }
            })tapa"));
  EXPECT_THAT(loops, HasSubstr("++j) chess_flatten_loop {"));
  EXPECT_EQ(llvm::StringRef(loops).count("chess_prepare_for_pipelining"), 2);
  EXPECT_EQ(llvm::StringRef(loops).count("chess_no_prepare_for_pipelining"), 1);
  EXPECT_EQ(llvm::StringRef(loops).count("chess_unroll_loop(2)"), 1);
  EXPECT_EQ(llvm::StringRef(loops).count("chess_flatten_loop"), 3) << loops;

  // A function-level pipeline has no chess form: ignored, like other
  // HLS-only attributes, so a portable source still builds.
  const auto function_level = Rewrite("function_pipeline", Design(R"tapa(
        [[tapa::target("aie")]] [[tapa::pipeline]]
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          for (int i = 0; i < n; ++i) c.write(a.read());
        }
      )tapa"));
  EXPECT_THAT(function_level, Not(HasSubstr("chess_prepare_for_pipelining")));
}

TEST(AieTest, PlOnlyAttrsAreIgnoredWithoutChangingThePlVariant) {
  const std::string add = R"tapa(
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          [[tapa::partition("complete")]] float bias[4] = {};
          [[tapa::pipeline]] [[tapa::dependence("c")]]
          for (int i = 0; i < n; ++i)
            c.write(a.read() + bias[i % 4]);
        }
      )tapa";
  const auto run = Analyze("pl_only_attrs",
                           Design("\n        [[tapa::target(\"aie\")]]" + add));
  ASSERT_TRUE(run.ok);
  const auto pl = Analyze("pl_only_attrs_hls", Design(add), "Top",
                          {{"Add", SynthTarget::HLS}});
  ASSERT_TRUE(pl.ok);
  const std::string& tu = pl.files.at("pl_only_attrs_hls.cpp");
  EXPECT_THAT(tu, HasSubstr("HLS array_partition"));
  EXPECT_THAT(tu, HasSubstr("HLS dependence"));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::partition")));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::dependence")));
}

TEST(AieTest, TripcountBoundsTheLoopItIsWrittenOn) {
  const auto tu = Rewrite("tripcount", WithAieAdd(R"tapa(
          [[tapa::pipeline]] [[tapa::tripcount(1, 4)]]
          for (int i = 0; i < n; ++i)
            c.write(a.read());
          [[tapa::tripcount(2, 8)]] { c.write(a.read()); })tapa"));
  EXPECT_THAT(tu,
              HasSubstr("chess_loop_range(1, 4) chess_prepare_for_pipelining"));
  EXPECT_EQ(llvm::StringRef(tu).count("chess_loop_range"), 1)
      << "a region is not a loop: " << tu;
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::tripcount")));
}

TEST(AieTest, MappingWinsOverTheAttributeAndNamesARealTask) {
  const std::string add = R"cpp(
    [[tapa::target("aie")]]
    void Add([[tapa::frame(64)]] tapa::istream<float>& a,
             tapa::ostream<float>& c, int n) {
      for (int i = 0; i < n; ++i) c.write(a.read());
    }
  )cpp";
  // Mapped to PL, the same source builds there; its frame stays in the graph
  // as the channel contract every target checks.
  const TreePipelineRun pl =
      Analyze("map_hls", Design(add), "Top", {{"Add", SynthTarget::HLS}});
  ASSERT_TRUE(pl.ok);
  const auto pl_add = pl.GraphTasks()["Add"];
  EXPECT_EQ(pl_add["synth"], "hls");
  EXPECT_EQ(pl_add["ports"][0]["frame"], 64);

  const TreePipelineRun aie = Analyze(
      "map_aie", Design(R"cpp(
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          for (int i = 0; i < n; ++i) c.write(a.read());
        }
      )cpp"),
      "Top", {{"Add", SynthTarget::Aie}});
  ASSERT_TRUE(aie.ok);
  EXPECT_EQ(aie.GraphTasks()["Add"]["synth"], "aie");
  // With no attribute before `void`, the guard and the inline marker share
  // an offset; the marker must stay inside the guard, or every PL task's
  // HLS compile of this file meets an undefined `TAPA_AIE_INLINE`.
  const std::string& mapped = aie.files.at("map_aie.cpp");
  const auto marker = mapped.find("TAPA_AIE_INLINE");
  const auto signature = mapped.find("void Add(");
  EXPECT_LT(mapped.find("#ifdef TAPA_TASK_DEF_Add"), marker) << mapped;
  EXPECT_LT(marker, signature) << mapped;
  EXPECT_NE(signature, std::string::npos) << mapped;

  const TreePipelineRun typo =
      Analyze("map_typo", Design(add), "Top", {{"Ad", SynthTarget::Aie}});
  EXPECT_FALSE(typo.ok);
  EXPECT_TRUE(AnyDiagContains(typo, "--target maps 'Ad'"));

  // A helper, or a task the top never reaches, is no task of this graph:
  // the mapping used to be accepted and ignored.
  const std::string extra = add + R"cpp(
    float Scale(float x) { return 2 * x; }
    void Spare(tapa::istream<float>& a, tapa::ostream<float>& c) {}
  )cpp";
  for (const char* name : {"Scale", "Spare"}) {
    const TreePipelineRun unreached = Analyze(
        "map_unreached", Design(extra), "Top", {{name, SynthTarget::Aie}});
    EXPECT_FALSE(unreached.ok) << name;
    ASSERT_EQ(unreached.builder.errors().size(), 1u) << name;
    EXPECT_THAT(
        unreached.builder.errors().front(),
        HasSubstr("but no task of that name runs under the top-level task"));
  }
}

TEST(AieTest, AnUpperTaskTargetIsItsSubtreesDefault) {
  const std::string leaves = R"cpp(
    void Inc(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      for (int i = 0; i < n; ++i) c.write(a.read() + 1);
    }
  )cpp";
  const std::string upper = R"cpp(
    [[tapa::target("aie")]]
    void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      tapa::stream<float> mid;
      tapa::task().invoke(Inc, a, mid, n).invoke(Inc, mid, c, n);
    }
  )cpp";
  const TreePipelineRun run = Analyze("upper", Design(leaves + upper));
  ASSERT_TRUE(run.ok);
  const auto tasks = run.GraphTasks();
  EXPECT_EQ(tasks["Add"]["synth"], "aie");
  EXPECT_EQ(tasks["Inc"]["synth"], "aie");
  EXPECT_EQ(tasks["Load"]["synth"], "hls");

  // An explicit target wins over the inherited one.
  const TreePipelineRun pl_leaf = Analyze(
      "upper_pl_leaf", Design("[[tapa::target(\"hls\")]]" + leaves + upper));
  ASSERT_TRUE(pl_leaf.ok);
  EXPECT_EQ(pl_leaf.GraphTasks()["Inc"]["synth"], "hls");

  // Inheriting the AI Engine through one invoker and the PL through
  // another leaves no single fabric to run on.
  const TreePipelineRun both = Analyze("upper_both", leaves + upper + R"cpp(
    void Top(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      tapa::stream<float> mid;
      tapa::task().invoke(Add, a, mid, n).invoke(Inc, mid, c, n);
    }
  )cpp");
  EXPECT_FALSE(both.ok);
  EXPECT_TRUE(AnyDiagContains(both, "inherits the AI Engine from 'Add'"));

  // Swap which upper is an ignored software model. Only the re-enabled
  // one supplies a target for their shared child.
  const TreePipelineRun swapped = Analyze(
      "swap_ignored", leaves + upper + R"cpp(
        [[tapa::target("ignore")]]
        void Model(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          tapa::task().invoke(Inc, a, c, n);
        }
        void Top(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          tapa::stream<float> mid;
          tapa::task().invoke(Add, a, mid, n).invoke(Model, mid, c, n);
        }
      )cpp",
      "Top", {{"Add", SynthTarget::Ignore}, {"Model", SynthTarget::Aie}});
  ASSERT_TRUE(swapped.ok) << swapped.json;
  EXPECT_EQ(swapped.GraphTasks()["Inc"]["synth"], "aie");

  // An AI Engine top sets the default and stays the PL kernel itself.
  const TreePipelineRun aie_top = Analyze("aie_top", leaves + R"cpp(
    [[tapa::target("hls")]]
    void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
      for (int i = 0; i < n; ++i) out.write(mem[i]);
    }
    [[tapa::target("hls")]]
    void Store(tapa::istream<float>& in, tapa::mmap<float> mem, int n) {
      for (int i = 0; i < n; ++i) mem[i] = in.read();
    }
    [[tapa::target("aie")]]
    void Top(tapa::mmap<const float> a, tapa::mmap<float> c, int n) {
      tapa::stream<float> a_q;
      tapa::stream<float> c_q;
      tapa::task()
          .invoke(Load, a, n, a_q)
          .invoke(Inc, a_q, c_q, n)
          .invoke(Store, c_q, c, n);
    }
  )cpp");
  ASSERT_TRUE(aie_top.ok);
  const auto top_tasks = aie_top.GraphTasks();
  EXPECT_EQ(top_tasks["Top"]["synth"], "hls");
  EXPECT_EQ(top_tasks["Inc"]["synth"], "aie");
  EXPECT_EQ(top_tasks["Load"]["synth"], "hls");

  // With no PL task below it and no memory, it needs no PL kernel and
  // stays on the AI Engine: its stream arguments are not AXIS ports.
  const TreePipelineRun aie_only = Analyze("aie_only", leaves + R"cpp(
    [[tapa::target("aie")]]
    void Top(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      tapa::stream<float> mid;
      tapa::task().invoke(Inc, a, mid, n).invoke(Inc, mid, c, n);
    }
  )cpp");
  ASSERT_TRUE(aie_only.ok);
  EXPECT_EQ(aie_only.GraphTasks()["Top"]["synth"], "aie");
  EXPECT_THAT(aie_only.files.at("aie_only.cpp"), Not(HasSubstr("qdma_axis")));

  // PL movers serve memory, so a top taking any stays the PL kernel.
  const TreePipelineRun memory = Analyze("aie_top_memory", R"cpp(
    void Fetch(tapa::async_mmap<float>& src, int n) {
      float tile[16];
      src.read_addr.write({0, n});
      src.read_data.read(tile, 16);
    }
    [[tapa::target("aie")]]
    void Top(tapa::mmap<float> a, int n) {
      tapa::task().invoke(Fetch, a, n);
    }
  )cpp");
  ASSERT_TRUE(memory.ok);
  const auto memory_tasks = memory.GraphTasks();
  EXPECT_EQ(memory_tasks["Top"]["synth"], "hls");
  EXPECT_EQ(memory_tasks["Fetch"]["synth"], "aie");
}

TEST(AieTest, IneligibleConstructsAreRejectedAtTheirSite) {
  const struct {
    const char* name;
    const char* add;
    const char* message;
  } cases[] = {
      {"close", R"cpp(
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
           for (int i = 0; i < n; ++i) c.write(a.read());
           c.close();
         })cpp",
       "'close' in AI Engine task 'Add' has no AI Engine form"},
      // Even a discarded branch must resolve nondependent names.
      {"discarded_close", R"cpp(
         template <bool End>
         void Finish(tapa::ostream<float>& out) {
           if constexpr (End) out.close();
         }
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
           for (int i = 0; i < n; ++i) c.write(a.read());
           Finish<false>(c);
         })cpp",
       "'close' in AI Engine task 'Add' has no AI Engine form"},
      // The code the task calls runs on the AI Engine too.
      {"helper_close", R"cpp(
         void Finish(tapa::ostream<float>& out) {
           out.close();
         }
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
           for (int i = 0; i < n; ++i) c.write(a.read());
           Finish(c);
         })cpp",
       "'close' in AI Engine task 'Add' has no AI Engine form"},
      {"peek", R"cpp(
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
           c.write(a.peek(nullptr));
         })cpp",
       "blocking and expose no occupancy"},
      {"narrow", R"cpp(
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n,
                  tapa::istream<short>& s) {
           for (int i = 0; i < n; ++i) c.write(a.read());
         })cpp",
       "carries 16-bit elements"},
      {"frame_on_scalar", R"cpp(
         [[tapa::target("aie")]]
         void Add(tapa::istream<float>& a, tapa::ostream<float>& c,
                  [[tapa::frame(8)]] int n) {
           for (int i = 0; i < n; ++i) c.write(a.read());
         })cpp",
       "[[tapa::frame(N)]] needs a positive N"},
  };
  for (const auto& c : cases) {
    const TreePipelineRun run = Analyze(c.name, Design(c.add));
    EXPECT_FALSE(run.ok) << c.name;
    EXPECT_TRUE(AnyDiagContains(run, c.message)) << c.name;
  }

  const TreePipelineRun top = Analyze("top", R"cpp(
    [[tapa::target("aie")]] void Top(tapa::istream<float>& a) {
      a.read();
    }
  )cpp");
  EXPECT_FALSE(top.ok);
  EXPECT_TRUE(
      AnyDiagContains(top, "is a leaf and cannot run on the AI Engine"));
}

TEST(AieTest, BulkReadsBlockWhereNonBlockingReadsAreRejected) {
  const TreePipelineRun bulk =
      Analyze("bulk", Design(R"cpp(
                [[tapa::target("aie")]]
                void Add([[tapa::frame(64)]] tapa::istream<float>& a,
                         tapa::ostream<float>& c, int n) {
                  float block[64];
                  a.read(block, 64);
                  c.write(block, 64);
                }
              )cpp"));
  EXPECT_TRUE(bulk.ok);

  const TreePipelineRun nonblocking = Analyze("nonblocking", WithAieAdd(R"tapa(
          c.write(a.read(nullptr));)tapa"));
  EXPECT_FALSE(nonblocking.ok);
  EXPECT_TRUE(
      AnyDiagContains(nonblocking, "AI Engine stream reads are blocking"));
}

TEST(AieTest, MixedTemplateTargetsGetIndependentBackends) {
  const auto tu = Rewrite("mixed_template", R"tapa(
    template <typename T>
    [[tapa::pipeline]] void Pass(tapa::istream<T>& in, tapa::ostream<T>& out) {
      [[tapa::pipeline]] for (int i = 0; i < 1; ++i)
        out.write(in.read());
    }
    [[tapa::target("aie")]]
    void AieUpper(tapa::istream<float>& in, tapa::ostream<float>& out) {
      tapa::task().invoke(Pass<float>, in, out);
    }
    void SrcF(tapa::ostream<float>& out) { out.write(0.f); }
    void SinkF(tapa::istream<float>& in) { in.read(); }
    void SrcI(tapa::ostream<int>& out) { out.write(0); }
    void SinkI(tapa::istream<int>& in) { in.read(); }
    void Top() {
      tapa::stream<float> af, bf;
      tapa::stream<int> ai, bi;
      tapa::task()
          .invoke(SrcF, af)
          .invoke(AieUpper, af, bf)
          .invoke(SinkF, bf)
          .invoke(SrcI, ai)
          .invoke(Pass<int>, ai, bi)
          .invoke(SinkI, bi);
    }
  )tapa");
  EXPECT_THAT(tu, HasSubstr("#elif "));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::pipeline")));
  EXPECT_THAT(tu, HasSubstr("TAPA_AIE_INLINE void Pass"));
  EXPECT_THAT(tu, HasSubstr("chess_prepare_for_pipelining"));
  EXPECT_THAT(tu, HasSubstr("_Pragma(\"HLS pipeline\")"));
}

TEST(AieTest, HelpersGetTargetVariants) {
  const auto tu = Rewrite("helper_pipeline", Design(R"tapa(
        void Copy(tapa::istream<float>& in, tapa::ostream<float>& out, int n) {
          [[tapa::pipeline]] for (int i = 0; i < n; ++i)
            out.write(in.read());
        }
        [[tapa::target("aie")]]
        void Add(tapa::istream<float>& in, tapa::ostream<float>& out, int n) {
          Copy(in, out, n);
        }
      )tapa"));
  const auto first = tu.find("void Copy(");
  const auto second = tu.rfind("void Copy(");
  const auto guard = tu.rfind("#ifdef TAPA_TARGET_AIE_", first);
  const auto fallback = tu.find("#else", guard);
  const auto end = tu.find("#endif", fallback);
  const auto chess = tu.find("chess_prepare_for_pipelining", first);
  const auto pl = tu.find("__attribute__((noinline))", fallback);
  EXPECT_LT(guard, first) << tu;
  EXPECT_LT(first, chess) << tu;
  EXPECT_LT(chess, fallback) << tu;
  EXPECT_LT(fallback, pl) << tu;
  EXPECT_LT(pl, second) << tu;
  EXPECT_LT(second, end) << tu;
  EXPECT_NE(end, std::string::npos) << tu;
  EXPECT_EQ(llvm::StringRef(tu).count("void Copy("), 2u) << tu;
}

// The leaf TU sees no top declaration. Both TUs still need the same
// helper variants in their shared header, even when every task is on AIE.
TEST(AieTest, SharedHelpersUseWholeProgramTargets) {
  for (const auto target : {SynthTarget::HLS, SynthTarget::Aie}) {
    const auto run = test_support::RunTreePipeline(
        {{"/proj/src/top.cpp", R"tapa(
          #include "copy.h"
          void Leaf(tapa::istream<int>&, tapa::ostream<int>&, int);
          void Top(tapa::istream<int>& in, tapa::ostream<int>& out, int n) {
            tapa::task().invoke(Leaf, in, out, n);
          }
        )tapa"},
         {"/proj/src/leaf.cpp", R"tapa(
          #include "copy.h"
          [[tapa::target("aie")]]
          void Leaf(tapa::istream<int>& in, tapa::ostream<int>& out, int n) {
            Copy(in, out, n);
          }
        )tapa"}},
        "Top", {}, {"-std=c++17"}, {{"/proj/src/copy.h", R"cpp(
                                       inline void Copy(tapa::istream<int>& in,
                                                        tapa::ostream<int>& out,
                                                        int n) {
                                         [[tapa::pipeline]] for (int i = 0; i < n; ++i)
                                           out.write(in.read());
                                       }
                                     )cpp"}},
        {{"Top", target}});
    ASSERT_TRUE(run.ok);
    const auto& header = run.files.at("copy.h");
    EXPECT_THAT(header, HasSubstr("chess_prepare_for_pipelining"));
    EXPECT_EQ(header.find("HLS pipeline") != std::string::npos,
              target == SynthTarget::HLS)
        << header;
  }
}

TEST(AieTest, RecursiveUpperTasksAreRejectedInsteadOfLooping) {
  const TreePipelineRun run = Analyze("recursive_upper", R"cpp(
    void B();
    [[tapa::target("aie")]] void A() { tapa::task().invoke(B); }
    void B() { tapa::task().invoke(A); }
    void Top() { tapa::task().invoke(A); }
  )cpp");
  EXPECT_FALSE(run.ok);
  EXPECT_TRUE(AnyDiagContains(run, "task invocation cycle"));
}

// Each target variant of a shared helper is rewritten on a scratch copy.
// An attribute a macro spells used to fail there ("this run recorded no
// token stream"): the copies now compose macro edits into splices of their
// own.
TEST(AieTest, HelperVariantsRewriteThroughMacros) {
  const auto tu = Rewrite("helper_macro", Design(R"tapa(
#define PIPE [[tapa::pipeline]]
#define VALUE(name) int name() { return 1; }
#define BOTH VALUE(First) VALUE(Second)
#define BODY { return First() + Second(); }
        BOTH
        int Sum() BODY
        struct Counter {
          int value;
          Counter() : value(Sum()) {}
        };
        void Copy(tapa::istream<float>& in, tapa::ostream<float>& out, int n) {
#if defined(TAPA_TARGET_AIE_)
          [[tapa::pipeline(2)]] for (int i = 0; i < n; ++i)
            out.write(in.read() + 1);
#else
          PIPE for (int i = 0; i < n; ++i) out.write(in.read());
#endif
        }
        [[tapa::target("aie")]]
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          Copy(a, c, n);
        }
      )tapa"));
  // First and Second come from one invocation and share one guard.
  // A constructor initializer list needs a body in every branch.
  const auto macros = tu.find("#define PIPE ");
  ASSERT_NE(macros, std::string::npos) << tu;
  EXPECT_EQ(llvm::StringRef(tu).substr(macros).count("#ifdef TAPA_TARGET_AIE_"),
            4u)
      << tu;
  EXPECT_THAT(tu, HasSubstr("chess_prepare_for_pipelining"));
  EXPECT_THAT(tu, HasSubstr("_Pragma(\"HLS pipeline\")"));
  EXPECT_THAT(tu, Not(HasSubstr("PIPE for")));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::pipeline(2)]]")));
  EXPECT_EQ(llvm::StringRef(tu).count("out.write(in.read() + 1)"), 2u) << tu;
  EXPECT_EQ(llvm::StringRef(tu).count("int First ( ) {"), 1u) << tu;
  EXPECT_EQ(llvm::StringRef(tu).count("int Second ( ) {"), 1u) << tu;
  EXPECT_EQ(llvm::StringRef(tu).count("int Sum() BODY"), 2u) << tu;
  EXPECT_EQ(llvm::StringRef(tu).count("Counter() : value(Sum()) {"), 2u) << tu;
}

// Both a guard over multiple helpers and a splice of a loop must include
// the arguments following the alias. A partial splice runs ++next twice.
TEST(AieTest, MacroAliasesConsumeTheirArgumentsOnce) {
  const auto tu = Rewrite("alias", Design(R"tapa(
#define VALUE(name) int name() { return 1; }
#define PAIR VALUE(First) VALUE
        PAIR(Second)
#define LOOP(x) for (int i = 0; i < n; ++i) { c.write(a.read() + x); }
#define STEP [[tapa::pipeline]] LOOP
        [[tapa::target("aie")]]
        void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
          int next = First() + Second();
          STEP(++next);
        }
      )tapa"));
  EXPECT_THAT(tu, HasSubstr("#ifdef TAPA_TARGET_AIE_\nPAIR(Second)"));
  EXPECT_THAT(tu, HasSubstr("int Second ( ) {"));
  EXPECT_THAT(tu, HasSubstr("chess_prepare_for_pipelining"));
  EXPECT_THAT(tu, HasSubstr("+ ++ next"));
  EXPECT_THAT(tu, Not(HasSubstr("(++next)")));
}

constexpr char kClosingLoad[] = R"tapa(
    void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
      for (int i = 0; i < n; ++i) out.write(mem[i]);
      out.close();
    })tapa";

constexpr char kAieCopy[] = R"tapa(
    [[tapa::target("aie")]]
    void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      for (int i = 0; i < n; ++i) c.write(a.read());
    })tapa";

TEST(AieTest, APlTaskMustNotCloseThroughHelpersAliasesOrUpperTasks) {
  const struct {
    const char* name;
    const char* load;
  } cases[] = {
      {"helper_eot", R"cpp(
         void Finish(tapa::ostream<float>& out) {
           out.close();
         }
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           for (int i = 0; i < n; ++i) out.write(mem[i]);
           Finish(out);
         })cpp"},
      {"helper_decl_eot", R"cpp(
         void Finish(tapa::ostream<float>&, tapa::ostream<float>& out);
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           tapa::stream<float> spare;
           Finish(out, spare);
         }
         void Finish(tapa::ostream<float>& out, tapa::ostream<float>& spare) {
           out.close();
         })cpp"},
      {"constructor_eot", R"cpp(
         struct Finish {
           explicit Finish(tapa::ostream<float>& out) { out.close(); }
         };
         struct Pipeline {
           Finish finish;
           explicit Pipeline(tapa::ostream<float>& out) : finish(out) {}
         };
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           Pipeline pipeline(out);
         })cpp"},
      {"lambda_eot", R"cpp(
         void Load(tapa::mmap<const float> mem, int n,
                   tapa::ostream<float>& out) {
           auto finish = [](tapa::ostream<float>& stream) { stream.close(); };
           finish(out);
         })cpp"},
      {"alias_eot", R"cpp(
         void Load(tapa::mmap<const float> mem, int n,
                   tapa::ostream<float>& out) {
           for (int i = 0; i < n; ++i) out.write(mem[i]);
           auto& alias = out;
           tapa::ostream<float>& same{alias};
           (same).close();
         })cpp"},
      {"copied_alias_eot", R"cpp(
         void Finish(tapa::ostream<float> out) {
           using View = tapa::ostream<float>;
           tapa::stream<float> spare;
           auto copy = out;
           auto selected = true ? View{copy} : View{spare};
           selected.close();
         }
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           Finish(out);
         })cpp"},
      {"moved_alias_eot", R"cpp(
         namespace std {
         template <class T>
         T&& move(T&);
         }
         void Finish(tapa::ostream<float>&) {}
         void Finish(tapa::ostream<float>&& out) { out.close(); }
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           auto copy = std::move(out);
           Finish(static_cast<tapa::ostream<float>&&>(copy));
         })cpp"},
      {"shadowed_alias_eot", R"cpp(
         void Finish(tapa::ostream<float>& out, tapa::ostream<float>& other) {
           auto& alias = out;
           {
             auto& alias = other;
             (void)alias;
           }
           alias.close();
         }
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           tapa::stream<float> spare;
           for (int i = 0; i < n; ++i) out.write(mem[i]);
           Finish(out, spare);
         })cpp"},
      {"upper_eot", R"cpp(
         void Leaf(tapa::ostream<float>& out) { out.close(); }
         void Load(tapa::mmap<const float> mem, int n, tapa::ostream<float>& out) {
           tapa::task().invoke(Leaf, out);
         })cpp"},
  };
  for (const auto& c : cases) {
    const TreePipelineRun run = Analyze(c.name, Design(kAieCopy, c.load));
    EXPECT_FALSE(run.ok) << c.name;
    EXPECT_TRUE(AnyDiagContains(run, "closes its stream")) << c.name;
  }
}

TEST(AieTest, AStreamCloseFollowsTheLinkedHelperSpecialization) {
  const std::string declarations = R"cpp(
    using Out = tapa::ostream<int>;
    Out& Receiver(Out&);
    template <int>
    void Finish(Out&);
    extern template void Finish<0>(Out&);
    extern template void Finish<1>(Out&);
  )cpp";
  const std::string helpers = declarations + R"cpp(
    Out& Receiver(Out& out) {
      return out;
    }
    static void Local(Out& out) { out.close(); }
    template <int N>
    void Finish(Out& result) {
      if constexpr (N) Local(result);
    }
    template void Finish<0>(Out&);
    template void Finish<1>(Out&);
  )cpp";
  const std::string design = declarations + R"cpp(
    static void Local(Out&) {}
    void Load(Out& out) {
      tapa::stream<int> spare;
      Receiver(spare).close();
      Local(out);
      auto get = [&out]() -> Out& { return Receiver(out); };
      Finish<SELECTED>(get());
    }
    [[tapa::target("aie")]] void Read(tapa::istream<int>& in) { in.read(); }
    void Top() {
      tapa::stream<int> q;
      tapa::task().invoke(Load, q).invoke(Read, q);
    }
  )cpp";
  for (const std::string selected : {"0", "1"}) {
    const VirtualTu top{"/proj/top.cpp", design},
        helper{"/proj/helper.cpp", helpers};
    for (const auto& order :
         {std::vector{top, helper}, std::vector{helper, top}}) {
      const auto run = test_support::RunTreePipeline(
          order, "Top", {}, {"-std=c++17", "-DSELECTED=" + selected});
      EXPECT_EQ(run.ok, selected == "0") << selected;
      EXPECT_EQ(AnyDiagContains(run, "closes its stream 'out'"),
                selected == "1")
          << selected;
    }
  }
}

TEST(AieTest, AStreamCloseFollowsOnlyItsOwnArrayLane) {
  const std::string code = R"cpp(
    using Pair = tapa::ostreams<int, 2>;
    Pair& Forward(Pair& pair) { return pair; }
    void Finish(Pair& pair, int i) {
      if constexpr (auto&& out = RECEIVER; sizeof(pair) < 64) {
        (out << 1).operator<<(2).close();
      } else {
        pair[1].close();
      }
    }
    void Load(tapa::ostreams<int, 2>& out, int i) { Finish(out, i); }
    void Kernel(tapa::istream<int>& in) { in.read(); }
    [[tapa::target("hls")]] void Drain(tapa::istream<int>& in) {}
    [[tapa::target("aie")]] void Route(tapa::istreams<int, 2>& in) {
      tapa::task().invoke(Kernel, in[1]).invoke(Drain, in[0]);
    }
    void Top(int i) {
      tapa::streams<int, 2> fifo;
      tapa::task().invoke(Load, fifo, i).invoke(Route, fifo);
    }
  )cpp";
  for (const std::string receiver :
       {"pair[LANE]", "Forward(pair)[LANE]", "pair.operator[](LANE)",
        "(pair[0] << 3, pair[LANE])", "(pair[1] << 3, pair)[LANE]",
        "static_cast<tapa::ostreams<int, 2>&>(pair)[LANE]",
        "true ? pair[LANE] : pair[1]", "i == 0 ? pair[0] : pair[LANE]",
        "(i ? tapa::ostreams<int, 2>{pair} : pair)[LANE]"}) {
    for (const std::string lane : {"0", "1", "i"}) {
      std::string source = code;
      source.replace(source.find("RECEIVER"), 8, receiver);
      source.replace(source.find("LANE"), 4, lane);
      const auto run = Analyze("lane_close_" + lane, source);
      EXPECT_EQ(run.ok, lane == "0") << receiver << lane;
      EXPECT_EQ(AnyDiagContains(run, "closes its stream 'out[1]'"), lane != "0")
          << receiver << lane;
    }
  }

  // TAPA sees a small stream view. A different HLS layout must not
  // activate the discarded close or redirect the selected one.
  const auto routed = Rewrite(
      "layout",
      std::string(code).replace(
          code.find("RECEIVER"), 8,
          "sizeof(pair) < 64 ? pair[sizeof(pair) < 64 ? 0 : 1] : pair[1]"));
  EXPECT_THAT(routed,
              HasSubstr("checked_stream_selector<1, bool(sizeof(pair) < 64)>"));
  EXPECT_THAT(
      routed,
      HasSubstr("checked_stream_selector<0, int(sizeof(pair) < 64 ? 0 : 1)>"));
  EXPECT_THAT(routed, HasSubstr("::tapa::internal::discarded_branch<>();"));
}

TEST(AieTest, APlTaskMustNotCloseIntoAPlUpperTaskOfAnAiEngineTask) {
  // The reader is the AI Engine task a PL upper task hands the stream to:
  // only a directly invoked AI Engine reader used to be checked.
  const std::string add = R"cpp(
    [[tapa::target("aie")]]
    void Inner(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      for (int i = 0; i < n; ++i) c.write(a.read());
    }
    [[tapa::target("hls")]]
    void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      tapa::task().invoke(Inner, a, c, n);
    }
  )cpp";
  const auto run = Analyze("upper_reader_eot", Design(add, kClosingLoad));
  EXPECT_FALSE(run.ok);
  EXPECT_TRUE(AnyDiagContains(
      run,
      "task 'Load' closes its stream 'out', which feeds the AI Engine "
      "task 'Inner' through 'a_q' in 'Top'"));
}

TEST(AieTest, ForwardDeclarationsCarryFramesWithoutLeaking) {
  const std::string code = Design(R"cpp(
    // The declaration swaps the names. The first parameter has the frame.
    void Add([[tapa::frame(64)]] tapa::istream<float>& c,
             tapa::ostream<float>& a, int n);
    [[tapa::target("aie")]]
    void Add(tapa::istream<float>& a, tapa::ostream<float>& c, int n) {
      for (int i = 0; i < n; ++i) c.write(a.read());
    }
  )cpp");
  const TreePipelineRun aie = Analyze("decl_aie", code);
  ASSERT_TRUE(aie.ok);
  const auto add = aie.GraphTasks()["Add"];
  EXPECT_EQ(add["ports"][0]["frame"], 64);
  EXPECT_FALSE(add["ports"][1].contains("frame"));
  const std::string& tu = aie.files.at("decl_aie.cpp");
  EXPECT_THAT(tu, HasSubstr("tapa::aie::frame_t<tapa::istream<float>, 64>& a"));
  EXPECT_THAT(tu, Not(HasSubstr("[[tapa::frame")));

  const TreePipelineRun pl =
      Analyze("decl_hls", code, "Top", {{"Add", SynthTarget::HLS}});
  ASSERT_TRUE(pl.ok);
  const auto pl_add = pl.GraphTasks()["Add"];
  EXPECT_EQ(pl_add["ports"][0]["frame"], 64);
  EXPECT_THAT(pl.files.at("decl_hls.cpp"), Not(HasSubstr("[[tapa::frame")));
}

TEST(AieTest, APlTaskMustNotCloseAStreamIntoTheAiEngine) {
  const auto run = Analyze("eot", Design(kAieCopy, kClosingLoad));
  EXPECT_FALSE(run.ok);
  EXPECT_TRUE(AnyDiagContains(
      run,
      "task 'Load' closes its stream 'out', which feeds the AI Engine "
      "task 'Add' through 'a_q' in 'Top'"));
}

}  // namespace
}  // namespace tapa::cc
