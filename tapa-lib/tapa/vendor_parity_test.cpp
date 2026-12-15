// Live parity against the vendor arbitrary-precision types.
//
// Compare the layout, result widths and bit patterns of TAPA values with
// the vendor types. Where the vendor's software conversions differ from
// synthesized RTL, use explicit operand types verified against hardware.
//
// Where the vendor headers are not installed there is nothing to compare
// against, and `@vitis_hls//:include` is an EMPTY cc_library, so this file
// would compile, check nothing, and report PASSED. The BUILD target declares
// itself incompatible there instead and Bazel reports SKIPPED, which is what
// actually happened; the `__has_include` guard below is the backstop for a
// build that reaches this file some other way. Either way a PASS means the
// comparison ran.
//
// Regenerate the constants in host/axis_test.cpp and base/int_test.cpp from
// this test's numbers whenever a new Vitis reshapes anything -- those are
// what still pins the layout where this cannot run.

#if defined(__has_include)
#if __has_include(<ap_int.h>) && __has_include(<ap_axi_sdata.h>) && \
    __has_include(<ap_fixed.h>)
#define TAPA_VENDOR_HEADERS_AVAILABLE 1
#endif
#endif

#ifdef TAPA_VENDOR_HEADERS_AVAILABLE
#include <ap_axi_sdata.h>
#include <ap_fixed.h>
#include <ap_int.h>
#endif

#include <cstddef>
#include <cstdint>
#include <functional>
#include <sstream>
#include <string>
#include <type_traits>
#include <vector>

#include "gtest/gtest.h"

#include "tapa.h"

namespace tapa {
namespace {

#ifndef TAPA_VENDOR_HEADERS_AVAILABLE

TEST(VendorParity, Skipped) {
  GTEST_SKIP() << "the vendor headers are not installed, so the oracle cannot "
                  "run. Reaching this is unexpected under Bazel, which marks "
                  "the target incompatible instead; layout stays pinned by "
                  "the recorded constants in host/axis_test.cpp and "
                  "base/int_test.cpp.";
}

#else

// The host vec_t also accepts explicit Vitis types. The second lane must
// see the original selection even after writing the first lane changes it.
TEST(VendorParity, HostVectorCapturesVendorSelections) {
  auto check = [](auto lane) {
    vec_t<decltype(lane), 2> v;
    v.set(0, 1);
    v.set(1, 2);
    v += v[0][0];
    EXPECT_EQ(v[1].to_int(), 3);
    v += v[0](3, 0);
    EXPECT_EQ(v[1].to_int(), 5);
  };
  check(ap_int<9>(0));
  check(ap_ufixed<9, 9>(0));
}

// A deterministic bit source: the same sequence on every host and every run,
// so a failure is reproducible from the test name alone.
uint64_t Next(uint64_t& state) {
  state += 0x9e3779b97f4a7c15ULL;
  uint64_t z = state;
  z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
  z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
  return z ^ (z >> 31);
}

std::vector<bool> RandomBits(int width, uint64_t& state) {
  std::vector<bool> bits(width);
  for (int b = 0; b < width; ++b) bits[b] = (Next(state) & 1) != 0;
  return bits;
}

template <typename T>
std::string TapaBits(const T& x) {
  std::string s;
  for (int b = x.length() - 1; b >= 0; --b) s += x.get_bit(b) ? '1' : '0';
  return s;
}

template <typename T>
std::string VendorBits(const T& x) {
  std::string s;
  for (int b = x.length() - 1; b >= 0; --b) s += x[b] ? '1' : '0';
  return s;
}

template <typename T>
void SetTapa(T& x, const std::vector<bool>& bits) {
  for (size_t b = 0; b < bits.size(); ++b)
    x.set_bit(static_cast<int>(b), bits[b]);
}

template <typename T>
void SetVendor(T& x, const std::vector<bool>& bits) {
  for (size_t b = 0; b < bits.size(); ++b) x[static_cast<int>(b)] = bits[b];
}

// ---------------------------------------------------------------- layout

template <int W>
void CheckIntLayout() {
  EXPECT_EQ(sizeof(u<W>), sizeof(ap_uint<W>)) << "unsigned width " << W;
  EXPECT_EQ(alignof(u<W>), alignof(ap_uint<W>)) << "unsigned width " << W;
  EXPECT_EQ(sizeof(i<W>), sizeof(ap_int<W>)) << "signed width " << W;
  EXPECT_EQ(alignof(i<W>), alignof(ap_int<W>)) << "signed width " << W;
}

TEST(VendorParity, IntegerObjectLayout) {
  // Both sides of every rounding boundary, plus the limb counts that are not
  // powers of two -- 3 limbs (192) and 5 (320) are where the two rules first
  // disagreed.
  CheckIntLayout<1>();
  CheckIntLayout<7>();
  CheckIntLayout<8>();
  CheckIntLayout<9>();
  CheckIntLayout<16>();
  CheckIntLayout<17>();
  CheckIntLayout<24>();
  CheckIntLayout<32>();
  CheckIntLayout<33>();
  CheckIntLayout<48>();
  CheckIntLayout<64>();
  CheckIntLayout<65>();
  CheckIntLayout<96>();
  CheckIntLayout<128>();
  CheckIntLayout<129>();
  CheckIntLayout<192>();
  CheckIntLayout<256>();
  CheckIntLayout<288>();
  CheckIntLayout<320>();
  CheckIntLayout<448>();
  CheckIntLayout<512>();
  CheckIntLayout<576>();
  CheckIntLayout<1024>();
}

template <typename T, typename Vendor>
void CheckStreamFrame() {
  // Set every bit, including the signed bit and bits beyond the first limb.
  const internal::elem_t<T> portable{T(-1), true};
  const internal::elem_t<Vendor> vendor{Vendor(-1), true};
  const auto bytes = internal::frt::ToBinaryString(portable);
  EXPECT_EQ(bytes.size(), (T::width + 7) / 8 + 1);
  EXPECT_EQ(bytes, internal::frt::ToBinaryString(vendor));
  const auto decoded =
      internal::frt::FromBinaryString<internal::elem_t<Vendor> >(bytes);
  EXPECT_EQ(decoded.val, vendor.val);
  EXPECT_TRUE(decoded.eot);
}

TEST(VendorParity, StreamFrames) {
  CheckStreamFrame<u<7>, ap_uint<7> >();
  CheckStreamFrame<i<17>, ap_int<17> >();
  CheckStreamFrame<u<544>, ap_uint<544> >();
  CheckStreamFrame<i<544>, ap_int<544> >();
  CheckStreamFrame<fixed<17, 5>, ap_fixed<17, 5> >();
  CheckStreamFrame<ufixed<80, 32>, ap_ufixed<80, 32> >();
}

// A struct is where a wrong alignment shows up: the size alone can agree
// while every member after the value sits somewhere else.
template <int W>
void CheckMixedStructLayout() {
  struct Tapa {
    u<W> wide;
    uint8_t tag;
  };
  struct Vendor {
    ap_uint<W> wide;
    uint8_t tag;
  };
  EXPECT_EQ(sizeof(Tapa), sizeof(Vendor)) << "width " << W;
  EXPECT_EQ(offsetof(Tapa, tag), offsetof(Vendor, tag)) << "width " << W;
}

TEST(VendorParity, IntegerInsideAStruct) {
  CheckMixedStructLayout<32>();
  CheckMixedStructLayout<64>();
  CheckMixedStructLayout<96>();
  CheckMixedStructLayout<192>();
  CheckMixedStructLayout<288>();
  CheckMixedStructLayout<512>();
}

template <int W, int WUser, int WId, int WDest>
void CheckAxisLayout() {
  using T = axis<u<W>, WUser, WId, WDest>;
  using V = ap_axiu<W, WUser, WId, WDest>;
  EXPECT_EQ(sizeof(T), sizeof(V)) << "axis width " << W;
  EXPECT_EQ(alignof(T), alignof(V)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, data), offsetof(V, data)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, keep), offsetof(V, keep)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, strb), offsetof(V, strb)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, user), offsetof(V, user)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, last), offsetof(V, last)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, id), offsetof(V, id)) << "axis width " << W;
  EXPECT_EQ(offsetof(T, dest), offsetof(V, dest)) << "axis width " << W;
  EXPECT_EQ(int{T::width_keep}, static_cast<int>(V::width_keep))
      << "axis width " << W;
  EXPECT_EQ(int{T::width_strb}, static_cast<int>(V::width_strb))
      << "axis width " << W;
}

TEST(VendorParity, AxisPacketLayout) {
  CheckAxisLayout<8, 0, 0, 0>();
  CheckAxisLayout<12, 0, 0, 0>();
  CheckAxisLayout<32, 0, 0, 0>();
  CheckAxisLayout<64, 0, 0, 0>();
  CheckAxisLayout<512, 0, 0, 0>();
  CheckAxisLayout<32, 4, 3, 2>();
  CheckAxisLayout<64, 8, 0, 0>();
  CheckAxisLayout<128, 0, 5, 0>();
  CheckAxisLayout<288, 2, 0, 0>();
}

TEST(VendorParity, AxisKeepAll) {
  // Vitis 2024.2 leaves a default ap_axiu's signals indeterminate, while
  // 2025.2 initializes them. Only compare behavior shared by both releases.
  axis<u<512> > wide_mine;
  ap_axiu<512, 0, 0, 0> wide_theirs;
  wide_mine.keep = 0;
  wide_theirs.keep = 0;
  wide_mine.keep_all();
  wide_theirs.keep_all();
  EXPECT_EQ(TapaBits(wide_mine.keep), VendorBits(wide_theirs.keep));
}

// ------------------------------------------------------------ arithmetic

// Result widths come from the vendor's RType rules; getting one wrong
// truncates a product or an intermediate sum with no other symptom.
TEST(VendorParity, MixedArithmeticResultWidths) {
  // `ap_int_base::width` is a static const with no out-of-class definition,
  // so it has to be read as a value; passing it to EXPECT_EQ by reference
  // would odr-use it and fail to link.
#define TAPA_CHECK_WIDTH(expr_tapa, expr_vendor) \
  EXPECT_EQ(int{decltype(expr_tapa)::width},     \
            int{decltype(expr_vendor)::width})   \
      << #expr_tapa
  u<12> a12;
  u<20> b20;
  i<12> s12;
  i<20> t20;
  ap_uint<12> va12;
  ap_uint<20> vb20;
  ap_int<12> vs12;
  ap_int<20> vt20;

  TAPA_CHECK_WIDTH(a12 + b20, va12 + vb20);
  TAPA_CHECK_WIDTH(a12 - b20, va12 - vb20);
  TAPA_CHECK_WIDTH(a12 * b20, va12 * vb20);
  TAPA_CHECK_WIDTH(a12 / b20, va12 / vb20);
  TAPA_CHECK_WIDTH(a12 % b20, va12 % vb20);
  TAPA_CHECK_WIDTH(a12 & b20, va12 & vb20);
  TAPA_CHECK_WIDTH(a12 | b20, va12 | vb20);
  TAPA_CHECK_WIDTH(a12 ^ b20, va12 ^ vb20);

  TAPA_CHECK_WIDTH(s12 + t20, vs12 + vt20);
  TAPA_CHECK_WIDTH(s12 - t20, vs12 - vt20);
  TAPA_CHECK_WIDTH(s12 * t20, vs12 * vt20);
  TAPA_CHECK_WIDTH(s12 / t20, vs12 / vt20);
  TAPA_CHECK_WIDTH(s12 % t20, vs12 % vt20);

  // Mixed signedness is where the width rules stop being symmetric.
  TAPA_CHECK_WIDTH(a12 + t20, va12 + vt20);
  TAPA_CHECK_WIDTH(s12 + b20, vs12 + vb20);
  TAPA_CHECK_WIDTH(a12 - t20, va12 - vt20);
  TAPA_CHECK_WIDTH(s12 * b20, vs12 * vb20);
  TAPA_CHECK_WIDTH(a12 / t20, va12 / vt20);
  TAPA_CHECK_WIDTH(s12 % b20, vs12 % vb20);
  TAPA_CHECK_WIDTH(a12 & t20, va12 & vt20);

  // A builtin dividend, which the vendor types as if it were the divisor.
  TAPA_CHECK_WIDTH(1000 / s12, 1000 / vs12);
  TAPA_CHECK_WIDTH(1000 % a12, 1000 % va12);
  TAPA_CHECK_WIDTH(-1 % b20, -1 % vb20);
  TAPA_CHECK_WIDTH(7u / t20, 7u / vt20);
  TAPA_CHECK_WIDTH(int64_t{-3} % s12, int64_t{-3} % vs12);
#undef TAPA_CHECK_WIDTH
}

// A builtin dividend's quotient and remainder truncate into that type.
TEST(VendorParity, BuiltinDividend) {
  uint64_t state = 0xd1d;
  for (int r = 0; r < 64; ++r) {
    const std::vector<bool> bits = RandomBits(8, state);
    i<8> s;
    u<8> u8;
    ap_int<8> vs;
    ap_uint<8> vu8;
    SetTapa(s, bits);
    SetTapa(u8, bits);
    SetVendor(vs, bits);
    SetVendor(vu8, bits);
    if (s.is_zero()) continue;
    const int n = static_cast<int>(Next(state));
    const std::string where = "n=" + std::to_string(n) + " x=" + TapaBits(s);
    EXPECT_EQ(TapaBits(n / s), VendorBits(n / vs)) << "int / i8, " << where;
    EXPECT_EQ(TapaBits(n % s), VendorBits(n % vs)) << "int % i8, " << where;
    EXPECT_EQ(TapaBits(n / u8), VendorBits(n / vu8)) << "int / u8, " << where;
    EXPECT_EQ(TapaBits(n % u8), VendorBits(n % vu8)) << "int % u8, " << where;
  }
}

template <int W>
void CheckBinaryOps(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    const std::vector<bool> ba = RandomBits(W, state);
    const std::vector<bool> bb = RandomBits(W, state);
    u<W> a;
    u<W> b;
    ap_uint<W> va;
    ap_uint<W> vb;
    SetTapa(a, ba);
    SetTapa(b, bb);
    SetVendor(va, ba);
    SetVendor(vb, bb);
    ASSERT_EQ(TapaBits(a), VendorBits(va)) << "width " << W << " round " << r;
    ASSERT_EQ(TapaBits(b), VendorBits(vb)) << "width " << W << " round " << r;

    const std::string where = "width " + std::to_string(W) + " round " +
                              std::to_string(r) + " a=" + TapaBits(a) +
                              " b=" + TapaBits(b);

    EXPECT_EQ(TapaBits(u<W + 1>(a + b)), VendorBits(ap_uint<W + 1>(va + vb)))
        << "add, " << where;
    EXPECT_EQ(TapaBits(u<W + 1>(a - b)), VendorBits(ap_uint<W + 1>(va - vb)))
        << "sub, " << where;
    EXPECT_EQ(TapaBits(u<2 * W>(a * b)), VendorBits(ap_uint<2 * W>(va * vb)))
        << "mul, " << where;
    EXPECT_EQ(TapaBits(u<W>(a & b)), VendorBits(ap_uint<W>(va & vb)))
        << "and, " << where;
    EXPECT_EQ(TapaBits(u<W>(a | b)), VendorBits(ap_uint<W>(va | vb)))
        << "or, " << where;
    EXPECT_EQ(TapaBits(u<W>(a ^ b)), VendorBits(ap_uint<W>(va ^ vb)))
        << "xor, " << where;
    EXPECT_EQ(TapaBits(u<W>(~a)), VendorBits(ap_uint<W>(~va)))
        << "not, " << where;

    if (!b.is_zero()) {
      EXPECT_EQ(TapaBits(u<W>(a / b)), VendorBits(ap_uint<W>(va / vb)))
          << "div, " << where;
      EXPECT_EQ(TapaBits(u<W>(a % b)), VendorBits(ap_uint<W>(va % vb)))
          << "mod, " << where;
    }

    // Reductions and the truth test.
    EXPECT_EQ(a.and_reduce(), va.and_reduce()) << "and_reduce, " << where;
    EXPECT_EQ(a.or_reduce(), va.or_reduce()) << "or_reduce, " << where;
    EXPECT_EQ(a.xor_reduce(), va.xor_reduce()) << "xor_reduce, " << where;

    EXPECT_EQ(a == b, va == vb) << "eq, " << where;
    EXPECT_EQ(a < b, va < vb) << "lt, " << where;
    EXPECT_EQ(a <= b, va <= vb) << "le, " << where;
    EXPECT_EQ(a > b, va > vb) << "gt, " << where;
    EXPECT_EQ(a >= b, va >= vb) << "ge, " << where;

    // Shifts, including the negative amounts that reverse direction.
    for (int sh : {0, 1, 3, W / 2, W - 1, W, -1, -(W / 2)}) {
      EXPECT_EQ(TapaBits(u<W>(a << sh)), VendorBits(ap_uint<W>(va << sh)))
          << "shl " << sh << ", " << where;
      EXPECT_EQ(TapaBits(u<W>(a >> sh)), VendorBits(ap_uint<W>(va >> sh)))
          << "shr " << sh << ", " << where;
    }
  }
}

template <int W>
void CheckSignedOps(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    const std::vector<bool> ba = RandomBits(W, state);
    const std::vector<bool> bb = RandomBits(W, state);
    i<W> a;
    i<W> b;
    ap_int<W> va;
    ap_int<W> vb;
    SetTapa(a, ba);
    SetTapa(b, bb);
    SetVendor(va, ba);
    SetVendor(vb, bb);

    const std::string where = "signed width " + std::to_string(W) + " round " +
                              std::to_string(r) + " a=" + TapaBits(a) +
                              " b=" + TapaBits(b);

    EXPECT_EQ(TapaBits(i<W + 1>(a + b)), VendorBits(ap_int<W + 1>(va + vb)))
        << "add, " << where;
    EXPECT_EQ(TapaBits(i<W + 1>(a - b)), VendorBits(ap_int<W + 1>(va - vb)))
        << "sub, " << where;
    EXPECT_EQ(TapaBits(i<2 * W>(a * b)), VendorBits(ap_int<2 * W>(va * vb)))
        << "mul, " << where;
    EXPECT_EQ(TapaBits(i<W>(-a)), VendorBits(ap_int<W>(-va)))
        << "neg, " << where;
    if (!b.is_zero()) {
      // Division truncates toward zero and the remainder keeps the dividend's
      // sign -- C rules, not floored ones.
      EXPECT_EQ(TapaBits(i<W>(a / b)), VendorBits(ap_int<W>(va / vb)))
          << "div, " << where;
      EXPECT_EQ(TapaBits(i<W>(a % b)), VendorBits(ap_int<W>(va % vb)))
          << "mod, " << where;
    }
    EXPECT_EQ(a < b, va < vb) << "lt, " << where;
    EXPECT_EQ(a >= b, va >= vb) << "ge, " << where;
    // An arithmetic right shift replicates the sign bit.
    for (int sh : {1, 3, W - 1, -1}) {
      EXPECT_EQ(TapaBits(i<W>(a >> sh)), VendorBits(ap_int<W>(va >> sh)))
          << "shr " << sh << ", " << where;
    }
  }
}

TEST(VendorParity, UnsignedArithmetic) {
  uint64_t state = 0x1234;
  CheckBinaryOps<8>(state, 24);
  CheckBinaryOps<13>(state, 24);
  CheckBinaryOps<32>(state, 24);
  CheckBinaryOps<64>(state, 24);
  CheckBinaryOps<65>(state, 16);
  CheckBinaryOps<96>(state, 16);
  CheckBinaryOps<128>(state, 16);
  CheckBinaryOps<192>(state, 8);
  CheckBinaryOps<256>(state, 8);
}

TEST(VendorParity, SignedArithmetic) {
  uint64_t state = 0x5678;
  CheckSignedOps<8>(state, 24);
  CheckSignedOps<13>(state, 24);
  CheckSignedOps<32>(state, 24);
  CheckSignedOps<64>(state, 24);
  CheckSignedOps<65>(state, 16);
  CheckSignedOps<128>(state, 16);
  CheckSignedOps<192>(state, 8);
}

// HLS compares at the promoted width. In particular, the vendor software
// comparator can sign-extend a negative operand past an unsigned operand
// of the same width. Specify the RTL type independently for each pair.
template <int W1, bool S1, int W2, bool S2, class Common>
void CheckMixedCompare(uint64_t& state, int rounds) {
  using mine1 = typename std::conditional<S1, i<W1>, u<W1> >::type;
  using mine2 = typename std::conditional<S2, i<W2>, u<W2> >::type;
  using theirs1 = typename std::conditional<S1, ap_int<W1>, ap_uint<W1> >::type;
  using theirs2 = typename std::conditional<S2, ap_int<W2>, ap_uint<W2> >::type;
  for (int r = 0; r < rounds; ++r) {
    const std::vector<bool> ba = RandomBits(W1, state);
    const std::vector<bool> bb = RandomBits(W2, state);
    mine1 a;
    mine2 b;
    theirs1 va;
    theirs2 vb;
    SetTapa(a, ba);
    SetTapa(b, bb);
    SetVendor(va, ba);
    SetVendor(vb, bb);
    const std::string where = std::string(S1 ? "i" : "u") + std::to_string(W1) +
                              " vs " + (S2 ? "i" : "u") + std::to_string(W2) +
                              " round " + std::to_string(r) +
                              " a=" + TapaBits(a) + " b=" + TapaBits(b);
    const Common x(va);
    const Common y(vb);
    EXPECT_EQ(a == b, x == y) << "eq " << where;
    EXPECT_EQ(a != b, x != y) << "ne " << where;
    EXPECT_EQ(a < b, x < y) << "lt " << where;
    EXPECT_EQ(a <= b, x <= y) << "le " << where;
    EXPECT_EQ(a > b, x > y) << "gt " << where;
    EXPECT_EQ(a >= b, x >= y) << "ge " << where;
  }
}

// Random inputs almost never draw the exact sign extension of a negative
// operand. Exercise that boundary with the promoted reference operands.
template <int WU, int WS>
void CheckExtendedEquality(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    std::vector<bool> bits = RandomBits(WS, state);
    bits[WS - 1] = true;  // negative
    std::vector<bool> extended(bits);
    extended.resize(WU, true);
    u<WU> a;
    i<WS> b;
    ap_uint<WU> va;
    ap_int<WS> vb;
    SetTapa(a, extended);
    SetTapa(b, bits);
    SetVendor(va, extended);
    SetVendor(vb, bits);
    const std::string where = "u" + std::to_string(WU) + " vs i" +
                              std::to_string(WS) + " b=" + TapaBits(b);
    using Common = std::conditional_t<(WU < 32), ap_int<32>, ap_uint<WU> >;
    EXPECT_EQ(a == b, Common(va) == Common(vb)) << "eq " << where;
    EXPECT_EQ(b != a, Common(vb) != Common(va)) << "ne " << where;
  }
}

TEST(VendorParity, MixedComparison) {
  uint64_t state = 0x77;
  // Both below 32 bits, where C promotes to int and the comparison goes
  // signed however the operands are spelled.
  CheckMixedCompare<8, true, 8, false, ap_int<32> >(state, 60);
  CheckMixedCompare<8, false, 8, true, ap_int<32> >(state, 60);
  CheckMixedCompare<15, false, 10, true, ap_int<32> >(state, 60);
  CheckMixedCompare<10, true, 15, false, ap_int<32> >(state, 60);
  // At and above 32, where the wider-or-equal operand's signedness wins.
  CheckMixedCompare<32, true, 32, false, ap_uint<32> >(state, 60);
  CheckMixedCompare<32, false, 32, true, ap_uint<32> >(state, 60);
  CheckMixedCompare<32, true, 8, false, ap_int<32> >(state, 60);
  CheckMixedCompare<8, false, 32, true, ap_int<32> >(state, 60);
  CheckMixedCompare<40, true, 32, false, ap_int<40> >(state, 60);
  CheckMixedCompare<32, false, 40, true, ap_int<40> >(state, 60);
  // Past one limb, where the vendor's narrow and wide implementations part
  // company.
  CheckMixedCompare<96, true, 64, false, ap_int<96> >(state, 40);
  CheckMixedCompare<64, false, 96, true, ap_int<96> >(state, 40);
  CheckMixedCompare<128, true, 128, false, ap_uint<128> >(state, 40);
  CheckMixedCompare<192, false, 65, true, ap_uint<192> >(state, 40);
  // Same signedness, for completeness.
  CheckMixedCompare<12, true, 20, true, ap_int<32> >(state, 40);
  CheckMixedCompare<12, false, 20, false, ap_int<32> >(state, 40);
  CheckMixedCompare<96, true, 40, true, ap_int<96> >(state, 40);
  // Patterns a wider unsigned shares with a narrower negative operand.
  CheckExtendedEquality<8, 5>(state, 4);
  CheckExtendedEquality<31, 8>(state, 4);
  CheckExtendedEquality<32, 8>(state, 4);
  CheckExtendedEquality<32, 31>(state, 4);
  CheckExtendedEquality<32, 32>(state, 4);
  CheckExtendedEquality<33, 32>(state, 4);
  CheckExtendedEquality<48, 40>(state, 4);
  CheckExtendedEquality<64, 32>(state, 4);
  CheckExtendedEquality<96, 40>(state, 4);
}

// ---------------------------------------------------------------- text

// Every text form is the vendor's, quirks included: a leading '0' digit
// for a value whose digits fall short of the width, radix 2 never signed,
// decimal signed by the type alone, and past 64 bits uppercase hex and a
// bare "0". Values: random, zero, the sign bit alone, all ones, and a few
// low bits.
template <int W, bool S>
void CheckText(uint64_t& state, int rounds) {
  using mine = typename std::conditional<S, i<W>, u<W> >::type;
  using theirs = typename std::conditional<S, ap_int<W>, ap_uint<W> >::type;
  for (int r = 0; r < rounds; ++r) {
    std::vector<bool> bits = RandomBits(W, state);
    for (int b = 0; b < W; ++b) {
      switch (r % 5) {
        case 1:
          bits[b] = false;
          break;
        case 2:
          bits[b] = b == W - 1;
          break;
        case 3:
          bits[b] = true;
          break;
        case 4:
          bits[b] = bits[b] && b < 3;
          break;
      }
    }
    mine a;
    theirs va;
    SetTapa(a, bits);
    SetVendor(va, bits);
    const std::string where =
        std::string(S ? "i" : "u") + std::to_string(W) + " " + TapaBits(a);
    EXPECT_EQ(a.to_string(), va.to_string()) << where;
    for (const int radix : {2, 8, 10, 16}) {
      EXPECT_EQ(a.to_string(radix), va.to_string(radix))
          << "radix " << radix << ", " << where;
      EXPECT_EQ(a.to_string(radix, true), va.to_string(radix, true))
          << "signed radix " << radix << ", " << where;
      EXPECT_EQ(a.to_string(radix, false), va.to_string(radix, false))
          << "unsigned radix " << radix << ", " << where;
      EXPECT_EQ(to_string(a, radix), va.to_string(radix))
          << "free radix " << radix << ", " << where;
    }
    // The vendor's ostream reads std::cout's basefield, decimal here, and
    // prints `to_string` in it; ours reads the stream's own.
    std::ostringstream ours, vendor, hex, oct;
    ours << a;
    vendor << va;
    EXPECT_EQ(ours.str(), vendor.str()) << "ostream, " << where;
    hex << std::hex << a;
    EXPECT_EQ(hex.str(), va.to_string(16)) << "hex ostream, " << where;
    oct << std::oct << a;
    EXPECT_EQ(oct.str(), va.to_string(8)) << "oct ostream, " << where;
  }
}

TEST(VendorParity, TextForms) {
  uint64_t state = 0x7e47;
  CheckText<1, false>(state, 10);
  CheckText<1, true>(state, 10);
  CheckText<3, false>(state, 20);
  CheckText<3, true>(state, 20);
  CheckText<8, false>(state, 40);
  CheckText<8, true>(state, 40);
  CheckText<13, false>(state, 40);
  CheckText<13, true>(state, 40);
  CheckText<31, true>(state, 40);
  CheckText<32, false>(state, 40);
  CheckText<32, true>(state, 40);
  CheckText<33, false>(state, 40);
  CheckText<63, true>(state, 40);
  CheckText<64, false>(state, 40);
  CheckText<64, true>(state, 40);
  CheckText<65, false>(state, 40);
  CheckText<65, true>(state, 40);
  CheckText<96, true>(state, 30);
  CheckText<128, false>(state, 30);
  CheckText<130, true>(state, 30);
  CheckText<200, false>(state, 20);
}

// ----------------------------------------------------------- bit access

// Reading a slice wider than 64 bits used to truncate here; nothing else in
// the API makes that visible.
template <int W>
void CheckRanges(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    const std::vector<bool> bits = RandomBits(W, state);
    u<W> a;
    ap_uint<W> va;
    SetTapa(a, bits);
    SetVendor(va, bits);
    const u<W>& ca = a;
    const ap_uint<W>& cva = va;

    for (int lo = 0; lo < W; lo += (W / 7) + 1) {
      for (int hi = lo; hi < W; hi += (W / 5) + 1) {
        const std::string where =
            "width " + std::to_string(W) + " [" + std::to_string(hi) + ":" +
            std::to_string(lo) + "] round " + std::to_string(r);
        // The result is right-aligned in the PARENT width on both sides.
        EXPECT_EQ(TapaBits(u<W>(ca(hi, lo))),
                  VendorBits(ap_uint<W>(cva(hi, lo))))
            << "range, " << where;
        EXPECT_EQ(TapaBits(u<W>(ca.range(hi, lo))),
                  VendorBits(ap_uint<W>(cva.range(hi, lo))))
            << "range(), " << where;
        // The mutable proxy assigns the same bits back.
        u<W> lhs;
        ap_uint<W> vlhs;
        SetTapa(lhs, bits);
        SetVendor(vlhs, bits);
        lhs(hi, lo) = ~u<W>(0);
        vlhs(hi, lo) = ~ap_uint<W>(0);
        EXPECT_EQ(TapaBits(lhs), VendorBits(vlhs)) << "range assign, " << where;
      }
    }

    for (int b = 0; b < W; b += (W / 9) + 1) {
      EXPECT_EQ(ca[b], static_cast<bool>(cva[b]))
          << "bit " << b << " width " << W;
    }
  }
}

TEST(VendorParity, RangeAndBitAccess) {
  uint64_t state = 0x9abc;
  CheckRanges<32>(state, 4);
  CheckRanges<64>(state, 4);
  CheckRanges<96>(state, 4);
  CheckRanges<128>(state, 4);
  CheckRanges<192>(state, 2);
  CheckRanges<256>(state, 2);
}

TEST(VendorParity, Concatenation) {
  uint64_t state = 0xdef0;
  for (int r = 0; r < 16; ++r) {
    const std::vector<bool> ba = RandomBits(40, state);
    const std::vector<bool> bb = RandomBits(24, state);
    u<40> a;
    u<24> b;
    ap_uint<40> va;
    ap_uint<24> vb;
    SetTapa(a, ba);
    SetTapa(b, bb);
    SetVendor(va, ba);
    SetVendor(vb, bb);
    EXPECT_EQ(TapaBits(u<64>((a, b))), VendorBits(ap_uint<64>((va, vb))))
        << "concat round " << r;
  }
}

// ---------------------------------------------------------- conversions

TEST(VendorParity, ConversionsFromAndToNative) {
  const int64_t values[] = {0,
                            1,
                            -1,
                            2,
                            -2,
                            127,
                            -128,
                            255,
                            256,
                            -256,
                            4095,
                            -4096,
                            65535,
                            -65536,
                            0x7fffffffLL,
                            -0x80000000LL,
                            0x123456789abcdefLL,
                            -0x123456789abcdefLL};
  for (const int64_t v : values) {
    EXPECT_EQ(TapaBits(u<12>(v)), VendorBits(ap_uint<12>(v))) << "u12 " << v;
    EXPECT_EQ(TapaBits(i<12>(v)), VendorBits(ap_int<12>(v))) << "i12 " << v;
    EXPECT_EQ(TapaBits(u<64>(v)), VendorBits(ap_uint<64>(v))) << "u64 " << v;
    EXPECT_EQ(TapaBits(i<64>(v)), VendorBits(ap_int<64>(v))) << "i64 " << v;
    EXPECT_EQ(TapaBits(u<96>(v)), VendorBits(ap_uint<96>(v))) << "u96 " << v;
    EXPECT_EQ(TapaBits(i<96>(v)), VendorBits(ap_int<96>(v))) << "i96 " << v;

    EXPECT_EQ(i<12>(v).to_int64(), ap_int<12>(v).to_int64())
        << "to_int64 " << v;
    EXPECT_EQ(u<12>(v).to_uint64(), ap_uint<12>(v).to_uint64())
        << "to_uint64 " << v;
    EXPECT_EQ(i<40>(v).to_int64(), ap_int<40>(v).to_int64())
        << "to_int64 " << v;
    EXPECT_EQ(i<96>(v).to_int64(), ap_int<96>(v).to_int64())
        << "to_int64 " << v;
  }

  const double reals[] = {0.0,     1.0,      -1.0, 2.5, -2.5,
                          1023.75, -1023.75, 1e6,  -1e6};
  for (const double d : reals) {
    EXPECT_EQ(TapaBits(i<32>(d)), VendorBits(ap_int<32>(d)))
        << "from double " << d;
    EXPECT_EQ(TapaBits(u<32>(d)), VendorBits(ap_uint<32>(d)))
        << "from double " << d;
    EXPECT_DOUBLE_EQ(i<32>(d).to_double(), ap_int<32>(d).to_double())
        << "to_double " << d;
  }
}

// ---------------------------------------------------------- fixed point

template <int W, int I, bool S, q_mode Q, o_mode O, int N>
struct fx {
  using mine = typename std::conditional<S, fixed<W, I, Q, O, N>,
                                         ufixed<W, I, Q, O, N> >::type;
  using theirs = typename std::conditional<
      S,
      ap_fixed<W, I, static_cast<ap_q_mode>(Q), static_cast<ap_o_mode>(O), N>,
      ap_ufixed<W, I, static_cast<ap_q_mode>(Q), static_cast<ap_o_mode>(O),
                N> >::type;
};

template <typename Mine, typename Theirs>
void SetPair(Mine& mine, Theirs& theirs, const std::vector<bool>& bits) {
  for (size_t b = 0; b < bits.size(); ++b) {
    mine.V.set_bit(static_cast<int>(b), bits[b]);
    theirs.V[static_cast<int>(b)] = bits[b];
  }
}

// Every conversion in one place: build the same source both ways, assign it
// into the target type, compare the raw patterns. Quantization and overflow
// are what this exercises, so the source is deliberately wider and finer
// than the target.
template <int W, int I, bool S, q_mode Q, o_mode O, int N, int W2, int I2,
          bool S2>
void CheckConvert(uint64_t& state, int rounds, const char* what) {
  using target = fx<W, I, S, Q, O, N>;
  using source = fx<W2, I2, S2, q_mode::trn, o_mode::wrap, 0>;
  for (int r = 0; r < rounds; ++r) {
    const std::vector<bool> bits = RandomBits(W2, state);
    typename source::mine src_mine;
    typename source::theirs src_theirs;
    SetPair(src_mine, src_theirs, bits);
    ASSERT_EQ(TapaBits(src_mine.V), VendorBits(src_theirs.V));

    typename target::mine dst_mine(src_mine);
    typename target::theirs dst_theirs(src_theirs);
    EXPECT_EQ(TapaBits(dst_mine.V), VendorBits(dst_theirs.V))
        << what << " round " << r << " src=" << TapaBits(src_mine.V);
  }
}

// Every quantization mode, against a source with more fractional bits than
// the target keeps.
TEST(VendorParity, FixedQuantizationModes) {
  uint64_t state = 0x11;
#define TAPA_CHECK_Q(q)                                                 \
  CheckConvert<12, 6, true, q_mode::q, o_mode::wrap, 0, 24, 6, true>(   \
      state, 40, "signed " #q);                                         \
  CheckConvert<12, 6, false, q_mode::q, o_mode::wrap, 0, 24, 6, false>( \
      state, 40, "unsigned " #q);                                       \
  CheckConvert<12, 6, true, q_mode::q, o_mode::wrap, 0, 24, 6, false>(  \
      state, 40, "signed from unsigned " #q);                           \
  CheckConvert<12, 6, false, q_mode::q, o_mode::wrap, 0, 24, 6, true>(  \
      state, 40, "unsigned from signed " #q);                           \
  CheckConvert<9, 9, true, q_mode::q, o_mode::wrap, 0, 20, 9, true>(    \
      state, 40, "to whole " #q);
  TAPA_CHECK_Q(trn)
  TAPA_CHECK_Q(trn_zero)
  TAPA_CHECK_Q(rnd)
  TAPA_CHECK_Q(rnd_zero)
  TAPA_CHECK_Q(rnd_min_inf)
  TAPA_CHECK_Q(rnd_inf)
  TAPA_CHECK_Q(rnd_conv)
#undef TAPA_CHECK_Q
}

// Every overflow mode, against a source with a wider integer part.
TEST(VendorParity, FixedOverflowModes) {
  uint64_t state = 0x22;
#define TAPA_CHECK_O(o, n)                                             \
  CheckConvert<10, 5, true, q_mode::trn, o_mode::o, n, 20, 14, true>(  \
      state, 40, "signed " #o "/" #n);                                 \
  CheckConvert<10, 5, true, q_mode::rnd, o_mode::o, n, 20, 14, true>(  \
      state, 40, "rounded signed " #o "/" #n);                         \
  CheckConvert<10, 5, true, q_mode::trn, o_mode::o, n, 20, 14, false>( \
      state, 40, "signed from unsigned " #o "/" #n);
  // Unsigned targets, for the modes an unsigned value can have: the vendor
  // aborts at run time on ap_ufixed with AP_WRAP_SM, and tapa::ufixed
  // refuses it at compile time.
#define TAPA_CHECK_O_UNSIGNED(o, n)                                     \
  CheckConvert<10, 5, false, q_mode::trn, o_mode::o, n, 20, 14, false>( \
      state, 40, "unsigned " #o "/" #n);                                \
  CheckConvert<10, 5, false, q_mode::rnd, o_mode::o, n, 20, 14, true>(  \
      state, 40, "unsigned from signed " #o "/" #n);
  TAPA_CHECK_O(wrap, 0)
  TAPA_CHECK_O(wrap, 1)
  TAPA_CHECK_O(wrap, 3)
  TAPA_CHECK_O(sat, 0)
  TAPA_CHECK_O(sat_zero, 0)
  TAPA_CHECK_O(sat_sym, 0)
  TAPA_CHECK_O(wrap_sm, 0)
  TAPA_CHECK_O(wrap_sm, 1)
  TAPA_CHECK_O(wrap_sm, 3)
  TAPA_CHECK_O_UNSIGNED(wrap, 0)
  TAPA_CHECK_O_UNSIGNED(wrap, 1)
  TAPA_CHECK_O_UNSIGNED(wrap, 3)
  TAPA_CHECK_O_UNSIGNED(sat, 0)
  TAPA_CHECK_O_UNSIGNED(sat_zero, 0)
  TAPA_CHECK_O_UNSIGNED(sat_sym, 0)
#undef TAPA_CHECK_O_UNSIGNED
#undef TAPA_CHECK_O
}

// Shapes the arithmetic never produces but a user can still write: no
// fractional bits, no integer bits, and a binary point outside the word.
TEST(VendorParity, FixedUnusualShapes) {
  uint64_t state = 0x33;
  CheckConvert<12, 12, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(
      state, 40, "whole");
  CheckConvert<12, 0, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(
      state, 40, "fraction");
  CheckConvert<12, 18, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(
      state, 40, "point above the word");
  CheckConvert<12, -4, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(
      state, 40, "point below the word");
  CheckConvert<1, 1, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(state, 40,
                                                                     "one bit");
  CheckConvert<40, 20, true, q_mode::rnd_conv, o_mode::sat_sym, 0, 80, 40,
               true>(state, 20, "wide");
}

TEST(VendorParity, FixedObjectLayout) {
  EXPECT_EQ(sizeof(ufixed<32, 8>), sizeof(ap_ufixed<32, 8>));
  EXPECT_EQ(alignof(ufixed<32, 8>), alignof(ap_ufixed<32, 8>));
  EXPECT_EQ(sizeof(fixed<18, 4>), sizeof(ap_fixed<18, 4>));
  EXPECT_EQ(sizeof(fixed<64, 32>), sizeof(ap_fixed<64, 32>));
  EXPECT_EQ(sizeof(fixed<96, 32>), sizeof(ap_fixed<96, 32>));
  EXPECT_EQ(alignof(fixed<96, 32>), alignof(ap_fixed<96, 32>));
}

TEST(VendorParity, FixedArithmeticResultWidths) {
  ufixed<32, 8> a;
  fixed<18, 4> b;
  ap_ufixed<32, 8> va;
  ap_fixed<18, 4> vb;
#define TAPA_CHECK_FX_WIDTH(mine, theirs)                               \
  EXPECT_EQ(int{decltype(mine)::width}, int{decltype(theirs)::width})   \
      << #mine " width";                                                \
  EXPECT_EQ(int{decltype(mine)::iwidth}, int{decltype(theirs)::iwidth}) \
      << #mine " iwidth"
  TAPA_CHECK_FX_WIDTH(a + b, va + vb);
  TAPA_CHECK_FX_WIDTH(a - b, va - vb);
  TAPA_CHECK_FX_WIDTH(a * b, va * vb);
  TAPA_CHECK_FX_WIDTH(a / b, va / vb);
  TAPA_CHECK_FX_WIDTH(b + a, vb + va);
  TAPA_CHECK_FX_WIDTH(b - a, vb - va);
  TAPA_CHECK_FX_WIDTH(b / a, vb / va);
#undef TAPA_CHECK_FX_WIDTH
}

template <int W1, int I1, bool S1, int W2, int I2, bool S2,
          typename Divide = std::divides<> >
void CheckFixedArithmetic(uint64_t& state, int rounds, Divide divide = {}) {
  using lhs = fx<W1, I1, S1, q_mode::trn, o_mode::wrap, 0>;
  using rhs = fx<W2, I2, S2, q_mode::trn, o_mode::wrap, 0>;
  for (int r = 0; r < rounds; ++r) {
    typename lhs::mine a;
    typename lhs::theirs va;
    typename rhs::mine b;
    typename rhs::theirs vb;
    SetPair(a, va, RandomBits(W1, state));
    SetPair(b, vb, RandomBits(W2, state));
    const std::string where = std::to_string(W1) + "," + std::to_string(I1) +
                              " op " + std::to_string(W2) + "," +
                              std::to_string(I2) + " round " +
                              std::to_string(r);

    EXPECT_EQ(TapaBits((a + b).V), VendorBits((va + vb).V)) << "add " << where;
    EXPECT_EQ(TapaBits((a - b).V), VendorBits((va - vb).V)) << "sub " << where;
    EXPECT_EQ(TapaBits((a * b).V), VendorBits((va * vb).V)) << "mul " << where;
    if (!b.is_zero()) {
      EXPECT_EQ(TapaBits((a / b).V), VendorBits(divide(va, vb).V))
          << "div " << where;
    }
    EXPECT_EQ(a == b, va == vb) << "eq " << where;
    EXPECT_EQ(a < b, va < vb) << "lt " << where;
    EXPECT_EQ(a <= b, va <= vb) << "le " << where;
    EXPECT_EQ(a > b, va > vb) << "gt " << where;
    EXPECT_EQ(a >= b, va >= vb) << "ge " << where;
  }
}

TEST(VendorParity, FixedArithmetic) {
  uint64_t state = 0x44;
  CheckFixedArithmetic<12, 6, false, 12, 6, false>(state, 40);
  CheckFixedArithmetic<12, 6, true, 12, 6, true>(state, 40);
  CheckFixedArithmetic<12, 6, true, 10, 2, false>(state, 40);
  CheckFixedArithmetic<12, 6, false, 10, 2, true>(state, 40);
  CheckFixedArithmetic<16, 16, true, 8, 0, true>(state, 40);
  // XSim uses an unsigned 46-bit divider after scaling the dividend
  // by 14 fractional bits. Vendor software uses signed division here.
  CheckFixedArithmetic<32, 8, false, 18, 4, true>(
      state, 20, [](const auto& a, const auto& b) {
        const ap_uint<46> numerator = a.V.to_uint64();
        const ap_uint<46> denominator = b.V.to_int64();
        return ap_uint<47>((numerator << 14) / denominator);
      });
  CheckFixedArithmetic<24, 30, true, 20, -2, false>(state, 20);
}

// Mixing a plain integer into fixed-point arithmetic: the vendor widens as
// if the integer were a fixed-point value of its C type's width, all of it
// above the binary point, so an `int` costs 32 bits of result even when the
// value is 2. Result widths and values both have to agree, or a design that
// scales by a literal gets different hardware.
TEST(VendorParity, FixedArithmeticWithNativeIntegers) {
  ufixed<32, 8, q_mode::rnd, o_mode::sat> a = 1.5;
  ap_ufixed<32, 8, AP_RND, AP_SAT> va = 1.5;
  fixed<18, 4> b = -2.25;
  ap_fixed<18, 4> vb = -2.25;

#define TAPA_CHECK_MIXED(expr_mine, expr_theirs)                  \
  EXPECT_EQ(int{decltype(expr_mine)::width},                      \
            int{decltype(expr_theirs)::width})                    \
      << #expr_mine " width";                                     \
  EXPECT_EQ(int{decltype(expr_mine)::iwidth},                     \
            int{decltype(expr_theirs)::iwidth})                   \
      << #expr_mine " iwidth";                                    \
  EXPECT_EQ(TapaBits((expr_mine).V), VendorBits((expr_theirs).V)) \
      << #expr_mine " value"

  TAPA_CHECK_MIXED(a * 2, va * 2);
  TAPA_CHECK_MIXED(2 * a, 2 * va);
  TAPA_CHECK_MIXED(a + 1, va + 1);
  TAPA_CHECK_MIXED(1 + a, 1 + va);
  TAPA_CHECK_MIXED(a - 1, va - 1);
  TAPA_CHECK_MIXED(a / 2, va / 2);
  // A plain integer dividend takes the type the vendor declares for it.
  TAPA_CHECK_MIXED(2 / a, 2 / va);
  TAPA_CHECK_MIXED(-3 / b, -3 / vb);
  TAPA_CHECK_MIXED(1000 / b, 1000 / vb);
  TAPA_CHECK_MIXED(7u / a, 7u / va);
  TAPA_CHECK_MIXED(u<4>(3) / b, ap_uint<4>(3) / vb);
  TAPA_CHECK_MIXED(b * 2, vb * 2);
  TAPA_CHECK_MIXED(b + 3, vb + 3);
  TAPA_CHECK_MIXED(b - 3, vb - 3);
  // The C type's width is what counts, not the literal's value.
  TAPA_CHECK_MIXED(a * static_cast<short>(2), va * static_cast<short>(2));
  TAPA_CHECK_MIXED(a * static_cast<char>(2), va * static_cast<char>(2));
  TAPA_CHECK_MIXED(a * 2LL, va * 2LL);
  TAPA_CHECK_MIXED(a * 2u, va * 2u);
  // An arbitrary-width integer keeps its own width.
  TAPA_CHECK_MIXED(a * u<4>(3), va * ap_uint<4>(3));
  TAPA_CHECK_MIXED(b * i<5>(-3), vb * ap_int<5>(-3));
#undef TAPA_CHECK_MIXED
}

TEST(VendorParity, FixedCompoundAssignmentAndNativeComparison) {
  ufixed<32, 8, q_mode::rnd, o_mode::sat> a = 1.5;
  ap_ufixed<32, 8, AP_RND, AP_SAT> va = 1.5;
  ufixed<32, 8, q_mode::rnd, o_mode::sat> b = 1.0;
  ap_ufixed<32, 8, AP_RND, AP_SAT> vb = 1.0;

  b += a;
  vb += va;
  EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "+=";
  b *= 2;
  vb *= 2;
  EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "*=";
  b -= a;
  vb -= va;
  EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "-=";
  b /= 2;
  vb /= 2;
  EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "/=";

  for (const double d : {0.0, 1.0, 1.5, 2.0, -1.0}) {
    EXPECT_EQ(a == d, va == d) << "== " << d;
    EXPECT_EQ(a != d, va != d) << "!= " << d;
    EXPECT_EQ(a < d, va < d) << "< " << d;
    EXPECT_EQ(a <= d, va <= d) << "<= " << d;
    EXPECT_EQ(a > d, va > d) << "> " << d;
    EXPECT_EQ(a >= d, va >= d) << ">= " << d;
  }
  for (const int n : {0, 1, 2, -1}) {
    EXPECT_EQ(a > n, va > n) << "> " << n;
    EXPECT_EQ(a == n, va == n) << "== " << n;
  }
}

// `++` and `--` add and subtract 1 through each type's own modes.
template <int W, int I, bool S, q_mode Q, o_mode O>
void CheckFixedIncrement(uint64_t& state, int rounds) {
  using type = fx<W, I, S, Q, O, 0>;
  for (int r = 0; r < rounds; ++r) {
    typename type::mine a;
    typename type::theirs va;
    SetPair(a, va, RandomBits(W, state));
    const std::string where =
        std::to_string(W) + "," + std::to_string(I) + " a=" + TapaBits(a.V);
    auto b = a;
    auto vb = va;
    EXPECT_EQ(TapaBits((b++).V), VendorBits((vb++).V)) << "post++ " << where;
    EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "post++ " << where;
    EXPECT_EQ(TapaBits((++b).V), VendorBits((++vb).V)) << "++ " << where;
    EXPECT_EQ(TapaBits((b--).V), VendorBits((vb--).V)) << "post-- " << where;
    EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V)) << "post-- " << where;
    EXPECT_EQ(TapaBits((--b).V), VendorBits((--vb).V)) << "-- " << where;
  }
}

TEST(VendorParity, FixedIncrement) {
  uint64_t state = 0x1ce;
  CheckFixedIncrement<8, 4, true, q_mode::trn, o_mode::wrap>(state, 40);
  CheckFixedIncrement<4, 2, true, q_mode::trn, o_mode::sat>(state, 40);
  CheckFixedIncrement<6, 3, false, q_mode::rnd, o_mode::sat_zero>(state, 40);
  CheckFixedIncrement<8, -2, true, q_mode::rnd_conv, o_mode::sat_sym>(state,
                                                                      40);
  CheckFixedIncrement<8, 8, true, q_mode::trn, o_mode::wrap_sm>(state, 40);
  CheckFixedIncrement<70, 40, true, q_mode::trn, o_mode::wrap>(state, 20);
  CheckFixedIncrement<1, 1, false, q_mode::trn, o_mode::wrap>(state, 8);
}

// Casting a fixed-point value to an integer truncates toward zero, and does
// so whatever the type's own quantization mode says -- the mode governs
// conversions between fixed-point types, not this. The exception is a
// signed type with no integer bits, whose negative values give -1.
TEST(VendorParity, FixedToInteger) {
  const double values[] = {0.0,  2.75, -2.75, 2.25, -2.25, 2.5,
                           -2.5, 7.0,  -7.0,  0.5,  -0.5};
  for (const double d : values) {
    EXPECT_EQ((fixed<16, 8>(d)).to_int64(), (ap_fixed<16, 8>(d)).to_int64())
        << "trn " << d;
    EXPECT_EQ((fixed<16, 8, q_mode::rnd>(d)).to_int64(),
              (ap_fixed<16, 8, AP_RND>(d)).to_int64())
        << "rnd " << d;
    EXPECT_EQ((ufixed<16, 8>(d < 0 ? -d : d)).to_int64(),
              (ap_ufixed<16, 8>(d < 0 ? -d : d)).to_int64())
        << "unsigned " << d;
    // `to_int` keeps the integer part's low 32 bits.
    const double big = d * 1e10;
    EXPECT_EQ((fixed<48, 40>(big)).to_int(), (ap_fixed<48, 40>(big)).to_int())
        << "to_int " << big;
  }
  // No integer bits, and fewer than none.
  uint64_t state = 0x70;
  for (int r = 0; r < 32; ++r) {
    using zero = fx<8, 0, true, q_mode::trn, o_mode::wrap, 0>;
    using below = fx<8, -2, true, q_mode::trn, o_mode::wrap, 0>;
    using above = fx<8, 1, true, q_mode::trn, o_mode::wrap, 0>;
    zero::mine z;
    zero::theirs vz;
    below::mine b;
    below::theirs vb;
    above::mine a;
    above::theirs va;
    SetPair(z, vz, RandomBits(8, state));
    SetPair(b, vb, RandomBits(8, state));
    SetPair(a, va, RandomBits(8, state));
    EXPECT_EQ(z.to_int64(), vz.to_int64()) << "I=0 " << TapaBits(z.V);
    EXPECT_EQ(b.to_int(), vb.to_int()) << "I=-2 " << TapaBits(b.V);
    EXPECT_EQ(a.to_int64(), va.to_int64()) << "I=1 " << TapaBits(a.V);
  }
}

// The text of a fixed-point value is the vendor's: `to_string` in every
// radix, signed and not, and the ostream at several precisions and widths.
// Values: random, zero, the sign bit alone, all ones, a few low bits (a
// tiny fraction), and a few high bits (a large integer part).
template <int W, int I, bool S, q_mode Q, o_mode O>
void CheckFixedText(uint64_t& state, int rounds) {
  using type = fx<W, I, S, Q, O, 0>;
  for (int r = 0; r < rounds; ++r) {
    std::vector<bool> bits = RandomBits(W, state);
    for (int b = 0; b < W; ++b) {
      switch (r % 6) {
        case 1:
          bits[b] = false;
          break;
        case 2:
          bits[b] = b == W - 1;
          break;
        case 3:
          bits[b] = true;
          break;
        case 4:
          bits[b] = bits[b] && b < 3;
          break;
        case 5:
          bits[b] = bits[b] && b >= W - 3;
          break;
      }
    }
    typename type::mine a;
    typename type::theirs va;
    SetPair(a, va, bits);
    const std::string where = std::to_string(W) + "," + std::to_string(I) +
                              (S ? " signed " : " unsigned ") + TapaBits(a.V);
    EXPECT_EQ(a.to_string(), va.to_string()) << where;
    for (const int radix : {2, 8, 10, 16}) {
      for (const bool sign : {true, false}) {
        EXPECT_EQ(a.to_string(radix, sign), va.to_string(radix, sign))
            << "radix " << radix << " sign " << sign << ", " << where;
      }
    }
    // The vendor's ostream reads past "-0" (a signed type with I > W prints
    // its most negative values so) and fails; ours prints it as it is.
    const std::string decimal = va.to_string(10, S);
    if (decimal.find_first_of("123456789") == std::string::npos &&
        decimal.find('-') != std::string::npos) {
      std::ostringstream ours;
      ours << a;
      EXPECT_EQ(ours.str(), decimal) << where;
      continue;
    }
    for (const int precision : {1, 3, 6, 10, 17, 40}) {
      for (const int width : {0, 30}) {
        std::ostringstream ours, vendor;
        for (std::ostringstream* os : {&ours, &vendor}) {
          os->precision(precision);
          os->width(width);
          os->fill('*');
        }
        ours << a;
        vendor << va;
        EXPECT_EQ(ours.str(), vendor.str())
            << "precision " << precision << " width " << width << ", " << where;
      }
    }
  }
}

TEST(VendorParity, FixedTextForms) {
  uint64_t state = 0xf1ed;
  CheckFixedText<8, 4, true, q_mode::trn, o_mode::wrap>(state, 60);
  CheckFixedText<8, 4, false, q_mode::rnd, o_mode::sat>(state, 60);
  CheckFixedText<12, 0, true, q_mode::rnd_conv, o_mode::sat_sym>(state, 60);
  CheckFixedText<10, -3, true, q_mode::trn, o_mode::wrap>(state, 60);
  CheckFixedText<10, -3, false, q_mode::trn_zero, o_mode::sat_zero>(state, 60);
  CheckFixedText<6, 9, true, q_mode::trn, o_mode::wrap>(state, 60);
  CheckFixedText<16, 16, false, q_mode::trn, o_mode::wrap>(state, 60);
  CheckFixedText<32, 1, true, q_mode::rnd, o_mode::wrap_sm>(state, 60);
  CheckFixedText<40, 20, true, q_mode::trn, o_mode::wrap>(state, 60);
  CheckFixedText<70, 66, true, q_mode::trn, o_mode::sat>(state, 30);
  CheckFixedText<96, 32, false, q_mode::trn, o_mode::wrap>(state, 30);
  CheckFixedText<80, 70, true, q_mode::trn, o_mode::wrap>(state, 30);
  CheckFixedText<1, 1, false, q_mode::trn, o_mode::wrap>(state, 12);
  CheckFixedText<2, 1, true, q_mode::trn, o_mode::wrap>(state, 12);
}

TEST(VendorParity, FixedFromAndToNative) {
  const double reals[] = {0.0,
                          1.0,
                          -1.0,
                          0.5,
                          -0.5,
                          0.25,
                          -0.25,
                          1.0 / 3,
                          -7.75,
                          1023.5,
                          -1023.5,
                          1e9,
                          -1e9,
                          1e-9,
                          -1e-9,
                          3.14159265358979,
                          -2.718281828459045,
                          65535.999,
                          -65536.001};
  for (const double d : reals) {
#define TAPA_CHECK_FROM_DOUBLE(W, I, S, Q, O)                       \
  {                                                                 \
    using P = fx<W, I, S, q_mode::Q, o_mode::O, 0>;                 \
    const P::mine mine(d);                                          \
    const P::theirs theirs(d);                                      \
    EXPECT_EQ(TapaBits(mine.V), VendorBits(theirs.V))               \
        << "from double " << d << " into " #W "," #I " " #Q " " #O; \
    EXPECT_DOUBLE_EQ(mine.to_double(), theirs.to_double())          \
        << "to double " << d;                                       \
  }
    TAPA_CHECK_FROM_DOUBLE(32, 16, true, trn, wrap)
    TAPA_CHECK_FROM_DOUBLE(32, 16, true, rnd, sat)
    TAPA_CHECK_FROM_DOUBLE(32, 8, false, rnd, sat)
    TAPA_CHECK_FROM_DOUBLE(16, 8, true, rnd_conv, sat_sym)
    TAPA_CHECK_FROM_DOUBLE(12, 20, true, rnd, wrap)
    TAPA_CHECK_FROM_DOUBLE(12, -2, true, rnd, sat)
    TAPA_CHECK_FROM_DOUBLE(64, 32, true, rnd, sat)
#undef TAPA_CHECK_FROM_DOUBLE
  }

  const int64_t ints[] = {0,    1,     -1,     7,       -7,        255,
                          -256, 65535, -65536, 1 << 20, -(1 << 20)};
  for (const int64_t n : ints) {
#define TAPA_CHECK_FROM_INT(W, I, S, Q, O)                       \
  {                                                              \
    using P = fx<W, I, S, q_mode::Q, o_mode::O, 0>;              \
    const P::mine mine(n);                                       \
    const P::theirs theirs(n);                                   \
    EXPECT_EQ(TapaBits(mine.V), VendorBits(theirs.V))            \
        << "from int " << n << " into " #W "," #I " " #Q " " #O; \
  }
    TAPA_CHECK_FROM_INT(32, 16, true, trn, wrap)
    TAPA_CHECK_FROM_INT(32, 16, true, rnd, sat)
    TAPA_CHECK_FROM_INT(12, 6, false, rnd, sat)
    TAPA_CHECK_FROM_INT(16, 24, true, trn, wrap)
#undef TAPA_CHECK_FROM_INT
  }
}

#endif  // TAPA_VENDOR_HEADERS_AVAILABLE

}  // namespace
}  // namespace tapa
