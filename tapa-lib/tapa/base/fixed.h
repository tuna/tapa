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

#include <cassert>
#include <climits>
#include <cmath>
#include <cstdint>
#include <ostream>
#include <string>
#include <type_traits>
#include <utility>

#include "tapa/base/int.h"

namespace tapa {

template <int W, int I, q_mode Q, o_mode O, int N>
class fixed;
template <int W, int I, q_mode Q, o_mode O, int N>
class ufixed;

namespace internal {

constexpr int imax(int a, int b) { return a > b ? a : b; }
constexpr int imin(int a, int b) { return a < b ? a : b; }

constexpr int clamp(int64_t value, int lo, int hi) {
  return value < lo ? lo : value > hi ? hi : static_cast<int>(value);
}

// Bit `k` of the infinite two's-complement extension of `x`: above the
// stored width every bit repeats the sign, which is zero when unsigned.
template <int W, bool S>
inline bool bit_at(const int_base<W, S>& x, int k) {
  if (k < 0) return false;
  if (k < W) return x.get_bit(k);
  return S && x.get_bit(W - 1);
}

// Whether any of bits [0, k] is set, with the same extension.
template <int W, bool S>
inline bool any_up_to(const int_base<W, S>& x, int k) {
  if (k < 0) return false;
  if (k >= W && S && x.get_bit(W - 1)) return true;
  const int top = imin(k, W - 1);
  for (int b = 0; b <= top; ++b) {
    if (x.get_bit(b)) return true;
  }
  return false;
}

/// The exact multiplier of a value under a new scale: given `m` whose value
/// is m * 2^-fs, the integer q whose value q * 2^-ft is what mode @p q_arg
/// makes of it. Returned wide and unbounded -- the range is O's business.
template <int Wq, int Wm, bool Sm>
inline i<Wq> quantize(const int_base<Wm, Sm>& m, int fs, int ft, q_mode q_arg) {
  const int s = fs - ft;
  const i<Wq> wide(m);
  if (s <= 0) return i<Wq>(wide << (-s));

  // An arithmetic shift right floors, which is AP_TRN itself; every other
  // mode is that plus a carry decided by the bit below the new LSB (`qb`)
  // and whether anything below THAT is set (`r`).
  const i<Wq> trunc(wide >> imin(s, Wq - 1));
  const bool sign = Sm && m.get_bit(Wm - 1);
  const bool qb = bit_at(m, s - 1);
  const bool r = any_up_to(m, s - 2);
  bool inc = false;
  switch (q_arg) {
    case q_mode::trn:
      inc = false;
      break;
    case q_mode::rnd:
      inc = qb;
      break;
    case q_mode::rnd_zero:
      inc = qb && (sign || r);
      break;
    case q_mode::rnd_min_inf:
      inc = qb && r;
      break;
    case q_mode::rnd_inf:
      inc = qb && (!sign || r);
      break;
    case q_mode::rnd_conv:
      inc = qb && (trunc.get_bit(0) || r);
      break;
    case q_mode::trn_zero:
      inc = sign && (qb || r);
      break;
  }
  return inc ? i<Wq>(trunc + i<Wq>(1)) : trunc;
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
  auto raw = quantize<Wq>(src, 0, shift, rounding);
  if (overflow == o_mode::wrap && saturation_bits == 0) return raw;

  const i<Wq> one(1);
  const i<Wq> hi((one << (width - sign)) - one);
  i<Wq> lo = sign ? i<Wq>(-(one << (width - 1))) : i<Wq>(0);
  if (sign && overflow == o_mode::sat_sym) lo = lo + one;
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

// Result types of mixed fixed-point arithmetic, term for term the vendor's
// RType: widths widen so a sum or product is exact, and every result
// carries the DEFAULT quantization and overflow modes, not the operands'.
template <int W1, int I1, bool S1, int W2, int I2, bool S2>
struct frtype {
  static constexpr int kF1 = W1 - I1;
  static constexpr int kF2 = W2 - I2;
  static constexpr int kI =
      imax(I1 + ((S2 && !S1) ? 1 : 0), I2 + ((S1 && !S2) ? 1 : 0));
  static constexpr int kF = imax(kF1, kF2);
  static constexpr bool kS = S1 || S2;

  template <int W, int I, bool S>
  using kind = typename std::conditional<
      S, fixed<W, I, q_mode::trn, o_mode::wrap, 0>,
      ufixed<W, I, q_mode::trn, o_mode::wrap, 0>>::type;

  using mult = kind<W1 + W2, I1 + I2, kS>;
  using plus = kind<kI + 1 + kF, kI + 1, kS>;
  using minus = kind<kI + 1 + kF, kI + 1, true>;
  using div = kind<S2 + W1 + imax(kF2, 0), S2 + I1 + kF2, kS>;
};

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
            typename std::enable_if<std::is_integral<T>::value, int>::type = 0>
  fixed_base(T x) {  // NOLINT(google-explicit-constructor)
    using integer = std::conditional_t<std::is_signed<T>::value, i<64>, u<64>>;
    assign_raw(integer(x));
  }
  fixed_base(double x) {  // NOLINT(google-explicit-constructor)
    // A finite double is an exact 53-bit integer times a power of two.
    // Non-finite values overflow in the direction of their sign bit.
    if (!std::isfinite(x)) {
      assign_raw(i<64>(std::signbit(x) ? -1 : 1), int64_t{W} + 1);
      return;
    }
    int exp = 0;
    const double mant = std::frexp(x, &exp);
    const int64_t bits = static_cast<int64_t>(std::ldexp(mant, 53));
    assign_raw(i<64>(bits), kScale + exp - 53);
  }
  fixed_base(float x) : fixed_base(static_cast<double>(x)) {}  // NOLINT

  template <int W2, int I2, bool S2, q_mode Q2, o_mode O2, int N2>
  fixed_base(const fixed_base<W2, I2, S2, Q2, O2, N2>& x) {  // NOLINT
    assign_raw(x.V, kScale - W2 + I2);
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
  template <typename T, typename std::enable_if<std::is_arithmetic<T>::value,
                                                int>::type = 0>
  fixed_base& operator=(T x) {
    *this = fixed_base(x);
    return *this;
  }

  /// The exact value as a double, which loses bits beyond the mantissa the
  /// same way the vendor's does.
  double to_double() const { return std::ldexp(V.to_double(), -(W - I)); }
  float to_float() const { return static_cast<float>(to_double()); }
  /// Truncated toward zero, like a C++ cast of the exact value -- and like
  /// the vendor's, which does the same whatever the type's own Q mode says.
  /// Except where the vendor's own result overflows, as hardware's does: a
  /// signed type with no integer bits (I <= 0) builds the part in one signed
  /// bit, so a negative value gives -1.
  int64_t to_int64() const {
    if constexpr (I <= 0) {
      return S && V.get_bit(W - 1) ? -1 : 0;
    } else {
      return static_cast<int64_t>(internal::quantize<internal::imax(W, 64) + 2>(
          V, W - I, 0, q_mode::trn_zero));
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
    *this = *this op x;                      \
    return *this;                            \
  }
  TAPA_FIXED_COMPOUND(+)
  TAPA_FIXED_COMPOUND(-)
  TAPA_FIXED_COMPOUND(*)
  TAPA_FIXED_COMPOUND(/)
#undef TAPA_FIXED_COMPOUND

  /// Adds or subtracts 1 as the vendor does: through `+=` or `-=` with a
  /// one of `W - I + 1` unsigned bits, so the type's own quantization and
  /// overflow modes apply.
  fixed_base& operator++() {
    *this += fixed_base<W - I + 1, 1, false, q_mode::trn, o_mode::wrap, 0>(1);
    return *this;
  }
  fixed_base& operator--() {
    *this -= fixed_base<W - I + 1, 1, false, q_mode::trn, o_mode::wrap, 0>(1);
    return *this;
  }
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
  static constexpr int64_t kScale = int64_t{W} - I;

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

// Both operands rescaled to a common fractional width in one wide integer,
// which is where every exact arithmetic result is computed.
template <int Wr, int Fr, int W, int I, bool S, q_mode Q, o_mode O, int N>
inline i<Wr> aligned(const fixed_base<W, I, S, Q, O, N>& x) {
  return i<Wr>(i<Wr>(x.V) << (Fr - (W - I)));
}

template <typename Result, int Wr>
inline Result from_wide(const i<Wr>& raw) {
  return Result(raw_tag{}, typename Result::raw_type(raw));
}

}  // namespace internal

#define TAPA_FIXED_BINARY_ARITH(op, member)                                   \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2,    \
            int I2, bool S2, q_mode Q2, o_mode O2, int N2>                    \
  inline typename internal::frtype<W1, I1, S1, W2, I2, S2>::member            \
  operator op(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,                  \
              const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {                \
    using result = typename internal::frtype<W1, I1, S1, W2, I2, S2>::member; \
    constexpr int kFr = result::fwidth;                                       \
    constexpr int kWr = result::width + 2;                                    \
    return internal::from_wide<result>(i<kWr>(internal::aligned<kWr, kFr>(    \
        lhs) op internal::aligned<kWr, kFr>(rhs)));                           \
  }

TAPA_FIXED_BINARY_ARITH(+, plus)
TAPA_FIXED_BINARY_ARITH(-, minus)
#undef TAPA_FIXED_BINARY_ARITH

// The product is exact in W1 + W2 bits with F1 + F2 fractional ones, so the
// raw patterns multiply directly with no rescaling at all.
template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2, int I2,
          bool S2, q_mode Q2, o_mode O2, int N2>
inline typename internal::frtype<W1, I1, S1, W2, I2, S2>::mult operator*(
    const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,
    const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {
  using result = typename internal::frtype<W1, I1, S1, W2, I2, S2>::mult;
  constexpr int kWr = W1 + W2 + 2;
  return internal::from_wide<result>(i<kWr>(i<kWr>(lhs.V) * i<kWr>(rhs.V)));
}

// Division scales the dividend up by the divisor's fractional width and
// then divides the raw patterns, truncating toward zero -- the vendor does
// exactly this, and the result width is chosen so it is exact.
template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2, int I2,
          bool S2, q_mode Q2, o_mode O2, int N2>
inline typename internal::frtype<W1, I1, S1, W2, I2, S2>::div operator/(
    const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,
    const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {
  using result = typename internal::frtype<W1, I1, S1, W2, I2, S2>::div;
  constexpr int kF2 = W2 - I2;
  constexpr int kWr = W1 + internal::imax(kF2, 0) + W2 + 3;
  const i<kWr> num(i<kWr>(lhs.V) << internal::imax(kF2, 0));
  const i<kWr> den(rhs.V);
  return internal::from_wide<result>(i<kWr>(num / den));
}

// The vendor compares by widening whichever operand has the coarser
// fractional width and then comparing the RAW integers. Transcribed rather
// than reasoned about: comparing the exact values instead would be more
// sensible and would not be what a design synthesizes to.
#define TAPA_FIXED_COMPARE(op)                                                 \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, int W2,     \
            int I2, bool S2, q_mode Q2, o_mode O2, int N2>                     \
  inline bool operator op(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,       \
                          const fixed_base<W2, I2, S2, Q2, O2, N2>& rhs) {     \
    constexpr int kF1 = W1 - I1;                                               \
    constexpr int kF2 = W2 - I2;                                               \
    if constexpr (kF1 == kF2) {                                                \
      return lhs.V op rhs.V;                                                   \
    } else if constexpr (kF1 > kF2) {                                          \
      return lhs                                                               \
          .V op fixed_base<internal::imax(W2 + kF1 - kF2, 1), I2, S2, Q2, O2,  \
                           N2>(rhs)                                            \
          .V;                                                                  \
    } else {                                                                   \
      return fixed_base<internal::imax(W1 + kF2 - kF1 + 1, 1), I1 + 1, S1, Q1, \
                        O1, N1>(lhs)                                           \
          .V op rhs.V;                                                         \
    }                                                                          \
  }

TAPA_FIXED_COMPARE(==)
TAPA_FIXED_COMPARE(!=)
TAPA_FIXED_COMPARE(<)
TAPA_FIXED_COMPARE(<=)
TAPA_FIXED_COMPARE(>)
TAPA_FIXED_COMPARE(>=)
#undef TAPA_FIXED_COMPARE

template <int W, int I, bool S, q_mode Q, o_mode O, int N>
inline typename internal::frtype<W, I, S, W, I, S>::minus operator-(
    const fixed_base<W, I, S, Q, O, N>& x) {
  using result = typename internal::frtype<W, I, S, W, I, S>::minus;
  constexpr int kWr = result::width + 2;
  return internal::from_wide<result>(i<kWr>(-i<kWr>(x.V)));
}

namespace internal {

// An operand that is not fixed-point, seen as one. The vendor widens
// `ufixed<32,8> * 2` as if the 2 were a 32-bit SIGNED value with 32 integer
// bits -- the width of the C type, not of the literal -- and an ap_uint<4>
// as a 4-bit unsigned one. Same rule here, so the result widths agree.
template <typename T, typename = void>
struct as_fixed {};

template <typename T>
struct as_fixed<T, typename std::enable_if<std::is_integral<T>::value>::type> {
  // The vendor widens bool as a 1-bit unsigned value, not an 8-bit one.
  static constexpr int kW =
      std::is_same<T, bool>::value ? 1 : static_cast<int>(sizeof(T)) * CHAR_BIT;
  using type = fixed_base<kW, kW, std::is_signed<T>::value, q_mode::trn,
                          o_mode::wrap, 0>;
};

template <int W>
struct as_fixed<u<W>> {
  using type = fixed_base<W, W, false, q_mode::trn, o_mode::wrap, 0>;
};

template <int W>
struct as_fixed<i<W>> {
  using type = fixed_base<W, W, true, q_mode::trn, o_mode::wrap, 0>;
};

}  // namespace internal

// Arithmetic against a plain integer or a tapa::u/i, in either order;
// `lhs_too` says which of them may be the left operand.
#define TAPA_FIXED_MIXED_ARITH(op, lhs_too)                                    \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, typename T, \
            typename U = typename internal::as_fixed<T>::type>                 \
  inline auto operator op(const fixed_base<W1, I1, S1, Q1, O1, N1>& lhs,       \
                          const T& rhs)                                        \
      ->decltype(lhs op std::declval<const U&>()) {                            \
    return lhs op U(rhs);                                                      \
  }                                                                            \
  template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, typename T, \
            typename U = typename internal::as_fixed<T>::type,                 \
            typename std::enable_if<(lhs_too), int>::type = 0>                 \
  inline auto operator op(const T& lhs,                                        \
                          const fixed_base<W1, I1, S1, Q1, O1, N1>& rhs)       \
      ->decltype(std::declval<const U&>() op rhs) {                            \
    return U(lhs) op rhs;                                                      \
  }

TAPA_FIXED_MIXED_ARITH(+, true)
TAPA_FIXED_MIXED_ARITH(-, true)
TAPA_FIXED_MIXED_ARITH(*, true)
// A plain integer dividend is below.
TAPA_FIXED_MIXED_ARITH(/, !std::is_integral<T>::value)
#undef TAPA_FIXED_MIXED_ARITH

// A plain integer dividend: the vendor types the quotient as if the integer
// were the divisor, `frtype<fixed, integer>::div`, and synthesis uses the
// same declaration, so the exact quotient truncates into it: `1 /
// fixed<12, 6>(0.25)` is a `fixed<13, 7>`, holding 4.
template <int W1, int I1, bool S1, q_mode Q1, o_mode O1, int N1, typename T,
          typename std::enable_if<std::is_integral<T>::value, int>::type = 0,
          typename U = typename internal::as_fixed<T>::type,
          typename R = typename internal::frtype<W1, I1, S1, U::width,
                                                 U::iwidth, U::is_signed>::div>
inline R operator/(T lhs, const fixed_base<W1, I1, S1, Q1, O1, N1>& rhs) {
  return R(U(lhs) / rhs);
}

// Comparison against a plain number: the vendor declares an overload per
// integral C type that wraps the operand as a fixed-point of that type's
// width and compares raw integers EXACTLY, plus a double overload for
// floating operands. Mirror both: integral goes through as_fixed (the
// double path loses bits past the 53-bit mantissa and flips comparisons
// against int64 literals), floating goes through double.
#define TAPA_FIXED_NATIVE_COMPARE(op)                                        \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,     \
            typename std::enable_if<std::is_integral<T>::value, int>::type = \
                0>                                                           \
  inline bool operator op(const fixed_base<W, I, S, Q, O, N>& lhs, T rhs) {  \
    return lhs op typename internal::as_fixed<T>::type(rhs);                 \
  }                                                                          \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,     \
            typename std::enable_if<std::is_integral<T>::value, int>::type = \
                0>                                                           \
  inline bool operator op(T lhs, const fixed_base<W, I, S, Q, O, N>& rhs) {  \
    return typename internal::as_fixed<T>::type(lhs) op rhs;                 \
  }                                                                          \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,     \
            typename std::enable_if<std::is_floating_point<T>::value,        \
                                    int>::type = 0>                          \
  inline bool operator op(const fixed_base<W, I, S, Q, O, N>& lhs, T rhs) {  \
    return lhs.to_double() op static_cast<double>(rhs);                      \
  }                                                                          \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, typename T,     \
            typename std::enable_if<std::is_floating_point<T>::value,        \
                                    int>::type = 0>                          \
  inline bool operator op(T lhs, const fixed_base<W, I, S, Q, O, N>& rhs) {  \
    return static_cast<double>(lhs) op rhs.to_double();                      \
  }

TAPA_FIXED_NATIVE_COMPARE(==)
TAPA_FIXED_NATIVE_COMPARE(!=)
TAPA_FIXED_NATIVE_COMPARE(<)
TAPA_FIXED_NATIVE_COMPARE(<=)
TAPA_FIXED_NATIVE_COMPARE(>)
TAPA_FIXED_NATIVE_COMPARE(>=)
#undef TAPA_FIXED_NATIVE_COMPARE

// Against a tapa::u/i, through the fixed-point path rather than through
// double: no precision is lost and the widths are already comparable.
#define TAPA_FIXED_INT_COMPARE(op)                                            \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, int W2, bool S2> \
  inline bool operator op(const fixed_base<W, I, S, Q, O, N>& lhs,            \
                          const int_base<W2, S2>& rhs) {                      \
    return lhs op typename internal::as_fixed<                                \
        typename std::conditional<S2, i<W2>, u<W2>>::type>::type(rhs);        \
  }                                                                           \
  template <int W, int I, bool S, q_mode Q, o_mode O, int N, int W2, bool S2> \
  inline bool operator op(const int_base<W2, S2>& lhs,                        \
                          const fixed_base<W, I, S, Q, O, N>& rhs) {          \
    return typename internal::as_fixed<                                       \
        typename std::conditional<S2, i<W2>, u<W2>>::type>::type(lhs) op rhs; \
  }

TAPA_FIXED_INT_COMPARE(==)
TAPA_FIXED_INT_COMPARE(!=)
TAPA_FIXED_INT_COMPARE(<)
TAPA_FIXED_INT_COMPARE(<=)
TAPA_FIXED_INT_COMPARE(>)
TAPA_FIXED_INT_COMPARE(>=)
#undef TAPA_FIXED_INT_COMPARE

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
  switch (radix) {
    case 2:
    case 8:
    case 10:
    case 16:
      break;
    default:
      assert(false && "to_string radix must be 2, 8, 10, or 16");
      radix = 10;
  }
  const bool minus = sign && S && V.get_bit(W - 1);
  i<W + 1> value(V);
  if (minus) value = i<W + 1>(-value);
  const u<W + 1> pattern(value);
  std::string text = minus ? "-" : "";
  if constexpr (I > 0) {
    u<I + 1> whole;
    if constexpr (W - I >= 0) {
      whole = u<I + 1>(pattern >> (W - I));
    } else {
      // With I > W the vendor reads its range [W - I, W] of the W + 1 bits
      // as the pattern shifted up and cut back to W + 1 bits.
      whole = u<I + 1>(u<W + 1>(pattern << (I - W)));
    }
    text += internal::vendor_text(whole, radix, false);
  } else {
    text += radix == 16 ? "0x0" : radix == 8 ? "0o0" : radix == 2 ? "0b0" : "0";
  }
  constexpr int F = W - I > 1 ? W - I : 1;
  // Sign-extended: an unsigned fraction of a negative value wraps.
  const u<F> fraction = W - I > 0 ? u<F>(value) : u<F>(0);
  if (fraction.is_zero()) return text;
  text += '.';
  if (radix == 10) {
    // Every binary fraction has a finite decimal expansion.
    u<F + 4> rest(fraction);
    while (!rest.is_zero()) {
      const u<F + 4> times10(rest * 10u);
      text += char('0' + (times10 >> F).to_uint64());
      rest = u<F + 4>(u<F>(times10));
    }
    return text;
  }
  const int step = radix == 16 ? 4 : radix == 8 ? 3 : 1;
  for (int top = F - 1; top >= 0; top -= step) {
    unsigned digit = 0;
    for (int b = top; b > top - step; --b) {
      digit = digit * 2 + (b >= 0 && fraction.get_bit(b) ? 1 : 0);
    }
    text += char(digit < 10 ? '0' + digit : 'a' + digit - 10);
  }
  if (radix == 16) text += "p0";
  return text;
}

namespace internal {

// The vendor's scientific form of an unsigned decimal string: its
// significant digits as d.ddd, then e+XX or e-XX (at least two exponent
// digits), or nothing for an exponent of 0.
inline std::string vendor_scientific(const std::string& digits) {
  if (digits.empty()) return digits;
  const auto significant = [](char c) { return c >= '1' && c <= '9'; };
  size_t point = digits.find('.');
  if (point == std::string::npos) point = digits.size();
  size_t first = 0;
  while (!significant(digits[first])) ++first;
  int exponent = first > point
                     ? static_cast<int>(point) - static_cast<int>(first)
                     : static_cast<int>(point) - static_cast<int>(first) - 1;
  std::string tail;
  if (exponent != 0) {
    tail = exponent < 0 ? "e-" : "e+";
    if (exponent < 0) exponent = -exponent;
    if (exponent < 10) tail += '0';
    tail += std::to_string(exponent);
  }
  size_t last = digits.size() - 1;
  while (!significant(digits[last])) --last;
  std::string text(1, digits[first]);
  if (first != last) {
    text += '.';
    for (size_t k = first + 1; k <= last; ++k) {
      if (digits[k] != '.') text += digits[k];
    }
  }
  return text + tail;
}

// The vendor's decimal text of an ap_fixed reduced to `precision`
// significant digits, as its ostream prints it: digits beyond the
// precision round half up, and a number that then needs more digits than
// it shows, or a fraction with four or more leading zeros, goes
// scientific.
inline std::string vendor_precision(const std::string& text, int precision) {
  const auto significant = [](char c) { return c >= '1' && c <= '9'; };
  if (text.find_first_not_of(".0") == std::string::npos) return "0";
  // "-0", from a signed type with I > W (see `to_string`): the vendor reads
  // past its text looking for a significant digit; print it as it is.
  if (text.find_first_of("123456789") == std::string::npos) return text;
  const int length = static_cast<int>(text.size());
  int first = 0;
  while (!significant(text[first])) ++first;
  int last = length - 1;
  while (!significant(text[last])) --last;
  int point = static_cast<int>(text.find('.'));
  if (point < 0) point = length;
  const bool minus = text[0] == '-';
  int cut;  // the position whose digit decides the rounding
  if (point > last) {
    if (last - first + 1 <= precision) return text;
    cut = first + precision;
  } else if (point < first) {
    if (last - first + 1 <= precision) {
      if (first - point - 1 < 4) return text;
      return minus ? "-" + vendor_scientific(text.substr(1))
                   : vendor_scientific(text);
    }
    cut = first + precision;
  } else {
    if (last - first <= precision) return text;
    cut = first + precision + 1;
  }
  // One more leading digit for the carry; the sign's place serves.
  std::string digits = minus ? "0" + text.substr(1) : (++cut, "0" + text);
  bool carry = digits[cut] > '4';
  for (int k = cut - 1; k >= 0 && carry; --k) {
    if (digits[k] == '.') continue;
    if (digits[k] == '9') {
      digits[k] = '0';
    } else {
      ++digits[k];
      carry = false;
    }
  }
  int start = 0;
  if (digits[0] != '1') {
    while (!significant(digits[start])) ++start;
  }
  int counted = 0;
  for (size_t k = start; k < digits.size(); ++k) {
    if (digits[k] == '.') continue;
    if (++counted > precision) digits[k] = '0';
  }
  size_t end = digits.size();
  if (digits.find('.') != std::string::npos) {
    for (int k = static_cast<int>(digits.size()) - 1; k >= 0; --k) {
      if (digits[k] == '.') {
        end = k;
        break;
      }
      if (digits[k] != '0') {
        end = k + 1;
        break;
      }
    }
  }
  digits = digits[0] == '1' ? digits.substr(0, end) : digits.substr(1, end - 1);
  const std::string sign = minus ? "-" : "";
  const size_t dot = digits.find('.');
  if (dot != std::string::npos) {
    size_t k = dot + 1;
    while (k < digits.size() && digits[k] == '0') ++k;
    return sign + (k - dot - 1 < 4 ? digits : vendor_scientific(digits));
  }
  if (static_cast<int>(digits.size()) <= precision) return sign + digits;
  return sign + vendor_scientific(digits);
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
  const int precision = static_cast<int>(os.precision());
  const char fill = os.fill();
  const std::string text =
      internal::vendor_precision(x.to_string(10, S), precision);
  if (width > text.size()) {
    for (unsigned k = 0; k < width - text.size(); ++k) os << fill;
  }
  return os << text;
}

}  // namespace tapa

#endif  // !defined(TAPA_TARGET_XILINX_HLS_)
