#include "vendor_scan.h"

#include <string>
#include <vector>

#include "gmock/gmock-matchers.h"
#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/Basic/Diagnostic.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Tooling/Tooling.h"

#include "build_program.h"
#include "codegen/diag_capture.h"
#include "codegen/test_util.h"
#include "codegen/tree_writer.h"

namespace tapa::cc {
namespace {

using ::testing::HasSubstr;

std::vector<std::string> RunScan(
    const std::string& code,
    const clang::tooling::FileContentMappings& virtual_files = {}) {
  CollectingDiagConsumer consumer;
  // The callback only fires for includes that resolve, so virtual headers
  // must be mapped.
  const bool ok = test_support::RunClang(
      code, {"-std=c++17", "-I."}, "t.cpp", "t", virtual_files,
      [&](clang::CompilerInstance& ci) {
        ci.getDiagnostics().setClient(&consumer, /*ShouldOwnClient=*/false);
        SourceRecorder::Attach(ci.getPreprocessor(), SourcePass::kVendorIndex);
      },
      [](clang::ASTContext& ctx) {
        CollectSourceFunctions(ctx, {}, nullptr, ScanVendorCall);
      });
  EXPECT_TRUE(ok);
  EXPECT_THAT(consumer.errors, ::testing::ElementsAre());
  return consumer.remarks;
}

TEST(VendorScan, KeywordPragmaNamesAreSuggested) {
  // `inline` lexes as a keyword token, not an identifier.
  const auto remarks = RunScan(R"cpp(
    inline void F();
    void G() {
#pragma HLS inline off
      G();
    }
  )cpp");
  ASSERT_EQ(remarks.size(), 1);
  EXPECT_THAT(remarks[0], HasSubstr("'#pragma HLS inline' is vendor-specific"));
  EXPECT_THAT(remarks[0], HasSubstr("omit the C++ `inline` keyword"));
}

TEST(VendorScan, VendorHeaderMatchRequiresBasename) {
  // myap_int.h must not trip the ap_int.h suggestion.
  const auto remarks = RunScan(
      "#include <myap_int.h>\nint x;\n",
      clang::tooling::FileContentMappings{{"myap_int.h", "using V = int;\n"}});
  ASSERT_TRUE(remarks.empty());
}

TEST(VendorScan, PragmasGetSuggestions) {
  const auto remarks = RunScan(R"cpp(
    void F(int n) {
      float acc[16];
#pragma HLS pipeline II = 1
#pragma HLS array_partition variable = acc cyclic factor = 4
#pragma HLS some_unmapped_pragma
      for (int i = 0; i < n; ++i) acc[0] = n;
    }
  )cpp");
  ASSERT_EQ(remarks.size(), 3);
  EXPECT_THAT(remarks[0],
              HasSubstr("'#pragma HLS pipeline' is vendor-specific"));
  EXPECT_THAT(remarks[0], HasSubstr("[[tapa::pipeline(II)]]"));
  EXPECT_THAT(remarks[1], HasSubstr("'#pragma HLS array_partition'"));
  EXPECT_THAT(remarks[1], HasSubstr("[[tapa::partition(type, factor, dim)]]"));
  // An unmapped pragma is named with its pass-through semantics, not
  // swallowed silently by the handler's registration.
  EXPECT_THAT(remarks[2], HasSubstr("'#pragma HLS some_unmapped_pragma'"));
  EXPECT_THAT(remarks[2], HasSubstr("no portable TAPA form"));
}

TEST(VendorScan, QualifiersAreSeparateFromValuesAndIdentifierSuffixes) {
  const auto remarks = RunScan(R"cpp(
    void F() {
#pragma HLS stream variable = handoff depth = 8
#pragma HLS stream variable = off depth = 8
#pragma HLS stream variable = handoff OFF
#pragma HLS pipeline II = cutoff
#pragma HLS pipeline II = 2 ENABLE_FLUSH
#pragma HLS pipeline OFF
#pragma HLS loop_flatten off
#pragma HLS inline region
    }
  )cpp");
  ASSERT_EQ(remarks.size(), 8);
  EXPECT_THAT(remarks[0], HasSubstr("tapa::stream<T, depth>"));
  EXPECT_THAT(remarks[1], HasSubstr("tapa::stream<T, depth>"));
  EXPECT_THAT(remarks[2], HasSubstr("no TAPA equivalent"));
  EXPECT_THAT(remarks[3], HasSubstr("[[tapa::pipeline(II)]]"));
  EXPECT_THAT(remarks[4], HasSubstr("[[tapa::pipeline(II, \"flp\")]]"));
  EXPECT_THAT(remarks[5], HasSubstr("[[tapa::pipeline(false)]]"));
  EXPECT_THAT(remarks[6], HasSubstr("[[tapa::flatten(false)]]"));
  EXPECT_THAT(remarks[7], HasSubstr("on the callee"));
}

TEST(VendorScan, DataflowRemarkNamesTheMissingForm) {
  // The leaf dataflow pragma is kept deliberately (docs rule on it); its
  // remark says so rather than pointing at a portable form that does not
  // exist.
  const auto remarks = RunScan(R"cpp(
    void F() {
#pragma HLS dataflow
    }
  )cpp");
  ASSERT_EQ(remarks.size(), 1);
  EXPECT_THAT(remarks[0], HasSubstr("no TAPA equivalent"));
}

TEST(VendorScan, VendorHeaderIncludeGetsSuggestion) {
  // The scan matches by header NAME; the mapped content is irrelevant.
  const auto remarks = RunScan(
      "#include <ap_int.h>\nint x;\n",
      clang::tooling::FileContentMappings{{"ap_int.h", "using V = int;\n"}});
  ASSERT_EQ(remarks.size(), 1);
  EXPECT_THAT(remarks[0], HasSubstr("'<ap_int.h>' is vendor-specific"));
  EXPECT_THAT(remarks[0], HasSubstr("tapa::u<W>/tapa::i<W>"));
}

TEST(VendorScan, ApWaitCallsGetSuggestion) {
  const auto remarks = RunScan(R"cpp(
    void ap_wait();
    void ap_wait_n(int);
    int f(int x);
    void F(int n) {
      if (n > 1) ap_wait();
      n = f(n);
      ap_wait_n(n);
    }
    int f(int x) { return x + 1; }
  )cpp");
  ASSERT_EQ(remarks.size(), 2);
  EXPECT_THAT(remarks[0], HasSubstr("'ap_wait' is vendor-specific"));
  EXPECT_THAT(remarks[0], HasSubstr("tapa::wait()"));
  EXPECT_THAT(remarks[1], HasSubstr("'ap_wait_n' is vendor-specific"));
  EXPECT_THAT(remarks[1], HasSubstr("tapa::wait(n)"));
}

}  // namespace
}  // namespace tapa::cc
