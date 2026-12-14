#include "emit.h"

#include <string>

#include "gtest/gtest.h"

#include "backend.h"
#include "code_sink.h"
#include "frontend/ports.h"
#include "frontend/tapa_stub_decls.h"

namespace tapa::cc {
namespace {

CodeSink StreamOps(const std::string& signature, bool qdma = false) {
  const auto probe = ParseProbe(signature);
  CodeSink out;
  EmitDummyStreamRW(FirstParamOf(probe.fn), IndexPorts(probe.fn).front(), out,
                    qdma);
  return out;
}

CodeSink ControlOps(const std::string& signature) {
  const auto probe = ParseProbe(signature);
  CodeSink out;
  TaskSignature model;
  model.ports = IndexPorts(probe.fn);
  model.level = TaskLevel::kUpper;
  const TaskDecl task{model, probe.fn};
  Backend(task, /*vitis_kernel=*/false)
      .EmitPortPreamble(ProjectPorts(task).front(), out);
  return out;
}

TEST(Emit, IStreamReadAndPeek) {
  const auto out = StreamOps("void probe(tapa::istream<float>& in);");
  ASSERT_EQ(out.Lines().size(), 2u);
  EXPECT_EQ(out.Lines()[0], "void(in.read());");
  EXPECT_EQ(out.Lines()[1], "void(in.peek(nullptr));");
}

TEST(Emit, OStreamWrite) {
  for (const std::string type : {"float", "unsigned long long"}) {
    const auto out = StreamOps("void probe(tapa::ostream<" + type + ">& out);");
    ASSERT_EQ(out.Lines().size(), 1u);
    EXPECT_EQ(out.Lines()[0],
              "out.write(::std::remove_reference_t<" + type + ">());");
  }
}

TEST(Emit, OStreamQdmaWrite) {
  const auto out =
      StreamOps("void probe(tapa::ostream<float>& out);", /*qdma=*/true);
  ASSERT_EQ(out.Lines().size(), 1u);
  EXPECT_EQ(out.Lines()[0], "out.write(qdma_axis<32, 0, 0, 0>());");
}

TEST(Emit, MmapOffset) {
  const auto out = ControlOps("void probe(tapa::mmap<float> m);");
  ASSERT_EQ(out.Lines().size(), 2u);
  EXPECT_EQ(out.Lines()[0],
            "#pragma HLS interface ap_none port = m_offset register");
  EXPECT_EQ(out.Lines()[1],
            "void(+reinterpret_cast<volatile uint8_t&>(m_offset));");
}

TEST(Emit, Scalar) {
  const auto out = ControlOps("void probe(int val);");
  ASSERT_EQ(out.Lines().size(), 2u);
  EXPECT_EQ(out.Lines()[0],
            "#pragma HLS interface ap_none port = val register");
  EXPECT_EQ(out.Lines()[1], "void(+reinterpret_cast<volatile uint8_t&>(val));");
}

TEST(Emit, ConstScalarKeepsConst) {
  const auto out = ControlOps("void probe(const int n);");
  ASSERT_EQ(out.Lines().size(), 2u);
  EXPECT_EQ(out.Lines()[0], "#pragma HLS interface ap_none port = n register");
  EXPECT_EQ(out.Lines()[1],
            "void(+reinterpret_cast<volatile const uint8_t&>(n));");
}

TEST(Emit, MmapsArrayChannels) {
  const auto out = ControlOps("void probe(tapa::mmaps<float, 2> m);");
  ASSERT_EQ(out.Lines().size(), 4u);
  EXPECT_EQ(out.Lines()[0],
            "#pragma HLS interface ap_none port = m_0_offset register");
  EXPECT_EQ(out.Lines()[1],
            "#pragma HLS interface ap_none port = m_1_offset register");
  EXPECT_EQ(out.Lines()[2],
            "void(+reinterpret_cast<volatile uint8_t&>(m_0_offset));");
  EXPECT_EQ(out.Lines()[3],
            "void(+reinterpret_cast<volatile uint8_t&>(m_1_offset));");
}

}  // namespace
}  // namespace tapa::cc
