#include "tapa/host/vec.h"

#include "tapa/base/int.h"

#include <climits>
#include <cmath>

#include <array>
#include <sstream>

#include <gtest/gtest.h>

namespace tapa {
namespace {

using Vec4 = vec_t<int, 4>;

template <typename T = int, typename... Values>
auto MakeVec(Values... values) {
  // Build from storage order independently of the subscript under test.
  return vec_t<T, sizeof...(Values)>(std::array{T(values)...});
}

template <typename T, int N, typename... Values>
::testing::AssertionResult Equals(const vec_t<T, N>& actual, Values... values) {
  static_assert(sizeof...(Values) == N);
  const T expected[] = {values...};
  auto result = ::testing::AssertionSuccess();
  for (int i = 0; i < N; ++i) {
    if (actual[i] == expected[i]) continue;
    if (result) result = ::testing::AssertionFailure() << "got " << actual;
    result << ", expected [" << i << "] " << expected[i];
  }
  return result;
}

template <typename V, typename... Values>
::testing::AssertionResult Updated(V& target, V& result, Values... values) {
  if (&target == &result) return Equals(target, values...);
  return ::testing::AssertionFailure()
         << "returned a different vector " << result << ", target " << target;
}

TEST(VecTest, LengthAndWidthDescribeTheLayout) {
  EXPECT_EQ(Vec4::length, 4);
  EXPECT_EQ(Vec4::width, widthof<int>() * 4);
  // `width` is the total bit width, so nesting multiplies rather than nests.
  EXPECT_EQ((vec_t<Vec4, 2>::width), widthof<int>() * 8);
}

TEST(VecTest, ElementsAreReadAndWrittenByPosition) {
  Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals(v, 1, 2, 3, 4));
  EXPECT_EQ(v.get(2), 3);

  v[2] = 30;
  EXPECT_EQ(v.get(2), 30);
  v.set(2, 300);
  EXPECT_EQ(v[2], 300);
}

TEST(VecTest, GetIsAvailableOnAConstVector) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_EQ(v.get(0), 1);
  EXPECT_EQ(v[3], 4);
}

TEST(VecTest, AScalarBroadcastsToEveryElement) {
  Vec4 assigned;
  EXPECT_TRUE(Updated(assigned, assigned = 7, 7, 7, 7, 7));

  Vec4 via_set;
  via_set.set(7);
  EXPECT_TRUE(Equals(via_set, 7, 7, 7, 7));

  EXPECT_TRUE(Equals(make_vec<4>(7), 7, 7, 7, 7));
}

TEST(VecTest, ConversionCastsEveryElement) {
  auto src = MakeVec<double>(1.9, -2.9, 3.0, 4.5);

  // static_cast<int> truncates toward zero, element by element.
  EXPECT_TRUE(Equals(static_cast<Vec4>(src), 1, -2, 3, 4));
}

TEST(VecTest, CompoundAssignmentAgainstAnotherVector) {
  Vec4 v = MakeVec(10, 20, 30, 40);
  EXPECT_TRUE(Updated(v, v += MakeVec(1, 2, 3, 4), 11, 22, 33, 44));
  EXPECT_TRUE(Updated(v, v -= MakeVec(1, 2, 3, 4), 10, 20, 30, 40));
  EXPECT_TRUE(Updated(v, v *= MakeVec(2, 2, 2, 2), 20, 40, 60, 80));
  EXPECT_TRUE(Updated(v, v /= MakeVec(2, 4, 5, 8), 10, 10, 12, 10));
  EXPECT_TRUE(Updated(v, v %= MakeVec(3, 4, 5, 6), 1, 2, 2, 4));
}

TEST(VecTest, CompoundAssignmentAgainstAScalar) {
  Vec4 v = MakeVec(0b1100, 0b1010, 0b0110, 0b0011);
  EXPECT_TRUE(Updated(v, v &= 0b1001, 0b1000, 0b1000, 0b0000, 0b0001));
  EXPECT_TRUE(Updated(v, v |= 0b0110, 0b1110, 0b1110, 0b0110, 0b0111));
  EXPECT_TRUE(Updated(v, v ^= 0b1111, 0b0001, 0b0001, 0b1001, 0b1000));
  EXPECT_TRUE(Updated(v, v <<= 2, 0b100, 0b100, 0b100100, 0b100000));
  EXPECT_TRUE(Updated(v, v >>= 2, 0b1, 0b1, 0b1001, 0b1000));
}

TEST(VecTest, ScalarCompoundAssignmentCapturesAnAliasedElement) {
  for (int pos = 0; pos < Vec4::length; ++pos) {
    SCOPED_TRACE(pos);
    Vec4 v = MakeVec(1, 2, 3, 4);
    const int scalar = v[pos];
    EXPECT_TRUE(Updated(v, v += v[pos], 1 + scalar, 2 + scalar, 3 + scalar,
                        4 + scalar));
  }
}

TEST(VecTest, SameLengthVectorOperandCanBeAnInnerRow) {
  auto rows = MakeVec<vec_t<int, 2>>(MakeVec(1, 2), MakeVec(3, 4));

  // Each row takes one lane from the operand. Updating the first row
  // changes its second lane from 2 to 3 before the second row needs it.
  EXPECT_EQ(&(rows += rows[0]), &rows);
  EXPECT_TRUE(Equals(rows[0], 2, 3));
  EXPECT_TRUE(Equals(rows[1], 5, 6));
}

// A scalar operand that proxies the vector's own storage must be evaluated
// once, before the loop writes any element: the loop's own writes (including
// carries out of a partial slice, or a flipped bit) must not feed back into
// later elements. Each expectation below is hand-computed against a snapshot
// taken when the compound assignment is entered.
TEST(VecTest, ScalarCompoundAssignmentCapturesAnAliasedRangeProxy) {
  auto v = MakeVec<u<8>>(1, 2, 3, 4);

  // The (7, 0) slice is all of element 0; iteration 0 doubles it, so a
  // proxy that re-reads would keep adding the doubled value.
  EXPECT_TRUE(Updated(v, v += v[0](7, 0), 2, 3, 4, 5));
}

TEST(VecTest, ScalarCompoundAssignmentCapturesAnAliasedPartialSlice) {
  auto v = MakeVec<u<8>>(0xff, 7, 7);

  // The (7, 4) slice of 0xff is 0xf; adding it to element 0 carries out of
  // the slice (0xff + 0xf truncates to 0x0e, whose slice is 0x0), so a
  // re-reading proxy would add 0 to the remaining elements.
  EXPECT_TRUE(Updated(v, v += v[0](7, 4), 0x0e, 7 + 0xf, 7 + 0xf));
}

TEST(VecTest, ScalarCompoundAssignmentCapturesAnAliasedWideRangeProxy) {
  u<100> seed(0);
  seed.set_bit(70, true);  // above 64 bits, so the slice is not a uint64_t
  seed.set_bit(2, true);
  auto v = MakeVec<u<100>>(seed, 1, 1);

  // The (99, 0) slice is the whole of element 0: 2^70 + 4.
  EXPECT_EQ(&(v += v[0](99, 0)), &v);
  u<100> elem0(0);
  elem0.set_bit(71, true);
  elem0.set_bit(3, true);  // 2 * (2^70 + 4) = 2^71 + 8
  EXPECT_EQ(v[0], elem0);
  EXPECT_EQ(v[1], u<100>(1) + seed);
  EXPECT_EQ(v[2], u<100>(1) + seed);
}

TEST(VecTest, ScalarCompoundAssignmentCapturesARangeProxyOfALaterElement) {
  auto v = MakeVec<u<8>>(1, 2, 3, 4);

  // Element 2 is overwritten by iteration 2 itself; iterations 3 and up
  // still need its original value.
  EXPECT_TRUE(Updated(v, v *= v[2](7, 0), 3, 6, 9, 12));
}

TEST(VecTest, ScalarCompoundAssignmentCapturesAnAliasedBitProxy) {
  auto v = MakeVec<u<8>>(0b1111, 1, 1, 1);

  // Bit 3 of 0b1111 is 1, but of 0b10000 (element 0 after the first add)
  // is 0.
  EXPECT_TRUE(Updated(v, v += v[0][3], 0b10000, 2, 2, 2));
}

// The scalar keeps its own width: truncating it to the element type first
// would divide by u<8>(300) = 44 and yield 5, not 0.
TEST(VecTest, ScalarCompoundAssignmentKeepsTheScalarsOwnWidth) {
  auto v = MakeVec<u<8>>(250, 100);
  EXPECT_TRUE(Updated(v, v /= 300, 0, 0));
}

TEST(VecTest, UnaryOperatorsApplyElementwise) {
  EXPECT_TRUE(Equals(-MakeVec(1, -2, 3, -4), -1, 2, -3, 4));
  EXPECT_TRUE(Equals(+MakeVec(1, -2, 3, -4), 1, -2, 3, -4));
  EXPECT_TRUE(Equals(~MakeVec(0, 1, -1, 5), ~0, ~1, ~(-1), ~5));
}

// `-v` used to negate `v` itself and hand back a copy of the result, so the
// operand of every unary operator was silently destroyed.
TEST(VecTest, UnaryOperatorsLeaveTheirOperandAlone) {
  Vec4 v = MakeVec(1, -2, 3, -4);
  EXPECT_TRUE(Equals(-v, -1, 2, -3, 4));
  EXPECT_TRUE(Equals(v, 1, -2, 3, -4));
  EXPECT_TRUE(Equals(~v, ~1, ~(-2), ~3, ~(-4)));
  EXPECT_TRUE(Equals(v, 1, -2, 3, -4));
}

// Reading a vector never modifies it, so every operator that only reads is
// callable on a `const` one.
TEST(VecTest, ConstVectorsSupportTheReadOnlyOperators) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals(-v, -1, -2, -3, -4));
  EXPECT_TRUE(Equals(v + v, 2, 4, 6, 8));
  EXPECT_TRUE(Equals(v * 3, 3, 6, 9, 12));
}

TEST(VecTest, BinaryOperatorsAgainstAnotherVector) {
  const Vec4 lhs = MakeVec(10, 20, 30, 40);
  const Vec4 rhs = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals(lhs + rhs, 11, 22, 33, 44));
  EXPECT_TRUE(Equals(lhs - rhs, 9, 18, 27, 36));
  EXPECT_TRUE(Equals(lhs * rhs, 10, 40, 90, 160));
  EXPECT_TRUE(Equals(lhs / rhs, 10, 10, 10, 10));
  EXPECT_TRUE(Equals(lhs % rhs, 0, 0, 0, 0));
  // Neither operand is touched.
  EXPECT_TRUE(Equals(lhs, 10, 20, 30, 40));
  EXPECT_TRUE(Equals(rhs, 1, 2, 3, 4));
}

TEST(VecTest, BinaryOperatorsAgainstAScalar) {
  Vec4 v = MakeVec(10, 20, 30, 40);
  EXPECT_TRUE(Equals(v + 5, 15, 25, 35, 45));
  EXPECT_TRUE(Equals(v - 5, 5, 15, 25, 35));
  EXPECT_TRUE(Equals(v * 2, 20, 40, 60, 80));
  EXPECT_TRUE(Equals(v / 10, 1, 2, 3, 4));
  EXPECT_TRUE(Equals(v % 7, 3, 6, 2, 5));
  // The vector is the left operand, so it is left unchanged throughout.
  EXPECT_TRUE(Equals(v, 10, 20, 30, 40));
}

TEST(VecTest, AScalarOnTheLeftKeepsOperandOrder) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals(100 - v, 99, 98, 97, 96));
  EXPECT_TRUE(Equals(24 / v, 24, 12, 8, 6));
  EXPECT_TRUE(Equals(1 << v, 2, 4, 8, 16));
}

TEST(VecTest, ShiftDropsTheFirstElementAndAppends) {
  Vec4 v = MakeVec(1, 2, 3, 4);
  v.shift(5);
  EXPECT_TRUE(Equals(v, 2, 3, 4, 5));
}

TEST(VecTest, ShiftAppendsTheOriginalValueOfAnAliasedElement) {
  for (int pos = 0; pos < Vec4::length; ++pos) {
    SCOPED_TRACE(pos);
    Vec4 v = MakeVec(1, 2, 3, 4);
    const int appended = v[pos];
    v.shift(v[pos]);
    EXPECT_TRUE(Equals(v, 2, 3, 4, appended));
  }
}

TEST(VecTest, HasFindsAnElementAndWorksOnAConstVector) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(v.has(1));
  EXPECT_TRUE(v.has(4));
  EXPECT_FALSE(v.has(5));

  // Every element is scanned, so a match in the last slot is still found.
  EXPECT_TRUE(MakeVec(0, 0, 0, 9).has(9));
}

TEST(VecTest, TruncatedSelectsACompileTimeRange) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals<int>(truncated<1, 3>(v), 2, 3));
  EXPECT_TRUE(Equals<int>(truncated<2>(v), 1, 2));
}

TEST(VecTest, TruncatedSelectsARuntimeOffset) {
  const Vec4 v = MakeVec(1, 2, 3, 4);
  EXPECT_TRUE(Equals<int>(truncated<2>(v, 2), 3, 4));
}

TEST(VecTest, CatJoinsVectorsAndScalars) {
  const vec_t<int, 2> pair = truncated<2>(MakeVec(1, 2, 3, 4));
  EXPECT_TRUE(Equals<int>(cat(pair, 3), 1, 2, 3));
  EXPECT_TRUE(Equals<int>(cat(0, pair), 0, 1, 2));
  EXPECT_TRUE(Equals(cat(pair, pair), 1, 2, 1, 2));
}

TEST(VecTest, CatIsVariadic) {
  const vec_t<int, 2> pair = truncated<2>(MakeVec(3, 4, 0, 0));
  // The recursion folds from the right (`cat(a, cat(b, rest))`), so only the
  // trailing argument may be a vector.
  EXPECT_TRUE(Equals(cat(1, 2, pair), 1, 2, 3, 4));
}

TEST(VecTest, SignedArithmeticKeepsTheLowLaneBits) {
  // A constant-folded example can wrap even when the compiler assumes
  // overflow is impossible for runtime inputs and folds these branches.
  volatile int high = INT_MAX;
  volatile int low = INT_MIN;
  const Vec4 v = MakeVec(high, low, 0, 1);
  EXPECT_FALSE((v + 1)[0] > v[0]);
  u<8> bits = 1;
  EXPECT_FALSE((v + bits[0])[0] > v[0]);
  EXPECT_FALSE((bits[0] + v)[0] > v[0]);
  EXPECT_FALSE((v - 1)[1] < v[1]);
  EXPECT_TRUE((-v)[1] == v[1]);
  EXPECT_EQ((v * v)[0], 1);
  EXPECT_EQ(sum(MakeVec(high, 1, 0, 0)), INT_MIN);
  EXPECT_EQ(product(MakeVec(low, -1, 1, 1)), INT_MIN);

  // Strict C++ libraries may omit compiler extensions from is_integral.
#ifdef __SIZEOF_INT128__
  volatile __int128 wide = (~static_cast<unsigned __int128>(0)) >> 1;
  EXPECT_TRUE((make_vec<2>(wide) + 1)[0] < 0);
#endif
#if defined(__BITINT_MAXWIDTH__) && __BITINT_MAXWIDTH__ >= 65
  volatile _BitInt(65) odd = static_cast<unsigned _BitInt(65)>(-1) >> 1;
  EXPECT_TRUE((make_vec<2>(odd) + 1)[0] < 0);
#endif
}

TEST(VecTest, SumAndProductReduceTheWholeVector) {
  EXPECT_EQ(sum(MakeVec(1, 2, 3, 4)), 10);
  EXPECT_EQ(product(MakeVec(1, 2, 3, 4)), 24);

  // The reduction recurses by halves, so a single element is the base case.
  auto one = MakeVec(42);
  EXPECT_EQ(sum(one), 42);
  EXPECT_EQ(product(one), 42);
}

TEST(VecTest, MaxAndMinCompareElementwise) {
  const Vec4 lhs = MakeVec(1, 5, 3, 7);
  const Vec4 rhs = MakeVec(4, 2, 6, 0);
  EXPECT_TRUE(Equals(max(lhs, rhs), 4, 5, 6, 7));
  EXPECT_TRUE(Equals(min(lhs, rhs), 1, 2, 3, 0));

  // A scalar operand is broadcast, on either side.
  EXPECT_TRUE(Equals(max(3, lhs), 3, 5, 3, 7));
  EXPECT_TRUE(Equals(min(lhs, 3), 1, 3, 3, 3));
}

TEST(VecTest, MathFunctionsApplyElementwise) {
  auto v = MakeVec<double>(0.0, 1.0);

  EXPECT_DOUBLE_EQ(exp(v)[0], 1.0);
  EXPECT_DOUBLE_EQ(exp(v)[1], std::exp(1.0));
  EXPECT_DOUBLE_EQ(exp2(v)[1], 2.0);
  EXPECT_DOUBLE_EQ(expm1(v)[0], 0.0);
  EXPECT_DOUBLE_EQ(log(v)[1], 0.0);
  EXPECT_DOUBLE_EQ(log10(v)[1], 0.0);
  EXPECT_DOUBLE_EQ(log1p(v)[0], 0.0);
  EXPECT_DOUBLE_EQ(log2(v)[1], 0.0);
}

// The lane orders of aie::interleave_zip / interleave_unzip, which the AI
// Engine variant calls.
TEST(VecTest, InterleaveZipsRunsOfLanesAndUnzipInvertsIt) {
  const Vec4 a = MakeVec(0, 1, 2, 3);
  const Vec4 b = MakeVec(10, 11, 12, 13);
  const auto ones = interleave_zip<1>(a, b);
  EXPECT_TRUE(Equals(ones.first, 0, 10, 1, 11));
  EXPECT_TRUE(Equals(ones.second, 2, 12, 3, 13));
  const auto twos = interleave_zip<2>(a, b);
  EXPECT_TRUE(Equals(twos.first, 0, 1, 10, 11));
  EXPECT_TRUE(Equals(twos.second, 2, 3, 12, 13));

  const auto back = interleave_unzip<1>(ones.first, ones.second);
  EXPECT_TRUE(Equals(back.first, 0, 1, 2, 3));
  EXPECT_TRUE(Equals(back.second, 10, 11, 12, 13));
  const auto halves = interleave_unzip<2>(a, b);
  EXPECT_TRUE(Equals(halves.first, 0, 1, 10, 11));
  EXPECT_TRUE(Equals(halves.second, 2, 3, 12, 13));
}

TEST(VecTest, StreamingPrintsIndexedElements) {
  std::ostringstream os;
  os << MakeVec(1, 2, 3, 4);
  EXPECT_EQ(os.str(), "{[0]: 1, [1]: 2, [2]: 3, [3]: 4}");
}

}  // namespace
}  // namespace tapa
