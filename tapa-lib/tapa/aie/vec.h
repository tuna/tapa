#pragma once

#include <aie_api/aie.hpp>

#include <algorithm>
#include <array>
#include <cstdint>
#include <type_traits>
#include <utility>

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

// The left operand can be a full vector or a lane of another vector.
// Keep the lane reference intact until the multiply or MAC.
template <typename T, int N, typename Left>
struct native_product {
  Left lhs;
  ::aie::vector<T, N> rhs;

  TAPA_AIE_INLINE ::aie::vector<T, N> eval() const {
    return ::aie::mul(lhs, rhs).template to_vector<T>();
  }
  TAPA_AIE_INLINE ::aie::vector<T, N> mac(const ::aie::vector<T, N>& acc,
                                          bool sub) const {
    decltype(::aie::mul(lhs, rhs)) a;
    a.from_vector(acc);
    a = sub ? ::aie::msc(a, lhs, rhs) : ::aie::mac(a, lhs, rhs);
    return a.template to_vector<T>();
  }
};

template <typename T, int N>
struct vec_product {
  std::array<T, N> lhs;
  std::array<T, N> rhs;

  TAPA_AIE_INLINE std::array<T, N> eval() const {
    std::array<T, N> out;
    for (int i = 0; i < N; ++i) out[i] = lhs[i] * rhs[i];
    return out;
  }
  TAPA_AIE_INLINE std::array<T, N> mac(const std::array<T, N>& acc,
                                       bool sub) const {
    std::array<T, N> out;
    for (int i = 0; i < N; ++i) {
      out[i] = sub ? acc[i] - lhs[i] * rhs[i] : acc[i] + lhs[i] * rhs[i];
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
    return product<decltype(a)>{a, b.v};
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

template <int N, typename T>
TAPA_AIE_INLINE vec_t<T, N> make_vec(T value) {
  vec_t<T, N> result;
  result.set(value);
  return result;
}

// The lane shuffles of base/vec.h: one `aie::interleave_zip` /
// `aie::interleave_unzip` on a native shape, lane moves otherwise.
template <int kStep, typename T, int N>
TAPA_AIE_INLINE std::pair<vec_t<T, N>, vec_t<T, N>> interleave_zip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  static_assert(kStep > 0 && N % kStep == 0, "a run of lanes divides N");
  if constexpr (internal::is_native_vector<T, N>::value) {
    const auto [lo, hi] = ::aie::interleave_zip(a.v, b.v, kStep);
    return {vec_t<T, N>(lo), vec_t<T, N>(hi)};
  } else {
    std::pair<vec_t<T, N>, vec_t<T, N>> out;
    for (int i = 0; i < 2 * N; ++i) {
      const int run = i / kStep;
      const int from = run / 2 * kStep + i % kStep;
      (i < N ? out.first : out.second).v[i % N] =
          run % 2 == 0 ? a.v[from] : b.v[from];
    }
    return out;
  }
}

template <int kStep, typename T, int N>
TAPA_AIE_INLINE std::pair<vec_t<T, N>, vec_t<T, N>> interleave_unzip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  static_assert(kStep > 0 && N % kStep == 0, "a run of lanes divides N");
  if constexpr (internal::is_native_vector<T, N>::value) {
    const auto [lo, hi] = ::aie::interleave_unzip(a.v, b.v, kStep);
    return {vec_t<T, N>(lo), vec_t<T, N>(hi)};
  } else {
    std::pair<vec_t<T, N>, vec_t<T, N>> out;
    for (int i = 0; i < 2 * N; ++i) {
      const int run = i / kStep;
      const int to = run / 2 * kStep + i % kStep;
      (run % 2 == 0 ? out.first : out.second).v[to] =
          i < N ? a.v[i] : b.v[i - N];
    }
    return out;
  }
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
