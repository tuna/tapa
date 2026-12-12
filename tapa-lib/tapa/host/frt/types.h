#pragma once

#include <array>
#include <cstddef>
#include <cstring>
#include <string>
#include <string_view>
#include <type_traits>

#include <glog/logging.h>

#include "tapa/base/int.h"
#include "tapa/base/stream.h"
#include "tapa/base/util.h"

// Recognize vendor integer payloads without requiring vendor headers on hosts.
template <int W>
struct ap_uint;
template <int W>
struct ap_int;

namespace tapa {
namespace internal {
namespace frt {

template <typename T, typename = void>
struct IntegerWidth : bitint_width<T> {};
template <typename T>
struct IntegerWidth<
    T, std::enable_if_t<is_builtin_int<T>::value && !std::is_same_v<T, bool>>>
    : std::integral_constant<int, tapa::widthof<T>()> {};
template <int W>
struct IntegerWidth<tapa::u<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<tapa::i<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<ap_uint<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<ap_int<W>> : std::integral_constant<int, W> {};

template <typename T, typename = void>
struct StreamWidth : IntegerWidth<T> {};

// The vendor's unscoped mode enums cannot be forward declared. Match the
// fixed-point signature and its format constants for both implementations.
template <template <int, int, auto, auto, int> class F, int W, int I, auto Q,
          auto O, int N>
struct StreamWidth<
    F<W, I, Q, O, N>,
    std::enable_if_t<
        F<W, I, Q, O, N>::width == W && F<W, I, Q, O, N>::iwidth == I &&
        F<W, I, Q, O, N>::qmode == Q && F<W, I, Q, O, N>::omode == O>>
    : std::integral_constant<int, W> {};

// Scalar registers and stream payloads use the declared bits. Objects in
// memory, including mmap elements, retain their full C++ layout.
template <typename T>
struct StreamCodec {
  static constexpr size_t kBits = StreamWidth<T>::value;
  static constexpr size_t kBytes = kBits == 0 ? sizeof(T) : (kBits + 7) / 8;
  static_assert(kBytes <= sizeof(T));

  static void Copy(void* dst, const void* src) {
    memcpy(dst, src, kBytes);
    if constexpr (kBits % 8 != 0)
      static_cast<unsigned char*>(dst)[kBytes - 1] &= (1u << (kBits % 8)) - 1;
  }

  static std::array<char, kBytes> Encode(const T& val) {
    std::array<char, kBytes> bytes;
    Copy(bytes.data(), &val);
    return bytes;
  }

  template <typename Bytes>
  static T Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    T val{};
    Copy(&val, bytes.data());
    return val;
  }
};

template <typename T>
struct StreamCodec<elem_t<T>> {
  using Payload = StreamCodec<T>;
  static constexpr size_t kBytes = Payload::kBytes + 1;

  static std::array<char, kBytes> Encode(const elem_t<T>& val) {
    std::array<char, kBytes> bytes;
    Payload::Copy(bytes.data(), &val.val);
    bytes.back() = val.eot;
    return bytes;
  }

  template <typename Bytes>
  static elem_t<T> Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    elem_t<T> val{};
    Payload::Copy(&val.val, bytes.data());
    val.eot = bytes[Payload::kBytes] != 0;
    return val;
  }
};

template <typename T>
std::string ToBinaryString(const T& val) {
  const auto bytes = StreamCodec<T>::Encode(val);
  return {bytes.data(), bytes.size()};
}

template <typename T>
T FromBinaryString(std::string_view bytes) {
  return StreamCodec<T>::Decode(bytes);
}

}  // namespace frt
}  // namespace internal
}  // namespace tapa
