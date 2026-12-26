#include "classify.h"

#include <string>

#include "gtest/gtest.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

TEST(Classify, ParameterKindsAndWireCategories) {
  constexpr struct {
    const char* type;
    TapaKind kind;
    const char* category = nullptr;
  } cases[] = {
      {"tapa::istream<float>&", TapaKind::kIStream, "istream"},
      {"tapa::ostream<float>&", TapaKind::kOStream, "ostream"},
      {"tapa::istreams<float, 4>&", TapaKind::kIStreams, "istreams"},
      {"tapa::ostreams<float, 4>&", TapaKind::kOStreams, "ostreams"},
      {"tapa::mmap<float>", TapaKind::kMmap, "mmap"},
      {"tapa::mmaps<float, 2>", TapaKind::kMmaps, "mmap"},
      {"tapa::async_mmap<float>", TapaKind::kAsyncMmap, "async_mmap"},
      {"tapa::hmap<float, 2, 8>", TapaKind::kHmap, "mmap"},
      {"const tapa::mmap<const float>&", TapaKind::kMmap, "mmap"},
      {"const tapa::mmap<const float>&&", TapaKind::kMmap, "mmap"},
      {"int", TapaKind::kNotTapa, "scalar"},
      {"unsigned long long", TapaKind::kNotTapa, "scalar"},
      {"tapa::seq", TapaKind::kSeq},
      {"tapa::executable", TapaKind::kExecutable},
  };
  std::string types;
  for (const auto& item : cases) {
    if (!types.empty()) types += ", ";
    types += item.type;
  }
  const auto probe = ParseProbe("void probe(" + types + ");");
  unsigned i = 0;
  for (const auto& item : cases) {
    SCOPED_TRACE(item.type);
    const auto kind = ClassifyTapaType(probe.Param(i++));
    EXPECT_EQ(kind, item.kind);
    if (item.category) {
      EXPECT_STREQ(TapaKindCat(kind), item.category);
    }
  }
}

TEST(Classify, Predicates) {
  EXPECT_TRUE(IsStreamInterface(TapaKind::kIStream));
  EXPECT_TRUE(IsInputStream(TapaKind::kIStreams));
  EXPECT_FALSE(IsStreamInterface(TapaKind::kMmap));
  EXPECT_TRUE(IsMmapInterface(TapaKind::kHmap));
  EXPECT_TRUE(IsAsyncMmap(TapaKind::kAsyncMmap));
}

}  // namespace
}  // namespace tapa::cc
