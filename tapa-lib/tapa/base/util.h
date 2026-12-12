// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <climits>
#include <cstdint>
#include <type_traits>

// The AI Engine's C++ library has no iostreams.
#if !defined(TAPA_TARGET_AIE_)
#include <ostream>
#endif

namespace tapa {

namespace internal {

// Two uint16_t samples promote to signed int before multiplication, which
// cannot hold 65535 * 65535. Use unsigned arithmetic for that product, even
// when one sample is a scalar. Preserve wider and user-defined operands.
template <typename L, typename R>
inline constexpr auto lane_product(const L& x, const R& y) {
  constexpr bool widen =
      std::is_integral<L>::value && std::is_integral<R>::value &&
      (std::is_same<L, uint16_t>::value || std::is_same<R, uint16_t>::value) &&
      std::is_same<decltype(x * y), int>::value;
  using X = std::conditional_t<widen, uint32_t, const L&>;
  using Y = std::conditional_t<widen, uint32_t, const R&>;
  return static_cast<X>(x) * static_cast<Y>(y);
}

// Native bit-precise integers have a padded object layout, just like
// arbitrary-precision classes, but no static width member.
template <typename T>
struct bitint_width : std::integral_constant<int, 0> {};
#ifdef __BITINT_MAXWIDTH__
template <int W>
struct bitint_width<_BitInt(W)> : std::integral_constant<int, W> {};
template <int W>
struct bitint_width<unsigned _BitInt(W)> : std::integral_constant<int, W> {};
#endif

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

template <typename To, typename From>
inline typename std::enable_if<sizeof(To) == sizeof(From), To>::type  //
bit_cast(From from) noexcept;

template <typename Addr, typename Payload>
struct packet {
  Addr addr;
  Payload payload;
};

#if !defined(TAPA_TARGET_AIE_)
template <typename Addr, typename Payload>
inline std::ostream& operator<<(std::ostream& os,
                                const packet<Addr, Payload>& obj) {
  return os << "{addr: " << obj.addr << ", payload: " << obj.payload << "}";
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
