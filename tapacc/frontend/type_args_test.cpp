#include "type_args.h"

#include <initializer_list>
#include <optional>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Frontend/ASTUnit.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

TEST(TypeArgs, WrittenElementNamesAndCanonicalShapes) {
  const auto p = ParseProbe(R"cpp(
    using Word = unsigned;
    template <class T>
    using Read = tapa::mmap<const T>;
    template <int N>
    using In = tapa::istreams<float, N>;
    void probe(tapa::mmap<const float> a, Read<Word> m, In<3>& in,
               tapa::istream<float>& stream, tapa::mmap<float> plain, int n,
               unsigned long long wide);
  )cpp");
  EXPECT_EQ(TemplateArgName(ElementArgument(p.Param())), "const float");
  EXPECT_EQ(TemplateArgName(ElementArgument(p.Param(1))), "const Word");
  for (const auto* param : {p.Param(2), p.Param(3)}) {
    SCOPED_TRACE(param->getType().getAsString());
    const auto* argument = ElementArgument(param);
    ASSERT_NE(argument, nullptr);
    EXPECT_EQ(TemplateArgName(argument), "float");
    EXPECT_EQ(StreamElementWidth(param), 32u);
  }
  EXPECT_EQ(ArraySize(p.Param(2)), 3u);
  // Scalar types and missing template arguments have no payload.
  EXPECT_EQ(IntTemplateArg(p.Param(4)->getType(), 1), std::nullopt);
  EXPECT_EQ(ElementArgument(p.Param(5)), nullptr);
  EXPECT_EQ(BitWidth(p.ast->getASTContext(), p.Param(6)->getType()), 64u);
}

TEST(TypeArgs, CanonicalDimensionsKeepTheFullGraphRange) {
  const auto p = ParseProbe(R"cpp(
    template <class, unsigned long long>
    struct Channels {};
    void probe(tapa::hmap<int, 2, 8> h, Channels<int, 4294967295ULL>& ok,
               Channels<int, 4294967296ULL>& overflow);
  )cpp");
  // The as-written arguments can be unevaluated expressions.
  EXPECT_EQ(IntTemplateArg(p.Param()->getType(), 1), 2);
  EXPECT_EQ(IntTemplateArg(p.Param()->getType(), 2), 8);
  // Skip unrepresentable counts even before the owner diagnoses them.
  EXPECT_EQ(ArraySize(p.Param(1)), 4294967295u);
  EXPECT_EQ(ArraySize(p.Param(2)), 0u);
}

}  // namespace
}  // namespace tapa::cc
