// Portable arbitrary-width integers for CPU simulation. Comparisons,
// division and remainder use the operand conversions in synthesized RTL.
// rtype specifies the separate result widths. Narrowing truncates bits.
// A negative shift count reverses direction. The low 32 bits of its
// magnitude determine the distance. Boolean tests use the full width.

#pragma once

// On Xilinx HLS targets tapa/xilinx/hls/int.h supplies the vendor aliases.
#if !defined(TAPA_TARGET_XILINX_HLS_)

#include <algorithm>
#include <cassert>
#include <climits>
#include <cmath>
#include <cstdint>
#include <functional>
#include <istream>
#include <limits>
#include <ostream>
#include <string>
#include <type_traits>
#include <utility>

#include "tapa/base/integer_traits.h"

namespace tapa {

template <int W, bool S>
class int_base;
template <int W>
class u;
template <int W>
class i;
template <int W, bool S>
class range_ref;
template <int W, bool S>
class bit_ref;
template <int W1, bool S1, int W2, bool S2>
class concat_ref;

// HLS widens sums and products to fit. Shifts keep the left width.
template <int W1, bool S1, int W2, bool S2>
struct rtype {
  static constexpr int kAdjustedW1 = W1 + (S2 && !S1 ? 1 : 0);
  static constexpr int kAdjustedW2 = W2 + (S1 && !S2 ? 1 : 0);
  static constexpr int kPlusW = std::max(kAdjustedW1, kAdjustedW2);
  static constexpr bool kSigned = S1 || S2;
  static constexpr int kModW2 = kAdjustedW2;
  template <int W, bool S>
  using kind = std::conditional_t<S, i<W>, u<W>>;
  using mult = kind<W1 + W2, kSigned>;
  using plus = kind<kPlusW + 1, kSigned>;
  using minus = kind<kPlusW + 1, true>;
  using div = kind<W1 + S2, kSigned>;
  using mod = kind<std::min(W1, kModW2), S1>;
  using logic = kind<kPlusW, kSigned>;
  using arg1 = kind<W1, S1>;
  using predicate = bool;
  // HLS promotes narrow operands to int. An unsigned operand at the
  // resulting width makes the operation unsigned, even on a tie.
  static constexpr int kWider = std::max(W1, W2);
  static constexpr int kCommonWidth = std::max(kWider, 32);
  static constexpr bool kCommonSigned =
      (S1 || W1 < kCommonWidth) && (S2 || W2 < kCommonWidth);
  using common = kind<kCommonWidth, kCommonSigned>;
};

namespace internal {

template <int W>
struct IntegerWidth<tapa::u<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<tapa::i<W>> : std::integral_constant<int, W> {};

// A finite double is exactly a signed integer times a power of two.
inline std::pair<int64_t, int> binary_parts(double x) {
  constexpr int digits = std::numeric_limits<double>::digits;
  int exp;
  const double mantissa = std::frexp(x, &exp);
  return {static_cast<int64_t>(std::ldexp(mantissa, digits)), exp - digits};
}

// The vendor rounds both size and alignment up to a power of two bytes.
// Both matter for struct offsets and mmap strides.
constexpr int object_bytes(int w) {
  int bytes = 1;
  while (bytes < 1 + (w - 1) / CHAR_BIT) bytes *= 2;
  return bytes;
}

// A fresh carry for each low-to-high pass. Subtraction adds ~y and
// starts with a carry of one.
template <bool Subtract>
struct limb_sum {
  uint64_t carry = Subtract;
  uint64_t operator()(uint64_t x, uint64_t y) {
    const uint64_t t = x + (Subtract ? ~y : y);
    const uint64_t result = t + carry;
    carry = uint64_t(t < x) | uint64_t(result < t);
    return result;
  }
};

inline uint64_t mul_add_limb(uint64_t x, uint64_t y, uint64_t z,
                             uint64_t& carry) {
#ifdef __SIZEOF_INT128__
  const auto cur = static_cast<unsigned __int128>(x) * y + z + carry;
  carry = static_cast<uint64_t>(cur >> 64);
  return static_cast<uint64_t>(cur);
#else
  // Split the accumulator and carry too. Each partial sum is at most
  // (2^32 - 1)^2 + 2 * (2^32 - 1) = 2^64 - 1.
  const auto lo = [](uint64_t word) { return word & 0xffffffff; };
  const uint64_t ll = lo(x) * lo(y) + lo(z) + lo(carry);
  const uint64_t hl = (x >> 32) * lo(y) + (z >> 32) + (ll >> 32);
  const uint64_t lh = lo(x) * (y >> 32) + (carry >> 32) + lo(hl);
  carry = (x >> 32) * (y >> 32) + (hl >> 32) + (lh >> 32);
  return (lh << 32) | lo(ll);
#endif
}

// Cut sign extension at the promoted width. Division compares raw limbs
// whose padding has already been masked by extended_limb().
template <typename A, typename B>
inline int compare_limbs(const A& a, const B& b, int n,
                         uint64_t top_mask = ~uint64_t(0)) {
  for (int li = n - 1; li >= 0; --li) {
    const auto mask = li == n - 1 ? top_mask : ~uint64_t(0);
    const auto x = a.extended_limb(li) & mask, y = b.extended_limb(li) & mask;
    if (x != y) return x < y ? -1 : 1;
  }
  return 0;
}

// Little-endian two's-complement limbs. Use the smallest native word for
// widths below 64, and widen reads to uint64_t for arithmetic and shifts.
// A bit cast can supply arbitrary padding. Numeric reads ignore the
// padding before sign extension. Raw storage keeps every byte.
template <int W>
struct limbs {
  static_assert(W > 0, "integer width must be positive");
  using native = std::conditional_t<
      W <= 8, uint8_t,
      std::conditional_t<W <= 16, uint16_t,
                         std::conditional_t<W <= 32, uint32_t, uint64_t>>>;
  static constexpr int bytes = object_bytes(W);
  static constexpr int count = 1 + (W - 1) / 64;
  static constexpr int stored = bytes / sizeof(native);
  static_assert(stored >= count, "storage cannot be narrower than the value");
  static constexpr uint64_t top_mask =
      W % 64 ? (uint64_t(1) << (W % 64)) - 1 : ~uint64_t(0);

  // Number of bits in a nonnegative magnitude, ignoring leading zeros.
  int bit_width() const {
    for (int li = count - 1; li >= 0; --li) {
      if (const auto word = extended_limb(li))
        return 64 * (li + 1) - __builtin_clzll(word);
    }
    return 0;
  }

  bool any_up_to(int64_t k = W - 1) const {
    if (k < 0) return false;
    if (k >= W) k = W - 1;
    return (uint64_t(v[k / 64]) << (63 - k % 64)) != 0 ||
           std::any_of(v, v + k / 64, [](native word) { return word != 0; });
  }

  uint64_t extended_limb(int li, bool sign = false) const {
    if (li < 0) return 0;
    if (li < count - 1) return v[li];
    const uint64_t top = v[count - 1] & top_mask;
    const uint64_t fill = sign && (top >> ((W - 1) % 64)) ? ~uint64_t(0) : 0;
    return li == count - 1 ? top | (fill & ~top_mask) : fill;
  }

  // Read before writing so negation and division can reuse an operand.
  // Division updates only the low n limbs of its remainder.
  template <typename Op, typename A, typename B>
  void apply(const A& a, const B& b, int n = count) {
    Op op{};
    for (int li = 0; li < n; ++li)
      v[li] = op(a.extended_limb(li), b.extended_limb(li));
  }

  void negate() {
    // A one-bit zero extends across the result, as in unary minus.
    apply<limb_sum<true>>(limbs<1>{}, *this);
    trim();
  }

  // Carry one digit in on extraction or out on fractional formatting.
  uint64_t scale(uint64_t base, uint64_t carry = 0) {
    for (int i = 0; i < count; ++i) v[i] = mul_add_limb(v[i], base, 0, carry);
    return carry;
  }

  template <typename A, typename B>
  void mul_add(const A& a, const B& b) {
    for (int bi = 0; bi < count; ++bi) {
      const uint64_t y = b.extended_limb(bi);
      if (y == 0) continue;
      uint64_t carry = 0;
      for (int ai = 0; ai + bi < count; ++ai) {
        const uint64_t x = a.extended_limb(ai);
        v[ai + bi] = mul_add_limb(x, y, v[ai + bi], carry);
      }
    }
  }

  // Copy bits starting at `from` into [lo, hi]. Only slice writes can alias,
  // as in x(hi, lo) = x. They copy toward higher bits, so start at the top.
  template <typename A>
  void copy_bits(int lo, int hi, const A& x, int64_t from) {
    // Clear the low bits before division to round negative offsets down.
    // The low limb of each pair becomes the high limb of the next, so
    // read each source limb only once.
    const auto offset = from - lo;
    const int bits = offset & 63;
    const int whole = static_cast<int>((offset & ~int64_t{63}) / 64);
    const int first = lo >> 6, last = hi >> 6;
    uint64_t high = bits ? x.extended_limb(last + whole + 1) : 0;
    for (int li = last; li >= first; --li) {
      const uint64_t low = x.extended_limb(li + whole);
      uint64_t word = low >> bits;
      if (bits) word |= std::exchange(high, low) << (64 - bits);
      auto mask = ~uint64_t(0);
      if (li == first) mask <<= lo & 63;
      if (li == last) mask &= ~uint64_t(0) >> (63 - (hi & 63));
      v[li] = (v[li] & ~mask) | (word & mask);
    }
  }

  template <typename A>
  static limbs read(const A& x, int64_t from) {
    limbs out;
    out.copy_bits(0, W - 1, x, from);
    return out;
  }

  void trim() { v[count - 1] &= top_mask; }
  native& operator[](int i) { return v[i]; }
  uint64_t operator[](int i) const { return v[i]; }

  native v[stored] = {};
};

// Detection also runs in C++14, before std::void_t.
template <typename...>
using void_t = void;
template <typename, template <typename> class, typename = void>
constexpr bool supports = false;
template <typename T, template <typename> class Feature>
constexpr bool supports<T, Feature, void_t<Feature<T>>> = true;

template <typename T>
using tapa_int_marker = typename T::tapa_int_base;
template <typename T>
using vendor_bit_methods =
    void_t<decltype(std::declval<const T&>().test(0)),
           decltype(std::declval<const T&>().length()),
           decltype(std::declval<const T&>().sign()),
           decltype(std::declval<const T&>().to_uint64())>;
template <typename T>
using vendor_bits = vendor_bit_methods<std::remove_reference_t<T>>;
template <typename T>
using vendor_slice = vendor_bits<decltype(std::declval<const T&>().get())>;
template <typename T>
using vendor_fixed =
    vendor_bits<decltype(std::declval<const T&>().to_ap_int_base())>;

// Arithmetic also accepts unscoped enums. Keep their own storage and
// wire types separate from the integer operand chosen by Vitis.
template <typename T>
using integer_input =
    std::conditional_t<std::is_enum<T>::value, std::is_convertible<T, int>,
                       is_builtin_int<T>>;
template <typename E>
using fixed_enum = decltype(E{0});
template <typename T>
using enable_if_integral = std::enable_if_t<integer_input<T>::value>;
template <typename T>
using enable_if_floating =
    typename std::enable_if<std::is_floating_point<T>::value>::type;

// An operand's bits and the type that determines its result width. The
// two agree except for a slice, which reads unsigned at its parent's width
// but keeps the parent's sign when mixed with a TAPA integer.
template <typename T, typename = void>
struct to_base {};
template <typename T>
struct to_base<T, enable_if_integral<T>> {
  // Older hosts promote even fixed enum bytes to int. C++17 direct
  // list initialization identifies their declared type unambiguously.
  using U =
      typename std::conditional_t<std::is_enum<T>::value &&
                                      supports<T, fixed_enum>,
                                  std::underlying_type<T>, std::decay<T>>::type;
  // Vitis overloads ordinary integers. Only these narrow types can
  // win over their integral promotion.
  using P = std::common_type_t<U, int>;
  static P select(P);
  static bool select(bool);
  static char select(char);
  static signed char select(signed char);
  static unsigned char select(unsigned char);
  static short select(short);
  static unsigned short select(unsigned short);
  using native = decltype(select(U{}));

  // Strict C++ libraries can omit signedness traits for __int128.
  static constexpr int width =
      std::is_same<native, bool>::value ? 1 : sizeof(native) * CHAR_BIT;
  using type = std::conditional_t<(static_cast<native>(-1) < native{}),
                                  i<width>, u<width>>;
  using declared = type;
};
template <int W, bool S>
struct to_base<bit_ref<W, S>> : to_base<bool> {};
template <typename T>
struct to_base<T, void_t<typename T::slice_parent>> {
  using declared = typename T::slice_parent;
  using type = u<declared::width>;
};
template <typename T>
using integer_operand = typename to_base<std::remove_cv_t<T>>::type;

// Const and temporary slices own their bits but participate in the same
// mixed expressions as lvalue slices. Never retain a temporary by reference.
template <int W, bool S>
struct slice_value : u<W> {
  using slice_parent = int_base<W, S>;
  using u<W>::u;

  u<W> value() const { return *this; }
};

// Write the value as a signed integer times a power of two. Keep a guard
// bit and fold all lower bits into one sticky bit for the native cast.
template <int W, bool S>
inline std::pair<int64_t, int64_t> binary_parts(const int_base<W, S>& x,
                                                int digits, int64_t min_shift) {
  const u<W> magnitude(x.magnitude());
  const int normal = magnitude.raw().bit_width() - digits;
  const int64_t shift = std::max<int64_t>(normal, min_shift) - 2;
  const auto top = limbs<64>::read(magnitude, shift);
  const int64_t bits = top[0] | magnitude.raw().any_up_to(shift - 1);
  return {S && x.negative() ? -bits : bits, shift};
}

template <typename F, int64_t Scale, int W, bool S>
inline F scaled_float(const int_base<W, S>& x) {
  constexpr int digits = std::numeric_limits<F>::digits;
  // The least subnormal unit sets a floor on the rounding position.
  constexpr int64_t min_shift =
      Scale + std::numeric_limits<F>::min_exponent - digits;
  if constexpr (W <= 64 && min_shift <= 0) {
    const auto value = static_cast<F>(x);
    return Scale == 0 ? value : std::ldexp(value, -Scale);
  } else {
    const auto [bits, shift] = binary_parts(x, digits, min_shift);
    // A subnormal lacks the leading bit that sets the cast's precision.
    // Supply it temporarily. Subtracting it after the cast is exact.
    constexpr int64_t lead = int64_t{1} << (digits + 1);
    const auto bias = min_shift > 0 && std::abs(bits) < lead ? lead : 0;
    F result = static_cast<F>(bits < 0 ? bits - bias : bits + bias);
    if (bias)
      result = std::copysign(std::abs(result) - static_cast<F>(bias), result);
    return std::ldexp(result, shift - Scale);
  }
}

}  // namespace internal

template <int W, bool S>
class int_base {
 public:
  using tapa_int_base = void;  // marker for the vendor bridge
  static constexpr int width = W;
  static constexpr bool sign_flag = S;
  using storage = internal::limbs<W>;

  int_base() = default;
  int_base(const int_base&) = default;

  template <typename T, typename = internal::enable_if_integral<T>>
  int_base(T x) {
    set_int(static_cast<typename internal::to_base<T>::native>(x));
  }
  int_base(float x) : int_base(static_cast<double>(x)) {}
  int_base(double x) {
    if (!std::isfinite(x)) return;
    const auto [bits, shift] = internal::binary_parts(x);
    // Fractional values fit in int64_t. Truncate them toward zero before
    // narrowing. Integral left shifts commute with truncation to W bits.
    set_int(shift < 0 ? static_cast<int64_t>(x) : bits);
    if (shift > 0) v_ = storage::read(*this, -shift);
  }
  // Keep the to_uint64 bridge independent of the vendor headers. For wider
  // destinations, materialize the integer value of a fixed-point number
  // or selection before copying its bits.
  template <
      typename T,
      typename std::enable_if<
          !std::is_integral<T>::value && !std::is_floating_point<T>::value &&
              !internal::supports<T, internal::tapa_int_marker>,
          decltype(std::declval<const T&>().to_uint64())>::type* = nullptr>
  int_base(const T& x) {
    using internal::supports;
    if constexpr (W <= 64) {
      set_int(x.to_uint64());
    } else if constexpr (supports<T, internal::vendor_bits>) {
      set_vendor_bits(x);
    } else if constexpr (supports<T, fixed_part>) {
      *this = x.template integer_part<int_base>();
    } else if constexpr (supports<T, internal::vendor_slice>) {
      set_vendor_bits(x.get());
    } else if constexpr (supports<T, internal::vendor_fixed>) {
      set_vendor_bits(x.to_ap_int_base());
    } else {
      set_int(x.to_uint64());
    }
  }
#ifdef __SIZEOF_INT128__
  int_base(__int128 x) { set_int(x); }
  int_base(unsigned __int128 x) { set_int(x); }
#endif

  // Truncating on narrowing, value-preserving on widening.
  template <int W2, bool S2>
  int_base(const int_base<W2, S2>& x) : v_(storage::read(x, 0)) {}
  template <int W2, bool S2>
  int_base(const range_ref<W2, S2>& x) : int_base(x.value()) {}
  template <int W2, bool S2>
  int_base(const bit_ref<W2, S2>& x) : int_base(static_cast<bool>(x) ? 1 : 0) {}
  template <int W1, bool S1, int W2, bool S2>
  int_base(const concat_ref<W1, S1, W2, S2>& x) : int_base(x.value()) {}

  int_base& operator=(const int_base&) = default;
  template <int W2, bool S2>
  int_base& operator=(const int_base<W2, S2>& x) {
    return *this = int_base(x);
  }

  // ── Inspectors ──────────────────────────────────────────────────────
  int length() const { return W; }

  bool get_bit(int idx) const {
    assert(idx >= 0 && idx < W);
    return (v_[idx >> 6] >> (idx & 63)) & 1;
  }

  int_base& set_bit(int idx, bool value) {
    assert(idx >= 0 && idx < W);
    const auto mask = uint64_t{1} << (idx & 63);
    auto& word = v_[idx >> 6];
    word = value ? word | mask : word & ~mask;
    return *this;
  }

  // Host rotations wrap modulo W, including negative counts.
  int_base& lrotate(int n) { return rotate_(-int64_t{n}); }
  int_base& rrotate(int n) { return rotate_(n); }

  int_base& reverse() {
    storage t = v_;
    for (int b = 0; b < W; ++b)
      set_bit(b, t[(W - 1 - b) >> 6] >> ((W - 1 - b) & 63) & 1);
    return *this;
  }

  // ── Conversions ─────────────────────────────────────────────────────
  // Exactly one implicit integer conversion per signedness (the vendor
  // RetType), so overload resolution never sees two competing conversions.
  using RetType = typename std::conditional<S, int64_t, uint64_t>::type;
  operator RetType() const {  // NOLINT(google-explicit-constructor)
    return static_cast<RetType>(extended_limb(0));
  }
  int64_t to_int64() const { return static_cast<int64_t>(operator RetType()); }
  // Sign-extends for signed types, like the vendor's (ap_ulong)(V) on a
  // signed storage member; to_int64() must not disagree with it.
  uint64_t to_uint64() const {
    return static_cast<uint64_t>(operator RetType());
  }
  float to_float() const { return internal::scaled_float<float, 0>(*this); }
  double to_double() const { return internal::scaled_float<double, 0>(*this); }

  // ── Slice and bit proxies ───────────────────────────────────────────
  // Mutable proxies bind only to lvalues (a proxy into a temporary would
  // dangle); const and rvalue objects read by value.
  range_ref<W, S> operator()(int hi, int lo) & {
    return range_ref<W, S>(*this, hi, lo);
  }
  internal::slice_value<W, S> operator()(int hi, int lo) const& {
    internal::slice_value<W, S> bits;
    if (hi >= lo) {
      assert(lo >= 0 && hi < W);
      bits.raw().copy_bits(0, hi - lo, *this, lo);
    }
    return bits;
  }
  range_ref<W, S> range(int hi, int lo) & { return (*this)(hi, lo); }
  auto range(int hi, int lo) const& { return (*this)(hi, lo); }
  template <int Hi, int Lo>
  u<Hi - Lo + 1> range() const {
    static_assert(Hi < W && Hi >= Lo && Lo >= 0,
                  "range<Hi,Lo>() out of bounds");
    return u<Hi - Lo + 1>((*this)(Hi, Lo));
  }
  bit_ref<W, S> operator[](int idx) & { return bit_ref<W, S>(*this, idx); }
  bool operator[](int idx) const& { return get_bit(idx); }

  // ── Reductions ──────────────────────────────────────────────────────
  bool and_reduce() const {
    for (int li = 0; li + 1 < storage::count; ++li)
      if (v_[li] != ~uint64_t(0)) return false;
    return v_.extended_limb(storage::count - 1) == storage::top_mask;
  }
  bool nand_reduce() const { return !and_reduce(); }
  bool or_reduce() const { return v_.any_up_to(); }
  bool nor_reduce() const { return !or_reduce(); }
  bool xor_reduce() const {
    uint64_t acc = v_.extended_limb(storage::count - 1);
    for (int li = 0; li + 1 < storage::count; ++li) acc ^= v_[li];
    return __builtin_parityll(acc);
  }
  bool xnor_reduce() const { return !xor_reduce(); }

  // ── Comparisons ─────────────────────────────────────────────────────
  //
  // Equality and ordering use the same promoted bit patterns. Opposite
  // signs decide the result immediately when the common type is signed.
  template <int W2, bool S2>
  int compare(const int_base<W2, S2>& x) const {
    using promotion = rtype<W, S, W2, S2>;
    if constexpr (promotion::kCommonSigned) {
      const bool a = S && negative();
      if (a != (S2 && x.negative())) return a ? -1 : 1;
    }
    using C = internal::limbs<promotion::kCommonWidth>;
    return internal::compare_limbs(*this, x, C::count, C::top_mask);
  }

#define TAPA_INT_COMPARE(op)                          \
  template <int W2, bool S2>                          \
  bool operator op(const int_base<W2, S2>& x) const { \
    return compare(x) op 0;                           \
  }
  TAPA_INT_COMPARE(==)
  TAPA_INT_COMPARE(!=)
  TAPA_INT_COMPARE(<)
  TAPA_INT_COMPARE(<=)
  TAPA_INT_COMPARE(>)
  TAPA_INT_COMPARE(>=)
#undef TAPA_INT_COMPARE

  // ── Unary ───────────────────────────────────────────────────────────
  int_base operator+() const { return *this; }
  int_base operator~() const {
    int_base r;
    for (int li = 0; li < storage::count; ++li) r.v_[li] = ~v_[li];
    r.v_.trim();
    return r;
  }
  bool operator!() const { return !or_reduce(); }
  explicit operator bool() const { return or_reduce(); }
  // Exactly the vendor member's text (see `internal::vendor_text`); the
  // radix defaults to 2. Defined after tapa::to_string below.
  std::string to_string(int base = 2, bool sign = S) const;
  typename rtype<1, false, W, S>::minus operator-() const {
    return int_base<1, false>{} - *this;
  }

  // ── Compound assignment ─────────────────────────────────────────────
  // +,-,*,&,|,^ take this width: two's complement is a ring homomorphism,
  // so converting the RHS here first equals vendor compute-then-truncate.
  // /,% and shifts are templates: their semantics depend on the RHS's own
  // width or signedness.
  int_base& operator+=(int_base x);
  int_base& operator-=(int_base x);
  int_base& operator*=(int_base x);
  int_base& operator&=(int_base x);
  int_base& operator|=(int_base x);
  int_base& operator^=(int_base x);

  // Keep the width and sign of a builtin or a selected bit range.
#define TAPA_INT_RHS_ASSIGN(op, result)                            \
  template <int W2, bool S2>                                       \
  int_base& operator op(const int_base<W2, S2>& x) {               \
    return result;                                                 \
  }                                                                \
  template <typename T, typename V = internal::integer_operand<T>> \
  int_base& operator op(const T& x) {                              \
    return *this op V(x);                                          \
  }
  TAPA_INT_RHS_ASSIGN(/=, *this = *this / x)
  TAPA_INT_RHS_ASSIGN(%=, *this = *this % x)
  TAPA_INT_RHS_ASSIGN(<<=, shift(x, /*left=*/true))
  TAPA_INT_RHS_ASSIGN(>>=, shift(x, /*left=*/false))
#undef TAPA_INT_RHS_ASSIGN

  int_base& operator++() { return *this += int_base(1); }
  int_base operator++(int) {
    int_base t = *this;
    ++*this;
    return t;
  }
  int_base& operator--() { return *this -= int_base(1); }
  int_base operator--(int) {
    int_base t = *this;
    --*this;
    return t;
  }

  // The absolute value (as an unsigned-pattern copy; public: free
  // operators and to_string build on it).
  int_base magnitude() const {
    int_base result = *this;
    if (S && negative()) result.v_.negate();
    return result;
  }

  // ── Storage access for the operators and the proxies ────────────────
  const storage& raw() const { return v_; }
  storage& raw() { return v_; }
  bool negative() const { return get_bit(W - 1); }
  bool is_zero() const { return !or_reduce(); }

  // Only integer reads extend the sign above W. Raw limbs read as unsigned.
  uint64_t extended_limb(int li) const { return v_.extended_limb(li, S); }

 private:
  // The ABI alignment belongs to the integer. Scratch limbs can use
  // native alignment even for a very wide product.
  alignas(storage::bytes) storage v_;

  template <typename T>
  using fixed_part =
      decltype(std::declval<const T&>().template integer_part<int_base>());

  template <typename T>
  void set_vendor_bits(const T& x) {
    // The low word includes any sign extension up to bit 63.
    set_int(x.to_uint64());
    const int width = static_cast<int>(x.length());
    const bool fill = x.sign();
    for (int bit = 64; bit < W; ++bit)
      set_bit(bit, bit < width ? x.test(bit) : fill);
  }

  template <typename T>
  void set_int(T x) {
    v_[0] = static_cast<typename storage::native>(x);
    if constexpr (storage::count > 1) {
      constexpr bool wide = sizeof(T) > sizeof(uint64_t);
      if constexpr (wide) v_[1] = static_cast<uint64_t>(x >> 64);
      const uint64_t fill = x < T{} ? ~uint64_t(0) : 0;
      for (int li = 1 + wide; li < storage::count; ++li) v_[li] = fill;
    }
    v_.trim();
  }

  template <int W2, bool S2>
  int_base& shift(const int_base<W2, S2>& count, bool left) {
    // HLS uses the low 32 bits of the magnitude. Widen before negating
    // the offset for a left shift, which reads from below bit zero.
    const bool reverse = S2 && count.negative();
    auto n = static_cast<uint32_t>(count.to_uint64());
    if (reverse) n = -n;
    v_ = storage::read(*this, left != reverse ? -int64_t{n} : n);
    return *this;
  }

  int_base& rotate_(int64_t n) {
    const int count = (n % W + W) % W;
    const auto low = storage::read(v_, count);
    v_ = storage::read(v_, count - W);
    v_.template apply<std::bit_or<>>(v_, low);
    return *this;
  }
};

/// Unsigned arbitrary-width integer: tapa::u<32> is a 32-bit unsigned value.
template <int W>
class u : public int_base<W, false> {
 public:
  using int_base<W, false>::int_base;

  // Explicitly forwarded from any tapa::u/i: relying on the inherited
  // constructor here loses to the RetType user conversion in overload
  // resolution for some argument forms, silently truncating to 64 bits.
  template <int W2, bool S2>
  u(const int_base<W2, S2>& x) : int_base<W, false>(x) {}
};

/// Signed arbitrary-width integer: tapa::i<32> is a 32-bit signed value.
template <int W>
class i : public int_base<W, true> {
 public:
  using int_base<W, true>::int_base;

  template <int W2, bool S2>
  i(const int_base<W2, S2>& x) : int_base<W, true>(x) {}
};

namespace internal {

// Divide magnitudes in the promoted width. Restore signs at that width
// so even the most negative input divided by -1 wraps without C++ UB.
template <int W, bool S>
inline std::pair<int_base<W, S>, int_base<W, S>> divmod(
    const int_base<W, S>& x, const int_base<W, S>& y) {
  std::pair<int_base<W, S>, int_base<W, S>> qr;
  const u<W> a(x.magnitude()), b(y.magnitude());
  const int width = b.raw().bit_width();
  if (width == 0) return qr;
  auto& q = qr.first;
  auto& r = qr.second;
  if constexpr (W <= 64) {
    const auto dividend = a.to_uint64(), divisor = b.to_uint64();
    q.raw()[0] = dividend / divisor;
    r.raw()[0] = dividend % divisor;
  } else {
    // Only W - floor(log2(b)) quotient bits can be nonzero.
    const int count = (width + 63) / 64;
    const int bits = W - width + 1;
    r = a >> bits;
    for (int bit = bits - 1; bit >= 0; --bit) {
      // A remainder needs only the divisor's limbs and one carry bit.
      const bool carry = r.raw()[count - 1] >> 63;
      for (int i = count - 1; i > 0; --i)
        r.raw()[i] = r.raw()[i] << 1 | r.raw()[i - 1] >> 63;
      r.raw()[0] = r.raw()[0] << 1 | a.get_bit(bit);
      if (carry || compare_limbs(r.raw(), b.raw(), count) >= 0) {
        r.raw().template apply<limb_sum<true>>(r.raw(), b.raw(), count);
        q.set_bit(bit, true);
      }
    }
  }
  if (S && x.negative() != y.negative()) q.raw().negate();
  if (S && x.negative()) r.raw().negate();
  return qr;
}

// Use the operand's extension above its width. Bits below zero read as zero.
template <typename A>
inline bool bit_at(const A& x, int k) {
  return k >= 0 && ((x.extended_limb(k / 64) >> (k % 64)) & 1);
}

// Nondecimal text groups bits at the binary point. Its prefix also
// overrides a stream's basefield on input.
struct radix {
  int bits;
  const char* prefix;
  constexpr int base() const { return bits ? 1 << bits : 10; }
};
inline constexpr radix kBitGroups[] = {{1, "0b"}, {3, "0o"}, {4, "0x"}};
inline constexpr char kDigits[] = "0123456789abcdef";

constexpr radix text_radix(int base) {
  for (auto group : kBitGroups)
    if (group.base() == base) return group;
  return {0, ""};
}

// Take whole digits from the top of each window. Zeroes pad integers
// above their top bit and fractions below their last one.
template <typename Bits>
inline void append_digits(std::string& text, const Bits& bits, int top,
                          int step, bool uppercase) {
  const auto alphabet = uppercase ? "0123456789ABCDEF" : kDigits;
  while (top >= 0) {
    const auto word = limbs<64>::read(bits, top - 63)[0];
    for (int i = step; i <= 64 && top >= 0; i += step, top -= step)
      text += alphabet[(word >> (64 - i)) & ((1u << step) - 1)];
  }
}

// Divide a trimmed magnitude by 10^9 in base 2^32. The remainder and
// next half-limb fit in 64 bits. Stop when one native word remains.
inline std::string decimal_digits(uint64_t* words, int n) {
  constexpr uint64_t chunk = 1'000'000'000;
  std::string tail;
  for (int i = n - 1; i > 0; --i) {
    while (words[i]) {
      uint64_t rem = 0;
      for (int j = i; j >= 0; --j) {
        const auto hi = (rem << 32) | (words[j] >> 32);
        const auto lo = ((hi % chunk) << 32) | uint32_t(words[j]);
        words[j] = ((hi / chunk) << 32) | (lo / chunk);
        rem = lo % chunk;
      }
      tail.insert(0, std::to_string(chunk + rem), 1);  // Pad to nine digits.
    }
  }
  return std::to_string(words[0]) + tail;
}

// Vitis 2025.2 uses uppercase hex and a bare zero above 64 bits.
// If the digits of a positive value span fewer than W bits, it always
// adds a leading zero above 64 bits. At smaller widths it adds one
// only when the top digit has its high bit set.
template <int W>
inline std::string vendor_text(limbs<W> rest, radix format, bool minus) {
  constexpr bool kWide = W > 64;
  const auto step = format.bits;
  if (minus) rest.negate();
  const std::string sign = minus ? "-" : "";
  if (!step) {
    rest.trim();
    if constexpr (kWide) return sign + decimal_digits(rest.v, rest.count);
    return sign + std::to_string(rest[0]);
  }
  const int top = rest.bit_width() - 1;
  if (top < 0) return kWide ? "0" : std::string(format.prefix) + "0";
  const int width = (top / step + 1) * step;
  std::string text = sign + format.prefix;
  if (!minus && width < W && (kWide || top == width - 1)) text += '0';
  append_digits(text, rest, width - 1, step, kWide);
  return text;
}

template <int W>
inline limbs<W> read_integer(std::istream& in) {
  std::string str;
  in >> str;
  const auto basefield = in.flags() & std::ios_base::basefield;
  int base = basefield == std::ios_base::oct   ? 8
             : basefield == std::ios_base::hex ? 16
                                               : 10;
  for (char& c : str)
    if (c >= 'A' && c <= 'Z') c += 'a' - 'A';
  const char sign = str.empty() ? 0 : str.front();
  size_t pos = sign == '-' || sign == '+';
  for (auto group : kBitGroups) {
    if (str.compare(pos, 2, group.prefix) == 0) {
      base = group.base();
      pos += 2;
      break;
    }
  }
  const auto first = pos;
  limbs<W> v;
  for (; pos < str.size(); ++pos) {
    const auto digit = std::find(kDigits, kDigits + base, str[pos]) - kDigits;
    if (digit == base) break;
    v.scale(base, digit);
  }
  if (pos == first) in.setstate(std::ios_base::failbit);
  v.trim();
  if (sign == '-') v.negate();
  return v;
}

}  // namespace internal

/// The vendor's `x.to_string(base)`, which is also what its ostream prints
/// in that base: see `int_base::to_string`.
template <int W, bool S>
inline std::string to_string(const int_base<W, S>& x, int base = 10) {
  return x.to_string(base);
}

// The vendor's ostream text: `x.to_string(16)`, `(8)` or `(10)` by the
// basefield. The vendor reads std::cout's basefield instead of the target
// stream's; that bug is not reproduced, or `os << std::hex << x` would print
// decimal into any stream but std::cout.
template <int W, bool S>
inline std::ostream& operator<<(std::ostream& os, const int_base<W, S>& x) {
  const std::ios_base::fmtflags ff = os.flags();
  if (ff & std::ios_base::hex) return os << to_string(x, 16);
  if (ff & std::ios_base::oct) return os << to_string(x, 8);
  return os << to_string(x);
}

// The vendor's member: radix 2 never prints a sign, and decimal follows the
// type's signedness whatever `sign` says.
template <int W, bool S>
inline std::string int_base<W, S>::to_string(int base, bool sign) const {
  const auto format = internal::text_radix(base);
  assert(format.base() == base && "to_string base must be 2, 8, 10, or 16");
  const bool minus = S && negative() && (base == 10 || (base != 2 && sign));
  return internal::vendor_text(v_, format, minus);
}

/// Reads one token into @p x: the stream's basefield selects the radix,
/// with 0x/0o/0b prefixes overriding it, like the vendor's operator>>.
/// Values truncate to W bits; a leading sign is accepted, and '-' negates.
template <int W, bool S>
inline std::istream& operator>>(std::istream& in, int_base<W, S>& x) {
  x.raw() = internal::read_integer<W>(in);
  return in;
}

// ── Slice, bit and concatenation proxies ─────────────────────────────────

// A slice and a concatenation both assign from a whole integer. Read every
// proxy before writing, including for overlapping operands. The explicit
// copy assignment is needed because both proxies hold references.
#define TAPA_INT_PROXY_ASSIGN(Proxy)                                \
  template <typename T, typename = internal::enable_if_integral<T>> \
  Proxy& operator=(T value) {                                       \
    return *this = internal::integer_operand<T>(value);             \
  }                                                                 \
  Proxy& operator=(uint64_t bits) { return *this = u<64>(bits); }   \
  Proxy& operator=(const Proxy& x) { return *this = x.value(); }    \
  template <int A, bool SA>                                         \
  Proxy& operator=(const range_ref<A, SA>& x) {                     \
    return *this = x.value();                                       \
  }                                                                 \
  template <int A, bool SA, int B, bool SB>                         \
  Proxy& operator=(const concat_ref<A, SA, B, SB>& x) {             \
    return *this = x.value();                                       \
  }

// Bits [lo, hi] of an int_base, as an lvalue. A read yields the selected
// bits right-aligned in the parent width, matching the vendor range
// reference (which converts to ap_int_base<parent width, false>, not to a
// 64-bit value); writes cover every selected bit, clearing (or
// sign-extending) what the source does not fill.
template <int W, bool S>
class range_ref {
 public:
  using slice_parent = int_base<W, S>;
  range_ref(int_base<W, S>& ref, int hi, int lo) : ref_(ref), hi_(hi), lo_(lo) {
    assert(hi >= lo && lo >= 0 && hi < W);
  }

  operator uint64_t() const { return value().to_uint64(); }  // NOLINT
  // The int_base constructor owns implicit conversions. A second implicit
  // path makes compound assignment from a mutable slice ambiguous.
  template <int W2, bool S2>
  explicit operator int_base<W2, S2>() const {
    return int_base<W2, S2>(value());
  }

  TAPA_INT_PROXY_ASSIGN(range_ref)
  template <int W2, bool S2>
  range_ref& operator=(const int_base<W2, S2>& x) {
    ref_.raw().copy_bits(lo_, hi_, x, 0);
    return *this;
  }
  template <int W2, bool S2>
  range_ref& operator|=(const int_base<W2, S2>& x) {
    return *this = value() | x;
  }
  template <int W2, bool S2>
  range_ref& operator&=(const int_base<W2, S2>& x) {
    return *this = value() & x;
  }

  u<W> value() const {
    const auto& source = ref_;
    return source(hi_, lo_);
  }

 private:
  int_base<W, S>& ref_;
  int hi_;
  int lo_;
};

// One bit of an int_base, as an lvalue.
template <int W, bool S>
class bit_ref {
 public:
  bit_ref(int_base<W, S>& ref, int idx) : ref_(ref), idx_(idx) {
    assert(idx >= 0 && idx < W);
  }

  operator bool() const { return ref_.get_bit(idx_); }  // NOLINT
  // Test the complete source before any conversion to an integer or
  // narrowing to a limb. Both 0.5 and a high-only slice set the bit.
  bit_ref& operator=(uint64_t value) {
    ref_.set_bit(idx_, value != 0);
    return *this;
  }
  template <typename T,
            typename = std::enable_if_t<internal::is_builtin_int<T>::value ||
                                        std::is_floating_point<T>::value>>
  bit_ref& operator=(T value) {
    return *this = static_cast<uint64_t>(value != 0);
  }
  bit_ref& operator|=(bool b) { return *this = ref_.get_bit(idx_) | b; }
  bit_ref& operator&=(bool b) { return *this = ref_.get_bit(idx_) & b; }
  bit_ref& operator^=(bool b) { return *this = ref_.get_bit(idx_) ^ b; }
  template <int W2, bool S2>
  bit_ref& operator=(const int_base<W2, S2>& x) {
    return *this = !x.is_zero();
  }
  template <int W2, bool S2>
  bit_ref& operator=(const range_ref<W2, S2>& x) {
    return *this = x.value();
  }
  bit_ref& operator=(const bit_ref& o) { return *this = static_cast<bool>(o); }

 private:
  int_base<W, S>& ref_;
  int idx_;
};

/// Read-only concatenation value.
template <int W1, bool S1, int W2, bool S2>
inline u<W1 + W2> concat_value(const int_base<W1, S1>& hi,
                               const int_base<W2, S2>& lo) {
  // Widen before shifting and keep a negative low operand from extending.
  return (u<W1 + W2>(hi) << W2) | u<W2>(lo);
}

// hi_ bits over lo_ bits, as an lvalue of width W1 + W2.
template <int W1, bool S1, int W2, bool S2>
class concat_ref {
 public:
  concat_ref(int_base<W1, S1>& hi, int_base<W2, S2>& lo) : hi_(hi), lo_(lo) {}

  u<W1 + W2> value() const { return concat_value(hi_, lo_); }

  TAPA_INT_PROXY_ASSIGN(concat_ref)
  template <int W3, bool S3>
  concat_ref& operator=(const int_base<W3, S3>& x) {
    const u<W1 + W2> bits(x);
    // HLS writes the low part last, observable in (x, x) = bits.
    hi_ = bits >> W2;
    lo_ = bits;
    return *this;
  }

 private:
  int_base<W1, S1>& hi_;
  int_base<W2, S2>& lo_;
};

#undef TAPA_INT_PROXY_ASSIGN

/// The vendor concatenation spelling: `(a, b)`. Concatenating slice
/// proxies has no static width and is unsupported (the built-in comma
/// would silently discard the left operand).
template <int W1, bool S1, int W2, bool S2>
inline concat_ref<W1, S1, W2, S2> operator,(int_base<W1, S1>& hi,
                                            int_base<W2, S2>& lo) {
  return concat_ref<W1, S1, W2, S2>(hi, lo);
}
template <int W1, bool S1, int W2, bool S2>
inline u<W1 + W2> operator,(const int_base<W1, S1>& hi,
                            const int_base<W2, S2>& lo) {
  return concat_value(hi, lo);
}

// `(a, b, c)` would silently degrade to the built-in comma — evaluating
// `(a, b)` for its side effects and yielding just `c` — because no
// operator matches a concat_result on the left. Make it loud instead.
template <int W1, bool S1, int W2, bool S2, typename T>
inline void operator,(const concat_ref<W1, S1, W2, S2>&, const T&) = delete;
template <int W1, bool S1, int W2, bool S2, typename T>
inline void operator,(const T&, const concat_ref<W1, S1, W2, S2>&) = delete;

#define TAPA_INT_BASE int_base
#include "tapa/base/concat.inc"

// ── Arithmetic between tapa types ────────────────────────────────────────

namespace internal {

template <int W, bool S, typename T,
          typename D = typename to_base<std::remove_cv_t<T>>::declared>
struct mixed_result {
  using rhs = rtype<W, S, D::width, D::sign_flag>;
  using lhs = rtype<D::width, D::sign_flag, W, S>;
  // A native dividend gets the reverse operation's type. For example,
  // 1000 / i<8>(3) is an i<9> holding -179 after truncation.
  using dividend =
      std::conditional_t<integer_input<std::remove_cv_t<T>>::value, rhs, lhs>;
};

}  // namespace internal

// Template deduction ignores implicit proxy conversions. Normalize the
// operand before computing. A builtin on the left of a comparison is
// special in HLS. It reads the slice through its unsigned 64-bit conversion.
#define TAPA_INT_MIXED_OP(op, rt, left, slice)                           \
  template <int W, bool S, typename T,                                   \
            typename V = internal::integer_operand<T>>                   \
  inline auto operator op(const int_base<W, S>& a, const T& b) {         \
    using R = typename internal::mixed_result<W, S, T>::rhs::rt;         \
    return R(a op V(b));                                                 \
  }                                                                      \
  template <int W, bool S, typename T,                                   \
            typename V = internal::integer_operand<T>>                   \
  inline auto operator op(const T& a, const int_base<W, S>& b) {         \
    using R = typename internal::mixed_result<W, S, T>::left::rt;        \
    return R(V(a) op b);                                                 \
  }                                                                      \
  template <typename A, typename B, typename = typename A::slice_parent, \
            typename = typename B::slice_parent>                         \
  inline auto operator op(const A& a, const B& b) {                      \
    return a.value() op b.value();                                       \
  }                                                                      \
  template <typename A, typename T, typename = typename A::slice_parent, \
            typename = internal::enable_if_integral<T>>                  \
  inline auto operator op(const A& a, T b) {                             \
    return a.value() op internal::integer_operand<T>(b);                 \
  }                                                                      \
  template <typename T, typename B, typename = typename B::slice_parent, \
            typename = internal::enable_if_integral<T>>                  \
  inline auto operator op(T a, const B& b) {                             \
    return internal::integer_operand<T>(a) op slice;                     \
  }

// Select the same result rule for each integer operator and its mixed forms.
#define TAPA_INT_BIN_OP(op, rt, left)                    \
  TAPA_INT_MIXED_OP(op, rt, left, b.value())             \
  template <int W1, bool S1, int W2, bool S2>            \
  inline typename rtype<W1, S1, W2, S2>::rt operator op( \
      const int_base<W1, S1>& a, const int_base<W2, S2>& b)

#define TAPA_INT_LIMB_OP(op, rt, combine)                               \
  TAPA_INT_BIN_OP(op, rt, lhs) {                                        \
    using R = typename rtype<W1, S1, W2, S2>::rt;                       \
    R r;                                                                \
    r.raw().template combine(a, b);                                     \
    r.raw().trim();                                                     \
    return r;                                                           \
  }                                                                     \
  template <int W, bool S>                                              \
  inline int_base<W, S>& int_base<W, S>::operator op## = (int_base x) { \
    storage result;                                                     \
    result.template combine(*this, x);                                  \
    result.trim();                                                      \
    v_ = result;                                                        \
    return *this;                                                       \
  }

TAPA_INT_LIMB_OP(+, plus, apply<internal::limb_sum<false>>)
TAPA_INT_LIMB_OP(-, minus, apply<internal::limb_sum<true>>)
TAPA_INT_LIMB_OP(*, mult, mul_add<>)
TAPA_INT_LIMB_OP(&, logic, apply<std::bit_and<>>)
TAPA_INT_LIMB_OP(|, logic, apply<std::bit_or<>>)
TAPA_INT_LIMB_OP(^, logic, apply<std::bit_xor<>>)

#undef TAPA_INT_LIMB_OP

// HLS converts to the declared result type after the operation.
TAPA_INT_BIN_OP(/, div, dividend) {
  using C = typename rtype<W1, S1, W2, S2>::common;
  return internal::divmod<C::width, C::sign_flag>(a, b).first;
}

TAPA_INT_BIN_OP(%, mod, dividend) {
  using C = typename rtype<W1, S1, W2, S2>::common;
  return internal::divmod<C::width, C::sign_flag>(a, b).second;
}

// Shifts keep the left operand's width; a negative count shifts the other way.
TAPA_INT_BIN_OP(<<, arg1, lhs) {
  typename rtype<W1, S1, W2, S2>::arg1 r(a);
  r <<= b;
  return r;
}
TAPA_INT_BIN_OP(>>, arg1, lhs) {
  typename rtype<W1, S1, W2, S2>::arg1 r(a);
  r >>= b;
  return r;
}

#undef TAPA_INT_BIN_OP

TAPA_INT_MIXED_OP(==, predicate, lhs, static_cast<uint64_t>(b))
TAPA_INT_MIXED_OP(!=, predicate, lhs, static_cast<uint64_t>(b))
TAPA_INT_MIXED_OP(<, predicate, lhs, static_cast<uint64_t>(b))
TAPA_INT_MIXED_OP(<=, predicate, lhs, static_cast<uint64_t>(b))
TAPA_INT_MIXED_OP(>, predicate, lhs, static_cast<uint64_t>(b))
TAPA_INT_MIXED_OP(>=, predicate, lhs, static_cast<uint64_t>(b))

#undef TAPA_INT_MIXED_OP

// Floating mixing truncates the tapa operand to its 64-bit RetType first,
// then computes in the floating type (vendor behavior).
#define TAPA_INT_FLOAT_OP(op)                                               \
  template <int W, bool S, typename T,                                      \
            typename = internal::enable_if_floating<T>>                     \
  inline T operator op(const int_base<W, S>& a, T b) {                      \
    return static_cast<T>(static_cast<typename int_base<W, S>::RetType>(a)) \
        op b;                                                               \
  }                                                                         \
  template <int W, bool S, typename T,                                      \
            typename = internal::enable_if_floating<T>>                     \
  inline T operator op(T a, const int_base<W, S>& b) {                      \
    return a op static_cast<T>(                                             \
        static_cast<typename int_base<W, S>::RetType>(b));                  \
  }

TAPA_INT_FLOAT_OP(+)
TAPA_INT_FLOAT_OP(-)
TAPA_INT_FLOAT_OP(*)

#undef TAPA_INT_FLOAT_OP

}  // namespace tapa

#endif  // !TAPA_TARGET_XILINX_HLS_
