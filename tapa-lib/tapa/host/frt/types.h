#pragma once

#include <array>
#include <cstddef>
#include <memory>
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

namespace tapa::internal {

template <typename T>
struct IntegerWidth<
    T, std::enable_if_t<is_builtin_int<T>::value && !std::is_same_v<T, bool>>>
    : std::integral_constant<int, tapa::widthof<T>()> {};
template <int W>
struct IntegerWidth<ap_uint<W>> : std::integral_constant<int, W> {};
template <int W>
struct IntegerWidth<ap_int<W>> : std::integral_constant<int, W> {};

namespace frt {

// The wire omits padding. Some ap_int operations, including division,
// widen the underlying word directly. Reassign the sign bit through the
// vendor API so it restores the word's sign extension on every lane.
template <typename T, typename Storage>
void RestoreSign(Storage& value) {
  using Lane = std::remove_const_t<typename StreamLanes<T>::Lane>;
  constexpr int width = IntegerWidth<Lane>::value;
  if constexpr (std::is_same_v<Lane, ap_int<width>> &&
                width < sizeof(Lane) * 8) {
    if constexpr (std::is_same_v<Storage, Lane>) {
      value[width - 1] = static_cast<bool>(value[width - 1]);
    } else {
      for (int i = 0; i < T::length; ++i)
        frt::RestoreSign<typename T::value_type>(value[i]);
    }
  }
}

// Scalars carry one contiguous value. A stream token packs numeric
// lanes from bit zero and appends a separate end flag.
template <typename T, bool Token = false>
struct StreamCodec {
  using Value = std::conditional_t<Token, elem_t<T>, T>;
  using Layout = StreamLayout<T, Token>;
  static constexpr size_t kBytes = Layout::kBytes + Token;

  static std::array<char, kBytes> Encode(const Value& val) {
    std::array<char, kBytes> bytes;
    if constexpr (Token) {
      Layout::template transfer<true>(bytes.data(), std::addressof(val.val));
      bytes.back() = val.eot;
    } else {
      Layout::template transfer<true>(bytes.data(), std::addressof(val));
    }
    return bytes;
  }

  template <typename Bytes>
  static Value Decode(const Bytes& bytes) {
    CHECK_EQ(bytes.size(), kBytes);
    auto decode = [&](auto& payload) __attribute__((always_inline)) {
      Layout::template transfer<false>(std::addressof(payload), bytes.data());
      if constexpr (Layout::kNumeric) frt::RestoreSign<T>(payload);
    };
    if constexpr (!Token) {
      T val = internal::initial_slot<T, T>();
      decode(val);
      return val;
    } else if constexpr (immutable_vector<T>) {
      auto val = internal::initial_slot<T>();
      decode(val.lanes);
      return {val, bytes[kBytes - 1] != 0};
    } else {
      Value val{internal::initial_slot<T>(), bytes[kBytes - 1] != 0};
      decode(val.val);
      return val;
    }
  }
};

template <typename T>
struct StreamCodec<elem_t<T>> : StreamCodec<T, true> {};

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
}  // namespace tapa::internal
