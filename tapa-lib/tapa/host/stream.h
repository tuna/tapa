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

#include "tapa/base/stream_view.h"

namespace tapa {

// Software simulation preserves each task's program order, so the fence is a
// no-op; sibling tasks still run concurrently.
inline void fence() {}

namespace internal {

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
  void acquire_frame(bool writes) {
    const bool held =
        frame_live_[writes].exchange(true, std::memory_order_acquire);
    CHECK(!held) << "frame port '" << get_name()
                 << "' acquired while a frame of it is still held; release "
                    "one before acquiring the next";
  }
  void release_frame(bool writes) {
    frame_live_[writes].store(false, std::memory_order_release);
  }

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
  const uint64_t capacity;
  virtual void push(const elem_t<T>& val) = 0;
  virtual elem_t<T> pop() = 0;
  virtual elem_t<T> front() const = 0;

  Queue forward(std::function<void()>& run, output_ring ring = {}) final;
  void close() override {
    this->wait_for_space();
    push({initial_slot<T>(), true});
  }
  Queue copy(bool reads) final;

 protected:
  base_queue(const std::string& name, const std::string& log_name,
             uint64_t depth = kStreamInfiniteDepth)
      : type_erased_queue(name, log_name), capacity(depth) {}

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
      : base_queue<T>(name, log_name, depth),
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

template <typename T>
template <bool Infinite>
basic_stream<T>::basic_stream(const std::string& name,
                              queue_depth<T, Infinite> depth,
                              const std::string& log_name) {
  if constexpr (Infinite) {
    VLOG(1) << "channel '" << name << "' created as a locked queue";
    queue = std::make_shared<locked_queue<T>>(name, log_name);
  } else {
    VLOG(1) << "channel '" << name << "' created as a lock-free queue";
    queue = std::make_shared<frt_queue<T>>(depth.value, name, log_name);
  }
}

// The formal port gives the direction and queue count. A frame uses one
// queue like an element, but even a one-lane array has a slice cursor.
template <typename V>
struct stream_port : std::false_type {
  static constexpr uint64_t lanes = 0;
  static constexpr bool array = false;
};

template <typename V>
struct stream_port<const V> : stream_port<V> {};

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
template <typename T, uint64_t S>
struct stream_port<istreams<T, S>> : stream_direction<T, true, true, S> {};
template <typename T, uint64_t S>
struct stream_port<ostreams<T, S>> : stream_direction<T, false, true, S> {};

// A frame binds through the corresponding element port.
template <typename T, uint64_t N>
struct stream_port<iframes<T, N>> : stream_direction<T, true> {
  using type = frame_port<T, N, false>;
};
template <typename T, uint64_t N>
struct stream_port<oframes<T, N>> : stream_direction<T, false> {
  using type = frame_port<T, N, true>;
};

template <typename Param, typename Arg,
          typename Kind =
              typename stream_port<std::remove_reference_t<Param>>::type>
struct accessor;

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
  void close() override { put({initial_slot<T>(), true}); }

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
      for (uint64_t i = 0; i < View::length; ++i)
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

  template <typename View, typename Fn>
  static void queues(const View& view, Fn fn) {
    if constexpr (stream_port<View>::array) {
      for (uint64_t i = 0; i < View::length; ++i)
        fn(CHECK_NOTNULL(view.template at<View::length>(i).queue));
    } else {
      fn(CHECK_NOTNULL(view.queue));
    }
  }

  // A PLIO must never exchange data on the host ring's own queue. Give
  // every selected lane a fresh queue of the same capacity, including
  // when callers supply slices or directional views.
  template <typename View, typename Fn>
  static auto substitute(const View& view, Fn next_name) {
    using T = typename stream_port<View>::element_type;
    auto result = std::make_shared<View>(view);
    auto copy = [&](const auto& lane) {
      return std::make_shared<frt_queue<T>>(lane.queue->capacity, next_name(),
                                            "");
    };
    if constexpr (stream_port<View>::array) {
      auto slots =
          std::make_shared<typename basic_streams<T>::channels>(View::length);
      for (uint64_t i = 0; i < View::length; ++i)
        slots->refs[i].queue = copy(view.template at<View::length>(i));
      result->begin_ = 0;
      result->channels_ = std::move(slots);
    } else {
      result->queue = copy(view);
    }
    return result;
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

// Select the formal port exactly once. The device and simulator both
// consume that selection in declaration order, including an array slice.
template <typename View, typename Arg>
struct accessor<View&, Arg, std::true_type> {
  using Port = stream_port<View>;
  using T = typename Port::element_type;

  static auto& from_start(std::remove_const_t<View>& view) {
    view.next_ = 0;
    return view;
  }

  static View access(Arg&& arg) {
    using A = std::decay_t<Arg>;
    // Const parameters take their exact view without selecting a slice.
    if constexpr (!std::is_const_v<View> &&
                  std::is_base_of_v<basic_streams<T>, A>) {
      using Direction = stream_array<T, A::length, Port::reads>;
      static_assert(std::is_base_of_v<Direction, A>,
                    "array and stream port directions must agree");
      Direction& side = arg;
      return side.template select<View>(side.next_, A::length,
                                        stream_port<A>::array);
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
template <typename View, typename Arg, typename T, uint64_t N, bool Writes>
struct accessor<View&, Arg, frame_port<T, N, Writes>> {
  using Element = std::conditional_t<Writes, ostream<T>, istream<T>>;

  static View access(Arg&& arg) {
    if constexpr (std::is_const_v<View> ||
                  std::is_same_v<std::decay_t<Arg>, View>) {
      return arg;
    } else {
      return View(accessor<Element&, Arg>::access(std::forward<Arg>(arg)));
    }
  }
};

}  // namespace internal

}  // namespace tapa
