// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <array>
#include <cstddef>
#include <cstdint>

#include <algorithm>
#include <limits>
#include <type_traits>
#include <utility>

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

// A const row still contributes all its lanes. Keep their qualification
// when deciding whether the stream needs assignable lane storage.
template <typename T>
struct StreamLanes<const T> : StreamLanes<T> {
  using Lane = const typename StreamLanes<T>::Lane;
};

template <typename V>
constexpr bool immutable_vector =
    std::is_const<typename StreamLanes<V>::Lane>::value &&
    !std::is_same<V, typename StreamLanes<V>::Lane>::value;

// Host and HLS can replace a whole vector in a stream or a frame.
// The lanes of a const row must be initialized, never assigned to.
// HLS also uses this storage for byte-wide Boolean lanes.
template <typename T,
          typename Lane = std::remove_const_t<typename StreamLanes<T>::Lane>>
struct LanePayload {
  using Storage = std::array<Lane, StreamLanes<T>::count>;
  static_assert(sizeof(T) == sizeof(Storage), "incompatible lane storage");
  Storage lanes;

  LanePayload() = default;
  LanePayload(const T& value) : lanes(convert<Storage>(value)) {}
  operator T() const { return convert<T>(lanes); }

 private:
  template <typename To, typename From>
  static To convert(const From& value) {
    TAPA_PRAGMA(HLS inline)
    if constexpr (!immutable_vector<T>) return ::tapa::bit_cast<To>(value);
#if defined(__has_builtin)
#if __has_builtin(__builtin_bit_cast)
    // Avoid expanding large vectors lane by lane on modern compilers.
    else if constexpr (std::is_trivially_copyable<To>::value &&
                       std::is_trivially_copyable<From>::value)
      return __builtin_bit_cast(To, value);
#endif
#endif
    else if constexpr (std::is_same<To, T>::value)
      return load<T>(value.data(), std::make_index_sequence<T::length>{});
    else
      return store(value, std::make_index_sequence<StreamLanes<T>::count>{});
  }

  // Vendor integers need not be trivially copyable. Initialize each
  // lane through its type, including records without a default constructor.
  template <typename V>
  static Lane get(const V& value, size_t i) {
    TAPA_PRAGMA(HLS inline)
    if constexpr (std::is_same<V, typename StreamLanes<V>::Lane>::value) {
      return static_cast<Lane>(value);
    } else {
      constexpr auto stride = StreamLanes<typename V::value_type>::count;
      return get(value[i / stride], i % stride);
    }
  }

  template <size_t... I>
  static Storage store(const T& value, std::index_sequence<I...>) {
    TAPA_PRAGMA(HLS inline)
    return {get(value, I)...};
  }

  template <typename V, size_t... I>
  static V load(const Lane* values, std::index_sequence<I...>) {
    TAPA_PRAGMA(HLS inline)
    using U = typename V::value_type;
    using Scalar = std::remove_const_t<typename StreamLanes<V>::Lane>;
    if constexpr (std::is_same<std::remove_const_t<U>, Scalar>::value) {
      return V(std::array<U, V::length>{static_cast<Scalar>(values[I])...});
    } else {
      return V(std::array<U, V::length>{
          load<U>(values + I * StreamLanes<U>::count,
                  std::make_index_sequence<U::length>{})...});
    }
  }
};

template <typename T>
struct StreamStorage
    : std::conditional<immutable_vector<T>, LanePayload<T>, T> {};

// A bulk buffer can be an array of immutable vectors. Keep its shape
// so HLS can still address every bank through the original indices.
template <typename T, size_t N>
struct StreamStorage<T[N]> {
  using type = typename StreamStorage<T>::type[N];
};

template <typename T>
using stream_slot = typename StreamStorage<T>::type;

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

// Numeric streams omit the padding of each lane. An ordinary record
// transfers its full object representation, even if it declares a width.
template <typename T>
struct StreamLayout {
  using Lane = typename StreamLanes<T>::Lane;
  static constexpr size_t kCount = StreamLanes<T>::count;
  static constexpr size_t kBits = StreamWidth<std::remove_cv_t<Lane>>::value;
  static constexpr size_t kStride = sizeof(Lane) * 8;
  static constexpr bool kNumeric = kCount && kBits;
  static constexpr bool kLanePadding = kNumeric && kBits < kStride;
  static constexpr bool kPacked = kLanePadding && !std::is_same_v<T, Lane>;
  static constexpr size_t kPayload = kNumeric ? kBits * kCount : sizeof(T) * 8;
  static constexpr size_t kBytes = (kPayload + 7) / 8;

  // Each lane byte touches at most two wire bytes. Inline the transfer
  // so host compilers can vectorize the copy at the storage stride.
  template <bool Pack, bool KeepStride = false>
  [[gnu::always_inline]] static void transfer(void* dst, const void* src) {
    static_assert(sizeof(T) == kCount * sizeof(Lane));
    auto* out = static_cast<unsigned char*>(dst);
    const auto* in = static_cast<const unsigned char*>(src);
    for (size_t i = 0; i < kCount; ++i) {
      const auto shift = KeepStride ? 0 : i * kBits % 8;
      const auto copy = [&](size_t j, unsigned n) {
        const auto lane = i * sizeof(Lane) + j;
        const auto wire = KeepStride ? lane : i * kBits / 8 + j;
        const auto mask = (1u << n) - 1;
        if constexpr (Pack) {
          const auto bits = (in[lane] & mask) << shift;
          // A nonzero shift continues the previous partial byte.
          out[wire] = (shift ? out[wire] : 0) | bits;
          if (n + shift > 8) out[wire + 1] = bits >> 8;
        } else {
          unsigned bits = in[wire];
          if (n + shift > 8) bits |= in[wire + 1] << 8;
          out[lane] = (bits >> shift) & mask;
        }
      };
      for (size_t j = 0; j < kBits / 8; ++j) copy(j, 8);
      if constexpr (kBits % 8) copy(kBits / 8, kBits % 8);
    }
  }

  // Replay compares whole memory beats. Numeric padding may contain sign
  // extension on the host and scratch data on the AI Engine. Write only
  // the declared bits at the original offsets. Records stay opaque.
  template <typename To>
  static TAPA_FUNC To storage(const T& value) {
    static_assert(sizeof(To) == sizeof(T));
    if constexpr (kLanePadding) {
      To result{};
      transfer</*Pack=*/true, /*KeepStride=*/true>(&result, &value);
      return result;
    } else {
      return ::tapa::bit_cast<To>(value);
    }
  }
};
#endif

template <typename T, typename Slot = stream_slot<T>>
Slot initial_slot() {
  TAPA_PRAGMA(HLS inline)
#if __cplusplus >= 201703L && !defined(TAPA_TARGET_DEVICE_)
  // Vendor integers and fixed-point lanes mask a word in their default
  // constructors. Static storage starts at zero before those constructors run.
  using Lane = std::remove_cv_t<typename StreamLanes<T>::Lane>;
  if constexpr (StreamWidth<Lane>::value &&
                !std::is_trivially_copyable_v<Lane>) {
    static const Slot zero{};
    return zero;
  }
#endif
  return Slot{};
}

// HLS consumes a packed FIFO word. Host and analysis queues keep T
// aligned even in an array of tokens. StreamCodec packs transport bytes.
template <typename T>
#if defined(TAPA_TARGET_DEVICE_) && !defined(TAPA_TARGET_STUB_)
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
void bulk_copy(stream_slot<U>& dst, const U& src) {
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
  using Slot = stream_slot<T>;
  using layout = bulk_layout<Slot, U>;
  for (int i = 0; i < n; i += layout::kValues) {
    TAPA_PRAGMA(HLS pipeline II = 1)
    if constexpr (std::is_same<T, U>::value) {
      if constexpr (Write)
        s.write(data[i]);
      else
        data[i] = s.read();
    } else {
      // Read T into U. Reverse the grouping to write U into T.
      using order =
          std::conditional_t<Write, bulk_layout<stream_slot<U>, Slot>, layout>;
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
