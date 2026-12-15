// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <array>
#include <cstddef>
#include <cstdint>

#include <limits>
#include <type_traits>

#include "tapa/base/util.h"

#include "tapa/base/directives.inc"

namespace tapa {

inline constexpr uint64_t kStreamDefaultDepth = 2;
inline constexpr uint64_t kStreamInfiniteDepth =
    std::numeric_limits<uint64_t>::max();

#if defined(TAPA_TARGET_AIE_)
template <typename T, int N, bool Native>
#else
template <typename T, int N>
#endif
struct vec_t;

namespace internal {

template <typename T>
struct StreamLanes {
  using Lane = T;
  static constexpr size_t count = 1;
};
#if defined(TAPA_TARGET_AIE_)
template <typename T, int N, bool Native>
struct StreamLanes<vec_t<T, N, Native>> : StreamLanes<T> {
#else
template <typename T, int N>
struct StreamLanes<vec_t<T, N>> : StreamLanes<T> {
#endif
  static constexpr size_t count = N * StreamLanes<T>::count;
};

// Only the host and AI Engine codecs need this C++17 matcher. This
// header is also used by the C++14 HLS compiler.
#if __cplusplus >= 201703L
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
#endif

// The device consumes a packed FIFO word. Host queues keep T aligned
// even in an array of tokens. StreamCodec packs the transport bytes.
template <typename T>
#if defined(TAPA_TARGET_DEVICE_)
struct [[gnu::packed]] elem_t {
#else
struct elem_t {
#endif
  T val;
  bool eot;
};

// An output view shares the target's frame lifetime but exposes only
// writes. Save the address immediately so a slot survives moving its view.
template <typename T, typename Frame, typename Port>
class frame_output : private Frame {
  // Older HLS compilers check access to inherited constructors here as
  // well as on Frame. Only the port can construct either kind of view.
  friend Port;
  using Frame::Frame;

 public:
  // A pointer to the inherited member would require private base access.
  TAPA_FUNC void release() {
    TAPA_PRAGMA(HLS inline)
    Frame::release();
  }

  class slot {
   public:
    // Pass the assigned value through a chain without reading the slot.
    TAPA_FUNC const T& operator=(const T& value) {
      TAPA_PRAGMA(HLS inline)
      Frame::store(at_, value);
      return value;
    }

   private:
    friend class frame_output;
    TAPA_FUNC explicit slot(typename Frame::address at) : at_(at) {}
    const typename Frame::address at_;
  };

  TAPA_FUNC slot operator[](int i) {
    TAPA_PRAGMA(HLS inline)
    return slot(this->locate(i));
  }
};

// One iteration moves the smallest group of whole stream elements (T)
// and whole buffer values (U) covering the same bytes.
template <typename T, typename U>
struct bulk_layout {
  static_assert(sizeof(U) % sizeof(T) == 0 || sizeof(T) % sizeof(U) == 0,
                "a bulk transfer needs the value size and the element size to "
                "divide one another");
  static constexpr size_t kBytes = sizeof(T) > sizeof(U) ? sizeof(T)
                                                         : sizeof(U);
  static constexpr int kValues = kBytes / sizeof(U);
  static constexpr int kElements = kBytes / sizeof(T);
  using values = std::array<U, kValues>;
  using elements = std::array<T, kElements>;
};

// Copy through array indices so HLS preserves the banks of every dimension.
template <typename U>
void bulk_copy(U& dst, const U& src) {
  TAPA_PRAGMA(HLS inline)
  if constexpr (std::is_array<U>::value) {
    for (size_t i = 0; i < std::extent<U>::value; ++i) {
      TAPA_PRAGMA(HLS unroll)
      bulk_copy(dst[i], src[i]);
    }
  } else {
    dst = src;
  }
}

// Each step gathers one group from the source, then scatters the
// same bytes to the destination. Matching types transfer directly,
// without a temporary array or bit cast.
template <bool Write, typename T, typename U, typename Stream>
void bulk_transfer(Stream& s, std::conditional_t<Write, const U, U>* data,
                   int n) {
  TAPA_PRAGMA(HLS inline)
  using layout = bulk_layout<T, U>;
  for (int i = 0; i < n; i += layout::kValues) {
    TAPA_PRAGMA(HLS pipeline II = 1)
    if constexpr (std::is_same<T, U>::value) {
      if constexpr (Write)
        s.write(data[i]);
      else
        data[i] = s.read();
    } else {
      // Read T into U. Reverse the grouping to write U into T.
      using order = std::conditional_t<Write, bulk_layout<U, T>, layout>;
      typename order::elements source;
      for (int k = 0; k < order::kElements; ++k) {
        TAPA_PRAGMA(HLS unroll)
        if constexpr (Write)
          bulk_copy(source[k], data[i + k]);
        else
          source[k] = s.read();
      }
      const auto dest = ::tapa::bit_cast<typename order::values>(source);
      for (int k = 0; k < order::kValues; ++k) {
        TAPA_PRAGMA(HLS unroll)
        if constexpr (Write)
          s.write(dest[k]);
        else
          bulk_copy(data[i + k], dest[k]);
      }
    }
  }
}

}  // namespace internal

// Keeps every stream or memory access after the fence behind every one
// before it. Synthesis orders accesses to different ports only by their
// data: HLS may issue a read in the same cycle as an earlier write, or ahead
// of it, and the AI Engine compiler may move a read above a write in an
// earlier loop. A task whose read waits on its own earlier write, such as
// one in a ring, then deadlocks in hardware, though software simulation,
// where the fence is a no-op, completes. Each target's `stream.h` defines it.
void fence();

}  // namespace tapa

#undef TAPA_FUNC
#undef TAPA_PRAGMA
