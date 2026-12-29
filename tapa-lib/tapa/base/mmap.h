#pragma once

#include <array>
#include <cstdint>
#include <type_traits>

namespace tapa {

/// A request for `n` consecutive elements of an `async_mmap`, starting at
/// element `offset`: `mem.read_addr.write({offset, n})` reads them in order
/// on `read_data`, `mem.write_addr.write({offset, n})` takes them in order
/// from `write_data`. An element index on its own requests one element. A
/// burst holds fewer than 2^32 elements.
struct burst {
  burst() = default;
  // A template, so `{i, n}` takes any integer types without narrowing.
  template <typename Offset, typename Count>
  constexpr burst(Offset offset, Count n) : offset(offset), n(n) {}

  int64_t offset = 0;
  int64_t n = 0;
};

namespace internal {

// A mover carries memory in whole words. Payload lanes keep their
// storage stride, and a write header may use every bit of a beat.
template <typename T>
using memory_beat = std::array<uint32_t, sizeof(T) / sizeof(uint32_t)>;

// The PL write mover receives a burst header and its data over one FIFO.
// Use the smaller of the two widths so neither needs padding.
template <typename T>
using write_beat =
    std::conditional_t<(sizeof(T) > sizeof(burst)), burst, memory_beat<T>>;

// The request an AI Engine task's kernel sends on each request channel it
// uses once its body returns: the PL mover then finishes and returns.
inline constexpr burst end_of_requests() { return burst(0, -1); }
inline constexpr bool ends_requests(const burst& value) { return value.n < 0; }

}  // namespace internal
}  // namespace tapa
