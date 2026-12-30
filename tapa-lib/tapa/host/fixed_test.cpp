// Semantics contract for tapa::fixed/ufixed: the portable stand-ins for the
// vendor fixed-point types. Every expectation is hand-computed from the
// scaling rule (value == V * 2^-(W - I)) and the documented quantization and
// overflow modes, so it says what the type is supposed to do rather than
// what it happens to do. tapa/vendor_parity_test.cpp is the other half:
// it asks ap_fixed the same questions when the vendor headers are installed.

#include "tapa/host/fixed.h"

#include <array>
#include <limits>
#include <sstream>
#include <type_traits>

#include "gtest/gtest.h"

namespace tapa {
namespace {

TEST(FixedTest, RawBitsAreTheScaledValue) {
  ufixed<8, 4> a = 1.5;
  EXPECT_EQ(a.V, u<8>(24));  // 1.5 * 2^4
  EXPECT_DOUBLE_EQ(a.to_double(), 1.5);

  fixed<8, 4> b = -1.5;
  EXPECT_EQ(b.V, i<8>(-24));
  EXPECT_DOUBLE_EQ(b.to_double(), -1.5);

  // A whole type has no fractional bits, a pure fraction no integer ones.
  fixed<8, 8> whole = -3;
  EXPECT_EQ(whole.V, i<8>(-3));
  ufixed<8, 0> frac = 0.5;
  EXPECT_EQ(frac.V, u<8>(128));
  EXPECT_DOUBLE_EQ(frac.to_double(), 0.5);
}

TEST(FixedTest, ShapeConstants) {
  EXPECT_EQ((ufixed<32, 8>::width), 32);
  EXPECT_EQ((ufixed<32, 8>::iwidth), 8);
  EXPECT_EQ((ufixed<32, 8>::fwidth), 24);
  EXPECT_FALSE((ufixed<32, 8>::is_signed));
  EXPECT_TRUE((fixed<32, 8>::is_signed));
  // The binary point may sit outside the word entirely.
  EXPECT_EQ((fixed<8, 12>::fwidth), -4);
  EXPECT_EQ((fixed<8, -4>::fwidth), 12);
}

// One ulp is 1/16. Sample +0.5 and -0.5 ulp, a tie above the odd
// integer 1, and 0.8 ulp to distinguish rounding from truncation.
template <q_mode Mode>
auto QuantizedSamples() {
  using T = fixed<8, 4, Mode>;
  return std::array{T(0.03125).V, T(-0.03125).V, T(0.09375).V, T(0.05).V};
}

TEST(FixedTest, QuantizationModes) {
  using Raw = std::array<i<8>, 4>;
  EXPECT_EQ(QuantizedSamples<q_mode::trn>(), (Raw{0, -1, 1, 0}));
  EXPECT_EQ(QuantizedSamples<q_mode::trn_zero>(), (Raw{0, 0, 1, 0}));
  EXPECT_EQ(QuantizedSamples<q_mode::rnd>(), (Raw{1, 0, 2, 1}));
  EXPECT_EQ(QuantizedSamples<q_mode::rnd_zero>(), (Raw{0, 0, 1, 1}));
  EXPECT_EQ(QuantizedSamples<q_mode::rnd_min_inf>(), (Raw{0, -1, 1, 1}));
  EXPECT_EQ(QuantizedSamples<q_mode::rnd_inf>(), (Raw{1, -1, 2, 1}));
  EXPECT_EQ(QuantizedSamples<q_mode::rnd_conv>(), (Raw{0, 0, 2, 1}));
}

TEST(FixedTest, OverflowModes) {
  // A 4-bit whole type holds -8..7 signed, 0..15 unsigned.
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat>(100).V), i<4>(7));
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat>(-100).V), i<4>(-8));
  // Symmetric saturation gives up the extra negative value.
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat_sym>(-100).V), i<4>(-7));
  // At width one Vitis keeps the sign bit for both -1 and underflow.
  using OneBit = fixed<1, 1, q_mode::trn, o_mode::sat_sym>;
  EXPECT_EQ(OneBit(-1).V, i<1>(-1));
  EXPECT_EQ(OneBit(-8).V, i<1>(-1));
  EXPECT_EQ(OneBit(1).V, i<1>(0));
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat_zero>(100).V), i<4>(0));
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat_zero>(-100).V), i<4>(0));
  // Wrapping keeps the low bits: 100 mod 16 == 4.
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::wrap>(100).V), i<4>(4));
  EXPECT_EQ((ufixed<4, 4, q_mode::trn, o_mode::sat>(100).V), u<4>(15));
  EXPECT_EQ((ufixed<4, 4, q_mode::trn, o_mode::sat>(-1).V), u<4>(0));
  EXPECT_EQ((ufixed<4, 4, q_mode::trn, o_mode::wrap>(100).V), u<4>(4));
  // In range, the mode does not matter.
  EXPECT_EQ((fixed<4, 4, q_mode::trn, o_mode::sat>(5).V), i<4>(5));
}

// Avoid the undefined cast of a non-finite mantissa to an integer.
TEST(FixedTest, NonFiniteValuesFollowTheOverflowMode) {
  using Saturated = fixed<5, 3, q_mode::trn, o_mode::sat>;
  for (const double x : {std::numeric_limits<double>::infinity(),
                         std::numeric_limits<double>::quiet_NaN()}) {
    EXPECT_EQ(Saturated(x).V, i<5>(15));
    EXPECT_EQ(Saturated(-x).V, i<5>(-16));
    EXPECT_EQ((fixed<5, 3>(x).V), i<5>(0));
  }
}

TEST(FixedTest, ArithmeticWidensSoResultsAreExact) {
  ufixed<8, 4> a = 1.5;
  ufixed<8, 4> b = 2.25;

  // The product is exact: W1 + W2 bits, I1 + I2 above the point.
  const auto product = a * b;
  EXPECT_EQ(decltype(product)::width, 16);
  EXPECT_EQ(decltype(product)::iwidth, 8);
  EXPECT_DOUBLE_EQ(product.to_double(), 3.375);

  // A sum takes one more integer bit than the wider operand.
  const auto sum = a + b;
  EXPECT_EQ(decltype(sum)::width, 9);
  EXPECT_EQ(decltype(sum)::iwidth, 5);
  EXPECT_DOUBLE_EQ(sum.to_double(), 3.75);

  // Subtraction is always signed, even between unsigned operands.
  const auto difference = a - b;
  EXPECT_TRUE(decltype(difference)::is_signed);
  EXPECT_DOUBLE_EQ(difference.to_double(), -0.75);

  EXPECT_DOUBLE_EQ((-a).to_double(), -1.5);
}

TEST(FixedTest, MixedWidthsAlignTheBinaryPoint) {
  ufixed<8, 4> coarse = 1.5;    // ulp 1/16
  ufixed<12, 4> fine = 1.0625;  // ulp 1/256
  const auto sum = coarse + fine;
  EXPECT_EQ(decltype(sum)::fwidth, 8);  // the finer of the two
  EXPECT_DOUBLE_EQ(sum.to_double(), 2.5625);
}

// The vendor types `integer / x` as `x / integer` would be, and hardware
// computes the same, so the exact quotient truncates into that type.
TEST(FixedTest, IntegerDividendTakesTheVendorsSwappedType) {
  const auto q = 1 / fixed<12, 6>(0.25);
  static_assert(decltype(q)::width == 13 && decltype(q)::iwidth == 7,
                "fixed<12, 6>'s div by an int");
  EXPECT_EQ(q.to_double(), 4.0);
  // 1000 needs 11 integer bits; 7 keep 1000 mod 128 = 104, then signed.
  EXPECT_EQ((1000 / fixed<12, 6>(1.0)).to_double(), -24.0);
}

TEST(FixedTest, TheScaledDividendSelectsTheHardwareDivider) {
  // One fractional bit on the divisor widens the unsigned dividend by
  // one bit. At 32 bits the negative divisor becomes unsigned too.
  const fixed<31, 30> divisor = -2;
  EXPECT_EQ((ufixed<30, 30>(6) / divisor).to_double(), -3);
  EXPECT_EQ((ufixed<31, 31>(6) / divisor).to_double(), 0);
  // Division takes place before widening the result to 33 bits.
  const fixed<32, 32> min = -(1LL << 31);
  EXPECT_EQ((min / fixed<32, 32>(-1)).to_int64(), -(1LL << 31));
}

TEST(FixedTest, DivisionTruncatesTowardZero) {
  fixed<16, 8> a = 7.5;
  fixed<16, 8> b = 2.0;
  EXPECT_DOUBLE_EQ((a / b).to_double(), 3.75);

  fixed<8, 8> odd = -7;
  fixed<8, 8> two = 2;
  // -7 / 2 is -3.5, and the result type here has no fractional bits.
  EXPECT_DOUBLE_EQ((odd / two).to_double(), -3.0);
}

TEST(FixedTest, ComparisonCrossesTypes) {
  ufixed<8, 4> a = 1.5;
  ufixed<12, 6> b = 1.5;
  EXPECT_TRUE(a == b);
  EXPECT_FALSE(a < b);
  EXPECT_TRUE(a <= b);

  fixed<8, 4> c = -1.5;
  fixed<8, 4> d = 1.5;
  EXPECT_TRUE(c < d);
  EXPECT_TRUE(d > c);
  EXPECT_TRUE(c != d);
}

TEST(FixedTest, BitAndSliceAccessReachTheRawPattern) {
  ufixed<32, 8> a = 1.5;
  EXPECT_EQ(a.V, u<32>(3u << 23));  // 1.5 * 2^24
  EXPECT_EQ(a(31, 24), u<32>(1));   // the integer part
  EXPECT_TRUE(a.get_bit(23));
  EXPECT_FALSE(a.get_bit(0));

  a.V = 0;
  a(31, 24) = 3;
  EXPECT_DOUBLE_EQ(a.to_double(), 3.0);
}

TEST(FixedTest, RoundsOnceAtTheDestinationPrecision) {
  // A halfway value rounds to even. One more raw bit tips it upward.
  ufixed<64, 1> x = 1;
  x[39] = true;  // 1 + 2^-24
  EXPECT_EQ(x.to_float(), 1.0f);
  x[0] = true;
  EXPECT_EQ(x.to_float(), 0x1.000002p0f);

  fixed<120, 2> y = 1;
  y[65] = true;  // 1 + 2^-53
  EXPECT_EQ(y.to_double(), 1.0);
  y[0] = true;
  EXPECT_EQ((-y).to_double(), -0x1.0000000000001p0);

  ufixed<1024, 0> fraction;
  fraction.V = -1;  // 1 - 2^-1024
  EXPECT_EQ(fraction.to_double(), 1.0);

  // A wide integer takes the entire truncated value, including its sign.
  EXPECT_EQ(i<129>(fixed<16, 8>(-2.75)), -2);
  ufixed<130, 100> large;
  large[125] = true;
  EXPECT_EQ(u<129>(large), u<129>(1) << 95);

  // A subnormal rounds in units of 2^-149. Rounding the raw integer
  // first would put this value exactly on a midpoint.
  fixed<27, -125> tiny;
  tiny.V = -((1 << 25) + 5);
  EXPECT_EQ(tiny.to_float(), -0x1.000004p-127f);
}

TEST(FixedTest, RoundTripsThroughNative) {
  EXPECT_DOUBLE_EQ((fixed<32, 16>(-2.5)).to_double(), -2.5);
  EXPECT_DOUBLE_EQ((fixed<32, 16>(0.0)).to_double(), 0.0);
  EXPECT_DOUBLE_EQ((ufixed<32, 16>(1024.25)).to_double(), 1024.25);
  EXPECT_EQ((fixed<16, 16>(-1234)).to_int64(), -1234);
  // The fractional part is discarded toward ZERO, whatever the type's own
  // quantization mode says: that mode governs conversions between
  // fixed-point types, not the cast to an integer.
  EXPECT_EQ((fixed<16, 8>(-2.5)).to_int64(), -2);
  EXPECT_EQ((fixed<16, 8>(2.5)).to_int64(), 2);
  EXPECT_EQ((fixed<16, 8, q_mode::rnd>(-2.75)).to_int64(), -2);
  // ... except for a negative value of a signed type with no integer bits,
  // where the vendor's (and hardware's) integer part overflows to -1.
  EXPECT_EQ((fixed<8, 0>(-0.5)).to_int64(), -1);
  EXPECT_EQ((fixed<8, -2>(-0.0625)).to_int(), -1);
  EXPECT_EQ((fixed<8, 0>(0.25)).to_int64(), 0);
  EXPECT_EQ((ufixed<8, 0>(0.5)).to_int64(), 0);
  // `to_int` is an `int`, so an integer part past 32 bits keeps its low 32.
  static_assert(std::is_same<decltype(fixed<48, 40>().to_int()), int>::value,
                "to_int returns an int");
  EXPECT_EQ((fixed<48, 40>(4294967298.5)).to_int(), 2);
}

TEST(FixedTest, StreamsAsItsValue) {
  std::ostringstream os;
  os << ufixed<8, 4>(1.5);
  EXPECT_EQ(os.str(), "1.5");
  // Negative widths add no padding. Give an accidental unsigned
  // conversion a small low word so it fails without a huge write.
  os.str("");
  os.width(std::numeric_limits<std::streamsize>::min() + 6);
  os << ufixed<8, 4>(1.5);
  EXPECT_EQ(os.str(), "1.5");
}

// The vendor's text, recorded from Vitis 2025.2's ap_fixed: `to_string`
// prints every fraction bit outside decimal, and the ostream rounds the
// exact decimal to the stream's precision, going scientific as the vendor
// does.
TEST(FixedTest, TextIsTheVendors) {
  EXPECT_EQ((fixed<8, 4>(-1.5)).to_string(), "-0b01.1000");
  EXPECT_EQ((fixed<8, 4>(1.5)).to_string(16), "0x1.8p0");
  EXPECT_EQ((fixed<16, -2>(0.0001)).to_string(10), "0.00009918212890625");
  const auto printed = [](const auto& value, int precision) {
    std::ostringstream os;
    os.precision(precision);
    os << value;
    return os.str();
  };
  EXPECT_EQ(printed(fixed<32, 20>(1234.5678), 3), "1.23e+03");
  EXPECT_EQ(printed(fixed<32, 20>(1234.5678), 6), "1234.57");
  EXPECT_EQ(printed(fixed<16, -2>(0.0001), 6), "9.91821e-05");
  // No significant digit remains to locate a scientific exponent.
  EXPECT_EQ(printed(fixed<8, 4>(1.5), 0), "0");
  EXPECT_EQ(printed(fixed<8, 4>(-1.5), 0), "-0");
}

// Assignment applies the destination format and returns the destination.
TEST(FixedTest, AssignsFromNativeValues) {
  enum Mask : unsigned long long { kBits = (1ULL << 54) + 3 };
  fixed<64, 64> mask = kBits;
  EXPECT_EQ(mask.V.to_uint64(), (1ULL << 54) + 3);

  ufixed<16, 8> a = 1.5;
  a = 0;
  EXPECT_TRUE(a.is_zero());
  a = 2;
  EXPECT_DOUBLE_EQ(a.to_double(), 2.0);
  a = 0.25;
  EXPECT_DOUBLE_EQ(a.to_double(), 0.25);
  a = 3.5f;
  EXPECT_DOUBLE_EQ(a.to_double(), 3.5);

  ufixed<16, 8> b;
  b = a;  // still the ordinary copy
  EXPECT_DOUBLE_EQ(b.to_double(), 3.5);
  fixed<24, 12> c;
  c = a;  // and a conversion between shapes
  EXPECT_DOUBLE_EQ(c.to_double(), 3.5);

  fixed<68, 67> d;
  fixed<68, 67>& result = (d = u<65>(1) << 64);
  EXPECT_EQ(&result, &d);
  EXPECT_TRUE(d[65]);  // bit 0 is fractional
  d = d(65, 0);
  EXPECT_TRUE(d[66]);  // the raw slice contributes 2^65
  d = d[66];
  EXPECT_DOUBLE_EQ(d.to_double(), 1.0);
}

// Mixing a plain number in: the vendor widens as if the integer were a
// fixed-point value of its C type's width, so `a * 2` costs 32 bits of
// result. Arithmetic with a `double` is deliberately absent, here and in
// the vendor.
TEST(FixedTest, MixesWithPlainNumbers) {
  ufixed<32, 8> a = 1.5;
  const auto scaled = a * 2;
  EXPECT_EQ(decltype(scaled)::width, 64);   // 32 + sizeof(int) * 8
  EXPECT_EQ(decltype(scaled)::iwidth, 40);  // 8 + 32
  EXPECT_DOUBLE_EQ(scaled.to_double(), 3.0);
  EXPECT_DOUBLE_EQ((2 * a).to_double(), 3.0);
  // An arbitrary-width integer keeps its own width instead.
  const auto by_u4 = a * u<4>(3);
  EXPECT_EQ(decltype(by_u4)::width, 36);
  EXPECT_DOUBLE_EQ(by_u4.to_double(), 4.5);

  a += 1;
  EXPECT_DOUBLE_EQ(a.to_double(), 2.5);
  a *= 2;
  EXPECT_DOUBLE_EQ(a.to_double(), 5.0);

  EXPECT_TRUE(a > 4);
  EXPECT_TRUE(a == 5.0);
  EXPECT_FALSE(a < 5);

#ifdef __SIZEOF_INT128__
  // Preserve both ends of a native integer even in strict C++ mode.
  const unsigned __int128 wide = (static_cast<unsigned __int128>(1) << 127) + 7;
  fixed<160, 144> exact = wide;
  EXPECT_EQ(exact.V, (i<160>(1) << 143) + (7 << 16));
  const __int128 negative = -(static_cast<__int128>(1) << 100) - 7;
  exact = negative;
  EXPECT_EQ(exact.V, -(i<160>(1) << 116) - (7 << 16));
  EXPECT_TRUE(exact == negative);
  EXPECT_EQ((negative / exact).to_int(), 1);
#endif
}

// `++` and `--` add and subtract 1 through the type's own modes.
TEST(FixedTest, IncrementAndDecrementApplyTheTypesModes) {
  fixed<8, 4> x = 1.5;
  EXPECT_EQ((x++).to_double(), 1.5);
  EXPECT_EQ(x.to_double(), 2.5);
  EXPECT_EQ((--x).to_double(), 1.5);
  EXPECT_EQ((x--).to_double(), 1.5);
  EXPECT_EQ(x.to_double(), 0.5);
  // 2.5 does not fit two integer bits: saturate, or wrap modulo 4.
  fixed<4, 2, q_mode::trn, o_mode::sat> saturating = 1.5;
  EXPECT_EQ((++saturating).to_double(), 1.75);
  fixed<4, 2> wrapping = 1.5;
  EXPECT_EQ((++wrapping).to_double(), -1.5);
  ufixed<4, 2> zero = 0;
  EXPECT_EQ((--zero).to_double(), 3.0);
}

TEST(FixedTest, DefaultIsZero) {
  const ufixed<16, 8> a;
  EXPECT_TRUE(a.is_zero());
  EXPECT_DOUBLE_EQ(a.to_double(), 0.0);
}

// Object size follows the raw integer, which is the vendor's rule too.
static_assert(sizeof(ufixed<32, 8>) == 4);
static_assert(sizeof(fixed<18, 4>) == 4);
static_assert(sizeof(fixed<96, 32>) == 16);
static_assert(alignof(fixed<96, 32>) == 16);

}  // namespace
}  // namespace tapa
