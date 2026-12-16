#include "classify.h"

#include <string>

#include "gtest/gtest.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

TapaKind ClassifyParam(const std::string& param) {
  return ClassifyTapaType(ParseProbe("void probe(" + param + ");").Param());
}

TEST(Classify, StreamInterfaces) {
  EXPECT_EQ(ClassifyParam("tapa::istream<float>& s"), TapaKind::kIStream);
  EXPECT_EQ(ClassifyParam("tapa::ostream<float>& s"), TapaKind::kOStream);
  EXPECT_EQ(ClassifyParam("tapa::istreams<float, 4>& s"), TapaKind::kIStreams);
  EXPECT_EQ(ClassifyParam("tapa::ostreams<float, 4>& s"), TapaKind::kOStreams);
}

TEST(Classify, MmapInterfaces) {
  EXPECT_EQ(ClassifyParam("tapa::mmap<float> m"), TapaKind::kMmap);
  EXPECT_EQ(ClassifyParam("tapa::mmaps<float, 2> m"), TapaKind::kMmaps);
  EXPECT_EQ(ClassifyParam("tapa::async_mmap<float> m"), TapaKind::kAsyncMmap);
  EXPECT_EQ(ClassifyParam("tapa::hmap<float, 2, 8> m"), TapaKind::kHmap);
}

TEST(Classify, ScalarAndReferencePeeling) {
  EXPECT_EQ(ClassifyParam("int n"), TapaKind::kNotTapa);
  EXPECT_EQ(ClassifyParam("unsigned long long n"), TapaKind::kNotTapa);
  // const-ref mmap still classifies as mmap (references/const are peeled).
  EXPECT_EQ(ClassifyParam("const tapa::mmap<const float>& m"), TapaKind::kMmap);
  EXPECT_EQ(ClassifyParam("const tapa::mmap<const float>&& m"),
            TapaKind::kMmap);
}

TEST(Classify, Markers) {
  EXPECT_EQ(ClassifyParam("tapa::seq s"), TapaKind::kSeq);
  EXPECT_EQ(ClassifyParam("tapa::executable e"), TapaKind::kExecutable);
}

TEST(Classify, Predicates) {
  EXPECT_TRUE(IsStreamInterface(TapaKind::kIStream));
  EXPECT_TRUE(IsInputStream(TapaKind::kIStreams));
  EXPECT_FALSE(IsStreamInterface(TapaKind::kMmap));
  EXPECT_TRUE(IsMmapInterface(TapaKind::kHmap));
  EXPECT_TRUE(IsAsyncMmap(TapaKind::kAsyncMmap));
}

TEST(Classify, Cat) {
  EXPECT_STREQ(TapaKindCat(TapaKind::kIStream), "istream");
  EXPECT_STREQ(TapaKindCat(TapaKind::kMmaps), "mmap");
  EXPECT_STREQ(TapaKindCat(TapaKind::kAsyncMmap), "async_mmap");
  EXPECT_STREQ(TapaKindCat(TapaKind::kHmap), "mmap");
  EXPECT_STREQ(TapaKindCat(TapaKind::kNotTapa), "scalar");
}

}  // namespace
}  // namespace tapa::cc
