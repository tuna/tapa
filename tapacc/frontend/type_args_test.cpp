#include "type_args.h"

#include <memory>
#include <string>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Frontend/ASTUnit.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

// Keep the ASTUnit alive: the ParmVarDecl and its ASTContext live in it.
struct Built {
  std::unique_ptr<clang::ASTUnit> ast;
  const clang::ParmVarDecl* param = nullptr;
};

Built BuildParam(const std::string& signature) {
  ParsedProbe parsed = ParseProbe(signature);
  Built b{std::move(parsed.ast), FirstParamOf(parsed.fn)};
  EXPECT_NE(b.param, nullptr);
  return b;
}

TEST(TypeArgs, ElementTypeName) {
  auto b = BuildParam("void probe(tapa::mmap<const float> a);");
  EXPECT_EQ(ElementTypeName(b.param), "const float");

  auto alias = BuildParam(
      "using Word = unsigned; "
      "template<class T> using Read = tapa::mmap<const T>; "
      "void probe(Read<Word> m);");
  EXPECT_EQ(ElementTypeName(alias.param), "const Word");

  auto stream = BuildParam(
      "template<int N> using In = tapa::istreams<float, N>; "
      "void probe(In<3>& input);");
  EXPECT_EQ(ElementTypeName(stream.param), "float");
  EXPECT_EQ(StreamElementWidth(stream.param), 32u);
  EXPECT_EQ(ArraySize(stream.param), 3);
}

TEST(TypeArgs, IntegralArgs) {
  auto b = BuildParam("void probe(tapa::hmap<int, 2, 8> h);");
  // Channel counts / sizes must resolve through the canonical specialization;
  // the as-written path stores them as unevaluated expressions.
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 1), 2);
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 2), 8);

  // Expansion sites must keep the full unsigned range but skip a count
  // the graph cannot represent, even before the owner diagnoses it.
  auto counts = ParseProbe(
      "template<class, unsigned long long> struct Channels {}; "
      "void probe(Channels<int, 4294967295ULL>& ok, "
      "Channels<int, 4294967296ULL>& overflow);");
  EXPECT_EQ(ArraySize(counts.fn->getParamDecl(0)), 4294967295u);
  EXPECT_EQ(ArraySize(counts.fn->getParamDecl(1)), 0u);
}

TEST(TypeArgs, IntArgMissingIsNullopt) {
  auto b = BuildParam("void probe(tapa::mmap<float> m);");
  // mmap has no integral parameter at index 1.
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 1), std::nullopt);
}

TEST(TypeArgs, MissingArgIsNullNotAssert) {
  auto b = BuildParam("void probe(int n);");
  // A non-templated scalar has no template arguments: null, no crash.
  EXPECT_EQ(GetTemplateArg(b.param->getType(), 0), nullptr);
}

TEST(TypeArgs, ReferenceIsPeeled) {
  auto b = BuildParam("void probe(tapa::istream<float>& s);");
  const auto* arg = GetTemplateArg(b.param->getType(), 0);
  ASSERT_NE(arg, nullptr);
  EXPECT_EQ(TemplateArgName(*arg), "float");
}

TEST(TypeArgs, BitWidth) {
  auto b = BuildParam("void probe(unsigned long long n);");
  EXPECT_EQ(BitWidth(b.ast->getASTContext(), b.param->getType()), 64u);
}

}  // namespace
}  // namespace tapa::cc
