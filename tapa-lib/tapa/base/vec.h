#pragma once

#include <cmath>

#include <algorithm>
#include <array>
#include <ostream>
#include <type_traits>
#include <utility>

#include "tapa/base/util.h"

// The host, Xilinx HLS and parse-only stub share this `vec_t`; the AI Engine
// has a native-vector implementation in tapa/aie/vec.h. HLS pragmas live in
// macros here and expand to nothing elsewhere, so no non-HLS compiler sees an
// unrecognized `#pragma`.
//
// Including this header requires the target's `CHECK_GE`/`CHECK_LE` to already
// be defined; each target's `vec.h` includes its own `logging.h` first.
#if defined(TAPA_TARGET_XILINX_HLS_)
#define TAPA_VEC_INLINE _Pragma("HLS inline")
#define TAPA_VEC_UNROLL _Pragma("HLS unroll")
#define TAPA_VEC_AGGREGATE _Pragma("HLS aggregate variable = this bit")
#else
#define TAPA_VEC_INLINE
#define TAPA_VEC_UNROLL
#define TAPA_VEC_AGGREGATE
#endif

namespace tapa {

template <int W, bool S>
class range_ref;
template <int W, bool S>
class bit_ref;
template <typename T, int N>
struct vec_t;

namespace internal {

// Capture a scalar before a compound assignment writes any lane. Copying a
// bit or slice proxy would keep reading a lane we may have already changed.
template <typename T>
inline const T& materialize(const T& value) {
  return value;
}
template <int W, bool S>
inline auto materialize(const range_ref<W, S>& proxy)
    -> decltype(proxy.value()) {
  return proxy.value();
}
template <int W, bool S>
inline bool materialize(const bit_ref<W, S>& proxy) {
  return static_cast<bool>(proxy);
}

// A vector of the same length supplies lanes. Everything else broadcasts,
// including an entire inner vector whose length differs from the outer one.
template <typename T, int N>
struct vec_operand {
  static constexpr bool scalar = !std::is_base_of<std::ios_base, T>::value;
  static auto capture(const T& value) {
    TAPA_VEC_INLINE;
    return internal::materialize(value);
  }
  template <typename U>
  static const U& lane(const U& value, int) {
    TAPA_VEC_INLINE;
    return value;
  }
};
template <typename T, int N>
struct vec_operand<vec_t<T, N>, N> {
  static constexpr bool scalar = false;
  static const vec_t<T, N>& capture(const vec_t<T, N>& v) {
    TAPA_VEC_INLINE;
    return v;
  }
  static const T& lane(const vec_t<T, N>& v, int i) {
    TAPA_VEC_INLINE;
    return v[i];
  }
};

}  // namespace internal

template <typename T, int N>
struct vec_t : protected std::array<T, N> {
 private:
  using base_type = std::array<T, N>;

 public:
  static constexpr int length = N;
  static constexpr int width = widthof<T>() * N;

  using size_type = int;
  using typename base_type::const_iterator;
  using typename base_type::const_pointer;
  using typename base_type::const_reference;
  using typename base_type::const_reverse_iterator;
  using typename base_type::difference_type;
  using typename base_type::iterator;
  using typename base_type::pointer;
  using typename base_type::reference;
  using typename base_type::reverse_iterator;
  using typename base_type::value_type;

  constexpr const_reference operator[](size_type pos) const {
    TAPA_VEC_INLINE;
    TAPA_VEC_AGGREGATE;
    return base_type::operator[](pos);
  }
  reference operator[](size_type pos) {
    TAPA_VEC_INLINE;
    TAPA_VEC_AGGREGATE;
    return base_type::operator[](pos);
  }
  constexpr const_reference get(size_type pos) const {
    TAPA_VEC_INLINE;
    return (*this)[pos];
  }
  void set(size_type pos, const T& value) {
    TAPA_VEC_INLINE;
    (*this)[pos] = value;
  }

  using base_type::base_type;
  using base_type::operator=;

  explicit vec_t(const base_type& other) : base_type(other) {}
  explicit vec_t(base_type&& other) : base_type(std::move(other)) {}

  template <typename U>
  explicit operator vec_t<U, N>() const {
    TAPA_VEC_INLINE;
    vec_t<U, N> result;
    for (size_type i = 0; i < N; ++i) {
      result.set(i, static_cast<U>(get(i)));
    }
    return result;
  }

  /// Sets every element to @p val.
  void set(T val) {
    TAPA_VEC_INLINE;
    *this = val;
  }

  vec_t& operator=(T val) {
    TAPA_VEC_INLINE;
    for (size_type i = 0; i < N; ++i) {
      TAPA_VEC_UNROLL;
      set(i, val);
    }
    return *this;
  }

// Unary operators build a new vector: `-v` must not negate `v` in place.
#define TAPA_VEC_DEFINE_OP(op)          \
  vec_t<T, N> operator op() const {     \
    TAPA_VEC_INLINE;                    \
    vec_t<T, N> result;                 \
    for (size_type i = 0; i < N; ++i) { \
      TAPA_VEC_UNROLL;                  \
      result.set(i, op get(i));         \
    }                                   \
    return result;                      \
  }
  TAPA_VEC_DEFINE_OP(+)
  TAPA_VEC_DEFINE_OP(-)
  TAPA_VEC_DEFINE_OP(~)
#undef TAPA_VEC_DEFINE_OP

#define TAPA_VEC_BINARY_OPS(M)       \
  M(+, x + y)                        \
  M(-, x - y)                        \
  M(*, internal::lane_product(x, y)) \
  M(/, x / y)                        \
  M(%, x % y)                        \
  M(&, (x & y))                      \
  M(|, x | y)                        \
  M(^, x ^ y)                        \
  M(<<, x << y)                      \
  M(>>, x >> y)

#define TAPA_VEC_DEFINE_OP(op, expr)                             \
  template <typename U>                                          \
  vec_t operator op(const U& rhs) const {                        \
    TAPA_VEC_INLINE;                                             \
    vec_t result;                                                \
    for (size_type i = 0; i < N; ++i) {                          \
      TAPA_VEC_UNROLL;                                           \
      const auto& x = get(i);                                    \
      const auto& y = internal::vec_operand<U, N>::lane(rhs, i); \
      result.set(i, expr);                                       \
    }                                                            \
    return result;                                               \
  }                                                              \
  template <typename U>                                          \
  vec_t& operator op## = (const U& rhs) {                        \
    TAPA_VEC_INLINE;                                             \
    using Operand = internal::vec_operand<U, N>;                 \
    const auto& value = Operand::capture(rhs);                   \
    for (size_type i = 0; i < N; ++i) {                          \
      TAPA_VEC_UNROLL;                                           \
      const auto& x = get(i);                                    \
      const auto& y = Operand::lane(value, i);                   \
      set(i, expr);                                              \
    }                                                            \
    return *this;                                                \
  }
  TAPA_VEC_BINARY_OPS(TAPA_VEC_DEFINE_OP)
#undef TAPA_VEC_DEFINE_OP

  /// Shifts all elements left by 1, discarding [0] and placing @p val at [N-1].
  void shift(const T& val) {
    TAPA_VEC_INLINE;
    const T value = val;
    for (size_type i = 1; i < N; ++i) {
      TAPA_VEC_UNROLL;
      set(i - 1, get(i));
    }
    set(N - 1, value);
  }

  /// Returns whether any element equals @p val.
  ///
  /// Scans all N elements rather than returning early so HLS can unroll this
  /// into an OR tree; N is a compile-time constant, so nothing is lost on host.
  bool has(const T& val) const {
    TAPA_VEC_INLINE;
    bool result = false;
    for (size_type i = 0; i < N; ++i) {
      TAPA_VEC_UNROLL;
      if (val == get(i)) result = true;
    }
    return result;
  }
};

// Leave ostream insertion and vector-left operations to their own overloads.
#define TAPA_VEC_DEFINE_OP(op, expr)                                           \
  template <typename T, int N, typename T2,                                    \
            typename = std::enable_if_t<internal::vec_operand<T2, N>::scalar>> \
  vec_t<T, N> operator op(const T2& lhs, const vec_t<T, N>& rhs) {             \
    TAPA_VEC_INLINE;                                                           \
    vec_t<T, N> result;                                                        \
    for (int i = 0; i < N; ++i) {                                              \
      TAPA_VEC_UNROLL;                                                         \
      const auto& x = lhs;                                                     \
      const auto& y = rhs[i];                                                  \
      result.set(i, expr);                                                     \
    }                                                                          \
    return result;                                                             \
  }
TAPA_VEC_BINARY_OPS(TAPA_VEC_DEFINE_OP)
#undef TAPA_VEC_DEFINE_OP
#undef TAPA_VEC_BINARY_OPS

#define TAPA_VEC_DEFINE_FUNC(func)    \
  template <typename T, int N>        \
  vec_t<T, N> func(vec_t<T, N> vec) { \
    TAPA_VEC_INLINE;                  \
    for (int i = 0; i < N; ++i) {     \
      TAPA_VEC_UNROLL;                \
      vec.set(i, std::func(vec[i]));  \
    }                                 \
    return vec;                       \
  }
TAPA_VEC_DEFINE_FUNC(exp)
TAPA_VEC_DEFINE_FUNC(exp2)
TAPA_VEC_DEFINE_FUNC(expm1)
TAPA_VEC_DEFINE_FUNC(log)
TAPA_VEC_DEFINE_FUNC(log10)
TAPA_VEC_DEFINE_FUNC(log1p)
TAPA_VEC_DEFINE_FUNC(log2)
#undef TAPA_VEC_DEFINE_FUNC

#define TAPA_VEC_DEFINE_FUNC(func)                                   \
  template <typename T, int N>                                       \
  vec_t<T, N> func(const vec_t<T, N>& lhs, const vec_t<T, N>& rhs) { \
    TAPA_VEC_INLINE;                                                 \
    vec_t<T, N> result;                                              \
    for (int i = 0; i < N; ++i) {                                    \
      TAPA_VEC_UNROLL;                                               \
      result.set(i, std::func(lhs[i], rhs[i]));                      \
    }                                                                \
    return result;                                                   \
  }
TAPA_VEC_DEFINE_FUNC(max)
TAPA_VEC_DEFINE_FUNC(min)
#undef TAPA_VEC_DEFINE_FUNC

template <typename T, int N>
inline std::ostream& operator<<(std::ostream& os, const vec_t<T, N>& obj) {
  os << "{";
  for (int i = 0; i < N; ++i) {
    if (i > 0) os << ", ";
    os << "[" << i << "]: " << obj[i];
  }
  return os << "}";
}

}  // namespace tapa

#undef TAPA_VEC_AGGREGATE

#include "tapa/base/vec_lanes.h"
