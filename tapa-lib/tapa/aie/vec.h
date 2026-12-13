#pragma once

#include <aie_api/aie.hpp>

#include <algorithm>
#include <array>
#include <cstdint>
#include <type_traits>
#include <utility>

#include "tapa/base/logging_dummy.h"
#include "tapa/base/util.h"

// Every AI Engine helper below is forced inline: the chess compiler keeps
// an out-of-line call per element otherwise, which costs tens of cycles
// where the vector unit needs one.
#define TAPA_AIE_INLINE inline __attribute__((always_inline))

// `tapa::vec_t` on the AI Engine: native vector shapes use one `aie::vector`
// register and single vector instructions. Other whole-word shapes use an
// array with the same API and scalar operations. `acc += a * b` lowers to one
// `aie::mac` on native shapes: `operator*` returns a lazy product that
// `+=`/`-=` consume, and that otherwise converts to a vector. So does
// `acc += x[k] * b` with `x` a non-const native vector: the multiply
// broadcasts lane `k` of `x` in place, without extracting it.

namespace tapa {

namespace internal {

// AIE1 has signed 16- and 32-bit vector lanes. The low bits of sums,
// differences and products are independent of the signed interpretation.
// Keep the public lane type for scalar access and bias ordered comparisons.
template <typename T>
using native_lane_t = std::conditional_t<
    std::is_same_v<T, uint16_t>, int16_t,
    std::conditional_t<std::is_same_v<T, uint32_t>, int32_t, T>>;

// Vitis 2022.2 cannot mangle a `requires` expression in a default
// template argument. Use a trait to share the test with the stream ports.
template <typename T, int N, typename = void>
struct is_native_vector : std::false_type {};
template <typename T, int N>
struct is_native_vector<
    T, N, std::void_t<::aie::detail::native_vector_type_t<native_lane_t<T>, N>>>
    : std::true_type {};

// A non-const subscript remains assignable and converts to an unsigned
// scalar. Keep the lane reference for a broadcast multiply.
template <typename T, unsigned N>
struct unsigned_lane {
  ::aie::vector_elem_ref<native_lane_t<T>, N> ref;
  TAPA_AIE_INLINE operator T() const { return static_cast<T>(ref.get()); }
  TAPA_AIE_INLINE unsigned_lane& operator=(T value) {
    ref = static_cast<native_lane_t<T>>(value);
    return *this;
  }
};

// Flipping the sign bit maps unsigned order to signed order and back.
template <typename T, typename V>
TAPA_AIE_INLINE V ordered(const V& v) {
  if constexpr (std::is_same_v<T, native_lane_t<T>>) {
    return v;
  } else {
    constexpr auto bias =
        static_cast<native_lane_t<T>>(T{1} << (sizeof(T) * 8 - 1));
    return ::aie::add(v, bias);
  }
}

// A lane reference borrows its vector. Save the vector and lane index by
// value so a later write cannot change the product. Recreate the reference
// at the multiply so the MAC can still broadcast the lane in place.
template <typename T, int N, typename Left>
struct native_product {
  Left lhs;
  ::aie::vector<T, N> rhs;

  TAPA_AIE_INLINE auto left() const {
    if constexpr (std::is_same_v<Left, ::aie::vector<T, N>>) {
      return lhs;
    } else {
      const auto& [parent, offset] = lhs;
      return parent[offset];
    }
  }

  TAPA_AIE_INLINE ::aie::vector<T, N> eval() const {
    return ::aie::mul(left(), rhs).template to_vector<T>();
  }
  TAPA_AIE_INLINE ::aie::vector<T, N> mac(const ::aie::vector<T, N>& acc,
                                          bool sub) const {
    const auto x = left();
    decltype(::aie::mul(x, rhs)) a;
    a.from_vector(acc);
    a = sub ? ::aie::msc(a, x, rhs) : ::aie::mac(a, x, rhs);
    return a.template to_vector<T>();
  }
};

template <typename T, int N>
struct vec_product {
  std::array<T, N> lhs;
  std::array<T, N> rhs;

  TAPA_AIE_INLINE std::array<T, N> eval() const {
    std::array<T, N> out;
    for (int i = 0; i < N; ++i) out[i] = lane_product(lhs[i], rhs[i]);
    return out;
  }
  TAPA_AIE_INLINE std::array<T, N> mac(const std::array<T, N>& acc,
                                       bool sub) const {
    std::array<T, N> out;
    for (int i = 0; i < N; ++i) {
      const auto p = lane_product(lhs[i], rhs[i]);
      out[i] = sub ? acc[i] - p : acc[i] + p;
    }
    return out;
  }
};

}  // namespace internal

template <typename T, int N,
          bool Native = internal::is_native_vector<T, N>::value>
struct vec_t;

template <typename T, int N>
struct vec_t<T, N, true> {
  static constexpr int length = N;
  static constexpr int width = widthof<T>() * N;
  using value_type = T;
  using lane_type = internal::native_lane_t<T>;
  using vector_type = ::aie::vector<lane_type, N>;
  template <typename Left = vector_type>
  using product = internal::native_product<lane_type, N, Left>;

  vector_type v;

  vec_t() = default;
  TAPA_AIE_INLINE vec_t(const vector_type& x) : v(x) {}
  template <typename Left>
  TAPA_AIE_INLINE vec_t(const product<Left>& p) : v(p.eval()) {}
  TAPA_AIE_INLINE operator vector_type() const { return v; }

  TAPA_AIE_INLINE T operator[](int pos) const { return get(pos); }
  TAPA_AIE_INLINE auto operator[](int pos) {
    if constexpr (std::is_same_v<T, lane_type>) {
      return v[pos];
    } else {
      return internal::unsigned_lane<T, N>{v[pos]};
    }
  }
  TAPA_AIE_INLINE T get(int pos) const { return static_cast<T>(v.get(pos)); }
  TAPA_AIE_INLINE void set(int pos, T value) {
    v.set(static_cast<lane_type>(value), pos);
  }
  TAPA_AIE_INLINE void set(T value) {
    v = ::aie::broadcast<lane_type, N>(static_cast<lane_type>(value));
  }
  TAPA_AIE_INLINE vec_t& operator=(T value) {
    set(value);
    return *this;
  }

  TAPA_AIE_INLINE bool has(T value) const {
    return !::aie::eq(v, static_cast<lane_type>(value)).empty();
  }
  TAPA_AIE_INLINE void shift(T value) {
    v = ::aie::shuffle_down_fill(
        v, ::aie::broadcast<lane_type, N>(static_cast<lane_type>(value)), 1);
  }

  friend TAPA_AIE_INLINE vec_t operator+(const vec_t& a, const vec_t& b) {
    return ::aie::add(a.v, b.v);
  }
  friend TAPA_AIE_INLINE vec_t operator-(const vec_t& a, const vec_t& b) {
    return ::aie::sub(a.v, b.v);
  }
  friend TAPA_AIE_INLINE vec_t operator+(const vec_t& a, T b) {
    return ::aie::add(a.v, static_cast<lane_type>(b));
  }
  friend TAPA_AIE_INLINE vec_t operator-(const vec_t& a, T b) {
    return ::aie::sub(a.v, static_cast<lane_type>(b));
  }
  friend TAPA_AIE_INLINE product<> operator*(const vec_t& a, const vec_t& b) {
    return {a.v, b.v};
  }
  friend TAPA_AIE_INLINE product<> operator*(const vec_t& a, T b) {
    return {a.v, ::aie::broadcast<lane_type, N>(static_cast<lane_type>(b))};
  }
  friend TAPA_AIE_INLINE product<> operator*(T a, const vec_t& b) {
    return {::aie::broadcast<lane_type, N>(static_cast<lane_type>(a)), b.v};
  }
  template <unsigned M>
  friend TAPA_AIE_INLINE auto operator*(::aie::vector_elem_ref<lane_type, M> a,
                                        const vec_t& b) {
    auto lane = std::make_pair(a.parent, a.offset);
    return product<decltype(lane)>{lane, b.v};
  }
  template <unsigned M>
  friend TAPA_AIE_INLINE auto operator*(
      const vec_t& a, ::aie::vector_elem_ref<lane_type, M> b) {
    return b * a;
  }
  template <unsigned M>
  friend TAPA_AIE_INLINE auto operator*(internal::unsigned_lane<T, M> a,
                                        const vec_t& b) {
    return a.ref * b;
  }
  template <unsigned M>
  friend TAPA_AIE_INLINE auto operator*(const vec_t& a,
                                        internal::unsigned_lane<T, M> b) {
    return a * b.ref;
  }
  TAPA_AIE_INLINE vec_t operator-() const { return ::aie::neg(v); }

  TAPA_AIE_INLINE vec_t& operator+=(const vec_t& o) {
    return *this = *this + o;
  }
  TAPA_AIE_INLINE vec_t& operator-=(const vec_t& o) {
    return *this = *this - o;
  }
  TAPA_AIE_INLINE vec_t& operator*=(const vec_t& o) {
    return *this = *this * o;
  }
  TAPA_AIE_INLINE vec_t& operator+=(T o) { return *this = *this + o; }
  TAPA_AIE_INLINE vec_t& operator-=(T o) { return *this = *this - o; }
  TAPA_AIE_INLINE vec_t& operator*=(T o) { return *this = *this * o; }
  template <typename Left>
  TAPA_AIE_INLINE vec_t& operator+=(const product<Left>& p) {
    v = p.mac(v, /*sub=*/false);
    return *this;
  }
  template <typename Left>
  TAPA_AIE_INLINE vec_t& operator-=(const product<Left>& p) {
    v = p.mac(v, /*sub=*/true);
    return *this;
  }
};

template <typename T, int N>
struct vec_t<T, N, false> {
  static constexpr int length = N;
  static constexpr int width = widthof<T>() * N;
  using value_type = T;
  using vector_type = std::array<T, N>;

  vector_type v;

  vec_t() = default;
  TAPA_AIE_INLINE vec_t(const vector_type& x) : v(x) {}
  TAPA_AIE_INLINE vec_t(const internal::vec_product<T, N>& p) : v(p.eval()) {}
  TAPA_AIE_INLINE operator vector_type() const { return v; }

  TAPA_AIE_INLINE T operator[](int pos) const { return v[pos]; }
  TAPA_AIE_INLINE T& operator[](int pos) { return v[pos]; }
  TAPA_AIE_INLINE T get(int pos) const { return v[pos]; }
  TAPA_AIE_INLINE void set(int pos, T value) { v[pos] = value; }
  TAPA_AIE_INLINE void set(T value) { v.fill(value); }
  TAPA_AIE_INLINE vec_t& operator=(T value) {
    set(value);
    return *this;
  }

  TAPA_AIE_INLINE bool has(T value) const {
    for (const auto lane : v) {
      if (lane == value) return true;
    }
    return false;
  }
  TAPA_AIE_INLINE void shift(T value) {
    for (int i = 1; i < N; ++i) v[i - 1] = v[i];
    v[N - 1] = value;
  }

  friend TAPA_AIE_INLINE vec_t operator+(const vec_t& a, const vec_t& b) {
    vec_t out;
    for (int i = 0; i < N; ++i) out.v[i] = a.v[i] + b.v[i];
    return out;
  }
  friend TAPA_AIE_INLINE vec_t operator-(const vec_t& a, const vec_t& b) {
    vec_t out;
    for (int i = 0; i < N; ++i) out.v[i] = a.v[i] - b.v[i];
    return out;
  }
  friend TAPA_AIE_INLINE vec_t operator+(const vec_t& a, T b) {
    vec_t out;
    for (int i = 0; i < N; ++i) out.v[i] = a.v[i] + b;
    return out;
  }
  friend TAPA_AIE_INLINE vec_t operator-(const vec_t& a, T b) {
    vec_t out;
    for (int i = 0; i < N; ++i) out.v[i] = a.v[i] - b;
    return out;
  }
  friend TAPA_AIE_INLINE internal::vec_product<T, N> operator*(const vec_t& a,
                                                               const vec_t& b) {
    return {a.v, b.v};
  }
  friend TAPA_AIE_INLINE internal::vec_product<T, N> operator*(const vec_t& a,
                                                               T b) {
    vec_t broadcast;
    broadcast.set(b);
    return {a.v, broadcast.v};
  }
  friend TAPA_AIE_INLINE internal::vec_product<T, N> operator*(T a,
                                                               const vec_t& b) {
    vec_t broadcast;
    broadcast.set(a);
    return {broadcast.v, b.v};
  }
  TAPA_AIE_INLINE vec_t operator-() const {
    vec_t out;
    for (int i = 0; i < N; ++i) out.v[i] = -v[i];
    return out;
  }

  TAPA_AIE_INLINE vec_t& operator+=(const vec_t& o) {
    return *this = *this + o;
  }
  TAPA_AIE_INLINE vec_t& operator-=(const vec_t& o) {
    return *this = *this - o;
  }
  TAPA_AIE_INLINE vec_t& operator*=(const vec_t& o) {
    return *this = *this * o;
  }
  TAPA_AIE_INLINE vec_t& operator+=(T o) { return *this = *this + o; }
  TAPA_AIE_INLINE vec_t& operator-=(T o) { return *this = *this - o; }
  TAPA_AIE_INLINE vec_t& operator*=(T o) { return *this = *this * o; }
  TAPA_AIE_INLINE vec_t& operator+=(const internal::vec_product<T, N>& p) {
    v = p.mac(v, /*sub=*/false);
    return *this;
  }
  TAPA_AIE_INLINE vec_t& operator-=(const internal::vec_product<T, N>& p) {
    v = p.mac(v, /*sub=*/true);
    return *this;
  }
};

template <typename To, typename From>
TAPA_AIE_INLINE
    typename std::enable_if<sizeof(To) == sizeof(From), To>::type  //
    bit_cast(From from) noexcept {
  return __builtin_bit_cast(To, from);
}

template <typename T, int N>
TAPA_AIE_INLINE T sum(const vec_t<T, N>& vec) {
  if constexpr (internal::is_native_vector<T, N>::value) {
    return static_cast<T>(::aie::reduce_add(vec.v));
  } else {
    T out{};
    for (int i = 0; i < N; ++i) out += vec.v[i];
    return out;
  }
}

template <typename T, int N>
TAPA_AIE_INLINE vec_t<T, N> max(const vec_t<T, N>& a, const vec_t<T, N>& b) {
  if constexpr (internal::is_native_vector<T, N>::value) {
    using internal::ordered;
    return ordered<T>(::aie::max(ordered<T>(a.v), ordered<T>(b.v)));
  } else {
    vec_t<T, N> out;
    for (int i = 0; i < N; ++i) out.v[i] = std::max(a.v[i], b.v[i]);
    return out;
  }
}

template <typename T, int N>
TAPA_AIE_INLINE vec_t<T, N> min(const vec_t<T, N>& a, const vec_t<T, N>& b) {
  if constexpr (internal::is_native_vector<T, N>::value) {
    using internal::ordered;
    return ordered<T>(::aie::min(ordered<T>(a.v), ordered<T>(b.v)));
  } else {
    vec_t<T, N> out;
    for (int i = 0; i < N; ++i) out.v[i] = std::min(a.v[i], b.v[i]);
    return out;
  }
}

}  // namespace tapa

#include "tapa/base/vec_lanes.h"
