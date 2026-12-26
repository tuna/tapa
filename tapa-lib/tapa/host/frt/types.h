#pragma once

#include <array>
#include <cstddef>
#include <cstring>
#include <memory>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>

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

template <typename T>
struct IntegerWidth<
    T, std::enable_if_t<is_builtin_int<T>::value && !std::is_same_v<T, bool>>>
    : std::integral_constant<int, tapa::widthof<T>()> {};
template <int W>
struct IntegerWidth<ap_uint<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<ap_int<W>> : std::integral_constant<int, W> {};

namespace frt {

using ::tapa::internal::IntegerWidth;
using ::tapa::internal::StreamWidth;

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

  // A contiguous value copies the same low bytes in either direction.
  template <bool Pack>
  static void transfer(void* dst, const void* src) {
    memcpy(dst, src, kBytes);
    if constexpr (kBits % 8 != 0)
      static_cast<unsigned char*>(dst)[kBytes - 1] &= (1u << (kBits % 8)) - 1;
  }

  static std::array<char, kBytes> Encode(const T& val) {
    std::array<char, kBytes> bytes;
    transfer<true>(bytes.data(), std::addressof(val));
    return bytes;
  }

  template <typename Bytes>
  static T Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    // The vendor default constructor masks a word it has not initialized.
    // Start integer storage at zero before copying a partial word.
    T val = [] {
      if constexpr (IntegerWidth<T>::value) return T(0);
      return T{};
    }();
    transfer<false>(std::addressof(val), bytes.data());
    if constexpr (kBits) frt::RestoreSign(val);
    return val;
  }
};

// A vector stream packs consecutive lanes from bit zero, including across
// nested vector boundaries. Scalar registers and mmap objects keep their
// own layouts. A raw record remains opaque even if it has a width member.
template <typename T>
struct StreamCodec<elem_t<T>> : StreamLayout<T> {
  using Layout = StreamLayout<T>;
  using Payload = std::conditional_t<Layout::kPacked, Layout, StreamCodec<T>>;
  static constexpr size_t kBytes = Payload::kBytes + 1;

  static std::array<char, kBytes> Encode(const elem_t<T>& val) {
    std::array<char, kBytes> bytes;
    Payload::template transfer<true>(bytes.data(), std::addressof(val.val));
    bytes.back() = val.eot;
    return bytes;
  }

  // Vendor integers need not be trivially copyable. Initialize each
  // immutable row from its lanes through vec_t's array constructor.
  template <typename V, typename Lane, size_t... I>
  static V MakeVector(const Lane* lanes, std::index_sequence<I...>) {
    using U = typename V::value_type;
    if constexpr (std::is_same_v<std::remove_cv_t<U>, Lane>) {
      return V(std::array<U, V::length>{lanes[I]...});
    } else {
      return V(std::array<U, V::length>{
          MakeVector<U>(lanes + I * StreamLanes<U>::count,
                        std::make_index_sequence<U::length>{})...});
    }
  }

  template <typename Bytes>
  static elem_t<T> Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    const bool eot = bytes[kBytes - 1] != 0;
    using Lane = typename Layout::Lane;
    if constexpr (Layout::kNumericVector && std::is_const_v<Lane>) {
      // Restore the sign while the lanes are mutable. Writing even the
      // payload bits directly into a const row would modify a const object.
      std::array<std::remove_cv_t<Lane>, Layout::kCount> lanes{};
      static_assert(sizeof(lanes) == sizeof(T));
      Payload::template transfer<false>(lanes.data(), bytes.data());
      for (auto& lane : lanes) frt::RestoreSign(lane);
#if defined(__has_builtin)
#if __has_builtin(__builtin_bit_cast)
      // Avoid expanding large arrays lane by lane on modern compilers.
      if constexpr (std::is_trivially_copyable_v<T>) {
        return {__builtin_bit_cast(T, lanes), eot};
      } else
#endif
#endif
      {
        return {
            MakeVector<T>(lanes.data(), std::make_index_sequence<T::length>{}),
            eot};
      }
    } else {
      elem_t<T> val{};
      Payload::template transfer<false>(std::addressof(val.val), bytes.data());
      frt::RestoreSign(val.val);
      val.eot = eot;
      return val;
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
