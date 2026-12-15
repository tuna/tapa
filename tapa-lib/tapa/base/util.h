// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <climits>
#include <cstdint>
#include <type_traits>

#include "tapa/base/integer_traits.h"

// The AI Engine's C++ library has no iostreams.
#if !defined(TAPA_TARGET_AIE_)
#include <cstring>
#include <memory>
#include <ostream>
#endif

#include "tapa/base/directives.inc"

namespace tapa {

namespace internal {

// A scalar's arithmetic type and the value to broadcast during an in-place
// update. A bit or range proxy needs the selected value before any write.
template <typename T, typename = void>
struct lane_value {
  using type = T;
  struct snapshot {
    std::decay_t<const T> value;
  };
};
template <typename T>
using lane_value_t = typename lane_value<std::remove_cv_t<T>>::type;

// Integral lane sums, differences and products keep the low bits. Convert
// one operand to the unsigned counterpart of the promoted arithmetic type,
// including for two uint16_t samples whose product can overflow int. Leave
// floating-point and overloaded operations to their original operands.
template <typename L, typename R>
inline constexpr decltype(auto) lane_bits(const L& x, const R&) {
  using A = lane_value_t<L>;
  using B = lane_value_t<R>;
  constexpr bool integral =
      native_integer<A>::value && native_integer<B>::value;
  using Promoted = std::conditional_t<integral, std::common_type<A, B, int>,
                                      std::common_type<int>>;
  using U =
      typename native_integer<typename Promoted::type>::make_unsigned::type;
  return static_cast<std::conditional_t<integral, U, const L&>>(x);
}

template <typename T, int width = T::width>
inline constexpr int widthof(int) {
  return T::width;
}

template <typename T>
inline constexpr int widthof(short) {
  constexpr int width = bitint_width<typename std::remove_cv<T>::type>::value;
  return width ? width : sizeof(T) * CHAR_BIT;
}

}  // namespace internal

template <typename T>
inline constexpr int widthof() {
  return internal::widthof<T>(0);
}

template <typename T>
inline constexpr int widthof(T) {
  return internal::widthof<T>(0);
}

template <uint64_t N>
inline constexpr uint64_t round_up_div(uint64_t i) {
  return i == 0 ? 0 : ((i - 1) / N + 1);
}

template <uint64_t N>
inline constexpr uint64_t round_up(uint64_t i) {
  return round_up_div<N>(i) * N;
}

/// Yields one clock cycle on synthesis targets (vendor ap_wait). A no-op in
/// software simulation, where tasks run as coroutines without a clock.
void wait() noexcept;

/// Yields @p n clock cycles on synthesis targets (vendor ap_wait_n). A no-op
/// in software simulation, like the nullary form.
void wait(int n) noexcept;

// The analyzer needs only the equal-size constraint. Host and HLS also
// accept vendor types that do not satisfy the builtin's trivial-copy check.
#if defined(TAPA_TARGET_STUB_)
template <typename To, typename From>
std::enable_if_t<sizeof(To) == sizeof(From), To> bit_cast(From from) noexcept;
#else
template <typename To, typename From>
TAPA_FUNC std::enable_if_t<sizeof(To) == sizeof(From), To> bit_cast(
    From from) noexcept {
#if defined(TAPA_TARGET_AIE_)
  return __builtin_bit_cast(To, from);
#else
  TAPA_PRAGMA(HLS inline)
  To to;
  std::memcpy(static_cast<void*>(std::addressof(to)), std::addressof(from),
              sizeof(To));
  return to;
#endif
}
#endif

#undef TAPA_FUNC
#undef TAPA_PRAGMA

template <typename Addr, typename Payload>
struct packet {
  Addr addr;
  Payload payload;
};

#if !defined(TAPA_TARGET_AIE_)
template <typename Addr, typename Payload>
inline auto operator<<(std::ostream& os, const packet<Addr, Payload>& obj)
    -> decltype(void(os << obj.addr), void(os << obj.payload), os) {
  os << "{addr: " << obj.addr;
  os << ", payload: " << obj.payload;
  return os << "}";
}
#endif

}  // namespace tapa

#define TAPA_WHILE_NOT_EOT(fifo)                                \
  for (bool tapa_##fifo##_valid;                                \
       !fifo.eot(tapa_##fifo##_valid) || !tapa_##fifo##_valid;) \
    if (tapa_##fifo##_valid)

#define TAPA_WHILE_NEITHER_EOT(fifo1, fifo2)                          \
  for (bool tapa_##fifo1##_valid, tapa_##fifo2##_valid;               \
       (!fifo1.eot(tapa_##fifo1##_valid) || !tapa_##fifo1##_valid) && \
       (!fifo2.eot(tapa_##fifo2##_valid) || !tapa_##fifo2##_valid);)  \
    if (tapa_##fifo1##_valid && tapa_##fifo2##_valid)

#define TAPA_WHILE_NONE_EOT(fifo1, fifo2, fifo3)                              \
  for (bool tapa_##fifo1##_valid, tapa_##fifo2##_valid, tapa_##fifo3##_valid; \
       (!fifo1.eot(tapa_##fifo1##_valid) || !tapa_##fifo1##_valid) &&         \
       (!fifo2.eot(tapa_##fifo2##_valid) || !tapa_##fifo2##_valid) &&         \
       (!fifo3.eot(tapa_##fifo3##_valid) || !tapa_##fifo3##_valid);)          \
    if (tapa_##fifo1##_valid && tapa_##fifo2##_valid && tapa_##fifo3##_valid)
