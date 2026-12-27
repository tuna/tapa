// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/stream.h"

#include <cassert>
#include <cstddef>
#include <cstdint>
#include <type_traits>

#include <hls_stream.h>

#include "tapa/xilinx/hls/fence.h"
#include "tapa/xilinx/hls/util.h"

namespace tapa {

// A clock boundary that HLS keeps every port access on its side of, while
// arithmetic may still cross it; in a pipelined loop it costs a stage, not
// initiation interval.
inline void fence() {
#pragma HLS inline
  ap_wait();
}

namespace internal {

// Keep Boolean lanes byte-wide on both the FIFO and the frame bank.
// HLS otherwise packs a bool or a bool-backed enum into one bit.
template <typename T, bool = std::is_enum<T>::value>
struct IsBoolean : std::is_same<T, bool> {};
template <typename T>
struct IsBoolean<T, true> : std::is_same<std::underlying_type_t<T>, bool> {};

template <typename T>
struct [[gnu::packed]] BooleanBytes {
  std::array<uint8_t, StreamLanes<T>::count> bytes;
  BooleanBytes() = default;
  BooleanBytes(const T& value)
      : bytes(::tapa::bit_cast<decltype(bytes)>(value)) {}
  operator T() const { return ::tapa::bit_cast<T>(bytes); }
};

template <typename T>
using StreamPayload =
    std::conditional_t<IsBoolean<typename StreamLanes<T>::Lane>::value,
                       BooleanBytes<T>, T>;

}  // namespace internal

template <typename T>
class tapa_stream {
  using Token = internal::elem_t<internal::StreamPayload<T>>;

 public:
  tapa_stream() = default;
  tapa_stream(const char* name) {}
  tapa_stream(const tapa_stream&) = delete;

  bool empty() const {
#pragma HLS inline
    return _.empty();
  }

  bool try_eot(bool& is_eot) const {
#pragma HLS inline
    Token elem;
    if (!peek_token(elem)) return false;
    is_eot = elem.eot;
    return true;
  }

  bool try_peek(T& value) const {
#pragma HLS inline
    Token elem;
    if (!peek_token(elem)) return false;
    value = elem.val;
    return true;
  }

  T peek(bool& is_success, bool& is_eot) const {
#pragma HLS inline
    Token peek_val;
    is_success = peek_token(peek_val);
    if (is_success) {
      is_eot = peek_val.eot;
      return peek_val.val;
    }
    is_eot = false;
    return T{};
  }

  bool try_read(T& value) {
#pragma HLS inline
    // read_nb supplies the whole token on success. Zero-initializing the
    // packed temporary makes Vitis HLS 2025.2 reject a burst's first field.
    Token elem;
    const bool is_success = _.read_nb(elem);
    if (is_success) value = elem.val;
    return is_success;
  }

  T read() {
#pragma HLS inline
    return _.read().val;
  }

#include "tapa/base/istream.inc"

  bool try_open() {
#pragma HLS inline
    Token elem;
    const bool succeeded = _.read_nb(elem);
    assert(!succeeded || elem.eot);
    return succeeded;
  }

  void open() {
#pragma HLS inline
    const auto elem = _.read();
    assert(elem.eot);
  }

  bool full() const {
#pragma HLS inline
    return _.full();
  }

  bool try_write(const T& value) {
#pragma HLS inline
    return _.write_nb({value, false});
  }

  void write(const T& value) {
#pragma HLS inline
    _.write({value, false});
  }

#include "tapa/base/ostream.inc"

  bool try_close() {
#pragma HLS inline
    return _.write_nb({{}, true});
  }

  void close() {
#pragma HLS inline
    _.write({{}, true});
  }

  // Indexing a const stream array gives a mutable lane handle on the host.
  // HLS uses C arrays, so const reaches the lane too. These operations
  // change only the mutable FIFOs and keep returning the same handle
  // for chained reads and writes.
#define TAPA_HLS_LANE(name, signature, args)                                \
  decltype(auto) name signature const {                                     \
    _Pragma("HLS inline") return const_cast<tapa_stream&>(*this).name args; \
  }
  TAPA_HLS_LANE(try_read, (T & value), (value))
  TAPA_HLS_LANE(read, (), ())
  TAPA_HLS_LANE(read, (bool& success), (success))
  TAPA_HLS_LANE(read, (std::nullptr_t), (nullptr))
  TAPA_HLS_LANE(operator>>, (T & value), (value))
  TAPA_HLS_LANE(try_open, (), ())
  TAPA_HLS_LANE(open, (), ())
  TAPA_HLS_LANE(try_write, (const T& value), (value))
  TAPA_HLS_LANE(write, (const T& value), (value))
  TAPA_HLS_LANE(operator<<, (const T& value), (value))
  TAPA_HLS_LANE(try_close, (), ())
  TAPA_HLS_LANE(close, (), ())
  template <typename U>
  TAPA_HLS_LANE(read, (U * dst, int n), (dst, n))
  template <typename U>
  TAPA_HLS_LANE(write, (const U* src, int n), (src, n))
#undef TAPA_HLS_LANE

  mutable hls::stream<Token> _;
  mutable hls::stream<Token> _peek;

 private:
  bool peek_token(Token& elem) const {
#pragma HLS inline
    return !empty() && _peek.read_nb(elem);
  }
};

namespace internal {

// The bits of a frame port's acquire token, which names the bank of the
// channel the frame occupies. A leaf is synthesized once whatever the depth
// of the streams it is given, so its bank port spans as many banks as a
// channel may have; the channel uses the address bits it needs.
inline constexpr int kFrameBankBits = 8;

}  // namespace internal

// A frame port. The channel hands out a bank with each acquire token and
// takes it back, in acquire order, with each release token; the task
// addresses element `i` of the frame at `bank * N + i`, so a frame acquired
// while the one before is still being released (as a pipelined loop does)
// addresses its own bank. tapacc puts `_buf` on an `ap_memory` port of one
// read (iframes) or write (oframes) port.
template <typename T, uint64_t N, bool kWrites>
class tapa_frames {
  using bank_t = ap_uint<internal::kFrameBankBits>;
  using buf_t = internal::StreamPayload<T>[N << internal::kFrameBankBits];
  using release_t = hls::stream<ap_uint<1>>;

  // What the views of both directions share: the bank they address and its
  // release. A view refers to the port's members, not to the port: HLS
  // cannot split a port up that an object outliving a loop refers to.
  class frame {
   public:
    frame(frame&& other) noexcept
        : buf_(other.buf_),
          release_(other.release_),
          base_(other.base_),
          live_(other.live_) {
#pragma HLS inline
      other.live_ = false;
    }

    // The release waits for every access before it: HLS orders accesses to
    // different ports only by their data, and would otherwise hand the bank
    // back while an access to it is still to come.
    void release() {
#pragma HLS inline
      if (live_) {
        internal::fence_one_way(buf_, release_, 0);
        release_.write(1);
        live_ = false;
      }
    }

    ~frame() {
#pragma HLS inline
      release();
    }

    T operator[](int i) const {
#pragma HLS inline
      return locate(i);
    }

   protected:
    friend class tapa_frames;
    frame(buf_t& buf, release_t& release, uint64_t base)
        : buf_(buf), release_(release), base_(base) {}
    using address = internal::StreamPayload<T>&;
    address locate(int i) const {
#pragma HLS inline
      return buf_[base_ + i];
    }
    static void store(address at, const T& value) {
#pragma HLS inline
      at = value;
    }
    buf_t& buf_;
    release_t& release_;
    uint64_t base_;
    bool live_ = true;
  };

 public:
  using iview = frame;
  using oview = internal::frame_output<T, frame, tapa_frames>;
  using view = std::conditional_t<kWrites, oview, iview>;

  // The acquire polls, which keeps HLS from flattening or pipelining the
  // loop around it: a port's frames never overlap in time. A pipeline that
  // overlapped them would stall on the next acquire with the release of the
  // frame before still in a later stage, and a channel whose two ends both
  // did so would deadlock.
  view acquire() {
#pragma HLS inline
    bank_t bank;
    while (!_acquire.read_nb(bank)) {
    }
    return view(_buf, _release, uint64_t(bank) * N);
  }

  buf_t _buf;
  hls::stream<bank_t> _acquire;
  release_t _release;
};

template <typename T, uint64_t N>
using iframes = tapa_frames<T, N, false>;

template <typename T, uint64_t N>
using oframes = tapa_frames<T, N, true>;

template <typename T>
using istream = tapa_stream<T>;

template <typename T>
using ostream = tapa_stream<T>;

template <typename T, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
using stream = tapa_stream<T>;

template <typename T, uint64_t S>
using istreams = istream<T>[S];

template <typename T, uint64_t S>
using ostreams = ostream<T>[S];

template <typename T, uint64_t S, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
using streams = stream<T, N, SimulationDepth>[S];

}  // namespace tapa
