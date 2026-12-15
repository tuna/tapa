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

template <int W, bool S>
struct lane_value<range_ref<W, S>>
    : lane_value<decltype(std::declval<const range_ref<W, S>&>().value())> {};
template <int W, bool S>
struct lane_value<bit_ref<W, S>> : lane_value<bool> {};

// A Vitis integer selection reads as a bool or unsigned integer. A
// fixed-point selection needs its original proxy for overload resolution,
// backed by private storage so writes to the vector cannot affect it.
template <typename Ref, typename Value, typename = void>
struct vendor_lane : lane_value<Value> {};
template <typename Ref, typename Value>
struct vendor_lane<Ref, Value, decltype(void(Ref::ref_type::iwidth))> {
  using bit = std::is_same<Value, bool>;
  using type = std::conditional_t<bit::value, bool, Ref>;
  struct snapshot {
    typename Ref::ref_type parent;
    Ref value;
    explicit snapshot(const Ref& r) : parent(r.d_bv), value(select(r, bit{})) {}

    Ref select(const Ref& r, std::true_type) { return parent[r.d_index]; }
    Ref select(const Ref& r, std::false_type) {
      return parent(r.h_index, r.l_index);
    }
  };
};

// Match the parent's actual bit or range reference without including any
// vendor header. Kernels may include those before or after TAPA.
template <typename Ref>
using selection_value = decltype(std::declval<const Ref&>().get());
template <typename Ref>
using selection_ref =
    std::conditional_t<std::is_same<selection_value<Ref>, bool>::value,
                       decltype(Ref::d_bv[0]), decltype(Ref::d_bv(0, 0))>;
template <typename Ref>
struct lane_value<
    Ref, std::enable_if_t<std::is_same<decltype(Ref::d_bv),
                                       typename Ref::ref_type&>::value &&
                          std::is_same<Ref, selection_ref<Ref>>::value>>
    : vendor_lane<Ref, selection_value<Ref>> {};

// A vector of the same length supplies lanes. Everything else broadcasts,
// including an entire inner vector whose length differs from the outer one.
template <typename T, int N>
struct vec_operand : lane_value<T> {
  static constexpr bool scalar = !std::is_base_of<std::ios_base, T>::value;
  template <typename U>
  static const U& lane(const U& value, int) {
    TAPA_VEC_INLINE;
    return value;
  }
};
template <typename T, int N>
struct vec_operand<vec_t<T, N>, N> {
  static constexpr bool scalar = false;
  struct snapshot {
    const vec_t<T, N>& value;
  };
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
#define TAPA_VEC_DEFINE_OP(op)                     \
  vec_t<T, N> operator op() const {                \
    TAPA_VEC_INLINE;                               \
    vec_t<T, N> result;                            \
    for (size_type i = 0; i < N; ++i) {            \
      TAPA_VEC_UNROLL;                             \
      const auto& x = get(i);                      \
      result.set(i, op internal::lane_bits(x, x)); \
    }                                              \
    return result;                                 \
  }
  TAPA_VEC_DEFINE_OP(+)
  TAPA_VEC_DEFINE_OP(-)
  TAPA_VEC_DEFINE_OP(~)
#undef TAPA_VEC_DEFINE_OP

#define TAPA_VEC_BINARY_OPS(M)        \
  M(+, internal::lane_bits(x, y) + y) \
  M(-, internal::lane_bits(x, y) - y) \
  M(*, internal::lane_bits(x, y) * y) \
  M(/, x / y)                         \
  M(%, x % y)                         \
  M(&, (x & y))                       \
  M(|, x | y)                         \
  M(^, x ^ y)                         \
  M(<<, x << y)                       \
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
    const typename Operand::snapshot copy{rhs};                  \
    for (size_type i = 0; i < N; ++i) {                          \
      TAPA_VEC_UNROLL;                                           \
      const auto& x = get(i);                                    \
      const auto& y = Operand::lane(copy.value, i);              \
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

// Stream logs fall back to object bytes when a lane cannot be printed.
template <typename T, int N>
inline auto operator<<(std::ostream& os, const vec_t<T, N>& obj)
    -> decltype(void(os << obj[0]), os) {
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
