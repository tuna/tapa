#pragma once

#include <algorithm>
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

// The wire omits padding. Some ap_int operations, including division,
// widen the underlying word directly. Reassign the sign bit through the
// vendor API so it restores the word's sign extension on every lane.
template <typename T>
void RestoreSign(T& value) {
  using Lane = typename StreamLanes<T>::Lane;
  constexpr int width = IntegerWidth<Lane>::value;
  if constexpr (std::is_same_v<Lane, ap_int<width>> &&
                width < sizeof(Lane) * 8) {
    if constexpr (std::is_same_v<T, Lane>) {
      value[width - 1] = static_cast<bool>(value[width - 1]);
    } else {
      for (int i = 0; i < T::length; ++i) frt::RestoreSign(value[i]);
    }
  }
}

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
    if constexpr (kBits) frt::RestoreSign(val);
    return val;
  }
};

// A vector stream packs consecutive lanes from bit zero, including across
// nested vector boundaries. Scalar registers and mmap objects keep their
// own layouts. A raw record remains opaque even if it has a width member.
template <typename T>
struct StreamCodec<elem_t<T>> {
  using Payload = StreamCodec<T>;
  using Lane = typename StreamLanes<T>::Lane;
  static constexpr size_t kCount = StreamLanes<T>::count;
  static constexpr size_t kBits = StreamWidth<Lane>::value;
  static constexpr size_t kStride = sizeof(Lane) * 8;
  static constexpr bool kPacked =
      !std::is_same_v<T, Lane> && kCount && kBits && kBits < kStride;
  static constexpr size_t kBytes =
      (kPacked ? (kBits * kCount + 7) / 8 : Payload::kBytes) + 1;

  static std::array<char, kBytes> Encode(const elem_t<T>& val) {
    std::array<char, kBytes> bytes;
    Copy<true>(bytes.data(), &val.val);
    bytes.back() = val.eot;
    return bytes;
  }

  template <typename Bytes>
  static elem_t<T> Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    elem_t<T> val{};
    Copy<false>(&val.val, bytes.data());
    frt::RestoreSign(val.val);
    val.eot = bytes[kBytes - 1] != 0;
    return val;
  }

 private:
  template <bool Pack>
  static void Copy(void* dst, const void* src) {
    if constexpr (!kPacked) {
      Payload::Copy(dst, src);
    } else {
      static_assert(sizeof(T) == kCount * sizeof(Lane));
      auto* out = static_cast<unsigned char*>(dst);
      const auto* in = static_cast<const unsigned char*>(src);
      for (size_t i = 0; i < kCount; ++i) {
        size_t from = i * (Pack ? kStride : kBits);
        size_t to = i * (Pack ? kBits : kStride);
        // Stop at either byte boundary. Each new byte starts with zero
        // padding, even when a lane occupies less than one byte.
        for (size_t left = kBits; left;) {
          const size_t n = std::min(left, 8 - std::max(from % 8, to % 8));
          const unsigned bits = (in[from / 8] >> (from % 8)) & ((1u << n) - 1);
          if (to % 8 == 0) out[to / 8] = 0;
          out[to / 8] |= bits << (to % 8);
          from += n;
          to += n;
          left -= n;
        }
      }
    }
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
