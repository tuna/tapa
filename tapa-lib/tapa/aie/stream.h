#pragma once

#include <array>
#include <cstdint>
#include <cstring>
#include <type_traits>
#include <utility>

#include <adf.h>
#include <aie_api/aie.hpp>
#include <aie_api/aie_adf.hpp>

#include "tapa/aie/frame.h"
#include "tapa/aie/vec.h"
#include "tapa/base/stream.h"

// TAPA stream ports on the AI Engine. Every ADF port TAPA generates carries
// 32-bit words. Ordinary streams and frames pack numeric lanes. Memory data
// channels transfer complete elements at their C++ storage stride.
// Only the blocking operations exist: AI Engine streams have no EoT and no
// visible occupancy, so `close`, `eot`, `peek`, `try_peek`, `empty` and
// `full` fail to compile here (tapacc rejects them first, with a portable
// hint). `try_read` and `try_write` below are accepted but block, always
// reporting success once the transfer completes.

namespace tapa {
namespace internal {
namespace aie {

template <typename T>
using element_layout = StreamLayout<std::remove_cv_t<T>>;

template <typename T>
inline constexpr int kWords = (element_layout<T>::kPayload + 31) / 32;

template <typename T>
inline constexpr int kStorageWords = sizeof(T) / sizeof(int32);

// An async_mmap exposes the same stream references as an ordinary port,
// including through helpers and copies. Only a type with two wire sizes
// needs to remember which one this handle carries. A record need not be
// complete until a transfer.
template <typename T>
inline constexpr bool kDistinctLayouts = [] {
  if constexpr (element_layout<T>::kBits != 0)
    return kWords<T> != kStorageWords<T>;
  return false;
}();

template <typename T>
using memory_layout =
    std::conditional_t<kDistinctLayouts<T>, bool, std::false_type>;

// Word-wise fallback for any trivially copyable whole-word element. Native
// vector specializations below retain their single-instruction fast path.
// Chess lowers std::memcpy to a byte-wise libc call; plain word loops are
// faster and do not grow program memory through forced unrolling. Bit casts
// preserve the element's object representation without type-punning pointers.
template <typename T, int Words = kWords<T>>
struct elem_io {
  static_assert(sizeof(T) % sizeof(int32) == 0 &&
                    std::is_trivially_copyable<T>::value,
                "an AI Engine stream element must be trivially copyable and "
                "a whole number of 32-bit words");
  using words_t = std::array<int32, Words>;

  template <typename To, typename From>
  static TAPA_AIE_INLINE To convert(const From& source) {
    if constexpr (sizeof(To) == sizeof(From)) {
      return __builtin_bit_cast(To, source);
    } else {
      // Build the representation separately, including for const lanes.
      std::array<int32, sizeof(To) / sizeof(int32)> result{};
      element_layout<T>::template transfer<std::is_same_v<To, words_t>>(
          result.data(), &source);
      return __builtin_bit_cast(To, result);
    }
  }

  static TAPA_AIE_INLINE T read(input_stream<int32>* s) {
    words_t words;
    for (auto& word : words) word = readincr(s);
    return convert<T>(words);
  }
  // An element's last word carries TLAST: the AI Engine interface to the PL
  // holds a lone 32-bit word until a second one arrives otherwise. AI Engine
  // streams carry no end-of-transmission token, so every reader ignores it.
  static TAPA_AIE_INLINE void write(output_stream<int32>* s, const T& value) {
    words_t words;
    if constexpr (Words == kStorageWords<T> && element_layout<T>::kLanePadding)
      words = element_layout<T>::template storage<words_t>(value);
    else
      words = convert<words_t>(value);
    for (int i = 0; i + 1 < Words; ++i) writeincr(s, words[i]);
    writeincr(s, words[Words - 1], true);
  }
  static TAPA_AIE_INLINE T load(const int32* p) {
    words_t words;
    for (auto& word : words) word = *p++;
    return convert<T>(words);
  }
  static TAPA_AIE_INLINE void store(int32* p, const T& value) {
    auto words = convert<words_t>(value);
    for (const auto word : words) *p++ = word;
  }
};

template <typename T>
using memory_io = elem_io<T, kStorageWords<T>>;

// The vector representation already selects native shapes. Use its lane
// type for the ADF port so unsigned vectors retain their bit pattern.
template <typename E, int N, int Words>
struct elem_io<vec_t<E, N, true>, Words> {
  using vector_type = vec_t<E, N, true>;
  using lane_type = typename vector_type::lane_type;
  static TAPA_AIE_INLINE vector_type read(input_stream<int32>* s) {
    return readincr_v<N>(reinterpret_cast<input_stream<lane_type>*>(s));
  }
  static TAPA_AIE_INLINE void write(output_stream<int32>* s,
                                    const vector_type& value) {
    writeincr(reinterpret_cast<output_stream<lane_type>*>(s), value.v, true);
  }
  static TAPA_AIE_INLINE vector_type load(const int32* p) {
    return ::aie::load_v<N>(reinterpret_cast<const lane_type*>(p));
  }
  static TAPA_AIE_INLINE void store(int32* p, const vector_type& value) {
    ::aie::store_v(reinterpret_cast<lane_type*>(p), value.v);
  }
};

// Keeps every later operation behind a stream write in a kernel a stream
// cycle runs through (the graph defines `TAPA_AIE_ORDERED_STREAMS` for it).
// A source whose kernels place a `tapa::fence()` between each loop that
// writes the cycle and the loop that reads it may define
// `TAPA_AIE_PHASE_ORDERED_STREAMS` to drop these per-write fences.
// The AI Engine compiler otherwise issues a read of another port ahead of an
// earlier write, which such a cycle turns into a deadlock where software
// simulation preserves the task's program order and makes progress. Elsewhere
// the overlap is safe and worth keeping: the fence makes each element of a
// pipelined read-compute-write loop take about 60% longer.
TAPA_AIE_INLINE void after_write() {
#if defined(__AIENGINE__) && defined(TAPA_AIE_ORDERED_STREAMS) && \
    !defined(TAPA_AIE_PHASE_ORDERED_STREAMS)
  chess_separator_scheduler();
#endif
}

}  // namespace aie
}  // namespace internal

// A barrier to the AI Engine compiler's scheduler: no instruction crosses it.
TAPA_AIE_INLINE void fence() {
#if defined(__AIENGINE__)
  chess_separator_scheduler();
#endif
}

template <typename T>
class istream {
 public:
  TAPA_AIE_INLINE explicit istream(input_stream<int32>* port) : port_(port) {}
  TAPA_AIE_INLINE T read() {
    if (memory_) return internal::aie::memory_io<T>::read(port_);
    return internal::aie::elem_io<T>::read(port_);
  }

#include "tapa/base/istream.inc"

 private:
  template <typename U>
  friend struct async_mmap;
  input_stream<int32>* port_;
  [[no_unique_address]] internal::aie::memory_layout<T> memory_{};
};

template <typename T>
class ostream {
 public:
  TAPA_AIE_INLINE explicit ostream(output_stream<int32>* port) : port_(port) {}
  TAPA_AIE_INLINE void write(const T& value) {
    if (memory_)
      internal::aie::memory_io<T>::write(port_, value);
    else
      internal::aie::elem_io<T>::write(port_, value);
    internal::aie::after_write();
  }

#include "tapa/base/ostream.inc"

 private:
  template <typename U>
  friend struct async_mmap;
  output_stream<int32>* port_;
  [[no_unique_address]] internal::aie::memory_layout<T> memory_{};
};

namespace internal::aie {

template <typename Port, uint64_t S>
class stream_ports {
 public:
  template <typename... Ports>
  explicit stream_ports(Ports... ports) : ports_{Port(ports)...} {
    static_assert(sizeof...(Ports) == S, "one ADF port per channel");
  }
  TAPA_AIE_INLINE Port& operator[](int pos) { return ports_[pos]; }
  TAPA_AIE_INLINE Port operator[](int pos) const { return ports_[pos]; }

 private:
  Port ports_[S];
};

// A frame port holds an async tile buffer for random access until its view
// releases it. A moved view transfers that responsibility with the buffer.
template <typename T, uint64_t N, bool Writes>
class frame_port {
  static constexpr auto kSize = N * kWords<T>;

 public:
  using buffer =
      std::conditional_t<Writes, tapa::aie::output_frame<int32, kSize>,
                         tapa::aie::input_frame<int32, kSize>>;

 private:
  class frame {
   public:
    TAPA_AIE_INLINE frame(frame&& other) noexcept
        : buf_(std::exchange(other.buf_, nullptr)),
          data_(other.data_),
          released_(other.released_) {}
    TAPA_AIE_INLINE ~frame() { release(); }
    TAPA_AIE_INLINE void release() {
      if (auto* buf = std::exchange(buf_, nullptr)) {
        buf->release();
        if constexpr (Writes) {
          if (released_ != nullptr) ++*released_;
        }
      }
    }

    TAPA_AIE_INLINE T operator[](int i) const {
      return elem_io<T>::load(locate(i));
    }

   protected:
    friend class frame_port;
    TAPA_AIE_INLINE explicit frame(frame_port& port)
        : buf_(&port.buf_), data_(buf_->data()), released_(port.released_) {}
    using address = decltype(std::declval<buffer&>().data());
    TAPA_AIE_INLINE address locate(int i) const {
      return data_ + i * kWords<T>;
    }
    static TAPA_AIE_INLINE void store(address at, const T& value) {
      elem_io<T>::store(at, value);
    }

   private:
    buffer* buf_;
    address data_;
    int32* released_;
  };

 public:
  using view =
      std::conditional_t<Writes, frame_output<T, frame, frame_port>, frame>;

  TAPA_AIE_INLINE explicit frame_port(buffer& buf, int32* released = nullptr)
      : buf_(buf), released_(released) {}
  TAPA_AIE_INLINE view acquire() {
    buf_.acquire();
    return view(*this);
  }

 private:
  buffer& buf_;
  int32* released_;
};

// One frame-buffer walk, for a frame-annotated stream: the buffer
// is acquired when a frame starts (position 0) and released when it fills
// (position N * the stream element's words). The position is in words, so a
// bulk walk of values narrower than an element keeps the boundary exactly.
// The port determines the direction. ADF can return a mutable pointer
// even for input data. With `released`, each release counts there.
template <typename T, int N, bool Writes>
struct frame_cursor {
  using Buffer = typename frame_port<T, N, Writes>::buffer;
  static constexpr int kFrameWords = N * kWords<T>;
  Buffer& buf_;
  int32* released_;
  decltype(std::declval<Buffer&>().data()) ptr_ = nullptr;
  int pos_ = 0;  // words into the frame

  TAPA_AIE_INLINE explicit frame_cursor(Buffer& buf, int32* released = nullptr)
      : buf_(buf), released_(released) {}

  frame_cursor(const frame_cursor&) = delete;
  // Discard unread input padding or zero-pad a partial output when
  // the task returns. Copies of the port borrow the same cursor.
  ~frame_cursor() {
    if (pos_ != 0) {
      if constexpr (Writes) {
        std::memset(ptr_, 0, (kFrameWords - pos_) * sizeof(int32));
      }
      release();
    }
  }

  TAPA_AIE_INLINE void acquire() {
    buf_.acquire();
    ptr_ = buf_.data();
  }
  TAPA_AIE_INLINE void release() {
    buf_.release();
    pos_ = 0;
    if (released_ != nullptr) ++*released_;
  }
  // A per-element access meets a frame boundary once every N calls, so its
  // tests are hinted cold. A bulk copy meets one on nearly every pass of its
  // loop and tests unhinted: the hint costs it cycles there.
  TAPA_AIE_INLINE void acquire_at_start() {
    if (pos_ == 0) [[unlikely]] {
      acquire();
    }
  }

  // Steps past one stream element of `kWords<T>` words.
  TAPA_AIE_INLINE void advance_element() {
    ptr_ += kWords<T>;
    pos_ += kWords<T>;
    if (pos_ == kFrameWords) [[unlikely]] {
      release();
    }
  }
  // Transfer whole runs directly in tile memory. A scalar access may
  // have left us between the boundaries of wider values. In that case,
  // or when a value straddles frames, let bulk_transfer move
  // complete stream elements through the ordinary cursor instead.
  template <typename U>
  TAPA_AIE_INLINE bool copy_values(U* values, int n) {
    using value_type = std::remove_all_extents_t<U>;
    using E = std::remove_const_t<value_type>;
    // Bulk values occupy their full storage. Unpack compressed elements
    // through the ordinary cursor before grouping them into values.
    if constexpr (kDistinctLayouts<T> || sizeof(E) % sizeof(int32) != 0 ||
                  kFrameWords * sizeof(int32) % sizeof(E) != 0) {
      return false;
    } else {
      constexpr int kValueWords = sizeof(E) / sizeof(int32);
      if (kWords<T> % kValueWords != 0 && pos_ % kValueWords != 0) return false;
      // Rows of an array are contiguous. A const pointer supplies the
      // values to write, a mutable one receives the values read.
      auto* data = reinterpret_cast<value_type*>(values);
      n *= int(sizeof(U) / sizeof(E));
      while (n > 0) {
        if (pos_ == 0) acquire();
        const int room = (kFrameWords - pos_) / kValueWords;
        const int m = n < room ? n : room;
        for (int i = 0; i < m; ++i) chess_prepare_for_pipelining {
            if constexpr (std::is_const_v<value_type>) {
              elem_io<E, kValueWords>::store(ptr_, data[i]);
            } else {
              data[i] = elem_io<E, kValueWords>::load(ptr_);
            }
            ptr_ += kValueWords;
          }
        data += m;
        n -= m;
        pos_ += m * kValueWords;
        if (pos_ == kFrameWords) release();
      }
      return true;
    }
  }
};

}  // namespace internal::aie

template <typename T, uint64_t S>
class istreams : public internal::aie::stream_ports<istream<T>, S> {
 public:
  using internal::aie::stream_ports<istream<T>, S>::stream_ports;
};
template <typename T, uint64_t S>
class ostreams : public internal::aie::stream_ports<ostream<T>, S> {
 public:
  using internal::aie::stream_ports<ostream<T>, S>::stream_ports;
};

template <typename T, uint64_t N>
class iframes : public internal::aie::frame_port<T, N, false> {
  using port = internal::aie::frame_port<T, N, false>;

 public:
  TAPA_AIE_INLINE explicit iframes(typename port::buffer& buf) : port(buf) {}
};
template <typename T, uint64_t N>
class oframes : public internal::aie::frame_port<T, N, true> {
 public:
  using internal::aie::frame_port<T, N, true>::frame_port;
};

namespace aie {

// A `[[tapa::frame(N)]]` stream port: the stream arrives as frames of
// `N` elements in tile memory (async ping-pong buffers), and `read()` walks
// the current frame, acquiring the next buffer every `N` reads. tapacc
// rewrites the port's type to `frame_t<...>` in the AI Engine variant only.
template <typename Port, int N>
class frame_stream;

#define TAPA_AIE_FRAME_
template <typename T, int N>
class frame_stream<tapa::istream<T>, N> {
 public:
  using cursor = internal::aie::frame_cursor<T, N, false>;
  TAPA_AIE_INLINE explicit frame_stream(cursor& c) : cursor_(&c) {}

  TAPA_AIE_INLINE T read() {
    cursor_->acquire_at_start();
    const T value = internal::aie::elem_io<T>::load(cursor_->ptr_);
    cursor_->advance_element();
    return value;
  }

#include "tapa/base/istream.inc"

 private:
  cursor* cursor_;
};

template <typename T, int N>
class frame_stream<tapa::ostream<T>, N> {
 public:
  using cursor = internal::aie::frame_cursor<T, N, true>;
  TAPA_AIE_INLINE explicit frame_stream(cursor& c) : cursor_(&c) {}

  TAPA_AIE_INLINE void write(const T& value) {
    cursor_->acquire_at_start();
    internal::aie::elem_io<T>::store(cursor_->ptr_, value);
    cursor_->advance_element();
  }

#include "tapa/base/ostream.inc"

 private:
  cursor* cursor_;
};
#undef TAPA_AIE_FRAME_

template <typename Port, int N>
using frame_t = frame_stream<std::remove_reference_t<Port>, N>;

// The channels of an `istreams`/`ostreams` port, as the generated kernel
// wrapper passes them.
template <typename... Ports>
struct pack {
  explicit pack(Ports... p) : ports{p...} {}
  template <typename Array, size_t... I>
  Array make(std::index_sequence<I...>) const {
    return Array(ports[I]...);
  }
  typename std::common_type<Ports...>::type ports[sizeof...(Ports)];
};

// A compile-time scalar argument (an invoke-site constant), as its raw bits.
struct bits {
  uint64_t value;
};

// An output frame port writing a stream argument of a top with no PL task
// (a GMIO), as the generated kernel wrapper passes it: the frames released
// through it count in `frames`, which the kernel reports to the host.
template <typename Buffer>
struct counted {
  Buffer& buf;
  int32& frames;
};
template <typename Buffer>
TAPA_AIE_INLINE counted<Buffer> count(Buffer& buf, int32& frames) {
  return {buf, frames};
}

// How one task parameter is built from what the kernel wrapper received.
template <typename Param>
struct arg {
  Param value;
  explicit arg(Param v) : value(v) {}
  // An RTP carries the host's bits. Its ADF type can differ from the
  // task's type, for example a byte transport for a bool.
  template <typename Wire,
            typename = std::enable_if_t<std::is_arithmetic_v<Param> &&
                                        std::is_arithmetic_v<Wire> &&
                                        sizeof(Param) == sizeof(Wire)>>
  explicit arg(Wire v) : value(tapa::bit_cast<Param>(v)) {}
  explicit arg(bits b) {
    static_assert(sizeof(Param) <= sizeof(b.value), "scalar wider than 64");
    std::memcpy(&value, &b.value, sizeof(Param));
  }
  TAPA_AIE_INLINE Param get() { return value; }
};

// A port parameter borrows its wrapper for one task call. ADF supplies
// one stream or buffer, a pack of stream lanes, or a counted GMIO buffer.
template <typename Port>
struct arg<Port&> {
  Port value;
  template <typename Raw>
  explicit arg(Raw&& port) : value(static_cast<Raw&&>(port)) {}
  template <typename... Ports>
  explicit arg(pack<Ports...> p)
      : value(p.template make<Port>(std::index_sequence_for<Ports...>{})) {}
  template <typename Buffer>
  explicit arg(counted<Buffer> port) : value(port.buf, &port.frames) {}
  TAPA_AIE_INLINE Port& get() { return value; }
};

// Keep frame ownership with the invocation, including for counted GMIO.
template <typename Port, int N>
struct arg<frame_stream<Port, N>&>
    : arg<typename frame_stream<Port, N>::cursor&> {
  using view = frame_stream<Port, N>;
  using arg<typename view::cursor&>::arg;
  TAPA_AIE_INLINE view get() { return view(this->value); }
};

// Calls a task with its ports built from the kernel wrapper's ADF ports,
// in parameter order. The holders are temporaries of the full expression,
// so they outlive the call.
template <typename... Params, typename... Raw>
TAPA_AIE_INLINE void invoke(void (*task)(Params...), Raw&&... raw) {
  static_assert(sizeof...(Params) == sizeof...(Raw),
                "one kernel argument per task parameter");
  // Name temporary frame views so the task can borrow them by reference.
  auto call = [task](auto&&... ports) { task(ports...); };
  call(arg<Params>(static_cast<Raw&&>(raw)).get()...);
}

}  // namespace aie
}  // namespace tapa
