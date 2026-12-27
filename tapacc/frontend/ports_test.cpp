#include "ports.h"

#include <initializer_list>
#include <iterator>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Frontend/ASTUnit.h"

#include "classify.h"
#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

std::vector<Port> ProbePorts(const ParsedProbe& probe) {
  TaskModel task;
  task.ports = IndexPorts(probe.fn);
  CompletePorts(probe.fn, task);
  return task.ports;
}

// CompletePorts runs after parsing. Use Clang's diagnostic counter since
// the text printer has already finished processing this source file.
unsigned PortErrors(const std::string& code) {
  clang::DiagnosticConsumer diags;
  auto probe = ParseProbe(code);
  probe.ast->getDiagnostics().setClient(&diags, /*ShouldOwn=*/false);
  ProbePorts(probe);
  return diags.getNumErrors();
}

// Omit the allowed qualifier for types that can never be task ports.
void CheckPassingModes(std::initializer_list<std::string> types,
                       std::optional<std::string_view> allowed = {}) {
  for (const auto& type : types) {
    for (const auto* qualifier : {"", "&", "&&"}) {
      const auto code = "void probe(" + type + qualifier + " p);";
      if (allowed) {
        EXPECT_EQ(PortErrors(code), *allowed == qualifier ? 0u : 1u) << code;
      } else {
        EXPECT_GT(PortErrors(code), 0u) << code;
      }
    }
  }
}

TEST(Ports, MixedSignature) {
  const auto probe = ParseProbe(R"cpp(
    void probe(tapa::mmap<const float> a, tapa::istream<float>& s, int n,
               tapa::mmaps<float, 2> m, tapa::hmap<int, 4, 8> h,
               tapa::istreams<float, 3>& ins, tapa::async_mmap<int>& async,
               tapa::mmaps<int, 0> empty, tapa::ostreams<float, 0>& outs);
  )cpp");
  const auto ports = ProbePorts(probe);
  // One descriptor per parameter. Only stream arrays and mmaps split
  // into multiple arguments, even though hmap has several addresses.
  constexpr struct {
    const char* name;
    const char* category;
    const char* type;
    uint32_t channels;
    uint32_t arguments;
    std::optional<uint32_t> size = std::nullopt;
  } expected[] = {
      {"a", "mmap", "const float*", 1, 1},   {"s", "istream", "float", 1, 1},
      {"n", "scalar", "int", 1, 1},          {"m", "mmap", "float*", 2, 2},
      {"h", "mmap", "int*", 4, 1, 8},        {"ins", "istreams", "float", 3, 3},
      {"async", "async_mmap", "int*", 1, 1}, {"empty", "mmap", "int*", 0, 0},
      {"outs", "ostreams", "float", 0, 0},
  };
  ASSERT_EQ(ports.size(), std::size(expected));
  for (size_t i = 0; i < ports.size(); ++i) {
    SCOPED_TRACE(expected[i].name);
    const auto& port = ports[i];
    EXPECT_EQ(port.name, expected[i].name);
    EXPECT_STREQ(TapaKindCat(port.kind), expected[i].category);
    EXPECT_EQ(port.GraphType(), expected[i].type);
    EXPECT_EQ(port.channels, expected[i].channels);
    EXPECT_EQ(port.ArgumentCount(), expected[i].arguments);
    EXPECT_EQ(port.chan_size, expected[i].size);
    EXPECT_EQ(port.width, 32u);
  }
}

// Channel counts and hmap sizes use the full unsigned 32-bit range.
TEST(Ports, IntegralArgsFitIn32Bits) {
  auto fits = ParseProbe("void probe(tapa::hmap<char, 2, 4294967295LL> h);");
  const std::vector<Port> ports = ProbePorts(fits);
  ASSERT_EQ(ports.size(), 1u);
  ASSERT_TRUE(ports[0].chan_size.has_value());
  EXPECT_EQ(*ports[0].chan_size, 4294967295u);

  for (const char* signature : {
           "void probe(tapa::hmap<char, 2, 4294967296LL> h);",
           "void probe(tapa::hmap<char, 0, 8> h);",
           "void probe(tapa::hmap<char, 2, 0> h);",
           "void probe(tapa::hmap<char, 2, -1> h);",
           "void probe(tapa::hmap<char, -1, 8> h);",
           "void probe(tapa::istreams<float, -1>& s);",
           "void probe(tapa::mmaps<float, -2> m);",
       }) {
    EXPECT_GT(PortErrors(signature), 0u) << signature;
  }
}

// Narrowing a large object width before validation produced a legal 8-bit
// port. Arbitrary integers also need a positive, representable width.
TEST(Ports, WidthsFitInTheGraphBeforeNarrowing) {
  const auto errors = PortErrors(R"cpp(
    struct Wide {
      char data[536870913];
    };
    template <int W>
    struct ap_uint {};
    void probe(Wide value, tapa::mmap<Wide> mem, tapa::istream<Wide>& in,
               ap_uint<-1> invalid, ap_uint<0> empty);
  )cpp");
  EXPECT_EQ(errors, 5u);
}

// A port is known by its parameter's name: an unnamed parameter used to
// become a port named "", which no vendor RTL port matches.
TEST(Ports, EveryParameterIsNamed) {
  for (const char* signature : {
           "void probe(tapa::mmap<int> m, int);",
           "void probe(tapa::istream<int>&, int n);",
       }) {
    EXPECT_EQ(PortErrors(signature), 1u) << signature;
  }
}

// A scalar by reference used to pass on the top with the reference's
// 64-bit width, which sized its kernel.xml register.
TEST(Ports, ScalarsArePassedByValue) {
  CheckPassingModes({"const int", "int", "float"}, "");
}

// A task may see a port element type only declared, as an upper task in
// one translation unit of a multi-file design can; its width used to be
// asked of Clang anyway, which aborts on an incomplete type.
TEST(Ports, ElementTypeIsComplete) {
  for (const char* signature : {
           "struct Opaque; void probe(tapa::mmap<Opaque> m);",
           "struct Opaque; void probe(tapa::mmaps<Opaque, 2> m);",
           "struct Opaque; void probe(tapa::istream<Opaque>& s);",
           "struct Opaque; void probe(tapa::ostreams<Opaque, 2>& s);",
       }) {
    EXPECT_EQ(PortErrors(signature), 1u) << signature;
  }
}

// HLS sizes a scalar's control register by the integer's declared width:
// `k(ap_uint<80> a, int b, ...)` gets a in 3 data words and b right after
// them. The object is wider (`tapa::u<80>` occupies 128 bits), and the
// object's width put every later argument's kernel.xml register past
// where HLS had it.
TEST(Ports, ArbitraryPrecisionScalarsCarryTheirDeclaredWidth) {
  auto b = ParseProbe(R"cpp(
    namespace tapa {
    template <int W>
    struct u {
      unsigned long long v[(W + 63) / 64 * 2];
    };
    template <int W>
    struct i {
      unsigned long long v[(W + 63) / 64 * 2];
    };
    template <class T, int N>
    struct vec_t {
      T lanes[N];
    };
    }  // namespace tapa
    template <int W>
    struct ap_uint {
      unsigned short v[(W + 15) / 16];
    };
    template <int W>
    struct ap_int {
      unsigned short v[(W + 15) / 16];
    };
    template <int W, int I>
    struct ap_ufixed {
      unsigned short v;
    };
    enum class Enable : bool { Off, On };
    enum Flag : bool { Off, On };
    using Fraction = ap_ufixed<13, 5>;
    using Vector = tapa::vec_t<Fraction, 3>;
    using Nested = tapa::vec_t<tapa::vec_t<unsigned _BitInt(7), 3>, 2>;
    using Switches = tapa::vec_t<tapa::vec_t<Enable, 2>, 3>;
    void probe(tapa::u<80> a, int b, ap_uint<12> c, long long d, tapa::i<12> e,
               ap_int<80> f, bool g, Fraction h, tapa::istream<Fraction>& in,
               tapa::mmap<Fraction> mem, _BitInt(17) x,
               tapa::istream<unsigned _BitInt(17)>& y,
               tapa::mmap<_BitInt(17)> z, tapa::istream<Vector>& packed,
               tapa::ostreams<Nested, 2>& nested, tapa::mmap<Vector> memory,
               Vector scalar, tapa::istream<Enable>& enabled,
               tapa::mmap<bool> flags, Flag control, tapa::istream<Flag>& flag,
               tapa::ostream<tapa::vec_t<Flag, 3>>& codes,
               tapa::istream<Switches>& switches) {}
  )cpp");
  const std::vector<Port> ports = ProbePorts(b);
  ASSERT_EQ(ports.size(), 23u);
  const uint32_t widths[] = {80, 32, 12, 64, 12, 80, 1, 13, 13, 16, 17, 17,
                             32, 39, 42, 48, 48, 8,  8, 1,  8,  24, 48};
  for (size_t index = 0; index < ports.size(); ++index) {
    EXPECT_EQ(ports[index].width, widths[index]) << ports[index].name;
  }

  auto decl = ParseProbe(
      "template<int W> struct ap_uint; "
      "void probe(ap_uint<13> a, tapa::istream<ap_uint<7>>& in);");
  const auto declared = ProbePorts(decl);
  ASSERT_EQ(declared.size(), 2u);
  EXPECT_EQ(declared[0].width, 13u);
  EXPECT_EQ(declared[1].width, 7u);
}

// The graph spells a scalar's type as C++ does: the AI Engine graph
// generator reads `bool` (an unsigned runtime parameter) from it, which a
// C-spelled `_Bool` never matched.
TEST(Ports, ScalarTypesAreSpelledAsInCpp) {
  auto b = ParseProbe(
      "struct Config { int v; }; "
      "void probe(bool flag, Config config);");
  const std::vector<Port> ports = ProbePorts(b);
  ASSERT_EQ(ports.size(), 2u);
  EXPECT_EQ(ports[0].GraphType(), "bool");
  EXPECT_EQ(ports[1].GraphType(), "Config");
}

TEST(Ports, StreamsAndAsyncMmapRequireReference) {
  CheckPassingModes(
      {"tapa::istream<int>", "tapa::ostream<int>", "tapa::istreams<int, 2>",
       "tapa::ostreams<int, 2>", "tapa::async_mmap<int>"},
      "&");
}

// A FIFO has no direction until it is bound to a stream port.
TEST(Ports, StreamInstanceIsNotAPort) {
  CheckPassingModes(
      {"tapa::stream<int>", "tapa::stream<int, 8>", "tapa::streams<int, 2>"});
}

TEST(Ports, RawPointerIsNotAMemoryPort) {
  CheckPassingModes({"int*", "const float*"});
}

TEST(Ports, MmapFamilyRequiresValue) {
  CheckPassingModes(
      {"tapa::mmap<int>", "tapa::mmaps<int, 2>", "tapa::hmap<int, 4, 8>"}, "");
}

}  // namespace
}  // namespace tapa::cc
