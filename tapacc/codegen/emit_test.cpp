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
  const auto ports = IndexPorts(probe.fn);
  EmitDummyStreamRW({probe.Param(), ports.front()}, out, qdma);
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
  EXPECT_EQ(out.Str(), "void(in.read());\nvoid(in.peek(nullptr));");
}

TEST(Emit, OStreamWrite) {
  for (const std::string type : {"float", "unsigned long long"}) {
    const auto out = StreamOps("void probe(tapa::ostream<" + type + ">& out);");
    EXPECT_EQ(out.Str(),
              "out.write(::std::remove_reference_t<" + type + ">());");
  }
}

TEST(Emit, OStreamQdmaWrite) {
  const auto out =
      StreamOps("void probe(tapa::ostream<float>& out);", /*qdma=*/true);
  EXPECT_EQ(out.Str(), "out.write(qdma_axis<32, 0, 0, 0>());");
}

TEST(Emit, MmapOffset) {
  const auto out = ControlOps("void probe(tapa::mmap<float> m);");
  EXPECT_EQ(out.Str(),
            "#pragma HLS interface ap_none port = m_offset register\n"
            "void(+reinterpret_cast<volatile uint8_t&>(m_offset));");
}

TEST(Emit, Scalar) {
  const auto out = ControlOps("void probe(int val);");
  EXPECT_EQ(out.Str(),
            "#pragma HLS interface ap_none port = val register\n"
            "void(+reinterpret_cast<volatile uint8_t&>(val));");
}

TEST(Emit, ConstScalarKeepsConst) {
  const auto out = ControlOps("void probe(const int n);");
  EXPECT_EQ(out.Str(),
            "#pragma HLS interface ap_none port = n register\n"
            "void(+reinterpret_cast<volatile const uint8_t&>(n));");
}

TEST(Emit, MmapsArrayChannels) {
  const auto out = ControlOps("void probe(tapa::mmaps<float, 2> m);");
  EXPECT_EQ(out.Str(),
            "#pragma HLS interface ap_none port = m_0_offset register\n"
            "#pragma HLS interface ap_none port = m_1_offset register\n"
            "void(+reinterpret_cast<volatile uint8_t&>(m_0_offset));\n"
            "void(+reinterpret_cast<volatile uint8_t&>(m_1_offset));");
}

}  // namespace
}  // namespace tapa::cc
