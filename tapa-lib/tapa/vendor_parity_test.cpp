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

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <initializer_list>
#include <memory>
#include <sstream>
#include <string>
#include <type_traits>
#include <utility>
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

  vec_t<ap_fixed<96, 96>, 2> wide;
  wide.set(0);
  wide[0][70] = true;
  vec_t<ap_uint<80>, 2> mixed;
  mixed.set(0);
  mixed += wide[0](95, 0);
  EXPECT_TRUE(static_cast<bool>(mixed[1][70]));

  wide += wide[0](95, 0);
  EXPECT_TRUE(static_cast<bool>(wide[0][71]));
  EXPECT_TRUE(static_cast<bool>(wide[1][70]));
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

template <typename Mine, typename Theirs>
void SetPair(Mine& mine, Theirs& theirs, const std::vector<bool>& bits) {
  for (size_t b = 0; b < bits.size(); ++b) {
    mine.set_bit(static_cast<int>(b), bits[b]);
    theirs[static_cast<int>(b)] = bits[b];
  }
}

template <int W, bool S>
using Integer = std::conditional_t<S, i<W>, u<W> >;
template <int W, bool S>
using VendorInteger = std::conditional_t<S, ap_int<W>, ap_uint<W> >;

template <int W, bool S = false>
auto IntegerPair(const std::vector<bool>& bits) {
  std::pair<Integer<W, S>, VendorInteger<W, S> > pair;
  SetPair(pair.first, pair.second, bits);
  return pair;
}

// ---------------------------------------------------------------- layout

// Visit widths and modes in declaration order. Each test consumes a
// single reproducible sequence of random bits.
template <auto... Values, typename Check>
void ForValues(Check check) {
  (check(std::integral_constant<decltype(Values), Values>{}), ...);
}

template <typename T>
constexpr auto kLayout = std::pair{sizeof(T), alignof(T)};

TEST(VendorParity, IntegerObjectLayout) {
  // Both sides of every rounding boundary, plus the limb counts that are not
  // powers of two -- 3 limbs (192) and 5 (320) are where the two rules first
  // disagreed.
  ForValues<1, 7, 8, 9, 16, 17, 24, 32, 33, 48, 64, 65, 96, 128, 129, 192, 256,
            288, 320, 448, 512, 576, 1024>([](auto w) {
    SCOPED_TRACE(w);
    EXPECT_EQ(kLayout<u<w> >, kLayout<ap_uint<w> >);
    EXPECT_EQ(kLayout<i<w> >, kLayout<ap_int<w> >);
  });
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
  CheckStreamFrame<fixed<17, 5, q_mode::rnd, o_mode::sat, 2>,
                   ap_fixed<17, 5, AP_RND, AP_SAT, 2> >();
  CheckStreamFrame<ufixed<80, 32>, ap_ufixed<80, 32> >();
}

// A vendor lane can mask the old contents of its storage before the
// stream has supplied a value. Exercise a second word and a partial byte.
TEST(VendorParity, HostStreamMarkersAndMissesUseFreshVectorLanes) {
  using Lane = ap_uint<65>;
  using Word = vec_t<Lane, 2>;
  stream<Word> words;
  for (bool blocking : {false, true}) {
    words.write(Word(std::array<Lane, 2>{-1, 3}));
    words.read();
    if (blocking) {
      words.close();
    } else {
      ASSERT_TRUE(words.try_close());
    }
    bool ok, eot;
    const auto marker = words.peek(ok, eot);
    ASSERT_TRUE(ok && eot);
    words.open();
    const auto miss = words.read(ok);
    ASSERT_FALSE(ok);
    for (int i = 0; i < 2; ++i) {
      EXPECT_EQ(marker[i], 0);
      EXPECT_EQ(miss[i], 0);
    }
  }
}

void CheckSignedRegister(ap_int<33> scalar) {
  EXPECT_EQ((scalar / 2).to_int64(), -2147483647);
}

// A vendor integer can compare equal and print correctly while dividing
// as a positive word. Peek returns the decoded value without assigning it
// to another integer first, which would repair the sign extension.
TEST(VendorParity, SignedDivisionAfterTaskAndStreamBinding) {
  // A five-byte scalar crosses signedness and occupies a 64-bit word.
  tapa::invoke(CheckSignedRegister, "", u<33>(0x100000002ULL));

  using Word = ap_int<24>;
  using Lanes = vec_t<vec_t<ap_int<17>, 2>, 2>;
  stream<Word> words;
  stream<Lanes> vectors;
  words.write(-5);
  vectors.write(make_vec<2>(make_vec<2>(ap_int<17>(-5))));
  task().invoke(
      [](Word scalar, istream<Word>& in, istream<Lanes>& packed) {
        bool ok, eot;
        EXPECT_EQ((scalar / 2).to_int(), -2);
        EXPECT_EQ((in.peek(ok, eot) / 2).to_int(), -2);
        EXPECT_EQ((packed.peek(ok, eot)[1][1] / 2).to_int(), -2);
        in.read();
        packed.read();
      },
      i<24>(-5), words, vectors);

  // The sign must already be correct when a const row is constructed.
  using Row = vec_t<ap_int<17>, 2>;
  using Rows = vec_t<const Row, 2>;
  const auto row = make_vec<2>(ap_int<17>(-5));
  const internal::elem_t<Rows> token{Rows(std::array<const Row, 2>{row, row}),
                                     false};
  const auto bytes = internal::frt::ToBinaryString(token);
  ASSERT_EQ(bytes.size(), 10);
  const auto restored =
      internal::frt::FromBinaryString<internal::elem_t<Rows> >(bytes);
  EXPECT_EQ((restored.val[1][1] / 2).to_int(), -2);
}

// The host needs sign extension for division, but the AI Engine writes
// zero padding at each lane's storage stride. Headers share the same FIFO.
TEST(VendorParity, SignedMemoryWrites) {
  using Lanes = vec_t<ap_int<17>, 4>;
  using Beat = internal::memory_beat<Lanes>;
  auto mem = async_mmap<Lanes>::unscheduled({nullptr, 0});
  mem.write_addr.write(0x0123456789abcdefLL);
  Lanes data;
  for (int i = 0; i < Lanes::length; ++i) data[i] = i - 2;
  mem.write_data.write(data);

  std::vector<internal::recorded_invoke> tasks;
  const auto done = std::make_shared<std::atomic<bool> >(true);
  const internal::memory_crossing crossing{
      {0, {}, {}, "writes", {}}, false, done, tasks};
  ASSERT_TRUE(crossing.bind(mem));
  ASSERT_EQ(tasks.size(), 1);
  tasks[0].functor();
  ASSERT_EQ(tasks[0].uses.size(), 1);
  auto* writes =
      dynamic_cast<internal::base_queue<Beat>*>(tasks[0].uses[0].queue.get());
  ASSERT_NE(writes, nullptr);
  for (const Beat& expected :
       {Beat{0x89abcdef, 0x01234567, 1, 0}, Beat{0x1fffe, 0x1ffff, 0, 1},
        Beat{0, 0, UINT32_MAX, UINT32_MAX}}) {
    ASSERT_FALSE(writes->empty());
    EXPECT_EQ(writes->pop().val, expected);
  }
  EXPECT_TRUE(writes->empty());
}

// A struct is where a wrong alignment shows up: the size alone can agree
// while every member after the value sits somewhere else.
template <typename T>
struct Tagged {
  T wide;
  uint8_t tag;
};

TEST(VendorParity, IntegerInsideAStruct) {
  ForValues<32, 64, 96, 192, 288, 512>([](auto w) {
    using T = Tagged<u<w> >;
    using V = Tagged<ap_uint<w> >;
    SCOPED_TRACE(w);
    EXPECT_EQ(kLayout<T>, kLayout<V>);
    EXPECT_EQ(offsetof(T, tag), offsetof(V, tag));
  });
}

template <int W, int WUser, int WId, int WDest>
void CheckAxisLayout() {
  using T = axis<u<W>, WUser, WId, WDest>;
  using V = ap_axiu<W, WUser, WId, WDest>;
  EXPECT_EQ(kLayout<T>, kLayout<V>) << "axis width " << W;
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
  ForValues<8, 12, 32, 64, 512>([](auto w) { CheckAxisLayout<w, 0, 0, 0>(); });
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

// The vendor width has no out-of-class definition. Copy it before
// EXPECT_EQ takes a reference. Keep the expressions unevaluated.
template <typename T>
constexpr int kWidth = T::width;

TEST(VendorParity, MixedArithmeticResultWidths) {
  u<12> a12;
  u<20> b20;
  i<12> s12;
  i<20> t20;
  ap_uint<12> va12;
  ap_uint<20> vb20;
  ap_int<12> vs12;
  ap_int<20> vt20;

  // Mixed signedness is where the width rules stop being symmetric.
  auto check = [](auto& a, auto& b, auto& x, auto& y) {
    SCOPED_TRACE(::testing::Message()
                 << (a.sign_flag ? "i" : "u") << a.width << " "
                 << (b.sign_flag ? "i" : "u") << b.width);
    EXPECT_EQ(kWidth<decltype(a + b)>, kWidth<decltype(x + y)>);
    EXPECT_EQ(kWidth<decltype(a - b)>, kWidth<decltype(x - y)>);
    EXPECT_EQ(kWidth<decltype(a * b)>, kWidth<decltype(x * y)>);
    EXPECT_EQ(kWidth<decltype(a / b)>, kWidth<decltype(x / y)>);
    EXPECT_EQ(kWidth<decltype(a % b)>, kWidth<decltype(x % y)>);
    EXPECT_EQ(kWidth<decltype(a & b)>, kWidth<decltype(x & y)>);
    EXPECT_EQ(kWidth<decltype(a | b)>, kWidth<decltype(x | y)>);
    EXPECT_EQ(kWidth<decltype(a ^ b)>, kWidth<decltype(x ^ y)>);
  };
  check(a12, b20, va12, vb20);
  check(s12, t20, vs12, vt20);
  check(a12, t20, va12, vt20);
  check(s12, b20, vs12, vb20);

  // A builtin dividend, which the vendor types as if it were the divisor.
  EXPECT_EQ(kWidth<decltype(1000 / s12)>, kWidth<decltype(1000 / vs12)>);
  EXPECT_EQ(kWidth<decltype(1000 % a12)>, kWidth<decltype(1000 % va12)>);
  EXPECT_EQ(kWidth<decltype(-1 % b20)>, kWidth<decltype(-1 % vb20)>);
  EXPECT_EQ(kWidth<decltype(7u / t20)>, kWidth<decltype(7u / vt20)>);
  EXPECT_EQ(kWidth<decltype(int64_t{-3} % s12)>,
            kWidth<decltype(int64_t{-3} % vs12)>);
}

// A builtin dividend's quotient and remainder truncate into that type.
TEST(VendorParity, BuiltinDividend) {
  uint64_t state = 0xd1d;
  for (int r = 0; r < 64; ++r) {
    const std::vector<bool> bits = RandomBits(8, state);
    auto [s, vs] = IntegerPair<8, true>(bits);
    auto [u8, vu8] = IntegerPair<8>(bits);
    if (s.is_zero()) continue;
    const int n = static_cast<int>(Next(state));
    const std::string where = "n=" + std::to_string(n) + " x=" + TapaBits(s);
    EXPECT_EQ(TapaBits(n / s), VendorBits(n / vs)) << "int / i8, " << where;
    EXPECT_EQ(TapaBits(n % s), VendorBits(n % vs)) << "int % i8, " << where;
    EXPECT_EQ(TapaBits(n / u8), VendorBits(n / vu8)) << "int / u8, " << where;
    EXPECT_EQ(TapaBits(n % u8), VendorBits(n % vu8)) << "int % u8, " << where;
  }
}

// Mixed integer tests pass the promoted RTL operands as x and y.
template <typename A, typename B, typename X, typename Y>
void CheckRelations(A& a, B& b, X& x, Y& y) {
  EXPECT_EQ(a == b, x == y);
  EXPECT_EQ(a != b, x != y);
  EXPECT_EQ(a < b, x < y);
  EXPECT_EQ(a <= b, x <= y);
  EXPECT_EQ(a > b, x > y);
  EXPECT_EQ(a >= b, x >= y);
}

template <int W, bool S>
void CheckBinaryOps(uint64_t& state, int rounds) {
  using T = Integer<W, S>;
  using V = VendorInteger<W, S>;
  using Sum = Integer<W + 1, S>;
  using VendorSum = VendorInteger<W + 1, S>;
  using Product = Integer<2 * W, S>;
  using VendorProduct = VendorInteger<2 * W, S>;
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = IntegerPair<W, S>(RandomBits(W, state));
    auto [b, vb] = IntegerPair<W, S>(RandomBits(W, state));
    SCOPED_TRACE(::testing::Message()
                 << (S ? "i" : "u") << W << " round " << r
                 << " a=" << TapaBits(a) << " b=" << TapaBits(b));
    ASSERT_EQ(TapaBits(a), VendorBits(va));
    ASSERT_EQ(TapaBits(b), VendorBits(vb));

    EXPECT_EQ(TapaBits(Sum(a + b)), VendorBits(VendorSum(va + vb)));
    EXPECT_EQ(TapaBits(Sum(a - b)), VendorBits(VendorSum(va - vb)));
    EXPECT_EQ(TapaBits(Product(a * b)), VendorBits(VendorProduct(va * vb)));
    EXPECT_EQ(TapaBits(T(a & b)), VendorBits(V(va & vb)));
    EXPECT_EQ(TapaBits(T(a | b)), VendorBits(V(va | vb)));
    EXPECT_EQ(TapaBits(T(a ^ b)), VendorBits(V(va ^ vb)));
    EXPECT_EQ(TapaBits(T(~a)), VendorBits(V(~va)));
    EXPECT_EQ(TapaBits(T(-a)), VendorBits(V(-va)));
    if (!b.is_zero()) {
      // Division truncates toward zero. The remainder keeps the dividend's
      // sign.
      EXPECT_EQ(TapaBits(T(a / b)), VendorBits(V(va / vb)));
      EXPECT_EQ(TapaBits(T(a % b)), VendorBits(V(va % vb)));
    }

    EXPECT_EQ(a.and_reduce(), va.and_reduce());
    EXPECT_EQ(a.or_reduce(), va.or_reduce());
    // HLS reduces exactly W bits. The vendor simulator can include
    // sign-extension bits in the parity of a narrow signed operand.
    EXPECT_EQ(a.xor_reduce(), ap_uint<W>(va).xor_reduce());
    EXPECT_EQ(a.xnor_reduce(), ap_uint<W>(va).xnor_reduce());

    CheckRelations(a, b, va, vb);

    // Negative counts reverse direction. Signed right shifts keep the sign.
    for (int sh : {0, 1, 3, W / 2, W - 1, W, -1, -(W / 2)}) {
      EXPECT_EQ(TapaBits(T(a << sh)), VendorBits(V(va << sh))) << sh;
      EXPECT_EQ(TapaBits(T(a >> sh)), VendorBits(V(va >> sh))) << sh;
    }
  }
}

TEST(VendorParity, UnsignedArithmetic) {
  uint64_t state = 0x1234;
  ForValues<8, 13, 32, 64>(
      [&](auto w) { CheckBinaryOps<w, false>(state, 24); });
  ForValues<65, 96, 128>([&](auto w) { CheckBinaryOps<w, false>(state, 16); });
  ForValues<192, 256>([&](auto w) { CheckBinaryOps<w, false>(state, 8); });
}

TEST(VendorParity, SignedArithmetic) {
  uint64_t state = 0x5678;
  ForValues<8, 13, 32, 64>([&](auto w) { CheckBinaryOps<w, true>(state, 24); });
  ForValues<65, 128>([&](auto w) { CheckBinaryOps<w, true>(state, 16); });
  CheckBinaryOps<192, true>(state, 8);
}

// HLS compares at the promoted width. In particular, the vendor software
// comparator can sign-extend a negative operand past an unsigned operand
// of the same width. Specify the RTL type independently for each pair.
template <int W1, bool S1, int W2, bool S2, class Common>
void CheckMixedCompare(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = IntegerPair<W1, S1>(RandomBits(W1, state));
    auto [b, vb] = IntegerPair<W2, S2>(RandomBits(W2, state));
    SCOPED_TRACE(::testing::Message()
                 << (S1 ? "i" : "u") << W1 << " vs " << (S2 ? "i" : "u") << W2
                 << " round " << r << " a=" << TapaBits(a)
                 << " b=" << TapaBits(b));
    const Common x(va), y(vb);
    CheckRelations(a, b, x, y);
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
    auto [a, va] = IntegerPair<WU>(extended);
    auto [b, vb] = IntegerPair<WS, true>(bits);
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
// bare "0". Both text tests use random bits, zero, the sign bit alone,
// all ones and a few low bits. Fixed-point also exercises a few high bits.
std::vector<bool> TextBits(int width, int pattern, uint64_t& state) {
  auto bits = RandomBits(width, state);
  for (int b = 0; b < width; ++b) {
    switch (pattern) {
      case 1:
        bits[b] = false;
        break;
      case 2:
        bits[b] = b == width - 1;
        break;
      case 3:
        bits[b] = true;
        break;
      case 4:
        bits[b] = bits[b] && b < 3;
        break;
      case 5:
        bits[b] = bits[b] && b >= width - 3;
        break;
    }
  }
  return bits;
}

constexpr int kRadices[] = {2, 8, 10, 16};

template <typename A, typename V>
void CheckTextSigns(A& a, V& va, int radix) {
  for (const bool sign : {true, false}) {
    EXPECT_EQ(a.to_string(radix, sign), va.to_string(radix, sign))
        << "radix " << radix << " sign " << sign;
  }
}

template <int W, bool S>
void CheckText(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = IntegerPair<W, S>(TextBits(W, r % 5, state));
    SCOPED_TRACE(::testing::Message() << (S ? "i" : "u") << W << " round " << r
                                      << " " << TapaBits(a));
    EXPECT_EQ(a.to_string(), va.to_string());
    for (const int radix : kRadices) {
      EXPECT_EQ(a.to_string(radix), va.to_string(radix)) << "radix " << radix;
      CheckTextSigns(a, va, radix);
      EXPECT_EQ(to_string(a, radix), va.to_string(radix))
          << "free radix " << radix;
    }
    // The vendor's ostream reads std::cout's basefield, decimal here, and
    // prints `to_string` in it; ours reads the stream's own.
    std::ostringstream ours, vendor, hex, oct;
    ours << a;
    vendor << va;
    EXPECT_EQ(ours.str(), vendor.str()) << "ostream";
    hex << std::hex << a;
    EXPECT_EQ(hex.str(), va.to_string(16)) << "hex ostream";
    oct << std::oct << a;
    EXPECT_EQ(oct.str(), va.to_string(8)) << "oct ostream";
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
    auto [a, va] = IntegerPair<W>(bits);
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
        EXPECT_EQ(TapaBits(u<W>(cva.range(hi, lo))),
                  VendorBits(ap_uint<W>(cva.range(hi, lo))))
            << "vendor range, " << where;
        // The mutable proxy assigns the same bits back.
        auto [lhs, vlhs] = IntegerPair<W>(bits);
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
  ForValues<32, 64, 96, 128>([&](auto w) { CheckRanges<w>(state, 4); });
  ForValues<192, 256>([&](auto w) { CheckRanges<w>(state, 2); });
}

TEST(VendorParity, Concatenation) {
  uint64_t state = 0xdef0;
  for (int r = 0; r < 16; ++r) {
    auto [a, va] = IntegerPair<40>(RandomBits(40, state));
    auto [b, vb] = IntegerPair<24>(RandomBits(24, state));
    EXPECT_EQ(TapaBits(u<64>((a, b))), VendorBits(ap_uint<64>((va, vb))))
        << "concat round " << r;
  }
}

// ---------------------------------------------------------- conversions

TEST(VendorParity, ConversionsFromAndToNative) {
  for (const int64_t v : std::initializer_list<int64_t>{
           0, 1, -1, 2, -2, 127, -128, 255, 256, -256, 4095, -4096, 65535,
           -65536, 0x7fffffffLL, -0x80000000LL, 0x123456789abcdefLL,
           -0x123456789abcdefLL}) {
    SCOPED_TRACE(v);
    ForValues<12, 64, 96>([&](auto w) {
      EXPECT_EQ(TapaBits(u<w>(v)), VendorBits(ap_uint<w>(v))) << "u" << w;
      EXPECT_EQ(TapaBits(i<w>(v)), VendorBits(ap_int<w>(v))) << "i" << w;
    });
    ForValues<12, 40, 96>([&](auto w) {
      EXPECT_EQ(i<w>(v).to_int64(), ap_int<w>(v).to_int64()) << "i" << w;
    });
    EXPECT_EQ(u<12>(v).to_uint64(), ap_uint<12>(v).to_uint64());
  }

  for (const double d :
       {0.0, 1.0, -1.0, 2.5, -2.5, 1023.75, -1023.75, 1e6, -1e6}) {
    EXPECT_EQ(TapaBits(i<32>(d)), VendorBits(ap_int<32>(d)))
        << "from double " << d;
    EXPECT_EQ(TapaBits(u<32>(d)), VendorBits(ap_uint<32>(d)))
        << "from double " << d;
    EXPECT_DOUBLE_EQ(i<32>(d).to_double(), ap_int<32>(d).to_double())
        << "to_double " << d;
  }
}

// ---------------------------------------------------------- fixed point

template <int W, int I, bool S, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
struct fx {
  using mine =
      std::conditional_t<S, fixed<W, I, Q, O, N>, ufixed<W, I, Q, O, N> >;
  using theirs = std::conditional_t<
      S,
      ap_fixed<W, I, static_cast<ap_q_mode>(Q), static_cast<ap_o_mode>(O), N>,
      ap_ufixed<W, I, static_cast<ap_q_mode>(Q), static_cast<ap_o_mode>(O),
                N> >;

  static auto Pair(const std::vector<bool>& bits) {
    std::pair<mine, theirs> pair;
    SetPair(pair.first.V, pair.second.V, bits);
    return pair;
  }
};

// Convert identical source patterns to the target, preserving both formats
// in failure messages, including the names of the quantization and overflow
// modes. The source is wider or finer than the target.
template <int W, int I, bool Signed, q_mode Q, o_mode O, int N, int SrcW,
          int SrcI, bool SrcSigned>
void CheckConvert(uint64_t& state, int rounds = 40) {
  using target = fx<W, I, Signed, Q, O, N>;
  using source = fx<SrcW, SrcI, SrcSigned>;
  SCOPED_TRACE(__PRETTY_FUNCTION__);
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = source::Pair(RandomBits(SrcW, state));
    ASSERT_EQ(TapaBits(a.V), VendorBits(va.V)) << "round " << r;
    typename target::mine b(a);
    typename target::theirs vb(va);
    EXPECT_EQ(TapaBits(b.V), VendorBits(vb.V))
        << "round " << r << " src=" << TapaBits(a.V);
  }
}

TEST(VendorParity, FixedQuantizationModes) {
  uint64_t state = 0x11;
  ForValues<q_mode::trn, q_mode::trn_zero, q_mode::rnd, q_mode::rnd_zero,
            q_mode::rnd_min_inf, q_mode::rnd_inf, q_mode::rnd_conv>(
      [&](auto q) {
        CheckConvert<12, 6, true, q, o_mode::wrap, 0, 24, 6, true>(state);
        CheckConvert<12, 6, false, q, o_mode::wrap, 0, 24, 6, false>(state);
        CheckConvert<12, 6, true, q, o_mode::wrap, 0, 24, 6, false>(state);
        CheckConvert<12, 6, false, q, o_mode::wrap, 0, 24, 6, true>(state);
        CheckConvert<9, 9, true, q, o_mode::wrap, 0, 20, 9, true>(state);
      });
}

template <bool Signed, o_mode Mode, int N = 0>
void CheckOverflow(uint64_t& state) {
  CheckConvert<10, 5, Signed, q_mode::trn, Mode, N, 20, 14, Signed>(state);
  CheckConvert<10, 5, Signed, q_mode::rnd, Mode, N, 20, 14, true>(state);
  if constexpr (Signed) {
    CheckConvert<10, 5, true, q_mode::trn, Mode, N, 20, 14, false>(state);
  }
}

template <bool Signed>
void CheckOverflowModes(uint64_t& state) {
  ForValues<0, 1, 3>(
      [&](auto n) { CheckOverflow<Signed, o_mode::wrap, n>(state); });
  CheckOverflow<Signed, o_mode::sat>(state);
  CheckOverflow<Signed, o_mode::sat_zero>(state);
  CheckOverflow<Signed, o_mode::sat_sym>(state);
  // Vitis aborts on unsigned wrap_sm. TAPA rejects it at compile time.
  if constexpr (Signed) {
    ForValues<0, 1, 3>(
        [&](auto n) { CheckOverflow<true, o_mode::wrap_sm, n>(state); });
  }
}

TEST(VendorParity, FixedOverflowModes) {
  uint64_t state = 0x22;
  CheckOverflowModes<true>(state);
  CheckOverflowModes<false>(state);
}

TEST(VendorParity, FixedUnusualShapes) {
  uint64_t state = 0x33;
  // No fraction, no integer part and a point outside either end of the word.
  ForValues<12, 0, 18, -4>([&](auto i) {
    CheckConvert<12, i, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(state);
  });
  CheckConvert<1, 1, true, q_mode::rnd, o_mode::sat, 0, 20, 6, true>(state);
  CheckConvert<40, 20, true, q_mode::rnd_conv, o_mode::sat_sym, 0, 80, 40,
               true>(state, 20);
}

TEST(VendorParity, FixedObjectLayout) {
  EXPECT_EQ((kLayout<ufixed<32, 8> >), (kLayout<ap_ufixed<32, 8> >));
  EXPECT_EQ((kLayout<fixed<18, 4> >), (kLayout<ap_fixed<18, 4> >));
  EXPECT_EQ((kLayout<fixed<64, 32> >), (kLayout<ap_fixed<64, 32> >));
  EXPECT_EQ((kLayout<fixed<96, 32> >), (kLayout<ap_fixed<96, 32> >));
}

// Copy the vendor constants just as for kWidth.
template <typename T>
constexpr auto kFixedWidths = std::pair{int{T::width}, int{T::iwidth}};

TEST(VendorParity, FixedArithmeticResultWidths) {
  ufixed<32, 8> a;
  fixed<18, 4> b;
  ap_ufixed<32, 8> va;
  ap_fixed<18, 4> vb;
  EXPECT_EQ(kFixedWidths<decltype(a + b)>, kFixedWidths<decltype(va + vb)>);
  EXPECT_EQ(kFixedWidths<decltype(a - b)>, kFixedWidths<decltype(va - vb)>);
  EXPECT_EQ(kFixedWidths<decltype(a * b)>, kFixedWidths<decltype(va * vb)>);
  EXPECT_EQ(kFixedWidths<decltype(a / b)>, kFixedWidths<decltype(va / vb)>);
  EXPECT_EQ(kFixedWidths<decltype(b + a)>, kFixedWidths<decltype(vb + va)>);
  EXPECT_EQ(kFixedWidths<decltype(b - a)>, kFixedWidths<decltype(vb - va)>);
  EXPECT_EQ(kFixedWidths<decltype(b * a)>, kFixedWidths<decltype(vb * va)>);
  EXPECT_EQ(kFixedWidths<decltype(b / a)>, kFixedWidths<decltype(vb / va)>);
}

template <int W1, int I1, bool S1, int W2, int I2, bool S2,
          typename Divide = std::divides<> >
void CheckFixedArithmetic(uint64_t& state, int rounds, Divide divide = {}) {
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = fx<W1, I1, S1>::Pair(RandomBits(W1, state));
    auto [b, vb] = fx<W2, I2, S2>::Pair(RandomBits(W2, state));
    SCOPED_TRACE(::testing::Message() << W1 << "," << I1 << " op " << W2 << ","
                                      << I2 << " round " << r);
    EXPECT_EQ(TapaBits((a + b).V), VendorBits((va + vb).V));
    EXPECT_EQ(TapaBits((a - b).V), VendorBits((va - vb).V));
    EXPECT_EQ(TapaBits((a * b).V), VendorBits((va * vb).V));
    if (!b.is_zero()) {
      EXPECT_EQ(TapaBits((a / b).V), VendorBits(divide(va, vb).V));
    }
    CheckRelations(a, b, va, vb);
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

#define TAPA_CHECK_MIXED(mine, theirs)                                     \
  EXPECT_EQ(kFixedWidths<decltype(mine)>, kFixedWidths<decltype(theirs)>); \
  EXPECT_EQ(TapaBits((mine).V), VendorBits((theirs).V))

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
    SCOPED_TRACE(d);
    CheckRelations(a, d, va, d);
  }
  for (const int n : {0, 1, 2, -1}) {
    EXPECT_EQ(a > n, va > n) << "> " << n;
    EXPECT_EQ(a == n, va == n) << "== " << n;
  }
}

// `++` and `--` add and subtract 1 through each type's own modes.
template <int W, int I, bool S, q_mode Q, o_mode O>
void CheckFixedIncrement(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = fx<W, I, S, Q, O>::Pair(RandomBits(W, state));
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
  for (const double d :
       {0.0, 2.75, -2.75, 2.25, -2.25, 2.5, -2.5, 7.0, -7.0, 0.5, -0.5}) {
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
  // The number truncates toward zero. A selection returns the raw bits.
  const ap_fixed<131, 121> wide = -33.875;
  EXPECT_EQ(TapaBits(i<150>(wide)), VendorBits(ap_int<150>(wide)));
  EXPECT_EQ(TapaBits(u<150>(wide(127, 3))),
            VendorBits(ap_uint<150>(wide(127, 3))));

  // No integer bits, and fewer than none.
  uint64_t state = 0x70;
  for (int r = 0; r < 32; ++r) {
    auto [z, vz] = fx<8, 0, true>::Pair(RandomBits(8, state));
    auto [b, vb] = fx<8, -2, true>::Pair(RandomBits(8, state));
    auto [a, va] = fx<8, 1, true>::Pair(RandomBits(8, state));
    EXPECT_EQ(z.to_int64(), vz.to_int64()) << "I=0 " << TapaBits(z.V);
    EXPECT_EQ(b.to_int(), vb.to_int()) << "I=-2 " << TapaBits(b.V);
    EXPECT_EQ(a.to_int64(), va.to_int64()) << "I=1 " << TapaBits(a.V);
  }
}

// The text of a fixed-point value is the vendor's: `to_string` in every
// radix, signed and not, and the ostream at several precisions and widths.
template <int W, int I, bool S, q_mode Q, o_mode O>
void CheckFixedText(uint64_t& state, int rounds) {
  for (int r = 0; r < rounds; ++r) {
    auto [a, va] = fx<W, I, S, Q, O>::Pair(TextBits(W, r % 6, state));
    SCOPED_TRACE(::testing::Message()
                 << W << "," << I << (S ? " signed " : " unsigned ") << "round "
                 << r << " " << TapaBits(a.V));
    EXPECT_EQ(a.to_string(), va.to_string());
    for (const int radix : kRadices) CheckTextSigns(a, va, radix);
    // The vendor's ostream reads past "-0" (a signed type with I > W prints
    // its most negative values so) and fails; ours prints it as it is.
    const std::string decimal = va.to_string(10, S);
    if (decimal.find_first_of("123456789") == std::string::npos &&
        decimal.find('-') != std::string::npos) {
      std::ostringstream ours;
      ours << a;
      EXPECT_EQ(ours.str(), decimal);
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
            << "precision " << precision << " width " << width;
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

template <int W, int I, bool Signed, q_mode Q, o_mode O, typename T>
void CheckFromNative(const T value) {
  using P = fx<W, I, Signed, Q, O>;
  SCOPED_TRACE(::testing::Message()
               << __PRETTY_FUNCTION__ << " input " << value);
  const typename P::mine mine(value);
  const typename P::theirs theirs(value);
  EXPECT_EQ(TapaBits(mine.V), VendorBits(theirs.V));
  if constexpr (std::is_floating_point_v<T>) {
    EXPECT_DOUBLE_EQ(mine.to_double(), theirs.to_double());
  }
}

TEST(VendorParity, FixedFromAndToNative) {
  for (const double d :
       {0.0, 1.0, -1.0, 0.5, -0.5, 0.25, -0.25, 1.0 / 3, -7.75, 1023.5, -1023.5,
        1e9, -1e9, 1e-9, -1e-9, 3.14159265358979, -2.718281828459045, 65535.999,
        -65536.001}) {
    CheckFromNative<32, 16, true, q_mode::trn, o_mode::wrap>(d);
    CheckFromNative<32, 16, true, q_mode::rnd, o_mode::sat>(d);
    CheckFromNative<32, 8, false, q_mode::rnd, o_mode::sat>(d);
    CheckFromNative<16, 8, true, q_mode::rnd_conv, o_mode::sat_sym>(d);
    CheckFromNative<12, 20, true, q_mode::rnd, o_mode::wrap>(d);
    CheckFromNative<12, -2, true, q_mode::rnd, o_mode::sat>(d);
    CheckFromNative<64, 32, true, q_mode::rnd, o_mode::sat>(d);
  }
  for (const int64_t n :
       {0, 1, -1, 7, -7, 255, -256, 65535, -65536, 1 << 20, -(1 << 20)}) {
    CheckFromNative<32, 16, true, q_mode::trn, o_mode::wrap>(n);
    CheckFromNative<32, 16, true, q_mode::rnd, o_mode::sat>(n);
    CheckFromNative<12, 6, false, q_mode::rnd, o_mode::sat>(n);
    CheckFromNative<16, 24, true, q_mode::trn, o_mode::wrap>(n);
  }
}

#endif  // TAPA_VENDOR_HEADERS_AVAILABLE

}  // namespace
}  // namespace tapa
