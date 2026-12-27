// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <fstream>
#include <functional>
#include <iomanip>
#include <memory>
#include <mutex>
#include <string>
#include <string_view>
#include <thread>
#include <type_traits>
#include <utility>
#include <vector>

#include <glog/logging.h>

#include "tapa/base/stream.h"
#include "tapa/host/coroutine.h"
#include "tapa/host/frt/c_api.h"
#include "tapa/host/frt/instance.h"
#include "tapa/host/frt/types.h"
#include "tapa/host/util.h"

namespace tapa {

// Software simulation preserves each task's program order, so the fence is a
// no-op; sibling tasks still run concurrently.
inline void fence() {}

template <typename T>
class istream;

template <typename T>
class ostream;

namespace internal {

template <typename T, uint64_t S, bool Reads>
class stream_array;

template <typename T, uint64_t N, bool Writes>
class frame_port;

struct stream_access;

template <typename T>
class frt_queue;

// The PL kernel of an AI Engine top needs both a whole number of frames
// on the data PLIO and that number on the count PLIO.
struct output_ring {
  uint32_t frame;
  std::shared_ptr<frt_queue<uint32_t>> counts;
};

class type_erased_queue {
 public:
  virtual ~type_erased_queue() = default;

  // debug helpers
  const std::string& get_name() const;
  void set_name(const std::string& name);

  virtual bool empty() const = 0;
  virtual bool full() const = 0;

  virtual const std::string& frt_path() const = 0;

  // A nonblocking stream operation yields on a miss but returns the
  // readiness sampled before yielding, even if the peer ran meanwhile.
  bool poll_blocked(bool reads) const {
    if (const auto* reason = blocking_reason(reads)) {
      yield(get_name(), reason);
      return true;
    }
    note_poll_progress();
    return false;
  }

  // A blocked poll may have yielded during the peer's final transfer.
  // Recheck readiness after acquiring its completion.
  void check_wait(bool reads) const {
    if (!peer_done()) return;
    if (const auto* reason = blocking_reason(reads)) {
      LOG(FATAL) << "channel '" << get_name() << "' is still " << reason
                 << " after its peer finished the transaction";
    }
  }
  void wait_for_space() const {
    while (const auto* reason = blocking_reason(/*reads=*/false)) {
      check_wait(/*reads=*/false);
      yield(get_name(), reason);
    }
    note_poll_progress();
  }

  // Only the compiler's chosen crossings need a bridge or a replay copy.
  using Queue = std::shared_ptr<type_erased_queue>;
  virtual Queue forward(std::function<void()>& run, output_ring ring = {}) = 0;
  virtual void close() = 0;
  virtual Queue copy(bool reads) = 0;

  // A kernel or a forwarding task publishes its own final transfer here.
  // Binding the queue to a new kernel starts a fresh transaction.
  void set_kernel_bound(bool bound) {
    peer_.store(bound ? Peer::kKernel : Peer::kSoftware,
                std::memory_order_release);
  }
  // Reuse a completed queue without unbinding a serving kernel.
  void reset_completion() {
    auto done = Peer::kDone;
    peer_.compare_exchange_strong(done, Peer::kSoftware);
  }
  void mark_peer_done() { peer_.store(Peer::kDone, std::memory_order_release); }
  bool peer_done() const {
    return peer_.load(std::memory_order_acquire) == Peer::kDone;
  }

 protected:
  const char* blocking_reason(bool reads) const {
    if (reads) return empty() ? "empty" : nullptr;
    return full() ? "full" : nullptr;
  }

  // Pops up to `n` elements and logs them as leftovers.
  virtual void log_leftovers(int n) = 0;

  struct LogContext {
    static std::unique_ptr<LogContext> New(std::string_view name);
    std::ofstream ofs;
    std::mutex mtx;
  };

  std::string name;
  const std::unique_ptr<LogContext> log;
  enum class Peer { kSoftware, kKernel, kDone };
  std::atomic<Peer> peer_{Peer::kSoftware};

  // A queue can have one outstanding frame at each end, across all aliases.
  template <typename, uint64_t, bool>
  friend class frame_port;
  std::atomic<bool> frame_live_[2]{{false}, {false}};

  // `log_name` names the log file, `<log_name>.txt` (see `LogContext`).
  type_erased_queue(const std::string& name, const std::string& log_name);

  void check_leftover();

  template <typename T>
  void maybe_log(const T& elem) {
    if (this->log != nullptr) {
      std::unique_lock<std::mutex> lock(this->log->mtx);
      this->log->ofs << elem << std::endl;
    }
  }
};

template <typename T>
class stream_copy;

template <typename T>
class base_queue : public type_erased_queue,
                   public std::enable_shared_from_this<base_queue<T>> {
 public:
  virtual void push(const elem_t<T>& val) = 0;
  virtual elem_t<T> pop() = 0;
  virtual elem_t<T> front() const = 0;

  Queue forward(std::function<void()>& run, output_ring ring = {}) final;
  void close() override {
    this->wait_for_space();
    push({{}, true});
  }
  Queue copy(bool reads) final;

 protected:
  using type_erased_queue::type_erased_queue;

  void observe(const elem_t<T>& elem) {
    this->maybe_log(elem);
    if (auto copy = pushes_.lock()) copy->push(elem);
  }

  void observe_pop(const elem_t<T>& elem) {
    if (auto copy = pops_.lock()) copy->push(elem);
  }

  void log_leftovers(int n) final override {
    for (int i = 0; i < n && !this->empty(); ++i) {
      LOG(WARNING) << "channel '" << this->name
                   << "' leftover: " << this->pop();
    }
  }

 private:
  // The run owns the copies. A feedback queue can supply both endpoints.
  std::weak_ptr<stream_copy<T>> pushes_, pops_;
};

// Only infinite simulation streams keep their elements as C++ objects.
template <typename T>
class locked_queue : public base_queue<T> {
  mutable std::mutex mtx;
  std::deque<elem_t<T>> buffer;

 public:
  locked_queue(const std::string& name, const std::string& log_name)
      : base_queue<T>(name, log_name) {}

  bool empty() const override {
    std::lock_guard lock(mtx);
    return buffer.empty();
  }
  bool full() const override { return false; }
  elem_t<T> front() const override {
    std::lock_guard lock(mtx);
    return buffer.front();
  }
  elem_t<T> pop() override {
    std::lock_guard lock(mtx);
    auto val = buffer.front();
    buffer.pop_front();
    this->observe_pop(val);
    return val;
  }
  void push(const elem_t<T>& val) override {
    std::lock_guard lock(mtx);
    this->observe(val);
    buffer.push_back(val);
  }

  [[noreturn]] const std::string& frt_path() const override {
    LOG(FATAL) << "stream '" << this->get_name()
               << "' has infinite depth and cannot be passed to an FRT "
                  "instance; declare it with a finite depth to use it as a "
                  "kernel argument";
  }

  ~locked_queue() { this->check_leftover(); }
};

// The Rust queue owns its mapping. Its handle and path live together,
// independently of the C++ type that encodes an element.
class shared_queue_storage {
 protected:
  shared_queue_storage(uint64_t depth, uint32_t bytes);
  ~shared_queue_storage() { frt_shmq_destroy(handle_); }
  shared_queue_storage(const shared_queue_storage&) = delete;
  shared_queue_storage& operator=(const shared_queue_storage&) = delete;

  std::string path_;
  void* handle_ = nullptr;

 private:
  shared_queue_storage() = default;
};

template <typename T>
class frt_queue : public base_queue<T>, private shared_queue_storage {
  using Codec = frt::StreamCodec<elem_t<T>>;

 public:
  explicit frt_queue(uint64_t depth, const std::string& name)
      : frt_queue(depth, name, name) {}
  frt_queue(uint64_t depth, const std::string& name,
            const std::string& log_name)
      : base_queue<T>(name, log_name),
        shared_queue_storage(depth, Codec::kBytes) {}

  ~frt_queue() override { this->check_leftover(); }

  bool empty() const override { return poll(/*reads=*/true); }
  bool full() const override { return poll(/*reads=*/false); }
  void push(const elem_t<T>& val) override {
    this->observe(val);
    const auto bytes = Codec::Encode(val);
    CHECK_EQ(
        frt_shmq_push(handle_, reinterpret_cast<const uint8_t*>(bytes.data()),
                      bytes.size()),
        0)
        << "frt_shmq_push failed";
  }
  elem_t<T> pop() override {
    auto val = read(/*consume=*/true);
    this->observe_pop(val);
    return val;
  }
  elem_t<T> front() const override { return read(/*consume=*/false); }

  const std::string& frt_path() const override { return path_; }

 private:
  elem_t<T> read(bool consume) const {
    std::array<char, Codec::kBytes> bytes;
    auto* data = reinterpret_cast<uint8_t*>(bytes.data());
    if (consume) {
      CHECK_EQ(frt_shmq_pop(handle_, data, bytes.size()), 0)
          << "frt_shmq_pop failed";
    } else {
      CHECK_EQ(frt_shmq_front(handle_, data, bytes.size()), 0)
          << "frt_shmq_front failed";
    }
    return Codec::Decode(bytes);
  }

  // Give the serving instance time to run when its stream is blocked.
  bool poll(bool reads) const {
    const int ret = reads ? frt_shmq_empty(handle_) : frt_shmq_full(handle_);
    CHECK_GE(ret, 0) << (reads ? "frt_shmq_empty failed"
                               : "frt_shmq_full failed");
    if (ret && this->peer_.load(std::memory_order_relaxed) ==
                   type_erased_queue::Peer::kKernel) {
      std::this_thread::yield();
    }
    return ret != 0;
  }
};

template <typename T, typename U>
void check_bulk_count(int n) {
  constexpr int kValues = bulk_layout<T, U>::kValues;
  CHECK(n <= 0 || n % kValues == 0)
      << "a bulk transfer must cover whole stream elements, got " << n
      << " values with " << kValues << " per element";
}

// Specialize by storage kind, sharing one constructor across finite depths.
// A finite stream is a shared-memory queue that copies each element byte for
// byte, so an element that owns resources, such as a std::string, would be
// freed under the copy; only an infinite one keeps elements as objects.
template <typename T, bool Infinite>
struct queue_depth {
  static_assert(Infinite || std::is_trivially_destructible_v<T>,
                "a finite tapa::stream copies its elements byte for byte in "
                "software simulation, so its element type must be trivially "
                "destructible: no std::string, std::vector or smart pointer "
                "(tapa::hls::stream takes any type)");
  uint64_t value;
};

template <typename T, uint64_t Depth>
inline constexpr queue_depth<T, Depth == kStreamInfiniteDepth> simulation{
    Depth};

template <typename T>
class basic_stream {
 public:
  const std::string& get_name() const { return get_queue().get_name(); }
  void set_name(const std::string& name) { get_queue().set_name(name); }

  basic_stream() = default;
  template <bool Infinite>
  basic_stream(const std::string& name, queue_depth<T, Infinite> depth)
      : basic_stream(name, depth, name) {}
  template <bool Infinite>
  basic_stream(const std::string& name, queue_depth<T, Infinite> depth,
               const std::string& log_name) {
    if constexpr (Infinite) {
      VLOG(1) << "channel '" << name << "' created as a locked queue";
      queue = std::make_shared<locked_queue<T>>(name, log_name);
    } else {
      VLOG(1) << "channel '" << name << "' created as a lock-free queue";
      queue = std::make_shared<frt_queue<T>>(depth.value, name, log_name);
    }
  }

  basic_stream(const basic_stream&) = default;
  basic_stream(basic_stream&&) = default;
  basic_stream& operator=(const basic_stream&) = default;
  basic_stream& operator=(basic_stream&&) = delete;  // -Wvirtual-move-assign

 protected:
  base_queue<T>& get_queue() const { return *CHECK_NOTNULL(queue); }

 private:
  friend struct internal::stream_access;
  template <typename, uint64_t, bool>
  friend class frame_port;

  std::shared_ptr<base_queue<T>> queue;
};

// The formal port gives the direction and queue count. A frame uses one
// queue like an element, but even a one-lane array has a slice cursor.
template <typename V>
struct stream_port : std::false_type {
  static constexpr uint64_t lanes = 0;
  static constexpr bool array = false;
};

template <typename T, bool Reads, bool Array = false, uint64_t Lanes = 1>
struct stream_direction : std::true_type {
  using element_type = T;
  static constexpr bool reads = Reads;
  static constexpr uint64_t lanes = Lanes;
  static constexpr bool array = Array;
};

template <typename T>
struct stream_port<istream<T>> : stream_direction<T, true> {};
template <typename T>
struct stream_port<ostream<T>> : stream_direction<T, false> {};
template <typename T, uint64_t N, bool Writes>
struct stream_port<frame_port<T, N, Writes>> : stream_direction<T, !Writes> {};
template <typename T, uint64_t S, bool Reads>
struct stream_port<stream_array<T, S, Reads>>
    : stream_direction<T, Reads, true, S> {};

template <typename Param, typename Arg,
          typename IsStream =
              typename stream_port<std::remove_reference_t<Param>>::type>
struct accessor;

// A slice borrows the same channels as the original array. Keep its bounds
// with the view, so a nested slice never copies a vector of channel handles.
template <typename T>
class basic_streams {
 protected:
  basic_streams() = default;
  template <bool Infinite>
  basic_streams(uint64_t size, queue_depth<T, Infinite> depth,
                const char* name = nullptr, const char* function = nullptr)
      : channels_(std::make_shared<channels>(size, depth, name, function)),
        size_(size) {}
  basic_streams(const basic_streams&) = default;
  basic_streams(basic_streams&&) = default;
  basic_streams& operator=(const basic_streams&) = default;
  basic_streams& operator=(basic_streams&&) = delete;  // -Wvirtual-move-assign

  // The public indexers copy the selected lane into their own view.
  const basic_stream<T>& operator[](int pos) const {
    CHECK_NOTNULL(channels_.get());
    CHECK_GE(pos, 0);
    CHECK_LT(pos, size_);
    return channels_->refs[begin_ + pos];
  }

 private:
  friend struct stream_access;
  template <typename, typename, typename>
  friend struct accessor;

  template <typename View>
  View select(uint64_t& pos, bool slice) const {
    using Port = stream_port<View>;
    const auto at =
        take(pos, Port::lanes, Port::reads ? "istream" : "ostream", slice);
    if constexpr (Port::array) {
      View result;
      result.begin_ = at;
      result.size_ = Port::lanes;
      result.channels_ = channels_;
      return result;
    } else {
      return channels_->refs[at];
    }
  }

  struct channels {
    template <bool Infinite>
    channels(uint64_t size, queue_depth<T, Infinite> depth, const char* base,
             const char* function)
        : name(base ? base : "") {
      refs.reserve(size);
      // Empty arrays and unnamed lanes leave the instance path unresolved.
      const auto parent = base && size ? instance_path(function) : "";
      std::string element;
      for (uint64_t i = 0; i < size; ++i) {
        if (base) element.assign(name).append("[" + std::to_string(i) + "]");
        refs.emplace_back(element, depth, join_path(parent, element));
      }
    }
    std::vector<basic_stream<T>> refs;
    std::string name;
  };

  uint64_t take(uint64_t& pos, uint64_t count, const char* direction,
                bool slice) const {
    CHECK_NOTNULL(channels_.get());
    CHECK(pos <= size_ && count <= size_ - pos)
        << (slice
                ? std::string(direction) + " slice '" + channels_->name + "[" +
                      std::to_string(begin_) + ":" +
                      std::to_string(begin_ + size_) + ")' accessed"
                : "channels '" + channels_->name + "' accessed as " + direction)
        << " for " << size_ + 1 << " times but it only contains " << size_
        << " channels";
    return begin_ + std::exchange(pos, pos + count);
  }

  std::shared_ptr<const channels> channels_;
  uint64_t begin_ = 0;
  uint64_t size_ = 0;
};

template <typename T, typename = void>
inline constexpr bool has_ostream_overload = false;
template <typename T>
inline constexpr bool has_ostream_overload<
    T, std::void_t<decltype(std::declval<std::ostream&>()
                            << std::declval<const T&>())>> = true;

template <typename T>
std::ostream& operator<<(std::ostream& os, const elem_t<T>& elem) {
  if (elem.eot) return os;
  if constexpr (has_ostream_overload<T>) {
    os << elem.val;
  } else {
    // A by-value copy can change the record or lose its padding.
    using Byte =
        std::conditional_t<std::is_volatile_v<std::remove_reference_t<T>>,
                           volatile unsigned char, unsigned char>;
    const auto* bytes = reinterpret_cast<const Byte*>(std::addressof(elem.val));
    auto flags = os.flags();
    os << "0x" << std::hex;
    for (size_t i = 0; i < sizeof(T); ++i) {
      os << std::setfill('0') << std::setw(2)
         << static_cast<unsigned>(bytes[i]);
    }
    os.flags(flags);
  }
  return os;
}

}  // namespace internal

/// Consumer-side view of a @c tapa::stream. Use only as a task parameter.
template <typename T>
class istream : virtual public internal::basic_stream<T> {
 public:
  /// Returns true if the stream is empty (non-blocking, non-destructive).
  bool empty() const { return this->get_queue().poll_blocked(/*reads=*/true); }

  /// Sets @p is_eot and returns true if next token is available (non-blocking,
  /// non-destructive).
  bool try_eot(bool& is_eot) const {
    if (empty()) return false;
    is_eot = this->get_queue().front().eot;
    return true;
  }

  /// Sets @p value to the next non-EoT token and returns true if available
  /// (non-blocking).
  bool try_peek(T& value) const { return try_data(value, /*consume=*/false); }

  /// Returns next token and sets @p is_success and @p is_eot (non-blocking).
  T peek(bool& is_success, bool& is_eot) const {
    is_success = !empty();
    if (!is_success) {
      is_eot = false;
      return T{};
    }
    auto elem = this->get_queue().front();
    is_eot = elem.eot;
    return elem.val;
  }

  /// Sets @p value and returns true if a non-EoT token was popped
  /// (non-blocking).
  bool try_read(T& value) { return try_data(value, /*consume=*/true); }

  /// Blocking read; returns the next non-EoT token value.
  T read() {
    T val;
    while (!try_read(val)) this->get_queue().check_wait(/*reads=*/true);
    return val;
  }

#define TAPA_HOST_STREAM_
#include "tapa/base/istream.inc"

  /// Non-blocking consume of an EoT token; returns true if consumed.
  bool try_open() {
    if (empty()) return false;
    if (!this->get_queue().pop().eot) {
      LOG(FATAL) << "channel '" << this->get_name()
                 << "' opened when not closed";
    }
    return true;
  }

  /// Blocking consume of an EoT token.
  void open() {
    while (!try_open()) this->get_queue().check_wait(/*reads=*/true);
  }

 protected:
  istream() : internal::basic_stream<T>() {}

 private:
  bool try_data(T& value, bool consume) const {
    if (empty()) return false;
    auto& queue = this->get_queue();
    auto elem = consume ? queue.pop() : queue.front();
    if (elem.eot) {
      LOG(FATAL) << "channel '" << this->get_name() << "' "
                 << (consume ? "read" : "peeked") << " when closed";
    }
    value = elem.val;
    return true;
  }

  friend class internal::basic_streams<T>;
  template <typename U, uint64_t S, bool Reads>
  friend class internal::stream_array;
  template <typename U, uint64_t N, bool Writes>
  friend class internal::frame_port;
  template <typename U>
  friend class async_mmap;
  istream(const internal::basic_stream<T>& base)
      : internal::basic_stream<T>(base) {}
};

/// Producer-side view of a @c tapa::stream. Use only as a task parameter.
template <typename T>
class ostream : virtual public internal::basic_stream<T> {
 public:
  /// Returns true if the stream is full (non-blocking, non-destructive).
  bool full() const { return this->get_queue().poll_blocked(/*reads=*/false); }

  /// Non-blocking write; returns true on success.
  bool try_write(const T& value) {
    if (full()) return false;
    this->get_queue().push({value, false});
    return true;
  }

  /// Blocking write of @p value.
  void write(const T& value) {
    auto& queue = this->get_queue();
    queue.wait_for_space();
    queue.push({value, false});
  }

#include "tapa/base/ostream.inc"
#undef TAPA_HOST_STREAM_

  /// Non-blocking write of an EoT token; returns true on success.
  bool try_close() {
    if (full()) return false;
    this->get_queue().push({{}, true});
    return true;
  }

  /// Blocking write of an EoT token.
  void close() { this->get_queue().close(); }

 protected:
  ostream() : internal::basic_stream<T>() {}

 private:
  friend class internal::basic_streams<T>;
  template <typename U, uint64_t S, bool Reads>
  friend class internal::stream_array;
  template <typename U, uint64_t N, bool Writes>
  friend class internal::frame_port;
  template <typename U>
  friend class async_mmap;
  ostream(const internal::basic_stream<T>& base)
      : internal::basic_stream<T>(base) {}
};

namespace internal {

// Simulation copies one whole frame at acquire (input) or release (output).
// Each end can hold that frame in addition to the depth of the stream.
template <typename T, uint64_t N, bool Writes>
class frame_port : public basic_stream<T> {
  static_assert(N > 0, "a frame holds at least one element");

  // A view keeps its queue when the port is rebound or goes out of scope.
  // Hold the endpoint through the final transfer, including cancellation.
  struct binding : basic_stream<T> {
    explicit binding(const frame_port& port) : basic_stream<T>(port) {
      const bool held = this->get_queue().frame_live_[Writes].exchange(
          true, std::memory_order_acquire);
      CHECK(!held) << "frame port '" << this->get_name()
                   << "' acquired while a frame of it is still held; release "
                      "one before acquiring the next";
    }
    binding(binding&&) noexcept = default;
    ~binding() {
      if (this->queue) {
        this->queue->frame_live_[Writes].store(false,
                                               std::memory_order_release);
      }
    }
  };

  class frame {
   public:
    frame(frame&&) noexcept = default;
    ~frame() { release(); }

    T operator[](int i) const { return locate(i); }

    void release() {
      auto port = std::move(port_);
      if constexpr (Writes) {
        if (port.queue && !task_cancelled) {
          ostream<T> out(port);
          for (uint64_t i = 0; i < N; ++i) out.write(data_[i]);
        }
      }
    }

   protected:
    friend class frame_port;
    explicit frame(frame_port& port)
        : port_(port), data_(std::make_unique<T[]>(N)) {}

    using address = T&;
    address locate(int i) const {
      constexpr const char* op = Writes ? "written" : "read";
      CHECK(port_.queue != nullptr)
          << "a released frame of a frame port was " << op;
      CHECK(i >= 0 && static_cast<uint64_t>(i) < N)
          << "frame port '" << port_.get_name() << "' " << op << " at " << i
          << ", outside its frame of " << N;
      return data_[i];
    }

    static void store(address at, const T& value) { at = value; }

   private:
    binding port_;
    // Views need addressable elements even for bool.
    std::unique_ptr<T[]> data_;
  };

 public:
  using view =
      std::conditional_t<Writes, frame_output<T, frame, frame_port>, frame>;

  view acquire() {
    view result(*this);
    if constexpr (!Writes) {
      istream<T> in(result.port_);
      for (uint64_t i = 0; i < N; ++i) result.data_[i] = in.read();
    }
    return result;
  }

 private:
  template <typename, typename, typename>
  friend struct accessor;
  explicit frame_port(const basic_stream<T>& base) : basic_stream<T>(base) {}
};

}  // namespace internal

/// Consumer-side frame port. Acquire a read-only view of N elements.
template <typename T, uint64_t N>
using iframes = internal::frame_port<T, N, false>;

/// Producer-side frame port. Fill N elements in any order through a write-only
/// view. Unwritten slots are unspecified. The frame enters the stream on
/// release.
template <typename T, uint64_t N>
using oframes = internal::frame_port<T, N, true>;

/// Communication channel between two task instances.
template <typename T, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class stream : public istream<T>, public ostream<T> {
  static constexpr auto kSimulation = internal::simulation<T, SimulationDepth>;

 public:
  constexpr static uint64_t depth = N;

  stream() : internal::basic_stream<T>("", kSimulation) {}

  /// Constructs with @p name for debugging. @p function, the body declaring
  /// the stream, places its log (see `internal::instance_path`).
  template <size_t S>
  stream(const char (&name)[S], const char* function = __builtin_FUNCTION())
      : internal::basic_stream<T>(
            name, kSimulation,
            *name ? internal::join_path(internal::instance_path(function), name)
                  : "") {}

 private:
  template <typename, uint64_t, uint64_t, uint64_t>
  friend class streams;

  stream(const internal::basic_stream<T>& base)
      : internal::basic_stream<T>(base) {}
};

namespace internal {

template <typename T, uint64_t S, bool Reads>
class stream_array : virtual public basic_streams<T> {
 public:
  constexpr static uint64_t length = S;

  std::conditional_t<Reads, istream<T>, ostream<T>> operator[](int pos) const {
    return basic_streams<T>::operator[](pos);
  }

 protected:
  stream_array() = default;

 private:
  friend class basic_streams<T>;
  template <typename, typename, typename>
  friend struct accessor;
  // A concrete array inherits one cursor per direction. References to
  // that direction advance it too. A new slice starts at its first lane.
  uint64_t next_ = 0;
};

}  // namespace internal

/// Consumer-side view of a stream array. Use only as a task parameter.
template <typename T, uint64_t S>
using istreams = internal::stream_array<T, S, true>;

/// Producer-side view of a stream array. Use only as a task parameter.
template <typename T, uint64_t S>
using ostreams = internal::stream_array<T, S, false>;

/// Array of communication channels.
template <typename T, uint64_t S, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class streams : public istreams<T, S>, public ostreams<T, S> {
  static constexpr auto kSimulation = internal::simulation<T, SimulationDepth>;

 public:
  constexpr static uint64_t length = S;
  constexpr static uint64_t depth = N;

  streams() : internal::basic_streams<T>(S, kSimulation) {}

  /// Constructs with @p name as base name; each element is named @c name[i].
  /// @p function, the body declaring them, places their logs.
  template <size_t name_length>
  streams(const char (&name)[name_length],
          const char* function = __builtin_FUNCTION())
      : internal::basic_streams<T>(S, kSimulation, name, function) {}

  stream<T, N, SimulationDepth> operator[](int pos) const {
    return internal::basic_streams<T>::operator[](pos);
  }
};

namespace internal {

// A replay sees all the data, then a single EoT from close(). Detached
// tasks may still push while the last joined task closes every copy.
template <typename T>
class stream_copy final : public frt_queue<T> {
 public:
  explicit stream_copy(const std::string& name)
      : frt_queue<T>(1024, name + ".copy") {}

  void push(const elem_t<T>& elem) override {
    if (!elem.eot) put(elem);
  }
  void close() override { put({{}, true}); }

 private:
  void put(const elem_t<T>& elem) {
    std::lock_guard<std::mutex> lock(mtx_);
    if (closed_) return;
    // The simulator drains the copy on its own thread.
    while (this->full()) {
      this->check_wait(/*reads=*/false);
      std::this_thread::yield();
    }
    frt_queue<T>::push(elem);
    closed_ = elem.eot;
  }

  std::mutex mtx_;
  bool closed_ = false;
};

// A recorded stream borrows its crossing name from the instance's host
// plan. A memory mover already owns its crossing name in its queue.
struct stream_use {
  bool task_reads;
  std::shared_ptr<type_erased_queue> queue;
  const std::string* crossing = nullptr;

  const std::string& name() const {
    return crossing ? *crossing : queue->get_name();
  }
};

struct stream_access {
  // Bind only the supplied lanes. Resetting completion must neither
  // consume a token nor require an unused handle to have a queue.
  template <typename View>
  static void begin_software(const View& view) {
    if constexpr (stream_port<View>::array) {
      if (!view.channels_) return;
      for (uint64_t i = 0; i < view.size_; ++i)
        begin_software(view.channels_->refs[view.begin_ + i]);
    } else if (view.queue) {
      view.queue->reset_completion();
    }
  }

  template <typename T>
  static uint64_t drain(base_queue<T>& src, base_queue<T>& dst,
                        bool strip_eot) {
    uint64_t count = 0;
    for (;;) {
      while (src.empty()) {
        // The writer can publish its last element between the empty poll
        // and completion. Check the queue again after acquiring completion.
        if (src.peer_done() && src.empty()) return count;
        yield(src.get_name(), "empty");
      }
      auto elem = src.pop();
      note_poll_progress();
      if (strip_eot) elem.eot = false;
      dst.wait_for_space();
      dst.push(elem);
      if (!elem.eot) ++count;
    }
  }

  template <typename T>
  static stream_use use(const basic_stream<T>& stream, bool task_reads) {
    return {task_reads, CHECK_NOTNULL(stream.queue)};
  }

  // Borrow the queues of a formal port in argument order. A top-level
  // binding may still be the concrete stream or array supplied by the host.
  template <typename View, typename Arg, typename Fn>
  static void queues(const Arg& arg, Fn fn) {
    using Port = stream_port<View>;
    auto visit = [&](const auto& stream) { fn(CHECK_NOTNULL(stream.queue)); };
    if constexpr (Port::array) {
      const basic_streams<typename Port::element_type>& lanes = arg;
      for (uint64_t i = 0; i < Port::lanes; ++i) visit(lanes[i]);
    } else {
      visit(arg);
    }
  }
};

template <typename T>
type_erased_queue::Queue base_queue<T>::forward(std::function<void()>& run,
                                                output_ring ring) {
  auto beats = std::make_shared<frt_queue<T>>(64, this->get_name() + ".beats");
  run = [queue = this->shared_from_this(), beats, ring = std::move(ring)] {
    if (!ring.counts) {
      // The kernel marks every output beat with TLAST.
      stream_access::drain(*beats, *queue, /*strip_eot=*/true);
      queue->mark_peer_done();
      return;
    }
    // Match the AI Engine output port's final release. Zero the wire bits
    // even when the element's default constructor supplies a nonzero value.
    CHECK_NE(ring.frame, 0);
    auto moved = stream_access::drain(*queue, *beats, /*strip_eot=*/false);
    for (; moved % ring.frame != 0; ++moved) {
      beats->wait_for_space();
      using Codec = frt::StreamCodec<elem_t<T>>;
      beats->push(Codec::Decode(std::array<char, Codec::kBytes>{}));
    }
    ring.counts->push({static_cast<uint32_t>(moved / ring.frame), false});
  };
  return beats;
}

template <typename T>
type_erased_queue::Queue base_queue<T>::copy(bool reads) {
  auto copy = std::make_shared<stream_copy<T>>(this->get_name());
  (reads ? pops_ : pushes_) = copy;
  return copy;
}

// Concrete streams and arrays can provide independent queues for PLIOs.
template <typename V>
struct is_tapa_stream : std::false_type {};
template <typename T, uint64_t N, uint64_t SimulationDepth>
struct is_tapa_stream<stream<T, N, SimulationDepth>> : std::true_type {};
template <typename T, uint64_t S, uint64_t N, uint64_t SimulationDepth>
struct is_tapa_stream<streams<T, S, N, SimulationDepth>> : std::true_type {};

// Select the formal port exactly once. The device and simulator both
// consume that selection in declaration order, including an array slice.
template <typename View, typename Arg>
struct accessor<View&, Arg, std::true_type> {
  using Port = stream_port<View>;
  using T = typename Port::element_type;

  static View& from_start(View& view) {
    view.next_ = 0;
    return view;
  }

  static View access(Arg&& arg) {
    using A = std::decay_t<Arg>;
    if constexpr (std::is_base_of_v<basic_streams<T>, A>) {
      using Direction = stream_array<T, A::length, Port::reads>;
      static_assert(std::is_base_of_v<Direction, A>,
                    "array and stream port directions must agree");
      Direction& side = arg;
      return side.template select<View>(side.next_, stream_port<A>::array);
    } else {
      return arg;
    }
  }

  // Any simulation depth: HLS streams reach frt_path, which rejects them.
  template <typename Instance>
  static void access(Instance& instance, int& idx, Arg&& arg) {
    stream_access::queues<View>(
        access(std::forward<Arg>(arg)),
        [&](auto queue) { instance.SetStreamArg(idx++, std::move(queue)); });
  }
};

// A frame view takes the same lane as its element port.
template <typename T, uint64_t N, bool Writes, typename Arg>
struct accessor<frame_port<T, N, Writes>&, Arg, std::true_type> {
  using View = frame_port<T, N, Writes>;
  using Element = std::conditional_t<Writes, ostream<T>, istream<T>>;

  static View access(Arg&& arg) {
    if constexpr (std::is_same_v<std::decay_t<Arg>, View>) {
      return arg;
    } else {
      return View(accessor<Element&, Arg>::access(std::forward<Arg>(arg)));
    }
  }
};

}  // namespace internal

}  // namespace tapa
