#pragma once

#include <type_traits>

namespace tapa {
namespace internal {

// Strict standard-library modes need not recognize compiler integers.
// Record the declared width of _BitInt separately from sizeof and defer
// make_unsigned until an integral promotion actually needs it.
template <typename T>
struct native_integer : std::is_integral<T> {
  static constexpr int width = 0;
  using make_unsigned = std::make_unsigned<T>;
};

template <typename U, int W = 0>
struct extended_integer : std::true_type {
  static constexpr int width = W;
  struct make_unsigned {
    using type = U;
  };
};

#ifdef __SIZEOF_INT128__
template <>
struct native_integer<__int128> : extended_integer<unsigned __int128> {};
template <>
struct native_integer<unsigned __int128> : native_integer<__int128> {};
#endif
#ifdef __BITINT_MAXWIDTH__
template <int W>
struct native_integer<unsigned _BitInt(W)>
    : extended_integer<unsigned _BitInt(W), W> {};
template <int W>
struct native_integer<_BitInt(W)> : native_integer<unsigned _BitInt(W)> {};
#endif

template <typename T>
using bitint_width = std::integral_constant<int, native_integer<T>::width>;
template <typename T>
using is_builtin_int =
    std::conditional_t<(bitint_width<T>::value != 0), std::is_integral<T>,
                       native_integer<T>>;

// Zero denotes an ordinary object whose storage determines the wire size.
template <typename T, typename = void>
struct IntegerWidth : bitint_width<T> {};

template <typename T, typename = void>
struct StreamWidth : IntegerWidth<T> {};

}  // namespace internal
}  // namespace tapa
