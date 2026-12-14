#pragma once

// Both implementations include this after defining vec_t. The HLS pragmas
// come from base/vec.h. The AI Engine compiler needs calls forced inline.
#if defined(TAPA_TARGET_AIE_)
#define TAPA_VEC_FUNC TAPA_AIE_INLINE
#define TAPA_VEC_INLINE
#define TAPA_VEC_UNROLL
#define TAPA_VEC_MINMAX(func)                                                \
  if constexpr (internal::is_native_vector<T, N>::value) {                   \
    using internal::ordered;                                                 \
    return ordered<T>(::aie::func(ordered<T>(lhs.v), ordered<T>(rhs.v)));    \
  } else {                                                                   \
    vec_t<T, N> result;                                                      \
    for (int i = 0; i < N; ++i) result.v[i] = std::func(lhs.v[i], rhs.v[i]); \
    return result;                                                           \
  }
#else
#define TAPA_VEC_FUNC inline
#define TAPA_VEC_MINMAX(func)                 \
  vec_t<T, N> result;                         \
  for (int i = 0; i < N; ++i) {               \
    TAPA_VEC_UNROLL;                          \
    result.set(i, std::func(lhs[i], rhs[i])); \
  }                                           \
  return result;
#endif

namespace tapa {

/// Returns a vector of @p N elements all equal to @p val.
template <int N, typename T>
TAPA_VEC_FUNC vec_t<T, N> make_vec(T val) {
  TAPA_VEC_INLINE;
  vec_t<T, N> result;
  result.set(val);
  return result;
}

#define TAPA_VEC_DEFINE_FUNC(func)                                       \
  template <typename T, int N>                                           \
  TAPA_VEC_FUNC vec_t<T, N> func(const vec_t<T, N>& lhs,                 \
                                 const vec_t<T, N>& rhs) {               \
    TAPA_VEC_INLINE;                                                     \
    TAPA_VEC_MINMAX(func)                                                \
  }                                                                      \
  template <typename T, int N>                                           \
  TAPA_VEC_FUNC vec_t<T, N> func(const T& lhs, const vec_t<T, N>& rhs) { \
    TAPA_VEC_INLINE;                                                     \
    return func(make_vec<N>(lhs), rhs);                                  \
  }                                                                      \
  template <typename T, int N>                                           \
  TAPA_VEC_FUNC vec_t<T, N> func(const vec_t<T, N>& lhs, const T& rhs) { \
    TAPA_VEC_INLINE;                                                     \
    return func(lhs, make_vec<N>(rhs));                                  \
  }
TAPA_VEC_DEFINE_FUNC(max)
TAPA_VEC_DEFINE_FUNC(min)
#undef TAPA_VEC_DEFINE_FUNC
#undef TAPA_VEC_MINMAX

/// Returns vec[begin:begin+length].
template <int length, typename T, int N>
TAPA_VEC_FUNC vec_t<T, length> truncated(const vec_t<T, N>& vec, int begin) {
  TAPA_VEC_INLINE;
  static_assert(length <= N, "cannot enlarge vector");
  CHECK_GE(begin, 0) << "cannot truncate before 0";
  CHECK_LE(begin, N - length) << "cannot truncate after N";
#if defined(TAPA_TARGET_AIE_)
  if constexpr (length == N) {
    return vec;
  } else if constexpr (internal::is_native_vector<T, N>::value &&
                       internal::is_native_vector<T, length>::value) {
    return ::aie::shuffle_down(vec.v, begin).template extract<length>(0);
  }
#endif
  vec_t<T, length> result;
  for (int i = 0; i < length; ++i) {
    TAPA_VEC_UNROLL;
    result.set(i, vec[begin + i]);
  }
  return result;
}

/// Returns vec[begin:end].
template <int begin, int end, typename T, int N>
TAPA_VEC_FUNC vec_t<T, end - begin> truncated(const vec_t<T, N>& vec) {
  TAPA_VEC_INLINE;
  static_assert(begin >= 0, "cannot truncate before 0");
  static_assert(end <= N, "cannot truncate after N");
#if defined(TAPA_TARGET_AIE_)
  constexpr int length = end - begin;
  if constexpr (length > 0 && length < N && begin % length == 0 &&
                internal::is_native_vector<T, N>::value &&
                internal::is_native_vector<T, length>::value) {
    return vec.v.template extract<length>(begin / length);
  }
#endif
  return truncated<end - begin>(vec, begin);
}

/// Returns vec[:length].
template <int length, typename T, int N>
TAPA_VEC_FUNC vec_t<T, length> truncated(const vec_t<T, N>& vec) {
  TAPA_VEC_INLINE;
  return truncated<0, length>(vec);
}

/// Returns v1[:] + v2[:].
template <typename T, int N1, int N2>
TAPA_VEC_FUNC vec_t<T, N1 + N2> cat(const vec_t<T, N1>& v1,
                                    const vec_t<T, N2>& v2) {
  TAPA_VEC_INLINE;
#if defined(TAPA_TARGET_AIE_)
  if constexpr (N1 == N2 && internal::is_native_vector<T, N1>::value &&
                internal::is_native_vector<T, N1 + N2>::value) {
    return ::aie::concat(v1.v, v2.v);
  }
#endif
  vec_t<T, N1 + N2> result;
  for (int i = 0; i < N1; ++i) {
    TAPA_VEC_UNROLL;
    result.set(i, v1[i]);
  }
  for (int i = 0; i < N2; ++i) {
    TAPA_VEC_UNROLL;
    result.set(i + N1, v2[i]);
  }
  return result;
}

/// Returns vec[:] + [val].
template <typename T, int N>
TAPA_VEC_FUNC vec_t<T, N + 1> cat(const vec_t<T, N>& vec, const T& val) {
  TAPA_VEC_INLINE;
  return cat(vec, make_vec<1>(val));
}

/// Returns [val] + vec[:].
template <typename T, int N>
TAPA_VEC_FUNC vec_t<T, N + 1> cat(const T& val, const vec_t<T, N>& vec) {
  TAPA_VEC_INLINE;
  return cat(make_vec<1>(val), vec);
}

template <typename T, typename... Args>
TAPA_VEC_FUNC auto cat(T arg, Args... args) {
  TAPA_VEC_INLINE;
  return cat(arg, cat(args...));
}

/// Interleaves `a` and `b` in runs of `kStep` lanes, `{a[0:kStep],
/// b[0:kStep], a[kStep:2 * kStep], ...}`: lanes [0, N) of the result in
/// `.first`, [N, 2N) in `.second`. On the AI Engine it is one shuffle of a
/// native vector, like `aie::interleave_zip`; in HLS it is wiring.
template <int kStep, typename T, int N>
TAPA_VEC_FUNC std::pair<vec_t<T, N>, vec_t<T, N>> interleave_zip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  TAPA_VEC_INLINE;
  static_assert(kStep > 0 && N % kStep == 0, "a run of lanes divides N");
#if defined(TAPA_TARGET_AIE_)
  if constexpr (internal::is_native_vector<T, N>::value) {
    const auto [lo, hi] = ::aie::interleave_zip(a.v, b.v, kStep);
    return {vec_t<T, N>(lo), vec_t<T, N>(hi)};
  }
#endif
  std::pair<vec_t<T, N>, vec_t<T, N>> result;
  for (int i = 0; i < 2 * N; ++i) {
    TAPA_VEC_UNROLL;
    const int run = i / kStep;
    const int from = run / 2 * kStep + i % kStep;
    (i < N ? result.first : result.second)
        .set(i % N, run % 2 == 0 ? a[from] : b[from]);
  }
  return result;
}

/// The inverse of `interleave_zip`: of the lanes `{a, b}`, the runs of
/// `kStep` at even positions go to `.first` and those at odd positions to
/// `.second`, in order (`aie::interleave_unzip`).
template <int kStep, typename T, int N>
TAPA_VEC_FUNC std::pair<vec_t<T, N>, vec_t<T, N>> interleave_unzip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  TAPA_VEC_INLINE;
  static_assert(kStep > 0 && N % kStep == 0, "a run of lanes divides N");
#if defined(TAPA_TARGET_AIE_)
  if constexpr (internal::is_native_vector<T, N>::value) {
    const auto [lo, hi] = ::aie::interleave_unzip(a.v, b.v, kStep);
    return {vec_t<T, N>(lo), vec_t<T, N>(hi)};
  }
#endif
  std::pair<vec_t<T, N>, vec_t<T, N>> result;
  for (int i = 0; i < 2 * N; ++i) {
    TAPA_VEC_UNROLL;
    const int run = i / kStep;
    const int to = run / 2 * kStep + i % kStep;
    (run % 2 == 0 ? result.first : result.second)
        .set(to, i < N ? a[i] : b[i - N]);
  }
  return result;
}

#define TAPA_VEC_DEFINE_FUNC(func, expr)         \
  template <typename T>                          \
  TAPA_VEC_FUNC T func(const vec_t<T, 1>& vec) { \
    TAPA_VEC_INLINE;                             \
    return vec[0];                               \
  }                                              \
  template <typename T, int N>                   \
  TAPA_VEC_FUNC T func(const vec_t<T, N>& vec) { \
    TAPA_VEC_INLINE;                             \
    const T x = func(truncated<N / 2>(vec));     \
    const T y = func(truncated<N / 2, N>(vec));  \
    return expr;                                 \
  }
#if !defined(TAPA_TARGET_AIE_)
TAPA_VEC_DEFINE_FUNC(sum, internal::lane_bits(x, y) + y)
#endif
TAPA_VEC_DEFINE_FUNC(product, internal::lane_bits(x, y) * y)
#undef TAPA_VEC_DEFINE_FUNC

}  // namespace tapa

#undef TAPA_VEC_FUNC
#undef TAPA_VEC_INLINE
#undef TAPA_VEC_UNROLL
