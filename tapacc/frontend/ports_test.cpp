#include "ports.h"

#include <initializer_list>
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
  auto b = ParseProbe(
      "void probe(tapa::mmap<const float> a, tapa::istream<float>& s, int n, "
      "tapa::mmaps<float, 2> m, tapa::hmap<int, 4, 8> h);");
  const std::vector<Port> ports = ProbePorts(b);

  // A memory array keeps one position until the graph is serialized.
  ASSERT_EQ(ports.size(), 5u);

  EXPECT_EQ(ports[0].name, "a");
  EXPECT_STREQ(TapaKindCat(ports[0].kind), "mmap");
  EXPECT_EQ(ports[0].GraphType(), "const float*");
  EXPECT_EQ(ports[0].width, 32u);

  EXPECT_EQ(ports[1].name, "s");
  EXPECT_STREQ(TapaKindCat(ports[1].kind), "istream");
  EXPECT_EQ(ports[1].GraphType(), "float");
  EXPECT_EQ(ports[1].width, 32u);

  EXPECT_EQ(ports[2].name, "n");
  EXPECT_STREQ(TapaKindCat(ports[2].kind), "scalar");
  EXPECT_EQ(ports[2].GraphType(), "int");
  EXPECT_EQ(ports[2].width, 32u);

  EXPECT_EQ(ports[3].name, "m");
  EXPECT_EQ(ports[3].channels, 2u);
  EXPECT_STREQ(TapaKindCat(ports[3].kind), "mmap");
  EXPECT_EQ(ports[3].GraphType(), "float*");

  EXPECT_EQ(ports[4].name, "h");
  EXPECT_STREQ(TapaKindCat(ports[4].kind), "mmap");
  EXPECT_EQ(ports[4].GraphType(), "int*");
  EXPECT_EQ(ports[4].channels, 4u);
  EXPECT_EQ(ports[4].chan_size, 8u);
}

TEST(Ports, StreamsCarryChanCountNotExpanded) {
  auto b = ParseProbe("void probe(tapa::istreams<float, 3>& s);");
  const std::vector<Port> ports = ProbePorts(b);
  ASSERT_EQ(ports.size(), 1u);
  EXPECT_EQ(ports[0].name, "s");
  EXPECT_STREQ(TapaKindCat(ports[0].kind), "istreams");
  EXPECT_EQ(ports[0].channels, 3u);
  EXPECT_FALSE(ports[0].chan_size.has_value());
}

TEST(Ports, AsyncMmap) {
  auto b = ParseProbe("void probe(tapa::async_mmap<int>& a);");
  const std::vector<Port> ports = ProbePorts(b);
  ASSERT_EQ(ports.size(), 1u);
  EXPECT_STREQ(TapaKindCat(ports[0].kind), "async_mmap");
  EXPECT_EQ(ports[0].GraphType(), "int*");
}

// The graph records an hmap's chan_size in 32 bits: the largest that fits
// passes through, and one past it is an error rather than a wrapped value.
TEST(Ports, HmapChanSizeFitsIn32Bits) {
  auto fits = ParseProbe("void probe(tapa::hmap<char, 2, 4294967295LL> h);");
  const std::vector<Port> ports = ProbePorts(fits);
  ASSERT_EQ(ports.size(), 1u);
  ASSERT_TRUE(ports[0].chan_size.has_value());
  EXPECT_EQ(*ports[0].chan_size, 4294967295u);

  for (const char* signature : {
           "void probe(tapa::hmap<char, 2, 4294967296LL> h);",
           "void probe(tapa::hmap<char, 2, -1> h);",
       }) {
    EXPECT_GT(PortErrors(signature), 0u) << signature;
  }
}

// The other integral template arguments the graph records in 32 bits are
// range-checked like an hmap's chan_size: a negative count is an error
// rather than a wrapped value.
TEST(Ports, IntegralArgsFitIn32Bits) {
  for (const char* signature : {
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
