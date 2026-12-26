#pragma once

// Both vector implementations include this after defining vec_t.
#include "tapa/base/directives.inc"

#if defined(TAPA_TARGET_AIE_)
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
#define TAPA_VEC_MINMAX(func)                 \
  vec_t<T, N> result;                         \
  for (int i = 0; i < N; ++i) {               \
    TAPA_PRAGMA(HLS unroll);                  \
    result.set(i, std::func(lhs[i], rhs[i])); \
  }                                           \
  return result;
#endif

namespace tapa {

/// Returns a vector of @p N elements all equal to @p val.
template <int N, typename T>
TAPA_FUNC vec_t<T, N> make_vec(T val) {
  TAPA_PRAGMA(HLS inline);
  vec_t<T, N> result;
  result.set(val);
  return result;
}

#define TAPA_VEC_DEFINE_FUNC(func)                                             \
  template <typename T, int N>                                                 \
  TAPA_FUNC vec_t<T, N> func(const vec_t<T, N>& lhs, const vec_t<T, N>& rhs) { \
    TAPA_PRAGMA(HLS inline);                                                   \
    TAPA_VEC_MINMAX(func)                                                      \
  }                                                                            \
  template <typename T, int N>                                                 \
  TAPA_FUNC vec_t<T, N> func(const T& lhs, const vec_t<T, N>& rhs) {           \
    TAPA_PRAGMA(HLS inline);                                                   \
    return func(make_vec<N>(lhs), rhs);                                        \
  }                                                                            \
  template <typename T, int N>                                                 \
  TAPA_FUNC vec_t<T, N> func(const vec_t<T, N>& lhs, const T& rhs) {           \
    TAPA_PRAGMA(HLS inline);                                                   \
    return func(lhs, make_vec<N>(rhs));                                        \
  }
TAPA_VEC_DEFINE_FUNC(max)
TAPA_VEC_DEFINE_FUNC(min)
#undef TAPA_VEC_DEFINE_FUNC
#undef TAPA_VEC_MINMAX

/// Returns vec[begin:begin+length].
template <int length, typename T, int N>
TAPA_FUNC vec_t<T, length> truncated(const vec_t<T, N>& vec, int begin) {
  TAPA_PRAGMA(HLS inline);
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
    TAPA_PRAGMA(HLS unroll);
    result.set(i, vec[begin + i]);
  }
  return result;
}

/// Returns vec[begin:end].
template <int begin, int end, typename T, int N>
TAPA_FUNC vec_t<T, end - begin> truncated(const vec_t<T, N>& vec) {
  TAPA_PRAGMA(HLS inline);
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
TAPA_FUNC vec_t<T, length> truncated(const vec_t<T, N>& vec) {
  TAPA_PRAGMA(HLS inline);
  return truncated<0, length>(vec);
}

/// Returns v1[:] + v2[:].
template <typename T, int N1, int N2>
TAPA_FUNC vec_t<T, N1 + N2> cat(const vec_t<T, N1>& v1,
                                const vec_t<T, N2>& v2) {
  TAPA_PRAGMA(HLS inline);
#if defined(TAPA_TARGET_AIE_)
  if constexpr (N1 == N2 && internal::is_native_vector<T, N1>::value &&
                internal::is_native_vector<T, N1 + N2>::value) {
    return ::aie::concat(v1.v, v2.v);
  }
#endif
  vec_t<T, N1 + N2> result;
  for (int i = 0; i < N1; ++i) {
    TAPA_PRAGMA(HLS unroll);
    result.set(i, v1[i]);
  }
  for (int i = 0; i < N2; ++i) {
    TAPA_PRAGMA(HLS unroll);
    result.set(i + N1, v2[i]);
  }
  return result;
}

/// Returns vec[:] + [val].
template <typename T, int N>
TAPA_FUNC vec_t<T, N + 1> cat(const vec_t<T, N>& vec, const T& val) {
  TAPA_PRAGMA(HLS inline);
  return cat(vec, make_vec<1>(val));
}

/// Returns [val] + vec[:].
template <typename T, int N>
TAPA_FUNC vec_t<T, N + 1> cat(const T& val, const vec_t<T, N>& vec) {
  TAPA_PRAGMA(HLS inline);
  return cat(make_vec<1>(val), vec);
}

template <typename T, typename... Args>
TAPA_FUNC auto cat(T arg, Args... args) {
  TAPA_PRAGMA(HLS inline);
  return cat(arg, cat(args...));
}

namespace internal {

// In the flattened pair, lane i of the zipped order corresponds to lane
// j of the split order. The inverse uses the same wiring in reverse.
template <int kStep, bool Zip, typename T, int N>
TAPA_FUNC std::pair<vec_t<T, N>, vec_t<T, N>> interleave(const vec_t<T, N>& a,
                                                         const vec_t<T, N>& b) {
  TAPA_PRAGMA(HLS inline);
  static_assert(kStep > 0 && N % kStep == 0, "a run of lanes divides N");
#if defined(TAPA_TARGET_AIE_)
  if constexpr (is_native_vector<T, N>::value) {
    const auto [lo, hi] = Zip ? ::aie::interleave_zip(a.v, b.v, kStep)
                              : ::aie::interleave_unzip(a.v, b.v, kStep);
    return {vec_t<T, N>(lo), vec_t<T, N>(hi)};
  }
#endif
  std::pair<vec_t<T, N>, vec_t<T, N>> result;
  for (int i = 0; i < 2 * N; ++i) {
    TAPA_PRAGMA(HLS unroll);
    const int run = i / kStep;
    const int j = (run % 2) * N + (run / 2) * kStep + i % kStep;
    const int from = Zip ? j : i;
    const int to = Zip ? i : j;
    (to < N ? result.first : result.second)
        .set(to % N, from < N ? a[from] : b[from - N]);
  }
  return result;
}

}  // namespace internal

/// Interleaves `a` and `b` in runs of `kStep` lanes, `{a[0:kStep],
/// b[0:kStep], a[kStep:2 * kStep], ...}`: lanes [0, N) of the result in
/// `.first`, [N, 2N) in `.second`. On the AI Engine it is one shuffle of a
/// native vector, like `aie::interleave_zip`; in HLS it is wiring.
template <int kStep, typename T, int N>
TAPA_FUNC std::pair<vec_t<T, N>, vec_t<T, N>> interleave_zip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  TAPA_PRAGMA(HLS inline);
  return internal::interleave<kStep, true>(a, b);
}

/// The inverse of `interleave_zip`: of the lanes `{a, b}`, the runs of
/// `kStep` at even positions go to `.first` and those at odd positions to
/// `.second`, in order (`aie::interleave_unzip`).
template <int kStep, typename T, int N>
TAPA_FUNC std::pair<vec_t<T, N>, vec_t<T, N>> interleave_unzip(
    const vec_t<T, N>& a, const vec_t<T, N>& b) {
  TAPA_PRAGMA(HLS inline);
  return internal::interleave<kStep, false>(a, b);
}

#define TAPA_VEC_DEFINE_FUNC(func, expr)        \
  template <typename T>                         \
  TAPA_FUNC T func(const vec_t<T, 1>& vec) {    \
    TAPA_PRAGMA(HLS inline);                    \
    return vec[0];                              \
  }                                             \
  template <typename T, int N>                  \
  TAPA_FUNC T func(const vec_t<T, N>& vec) {    \
    TAPA_PRAGMA(HLS inline);                    \
    const T x = func(truncated<N / 2>(vec));    \
    const T y = func(truncated<N / 2, N>(vec)); \
    return expr;                                \
  }
#if !defined(TAPA_TARGET_AIE_)
TAPA_VEC_DEFINE_FUNC(sum, internal::lane_bits(x, y) + y)
#endif
TAPA_VEC_DEFINE_FUNC(product, internal::lane_bits(x, y) * y)
#undef TAPA_VEC_DEFINE_FUNC

}  // namespace tapa

#undef TAPA_FUNC
#undef TAPA_PRAGMA
