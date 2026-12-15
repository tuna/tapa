#include "tapa/xilinx/hls/vec.h"

#include <type_traits>

#include <ap_fixed.h>
#include <gtest/gtest.h>

#include "tapa/xilinx/hls/int.h"

namespace tapa {
namespace {

// The Xilinx target needs its own translation unit, like
// vendor_stream_test.cpp, because vendor_parity_test.cpp includes the host
// vec_t and u/i definitions first.

TEST(VendorIntTest, ConcatWritesLvaluesAndCopiesTemporaryOperands) {
  i<5> hi;
  u<67> lo;
  concat(hi, lo) = (u<72>(31) << 67) | 5;
  auto full = concat(i<5>(hi), lo);
  static_assert(std::is_same<decltype(full), u<72>>::value);
  lo = 0;
  EXPECT_EQ((full >> 67).to_uint(), 31);
  EXPECT_EQ(full.to_uint(), 5);
}

TEST(VendorVecTest, ScalarCompoundAssignmentCapturesAnAliasedRangeProxy) {
  vec_t<ap_uint<8>, 4> v;
  for (int i = 0; i < 4; ++i) v.set(i, ap_uint<8>(i + 1));

  v += v[0](7, 0);

  for (int i = 0; i < 4; ++i) EXPECT_EQ(v[i].to_int(), i + 2);
}

TEST(VendorVecTest, ScalarCompoundAssignmentCapturesAnAliasedBitProxy) {
  vec_t<ap_uint<8>, 4> v;
  v.set(0, ap_uint<8>(0b1111));
  for (int i = 1; i < 4; ++i) v.set(i, ap_uint<8>(1));

  // Bit 3 is initially one, but the first write turns it into zero.
  v += v[0][3];

  EXPECT_EQ(v[0].to_int(), 0b10000);
  for (int i = 1; i < 4; ++i) EXPECT_EQ(v[i].to_int(), 2);
}

TEST(VendorVecTest, ScalarCompoundAssignmentCapturesFixedPointSelections) {
  vec_t<ap_fixed<8, 8>, 2> v;
  v.set(0, 1);
  v.set(1, 2);
  v += v[0][0];
  EXPECT_EQ(v[1].to_int(), 3);
  v += v[0](3, 0);
  EXPECT_EQ(v[1].to_int(), 5);
}

TEST(VendorVecTest, ScalarCompoundAssignmentKeepsTheScalarsOwnWidth) {
  vec_t<ap_uint<8>, 2> v;
  v.set(0, ap_uint<8>(250));
  v.set(1, ap_uint<8>(100));

  // Casting the scalar to ap_uint<8> would divide by 44 instead of 300.
  v /= 300;

  EXPECT_EQ(v[0].to_int(), 0);
  EXPECT_EQ(v[1].to_int(), 0);
}

}  // namespace
}  // namespace tapa
