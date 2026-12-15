#include "type_args.h"

#include <optional>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Frontend/ASTUnit.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

TEST(TypeArgs, ElementTypeName) {
  auto b = ParseProbe("void probe(tapa::mmap<const float> a);");
  EXPECT_EQ(TemplateArgName(ElementArgument(b.Param())), "const float");

  auto alias = ParseProbe(
      "using Word = unsigned; "
      "template<class T> using Read = tapa::mmap<const T>; "
      "void probe(Read<Word> m);");
  EXPECT_EQ(TemplateArgName(ElementArgument(alias.Param())), "const Word");

  auto stream = ParseProbe(
      "template<int N> using In = tapa::istreams<float, N>; "
      "void probe(In<3>& input);");
  EXPECT_EQ(TemplateArgName(ElementArgument(stream.Param())), "float");
  EXPECT_EQ(StreamElementWidth(stream.Param()), 32u);
  EXPECT_EQ(ArraySize(stream.Param()), 3);
}

TEST(TypeArgs, IntegralArgs) {
  auto b = ParseProbe("void probe(tapa::hmap<int, 2, 8> h);");
  // Channel counts / sizes must resolve through the canonical specialization;
  // the as-written path stores them as unevaluated expressions.
  EXPECT_EQ(IntTemplateArg(b.Param()->getType(), 1), 2);
  EXPECT_EQ(IntTemplateArg(b.Param()->getType(), 2), 8);

  // Expansion sites must keep the full unsigned range but skip a count
  // the graph cannot represent, even before the owner diagnoses it.
  auto counts = ParseProbe(
      "template<class, unsigned long long> struct Channels {}; "
      "void probe(Channels<int, 4294967295ULL>& ok, "
      "Channels<int, 4294967296ULL>& overflow);");
  EXPECT_EQ(ArraySize(counts.Param()), 4294967295u);
  EXPECT_EQ(ArraySize(counts.Param(1)), 0u);
}

TEST(TypeArgs, IntArgMissingIsNullopt) {
  auto b = ParseProbe("void probe(tapa::mmap<float> m);");
  // mmap has no integral parameter at index 1.
  EXPECT_EQ(IntTemplateArg(b.Param()->getType(), 1), std::nullopt);
}

TEST(TypeArgs, MissingArgIsNullNotAssert) {
  auto b = ParseProbe("void probe(int n);");
  // A non-templated scalar has no template arguments: null, no crash.
  EXPECT_EQ(ElementArgument(b.Param()), nullptr);
}

TEST(TypeArgs, ReferenceIsPeeled) {
  auto b = ParseProbe("void probe(tapa::istream<float>& s);");
  const auto* arg = ElementArgument(b.Param());
  ASSERT_NE(arg, nullptr);
  EXPECT_EQ(TemplateArgName(arg), "float");
}

TEST(TypeArgs, BitWidth) {
  auto b = ParseProbe("void probe(unsigned long long n);");
  EXPECT_EQ(BitWidth(b.ast->getASTContext(), b.Param()->getType()), 64u);
}

}  // namespace
}  // namespace tapa::cc
