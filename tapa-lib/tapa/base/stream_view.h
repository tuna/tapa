#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

#include "tapa/base/mmap.h"
#include "tapa/base/stream.h"

// The host and analysis use the same handles, including ownership,
// array cursors and overloads. The host supplies the queue implementation.
namespace tapa {

template <typename T>
class async_mmap;

namespace internal {

template <typename T>
class base_queue;

template <typename View>
struct stream_port;
template <typename, typename, typename>
struct accessor;

template <typename T, uint64_t N, bool Writes>
class frame_port;

struct stream_access;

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
  static_assert(Infinite || std::is_trivially_destructible<T>::value,
                "a finite tapa::stream copies its elements byte for byte in "
                "software simulation, so its element type must be trivially "
                "destructible: no std::string, std::vector or smart pointer "
                "(tapa::hls::stream takes any type)");
  uint64_t value;
};

template <typename T, uint64_t Depth>
inline constexpr queue_depth<T, Depth == kStreamInfiniteDepth> simulation{
    Depth};

// Instantiate a visible payload definition even if a task only queries the
// view. A forward declaration can still provide a width, as for ap_uint<W>.
template <typename T, typename = void>
inline constexpr bool valid_stream_element = std::is_object<T>::value;
template <typename T>
inline constexpr bool valid_stream_element<T, decltype(void(sizeof(T)))> =
    sizeof(T) > 0;

template <typename T>
class basic_stream {
  static_assert(valid_stream_element<T>, "a stream element must be nonempty");

 public:
  const std::string& get_name() const { return get_queue().get_name(); }
  void set_name(const std::string& name) { get_queue().set_name(name); }

  basic_stream() = default;
  template <bool Infinite>
  basic_stream(const std::string& name, queue_depth<T, Infinite> depth)
      : basic_stream(name, depth, name) {}
  template <bool Infinite>
  basic_stream(const std::string& name, queue_depth<T, Infinite> depth,
               const std::string& log_name);

  // A stream handle names a queue even when forwarded as an rvalue.
  basic_stream(const basic_stream&) = default;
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

// Each array or slice knows its length from its type. Only the first
// lane and the shared ownership of the channels travel with the view.
template <typename T>
class basic_streams {
  static_assert(valid_stream_element<T>, "a stream element must be nonempty");

 protected:
  basic_streams() = default;
  template <bool Infinite>
  basic_streams(uint64_t size, queue_depth<T, Infinite> depth,
                const char* name = nullptr, const char* function = nullptr)
      : channels_(std::make_shared<channels>(size, depth, name, function)) {}
  // A copied view takes its own cursor without detaching the source.
  basic_streams(const basic_streams&) = default;
  basic_streams& operator=(const basic_streams&) = default;
  basic_streams& operator=(basic_streams&&) = delete;  // -Wvirtual-move-assign

  // The public indexers copy the selected lane into their own view.
  template <uint64_t Size>
  const basic_stream<T>& at(int pos) const {
    CHECK_NOTNULL(channels_.get());
    CHECK_GE(pos, 0);
    CHECK_LT(pos, Size);
    return channels_->refs[begin_ + pos];
  }

 private:
  friend struct stream_access;
  template <typename, typename, typename>
  friend struct accessor;

  template <typename View>
  View select(uint64_t& pos, uint64_t size, bool slice) const {
    using Port = stream_port<View>;
    const auto at = take(pos, size, Port::lanes,
                         Port::reads ? "istream" : "ostream", slice);
    if constexpr (Port::array) {
      View result;
      result.begin_ = at;
      result.channels_ = channels_;
      return result;
    } else {
      return channels_->refs[at];
    }
  }

  struct channels {
    explicit channels(uint64_t size) : refs(size) {}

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

  uint64_t take(uint64_t& pos, uint64_t size, uint64_t count,
                const char* direction, bool slice) const {
    CHECK_NOTNULL(channels_.get());
    CHECK(pos <= size && count <= size - pos)
        << (slice
                ? std::string(direction) + " slice '" + channels_->name + "[" +
                      std::to_string(begin_) + ":" +
                      std::to_string(begin_ + size) + ")' accessed"
                : "channels '" + channels_->name + "' accessed as " + direction)
        << " for " << size + 1 << " times but it only contains " << size
        << " channels";
    return begin_ + std::exchange(pos, pos + count);
  }

  std::shared_ptr<const channels> channels_;
  uint64_t begin_ = 0;
};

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
  template <typename, uint64_t>
  friend class istreams;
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
  template <typename, uint64_t>
  friend class ostreams;
  template <typename U, uint64_t N, bool Writes>
  friend class internal::frame_port;
  template <typename U>
  friend class async_mmap;
  ostream(const internal::basic_stream<T>& base)
      : internal::basic_stream<T>(base) {}
};

namespace internal {

// An address channel of an async_mmap. It queues bursts; an element index
// is a burst of one.
class request_ostream : public ostream<burst> {
  using index_arg = int64_t;

 public:
  explicit request_ostream(const ostream<burst>& channel)
      : basic_stream<burst>(channel), ostream<burst>(channel) {}

  bool try_write(const burst& value);
  void write(const burst& value);

#include "tapa/base/request.inc"

 private:
  // The hardware request carries a 32-bit count.
  static const burst& checked(const burst& value) {
    CHECK_GE(value.n, 0) << "a burst cannot request " << value.n << " elements";
    CHECK_LT(value.n, int64_t{1} << 32)
        << "a burst holds fewer than 2^32 elements, got " << value.n;
    return value;
  }
};

// Simulation copies one whole frame at acquire (input) or release (output).
// Each end can hold that frame in addition to the depth of the stream.
template <typename T, uint64_t N, bool Writes>
class frame_port : public basic_stream<T> {
  static_assert(N > 0, "a frame holds at least one element");

  // A view keeps its queue when the port is rebound or goes out of scope.
  // Hold the endpoint through the final transfer, including cancellation.
  struct binding : basic_stream<T> {
    explicit binding(const frame_port& port) : basic_stream<T>(port) {
      this->get_queue().acquire_frame(Writes);
    }
    // Only a held frame transfers the obligation to release its queue.
    binding(binding&& other) noexcept { this->queue.swap(other.queue); }
    ~binding() {
      if (this->queue) this->queue->release_frame(Writes);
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

 protected:
  view acquire_frame() {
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

// A concrete array inherits a separate cursor from each direction.
// References share it. A new slice starts at its first lane.
template <typename T, uint64_t S, bool Reads>
class stream_array : virtual public basic_streams<T> {
 public:
  static constexpr uint64_t length = S;

 private:
  template <typename, typename, typename>
  friend struct accessor;
  uint64_t next_ = 0;
};

}  // namespace internal

/// Consumer-side view of a stream array. Use only as a task parameter.
template <typename T, uint64_t S>
class istreams : public internal::stream_array<T, S, true> {
 public:
  istream<T> operator[](int pos) const { return this->template at<S>(pos); }

 protected:
  friend class internal::basic_streams<T>;
  istreams() = default;
};

/// Producer-side view of a stream array. Use only as a task parameter.
template <typename T, uint64_t S>
class ostreams : public internal::stream_array<T, S, false> {
 public:
  ostream<T> operator[](int pos) const { return this->template at<S>(pos); }

 protected:
  friend class internal::basic_streams<T>;
  ostreams() = default;
};

/// Consumer-side frame port. Acquire a read-only view of N elements.
template <typename T, uint64_t N>
class iframes : public internal::frame_port<T, N, false> {
  using Base = internal::frame_port<T, N, false>;
  using Base::Base;

 public:
  typename Base::view acquire() { return this->acquire_frame(); }
};

/// Producer-side frame port. Fill N elements in any order through a write-only
/// view. Unwritten slots are unspecified. The frame enters the stream on
/// release.
template <typename T, uint64_t N>
class oframes : public internal::frame_port<T, N, true> {
  using Base = internal::frame_port<T, N, true>;
  using Base::Base;

 public:
  typename Base::view acquire() { return this->acquire_frame(); }
};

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
    return this->template at<S>(pos);
  }
};

}  // namespace tapa
