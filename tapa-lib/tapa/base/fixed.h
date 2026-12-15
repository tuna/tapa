// Fixed-point types: tapa::fixed<W, I, Q, O, N> (signed) and
// tapa::ufixed<...> (unsigned), the portable form of ap_fixed / ap_ufixed.
//
// A value is an W-bit two's-complement integer scaled by 2^-(W-I): I bits
// above the binary point (the sign bit among them when signed), W - I below.
// Either count may exceed W or go negative, as the vendor allows.
//
// Q and O say what happens when a result does not fit. Q quantizes away the
// fractional bits the target cannot hold; O then brings what is left into
// range. Both mirror the vendor's ap_q_mode / ap_o_mode exactly, including
// their default (truncate toward minus infinity, wrap around).
//
// On synthesis targets these alias the vendor types instead
// (tapa/xilinx/hls/fixed.h), the way tapa::u/i do -- fixed-point arithmetic
// is something the HLS compiler implements natively, and an emulation of it
// written in C++ would synthesize into something else entirely. The enums
// below are declared for every target so that one spelling of the mode
// arguments works in both places.

#pragma once

namespace tapa {

/// What to do with fractional bits the target cannot hold. The enumerator
/// order matches the vendor's ap_q_mode, which the Xilinx alias casts to.
enum class q_mode {
  rnd,          ///< round toward plus infinity
  rnd_zero,     ///< round toward zero
  rnd_min_inf,  ///< round toward minus infinity
  rnd_inf,      ///< round away from zero
  rnd_conv,     ///< round to nearest, ties to even
  trn,          ///< truncate toward minus infinity (the default)
  trn_zero,     ///< truncate toward zero
};

/// What to do with a value that does not fit. The enumerator order matches
/// the vendor's ap_o_mode.
enum class o_mode {
  sat,       ///< clamp to the largest representable magnitude
  sat_zero,  ///< replace with zero
  sat_sym,   ///< clamp to a range symmetric about zero
  wrap,      ///< keep the low bits (the default)
  wrap_sm,   ///< sign-magnitude wrap-around
};

}  // namespace tapa

// The self-implemented layer, exactly as in tapa/base/int.h: under the
// Xilinx target this file contributes only the enums above, and
// tapa/xilinx/hls/fixed.h aliases the vendor types.
#if !defined(TAPA_TARGET_XILINX_HLS_)

#include <algorithm>
#include <cassert>
#include <cmath>
#include <cstdint>
#include <limits>
#include <ostream>
#include <string>
#include <type_traits>

#include "tapa/base/int.h"

namespace tapa {

template <int W, int I, q_mode Q, o_mode O, int N>
class fixed;
template <int W, int I, q_mode Q, o_mode O, int N>
class ufixed;

namespace internal {

constexpr int clamp(int64_t value, int lo, int hi) {
  return value < lo ? lo : value > hi ? hi : static_cast<int>(value);
}

// Whether any bit in [0, k] is set. Beyond the width the sign bit
// repeats, so the full-width reduction already includes it.
template <int W, bool S>
inline bool any_up_to(const int_base<W, S>& x, int k) {
  if (k < 0) return false;
  if (k >= W - 1) return x.or_reduce();
  for (int li = 0; li < k / 64; ++li) {
    if (x.raw()[li]) return true;
  }
  return (x.raw()[k / 64] << (63 - k % 64)) != 0;
}

// Scale by 2^shift and round once. A negative shift already floors the
// signed result. Nearest modes agree except on an exact half.
template <int Wq, int Wm, bool Sm>
inline i<Wq> quantize(const int_base<Wm, Sm>& m, int shift, q_mode mode) {
  i<Wq> result;
  const uint32_t distance = shift < 0 ? -uint32_t(shift) : shift;
  result.raw() = shift_limbs<Wq>(m, distance, shift >= 0);
  const bool nearest = mode >= q_mode::rnd && mode <= q_mode::rnd_conv;
  if (shift >= 0 || (!nearest && mode != q_mode::trn_zero)) return result;

  const int guard = -(shift + 1);
  const bool negative = Sm && m.negative();
  if (mode == q_mode::trn_zero) {
    if (negative && any_up_to(m, guard)) ++result;
  } else if (bit_at(m, guard)) {
    // rnd_min_inf always keeps the floor on a tie.
    const bool tie_up = mode == q_mode::rnd ||
                        (mode == q_mode::rnd_zero && negative) ||
                        (mode == q_mode::rnd_inf && !negative) ||
                        (mode == q_mode::rnd_conv && result.get_bit(0));
    if (tie_up || any_up_to(m, guard - 1)) ++result;
  }
  return result;
}

// Convert a raw integer by a binary scale, retaining the low `width` bits.
// The host knows the format statically. The compiler reads it from the
// declaration and uses the same conversion when binding a constant.
template <int MaxWidth, int Wm, bool Sm>
inline auto fixed_bits(const int_base<Wm, Sm>& src, int64_t scale, int width,
                       bool sign, q_mode rounding, o_mode overflow,
                       int saturation_bits) {
  assert(width > 0 && width <= MaxWidth);
  // Hold the shifted source, target range and a rounding carry.
  constexpr int Wq = Wm + MaxWidth + 3;
  // Past the source's sign extension a further right shift cannot change a
  // rounding decision. Past the high discarded bit every retained bit is
  // zero, and only the direction of overflow still matters.
  const int shift = clamp(scale, -Wm - 1, width + 1);
  auto raw = quantize<Wq>(src, shift, rounding);
  if (overflow == o_mode::wrap && saturation_bits == 0) return raw;

  const i<Wq> one(1);
  const i<Wq> hi((one << (width - sign)) - one);
  i<Wq> lo = sign ? i<Wq>(-(one << (width - 1))) : i<Wq>(0);
  // Vitis sets the low bit of the minimum. At width one it is already set.
  if (sign && overflow == o_mode::sat_sym) lo.set_bit(0, true);
  if (raw >= lo && raw <= hi) return raw;
  if (overflow == o_mode::sat_zero) return i<Wq>(0);
  if (overflow == o_mode::sat || overflow == o_mode::sat_sym)
    return raw > hi ? hi : lo;

  const bool negative = Sm && src.get_bit(Wm - 1);
  const int kept = width - clamp(saturation_bits, 0, width);
  if (overflow == o_mode::wrap_sm) {
    const bool msb = raw.get_bit(width - 1);
    if (saturation_bits == 0) {
      if (bit_at(src, width - shift) != msb) raw = ~raw;
      return raw;
    }
    if ((saturation_bits == 1 && negative != msb) ||
        (saturation_bits > 1 && raw.get_bit(kept) == negative))
      raw = ~raw;
  }
  // Both wrapping modes pin the high saturation bits on overflow.
  if (sign) raw.set_bit(width - 1, negative);
  for (int b = kept; b < width - sign; ++b) raw.set_bit(b, !sign || !negative);
  return raw;
}

struct raw_tag {};

}  // namespace internal

/// A W-bit fixed-point value with I bits above the binary point.
///
/// @tparam W  Total bits.
/// @tparam I  Bits above the binary point, sign bit included when @p S.
/// @tparam S  Signedness.
/// @tparam Q  Quantization mode.
/// @tparam O  Overflow mode.
/// @tparam N  Saturation bits, read by AP_WRAP and AP_WRAP_SM.
template <int W, int I, bool S, q_mode Q, o_mode O, int N>
class fixed_base {
  static_assert(W > 0, "a fixed-point value needs at least one bit");
  // The vendor rejects this combination too, but at run time, with a
  // message and an abort from inside whichever conversion first hit it.
  static_assert(S || O != o_mode::wrap_sm,
                "sign-magnitude wrap needs a sign bit; an unsigned "
                "fixed-point type cannot use o_mode::wrap_sm");

 public:
  static constexpr int width = W;
  static constexpr int iwidth = I;
  static constexpr int fwidth = W - I;
  static constexpr bool is_signed = S;
  static constexpr q_mode qmode = Q;
  static constexpr o_mode omode = O;
  static constexpr int nbits = N;

  using raw_type = typename std::conditional<S, i<W>, u<W>>::type;

  /// The raw bit pattern, named as the vendor names it: the value is
  /// `V * 2^-(W - I)`.
  raw_type V;

  fixed_base() : V(0) {}
  fixed_base(internal::raw_tag, const raw_type& raw) : V(raw) {}

  template <typename T,
            std::enable_if_t<internal::is_builtin_int<T>::value, int> = 0>
  fixed_base(T x) {  // NOLINT(google-explicit-constructor)
    assign_raw(internal::integer_operand<T>(x));
  }
  fixed_base(double x) {  // NOLINT(google-explicit-constructor)
    // Non-finite values overflow in the direction of their sign bit.
    if (!std::isfinite(x)) {
      assign_raw(i<64>(std::signbit(x) ? -1 : 1), int64_t{W} + 1);
      return;
    }
    const auto [bits, shift] = internal::binary_parts(x);
    assign_raw(i<64>(bits), kScale + shift);
  }
  fixed_base(float x) : fixed_base(static_cast<double>(x)) {}  // NOLINT

  template <int W2, int I2, bool S2, q_mode Q2, o_mode O2, int N2>
  fixed_base(const fixed_base<W2, I2, S2, Q2, O2, N2>& x) {  // NOLINT
    *this = x;
  }

  template <int W2, bool S2>
  fixed_base(const int_base<W2, S2>& x) {  // NOLINT
    assign_raw(x);
  }

  template <int W2, int I2, bool S2, q_mode Q2, o_mode O2, int N2>
  fixed_base& operator=(const fixed_base<W2, I2, S2, Q2, O2, N2>& x) {
    assign_raw(x.V, kScale - W2 + I2);
    return *this;
  }

  // Without this, `x = 0` is ambiguous: converting the literal for the
  // template above and converting it for the implicit copy assignment are
  // both one user conversion. An exact match on the literal settles it.
  template <typename T, std::enable_if_t<internal::is_builtin_int<T>::value ||
                                             std::is_floating_point<T>::value,
                                         int> = 0>
  fixed_base& operator=(T x) {
    return *this = fixed_base(x);
  }

  /// Round the scaled value once, to the destination precision.
  double to_double() const { return to_floating<double>(); }
  float to_float() const { return to_floating<float>(); }
  /// Truncated toward zero, like a C++ cast of the exact value -- and like
  /// the vendor's, which does the same whatever the type's own Q mode says.
  /// Except where the vendor's own result overflows, as hardware's does: a
  /// signed type with no integer bits (I <= 0) builds the part in one signed
  /// bit, so a negative value gives -1.
  int64_t to_int64() const {
    if constexpr (I <= 0) {
      return S && V.get_bit(W - 1) ? -1 : 0;
    } else {
      return internal::quantize<64>(V, I - W, q_mode::trn_zero).to_int64();
    }
  }
  /// An `int`, as the vendor's: the integer part's low 32 bits.
  int to_int() const { return static_cast<int>(to_int64()); }
  uint64_t to_uint64() const { return static_cast<uint64_t>(to_int64()); }
  int length() const { return W; }
  /// The vendor's text of the value: radix 2, 8, 10 or 16, signed by
  /// default as the type is (see the definition below).
  std::string to_string(int radix = 2, bool sign = S) const;

#define TAPA_FIXED_COMPOUND(op)              \
  template <typename T>                      \
  fixed_base& operator op## = (const T& x) { \
    return *this = *this op x;               \
  }
  TAPA_FIXED_COMPOUND(+)
  TAPA_FIXED_COMPOUND(-)
  TAPA_FIXED_COMPOUND(*)
  TAPA_FIXED_COMPOUND(/)
#undef TAPA_FIXED_COMPOUND

  /// Adds or subtracts 1 as the vendor does: through `+=` or `-=` with a
  /// one of `W - I + 1` unsigned bits, so the type's own quantization and
  /// overflow modes apply.
  fixed_base& operator++() { return *this += one(); }
  fixed_base& operator--() { return *this -= one(); }
  fixed_base operator++(int) {
    const fixed_base old(*this);
    ++*this;
    return old;
  }
  fixed_base operator--(int) {
    const fixed_base old(*this);
    --*this;
    return old;
  }

  /// Bit and slice access on the raw pattern, as on the vendor type.
  bool get_bit(int idx) const { return V.get_bit(idx); }
  bit_ref<W, S> operator[](int idx) & { return V[idx]; }
  bool operator[](int idx) const& { return V.get_bit(idx); }
  range_ref<W, S> operator()(int hi, int lo) & { return V(hi, lo); }
  u<W> operator()(int hi, int lo) const& { return V(hi, lo); }
  range_ref<W, S> range(int hi, int lo) & { return V(hi, lo); }
  u<W> range(int hi, int lo) const& { return V(hi, lo); }

  bool is_zero() const { return V.is_zero(); }
  bool operator!() const { return V.is_zero(); }

 private:
  static auto one() {
    return fixed_base<fwidth + 1, 1, false, q_mode::trn, o_mode::wrap, 0>(1);
  }
  static constexpr int64_t kScale = int64_t{W} - I;

  template <typename F>
  F to_floating() const {
    using format = std::numeric_limits<F>;
    // The least subnormal unit sets a floor on the rounding position.
    constexpr int64_t min_shift =
        kScale + format::min_exponent - format::digits;
    if constexpr (W <= 64 && min_shift <= 0) {
      return std::ldexp(static_cast<F>(V), -kScale);
    } else {
      // A full-width integer can overflow before scaling. Keep just the
      // significand and its rounding carry, then restore the binary point.
      const u<W> magnitude(V.magnitude());
      const int bits = internal::bit_width(magnitude.raw());
      const int shift =
          std::max(bits - format::digits, internal::clamp(min_shift, 0, W + 1));
      const auto rounded =
          internal::quantize<64>(magnitude, -shift, q_mode::rnd_conv);
      const F result = std::ldexp(static_cast<F>(rounded), shift - kScale);
      return S && V.negative() ? -result : result;
    }
  }

  template <int W2, bool S2>
  void assign_raw(const int_base<W2, S2>& src, int64_t scale = kScale) {
    V = internal::fixed_bits<W>(src, scale, W, S, Q, O, N);
  }
};

/// Signed fixed-point, the portable ap_fixed.
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class fixed : public fixed_base<W, I, true, Q, O, N> {
 public:
  using base = fixed_base<W, I, true, Q, O, N>;
  using base::base;
  using base::operator=;
  fixed() = default;
  fixed(const base& x) : base(x) {}  // NOLINT(google-explicit-constructor)
};

/// Unsigned fixed-point, the portable ap_ufixed.
template <int W, int I, q_mode Q = q_mode::trn, o_mode O = o_mode::wrap,
          int N = 0>
class ufixed : public fixed_base<W, I, false, Q, O, N> {
 public:
  using base = fixed_base<W, I, false, Q, O, N>;
  using base::base;
  using base::operator=;
  ufixed() = default;
  ufixed(const base& x) : base(x) {}  // NOLINT(google-explicit-constructor)
};

namespace internal {

// The integer operations already determine the width and sign of the exact
// result. Restore its binary point with the default modes, without quantizing.
template <int F, typename Raw>
inline auto with_fraction(const Raw& bits) {
  constexpr int w = Raw::width;
  using result =
      std::conditional_t<Raw::sign_flag, fixed<w, w - F>, ufixed<w, w - F>>;
  return result(raw_tag{}, bits);
}

enum class alignment { arithmetic, compare_left, compare_right };

// Widen only the operand with fewer fractional bits. Arithmetic aligns raw
// bits. HLS comparisons keep the operand's modes (including symmetric
// saturation) and give the left operand an extra integer bit if widened.
template <int F, alignment Mode = alignment::arithmetic, int W, int I, bool S,
          q_mode Q, o_mode O, int N>
inline decltype(auto) aligned(const fixed_base<W, I, S, Q, O, N>& x) {
  constexpr int shift = F - (W - I);
  if constexpr (shift == 0) {
    return (x.V);
  } else if constexpr (Mode == alignment::arithmetic) {
    using raw = std::conditional_t<S, i<W + shift>, u<W + shift>>;
    return raw(x.V) << shift;
  } else {
    constexpr int guard = Mode == alignment::compare_left;
    return fixed_base<W + shift + guard, I + guard, S, Q, O, N>(x).V;
  }
}

}  // namespace internal

#define TAPA_FIXED_BINARY_ARITH(op)                                        \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2, \
            int I2, bool S2, q_mode Q2, o_mode O2, int N2>                 \
  inline auto operator op(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,   \
                          const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) { \
    constexpr int f = std::max(W1 - I1, W2 - I2);                          \
    return internal::with_fraction<f>(internal::aligned<f>(lhs)            \
                                          op internal::aligned<f>(rhs));   \
  }

TAPA_FIXED_BINARY_ARITH(+)
TAPA_FIXED_BINARY_ARITH(-)
#undef TAPA_FIXED_BINARY_ARITH

template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2, int I2,
          bool S2, q_mode Q2, o_mode O2, int N2>
inline auto operator*(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,
                      const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {
  return internal::with_fraction<(W1 - I1) + (W2 - I2)>(lhs.V * rhs.V);
}

// The quotient retains the dividend's fractional bits. A negative
// fractional width in the divisor moves the binary point instead of
// shifting the dividend right and losing low bits.
template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2, int I2,
          bool S2, q_mode Q2, o_mode O2, int N2>
inline auto operator/(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,
                      const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {
  constexpr int f1 = W1 - I1;
  constexpr int f2 = W2 - I2;
  // HLS promotes the scaled raw dividend and the original divisor before
  // division. Widening both to a signed type would change the quotient.
  return internal::with_fraction<f1 - std::min(f2, 0)>(
      internal::aligned<f1 + std::max(f2, 0)>(lhs) / rhs.V);
}

template <int W, int I, bool S, q_mode Q, o_mode O, int N>
inline auto operator-(const fixed_base<W, I, S, Q, O, N>& x) {
  return internal::with_fraction<W - I>(decltype(x.V)(0) - x.V);
}

namespace internal {

// An operand that is not fixed-point, seen as one. The vendor widens
// `ufixed<32,8> * 2` as if the 2 were a 32-bit SIGNED value with 32 integer
// bits -- the width of the C type, not of the literal -- and an ap_uint<4>
// as a 4-bit unsigned one. Same rule here, so the result widths agree.
template <int W, bool S>
inline fixed_base<W, W, S, q_mode::trn, o_mode::wrap, 0> as_fixed(
    const int_base<W, S>& value) {
  return {raw_tag{}, value};
}

template <typename T, typename = enable_if_integral<T>>
inline auto as_fixed(T value) {
  return as_fixed(integer_operand<T>(value));
}

}  // namespace internal

// Arithmetic and comparisons share the integer's width and sign.
// Only division needs a separate overload for a builtin left operand.
#define TAPA_FIXED_MIXED_OP(op, lhs_too)                                 \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T> \
  inline auto operator op(const fixed_base<W, I, S, Q, O, N>& lhs,       \
                          const T& rhs)                                  \
      ->decltype(lhs op internal::as_fixed(rhs)) {                       \
    return lhs op internal::as_fixed(rhs);                               \
  }                                                                      \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T, \
            std::enable_if_t<(lhs_too), int> = 0>                        \
  inline auto operator op(const T& lhs,                                  \
                          const fixed_base<W, I, S, Q, O, N>& rhs)       \
      ->decltype(internal::as_fixed(lhs) op rhs) {                       \
    return internal::as_fixed(lhs) op rhs;                               \
  }

TAPA_FIXED_MIXED_OP(+, true)
TAPA_FIXED_MIXED_OP(-, true)
TAPA_FIXED_MIXED_OP(*, true)
TAPA_FIXED_MIXED_OP(/, !internal::is_builtin_int<T>::value)

// A plain integer dividend: the vendor types the quotient as if the integer
// were the divisor. The raw quotient converts to that type, so
// `1 / fixed<12, 6>(0.25)` is a `fixed<13, 7>`, holding 4.
template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,
          std::enable_if_t<internal::is_builtin_int<T>::value, int> = 0>
inline auto operator/(T lhs, const fixed_base<W, I, S, Q, O, N>& rhs) {
  const auto dividend = internal::as_fixed(lhs);
  return decltype(rhs / dividend)(dividend / rhs);
}

// Only floating comparisons use double. Converting integral operands
// through double would lose bits beyond the mantissa.
#define TAPA_FIXED_COMPARE(op)                                              \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2,  \
            int I2, bool S2, q_mode Q2, o_mode O2, int N2>                  \
  inline bool operator op(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,    \
                          const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {  \
    constexpr int f = std::max(W1 - I1, W2 - I2);                           \
    using internal::alignment;                                              \
    return internal::aligned<f, alignment::compare_left>(lhs)               \
        op internal::aligned<f, alignment::compare_right>(rhs);             \
  }                                                                         \
  TAPA_FIXED_MIXED_OP(op, true)                                             \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,    \
            typename = internal::enable_if_floating<T>>                     \
  inline bool operator op(const fixed_base<W, I, S, Q, O, N>& lhs, T rhs) { \
    return lhs.to_double() op static_cast<double>(rhs);                     \
  }                                                                         \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,    \
            typename = internal::enable_if_floating<T>>                     \
  inline bool operator op(T lhs, const fixed_base<W, I, S, Q, O, N>& rhs) { \
    return static_cast<double>(lhs) op rhs.to_double();                     \
  }

TAPA_FIXED_COMPARE(==)
TAPA_FIXED_COMPARE(!=)
TAPA_FIXED_COMPARE(<)
TAPA_FIXED_COMPARE(<=)
TAPA_FIXED_COMPARE(>)
TAPA_FIXED_COMPARE(>=)
#undef TAPA_FIXED_COMPARE
#undef TAPA_FIXED_MIXED_OP

// The vendor's ap_fixed text (Vitis 2025.2), quirks included.
//
// `to_string` prints, for a negative value when `sign`, '-' and then its
// magnitude, else the bit pattern sign-extended by one bit. The integer
// part is that of an ap_uint<I + 1> (tapa::u<I + 1>, prefix and leading
// '0' digit included), or the radix prefix and "0" when I <= 0. A nonzero
// fraction follows a '.': in decimal its exact digits, else every one of
// its W - I bits, grouped from the top, the last group padded with zero
// bits, and hex ending in "p0". Radix 2 is signed like any other.
template <int W, int I, bool S, q_mode Q, o_mode O, int N>
inline std::string fixed_base<W, I, S, Q, O, N>::to_string(int radix,
                                                           bool sign) const {
  const auto format = internal::text_radix(radix);
  assert(format.base() == radix && "to_string radix must be 2, 8, 10, or 16");
  const bool minus = sign && S && V.get_bit(W - 1);
  i<W + 1> value(V);
  if (minus) value = i<W + 1>(-value);
  const u<W + 1> pattern(value);
  std::string text = minus ? "-" : "";
  // A negative fractional width shifts the W + 1 bits left, discarding
  // any overflow at that width before the whole part widens.
  u<std::max(I, 0) + 1> whole;
  if constexpr (I > 0) whole = pattern >> (W - I);
  text += internal::vendor_text(whole, format, false);
  constexpr int F = std::max(W - I, 1);
  // Sign-extended: an unsigned fraction of a negative value wraps.
  const u<F> fraction = W - I > 0 ? u<F>(value) : u<F>(0);
  if (fraction.is_zero()) return text;
  text += '.';
  if (!format.bits) {
    // Every binary fraction has a finite decimal expansion.
    u<F + 4> rest(fraction);
    while (!rest.is_zero()) {
      const u<F + 4> times10(rest * 10u);
      text += char('0' + (times10 >> F).to_uint64());
      rest = u<F + 4>(u<F>(times10));
    }
    return text;
  }
  internal::append_digits(text, fraction, F - 1, format.bits,
                          /*uppercase=*/false);
  if (radix == 16) text += "p0";
  return text;
}

namespace internal {

// The vendor rounds the exact decimal text to significant digits. Keep
// the decimal point's position separately while trimming and formatting.
inline std::string vendor_precision(std::string text,
                                    std::streamsize precision) {
  const size_t sign = !text.empty() && text.front() == '-';
  auto first = text.find_first_not_of("-0.");
  // The vendor reads past "-0" and past the last digit at precision 0.
  if (first == std::string::npos || precision <= 0) return sign ? "-0" : "0";

  const auto keep = static_cast<size_t>(precision);
  const auto last = text.find_last_not_of("0.");
  auto point = text.find('.');
  if (point == std::string::npos) point = text.size();
  // With significant digits on both sides the vendor counts the point
  // even when the rounding digit would fall in the integer part.
  const auto cut = first + keep + (first < point && point < last);
  if (cut > last && first <= point + 4) return text;

  bool carry = cut <= last && text[cut] >= '5';
  for (size_t i = cut; carry && i > sign;) {
    char& digit = text[--i];
    if (digit == '.') continue;
    carry = digit == '9';
    digit = carry ? '0' : digit + 1;
  }
  if (carry) {
    text.insert(sign, 1, '1');
    ++point;
  }

  text.erase(point, 1);
  first = text.find_first_not_of("-0");
  if (first + keep < text.size()) text.resize(first + keep);
  text.erase(text.find_last_not_of('0') + 1);
  if (text.size() <= point) {
    if (point - sign <= keep) {
      text.resize(point, '0');
      return text;
    }
  } else if (text.compare(point, 4, "0000") != 0) {
    text.insert(point, 1, '.');
    return text;
  }

  // Scientific notation for long integers and four leading fractional zeros.
  auto exponent = static_cast<int64_t>(point) - static_cast<int64_t>(first) - 1;
  text.erase(sign, first - sign);
  if (text.size() > sign + 1) text.insert(sign + 1, 1, '.');
  if (exponent != 0) {
    text += exponent < 0 ? "e-" : "e+";
    if (exponent < 0) exponent = -exponent;
    if (exponent < 10) text += '0';
    text += std::to_string(exponent);
  }
  return text;
}

}  // namespace internal

// The vendor's ostream text: the decimal `to_string` reduced to the
// stream's precision and padded to its width with its fill character, as
// the vendor pads (the first fill character takes the stream's width
// itself). Like the vendor's, it ignores the basefield.
template <int W, int I, bool S, q_mode Q, o_mode O, int N>
inline std::ostream& operator<<(std::ostream& os,
                                const fixed_base<W, I, S, Q, O, N>& x) {
  const unsigned width = static_cast<unsigned>(os.width());
  const char fill = os.fill();
  const std::string text =
      internal::vendor_precision(x.to_string(10, S), os.precision());
  if (width > text.size()) {
    for (unsigned k = 0; k < width - text.size(); ++k) os << fill;
  }
  return os << text;
}

}  // namespace tapa

#endif  // !defined(TAPA_TARGET_XILINX_HLS_)
