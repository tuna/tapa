// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/task.h"

#include "tapa/host/coroutine.h"
#include "tapa/host/logging.h"

#include <array>
#include <atomic>
#include <chrono>
#include <csignal>
#include <functional>
#include <map>
#include <memory>
#include <string>
#include <tuple>
#include <type_traits>
#include <utility>
#include <vector>

#include "tapa/host/frt/instance.h"
#include "tapa/host/frt/types.h"
#include "tapa/host/mmap.h"
#include "tapa/host/stream.h"

// After the stream and memory types it is written against.
#include "tapa/base/mover.h"

namespace tapa {

namespace internal {

extern frt::Instance* frt_sync_kernel_instance;
extern "C" void kill_frt_sync_kernel(int);

// Installs TAPA's handler only while a synchronous FRT instance exists, then
// puts the program's handler back before the instance can be destroyed.
class scoped_frt_sigint_handler {
 public:
  explicit scoped_frt_sigint_handler(frt::Instance& instance)
      : instance_(&instance) {
    CHECK(frt_sync_kernel_instance == nullptr)
        << "kernel instance already exists";
    frt_sync_kernel_instance = instance_;
    previous_sigint_ = signal(SIGINT, &kill_frt_sync_kernel);
    CHECK(previous_sigint_ != SIG_ERR) << "failed to install SIGINT handler";
  }

  scoped_frt_sigint_handler(const scoped_frt_sigint_handler&) = delete;
  scoped_frt_sigint_handler& operator=(const scoped_frt_sigint_handler&) =
      delete;

  ~scoped_frt_sigint_handler() {
    signal(SIGINT, previous_sigint_);
    CHECK(frt_sync_kernel_instance == instance_) << "kernel instance mismatch";
    frt_sync_kernel_instance = nullptr;
  }

 private:
  frt::Instance* instance_;
  void (*previous_sigint_)(int) = SIG_DFL;
};

// A matching integer source already has the wire bits. Only software
// needs to decode them into the parameter's integer family.
template <typename To, typename From, int W = IntegerWidth<To>::value>
using scalar_wire =
    std::conditional_t<W && W == IntegerWidth<From>::value, From, To>;

template <typename Param, typename Arg>
decltype(auto) forward_scalar(Arg&& arg) {
  using To = std::remove_cv_t<Param>;
  using Wire = scalar_wire<To, std::decay_t<Arg>>;
  if constexpr (std::is_same_v<Wire, To>) {
    return std::forward<Arg>(arg);
  } else {
    const Wire source(arg);
    return frt::StreamCodec<To>::Decode(frt::StreamCodec<Wire>::Encode(source));
  }
}

template <typename Param, typename Arg>
struct accessor {
  static Param access(Arg&& arg) { return forward_scalar<Param>(arg); }
  static void access(frt::Instance& instance, int& idx, Arg&& arg) {
    static_assert(!stream_port<std::decay_t<Param>>::value,
                  "a kernel's stream parameter must be a non-const port "
                  "reference");
    static_assert(!is_memory_handle<std::decay_t<Param>> &&
                      !is_async_mmap<std::decay_t<Param>>,
                  "a kernel's memory parameter takes a tapa::read_only_mmap, "
                  "write_only_mmap, read_write_mmap or placeholder_mmap of its "
                  "element type (or mmaps of its count)");
    using Wire = scalar_wire<std::remove_cv_t<Param>, std::decay_t<Arg>>;
    using Value = std::remove_cv_t<std::remove_reference_t<Wire>>;
    const auto bytes = frt::StreamCodec<Value>::Encode(static_cast<Wire>(arg));
    instance.SetScalarArg(idx++, bytes.data(), bytes.size());
  }
};

template <typename T>
struct accessor<T, seq> {
  static T access(seq&& arg) { return arg.pos++; }
  static void access(frt::Instance& instance, int& idx, seq&& arg) {
    accessor<T, int>::access(instance, idx, arg.pos++);
  }
};

void* allocate(size_t length);
void* allocate_aligned(size_t length, size_t alignment);
void deallocate(void* addr, size_t length);

// Runs the kernel instance as a task.
template <typename InstancePtr>
void schedule_frt_instance(InstancePtr instance) {
  schedule_cleanup([instance]() { instance->Kill(); });
  // Suppress stall warnings for the lifetime of the scheduled work. Copies
  // can wait in the queue, and a detached parent can end the wait at yield.
  struct device_wait {
    device_wait() { note_frt_instance_scheduled(); }
    device_wait(const device_wait&) : device_wait() {}
    ~device_wait() { note_frt_instance_finished(); }
  };
  submit(/*detach=*/false, [instance, wait = device_wait{}]() {
    instance->WriteToDevice();
    instance->Exec();
    instance->ReadFromDevice();
    while (!instance->IsFinished()) {
      yield("frt::Instance() is not finished");
    }
    instance->Finish();
  });
}

// One invoke of a hybrid run's top body, recorded instead of run.
struct recorded_invoke {
  bool detach;
  std::function<void()> functor;
  std::vector<stream_use> uses;
  // A crossing consumes its binding before the remaining servers start.
  struct memory_bindings {
    virtual bool bind(const memory_crossing&) = 0;
    virtual void serve() = 0;
    virtual ~memory_bindings() = default;
  };
  std::shared_ptr<memory_bindings> memories;
  std::vector<std::function<void()>> on_return = {};

  template <typename T>
  void record_stream(const T& value) {
    if constexpr (stream_port<T>::value)
      stream_access::queues<T>(value, [&](auto queue) {
        uses.push_back({stream_port<T>::reads, std::move(queue)});
      });
  }
};

// A compiler-selected memory port. A bridge watches its task return, a
// mover serves its requests, and replay connects the two directly.
struct memory_crossing {
  const frt::MemoryCrossing& port;
  bool mover;
  const std::function<bool()>& returned;
  std::vector<recorded_invoke>& out;

  template <typename T>
  bool bind(const async_mmap<T>& mem) const {
    // Only whole AI Engine words that fit one AXI beat cross to the array.
    if constexpr (sizeof(T) >= 4 && sizeof(T) <= 128 &&
                  (sizeof(T) & (sizeof(T) - 1)) == 0) {
      connect</*Write=*/false>(mem);
      connect</*Write=*/true>(mem);
      return true;
    }
    return false;
  }

 private:
  template <typename U>
  static auto channel(const std::string& name) {
    auto queue = std::make_shared<stream<U, 64>>();
    queue->set_name(name);
    return queue;
  }

  // Each direction sends requests to its mover. Read data or optional
  // write acknowledgements travel back over a second channel.
  template <bool Write, typename T>
  void connect(const async_mmap<T>& mem) const {
    const auto& name = Write ? port.write_requests : port.read_requests;
    if (name.empty()) return;
    using Request =
        std::conditional_t<Write, write_beat<memory_beat<T>>, burst>;
    using Reply = std::conditional_t<Write, uint32_t, memory_beat<T>>;
    auto requests = channel<Request>(name);
    auto replies =
        Write && port.write_responses.empty()
            ? nullptr
            : channel<Reply>(Write ? port.write_responses : port.read_data);
    auto add = [&](bool reads_requests, std::function<void()> run) {
      std::vector<stream_use> uses(replies ? 2 : 1);
      uses[0] = stream_access::use(*requests, reads_requests);
      if (replies) uses[1] = stream_access::use(*replies, !reads_requests);
      out.push_back({false, std::move(run), std::move(uses), {}});
    };
    if (returned) {
      add(false,
          [task = mem, requests, replies, returned = returned]() mutable {
            if constexpr (Write) {
              task.template relay_writes<memory_beat<T>>(
                  *requests, replies.get(), returned);
            } else {
              task.relay_reads(*requests, *replies, returned);
            }
          });
    }
    if (mover) {
      add(true, [buffer = mmap<T>(mem), requests, replies] {
        auto server = async_mmap<T>::unscheduled(buffer);
        server.serve_while([&](async_mmap<T>& memory) {
          if constexpr (!Write) {
            serve_reads(memory, *requests, *replies);
          } else if (replies) {
            serve_writes(memory, *requests, *replies);
          } else {
            serve_writes(memory, *requests);
          }
        });
      });
    }
  }
};

// Expand the compiler's plan in source order, retaining the software
// calls and the tasks that serve their memory crossings.
std::vector<recorded_invoke> record_invokes(
    const std::function<void()>& body, const std::vector<frt::HostTask>& tasks,
    frt::AieSimulation aie);

// Hybrid cosimulation runs AI Engine calls against the PL kernel. Live
// simulation runs PL calls against the AI Engine simulator. Replay runs
// both in software and sends copies of the streams to the simulator.
// The kernel names its boundary streams. A top with no PL task leaves the
// simulator its own streams (GMIOs), bound by argument index. Returns
// false when the kernel needs no software calls or stream replay.
bool hybrid_run(frt::Instance& instance, int bound_args,
                const std::function<void()>& top_body);

// Check the formal type once, independently of the actual argument,
// accessor specialization and execution backend.
template <typename Param>
constexpr bool check_task_parameter() {
  using V = std::decay_t<Param>;
  static_assert(!(stream_port<V>::value || is_async_mmap<V>) ||
                    std::is_lvalue_reference_v<Param>,
                "stream, frame and async_mmap task parameters must be passed "
                "by lvalue reference");
  static_assert(!is_memory_handle<V> || !std::is_reference_v<Param>,
                "mmap, mmaps and hmap task parameters must be passed by value");
  return true;
}

// Inspect the declared signature before decay. A function name binds a
// task directly, while a pointer variable cannot name a hardware instance.
template <typename T, typename = void>
struct task_signature {
  static_assert(std::is_function_v<T>,
                "the first argument for tapa::task::invoke() must be callable");
};
template <typename R, bool Noexcept, typename... Args>
struct task_signature<R(Args...) noexcept(Noexcept)> {
  static_assert(std::is_same_v<R, void>, "task function must return void");
  static_assert((check_task_parameter<Args>() && ...));
  using params = std::tuple<Args...>;
};
template <typename T>
struct task_signature<T, std::void_t<decltype(&T::operator())>>
    : task_signature<decltype(&T::operator())> {};
template <typename C, typename R, bool Noexcept, typename... Args>
struct task_signature<R (C::*)(Args...) const noexcept(Noexcept)>
    : task_signature<R(Args...)> {};

// The PL kernel carries an AI Engine top's stream arguments through rings.
// Software tasks take independent queues named for the PLIOs. The instance
// owns their names, and the replacement queues must survive the whole run.
struct plio_bindings {
  explicit plio_bindings(const frt::Instance& instance) {
    for (const auto& port : instance.HostStreams())
      if (port.ring && !port.ring->count) ports.emplace(port.ring->arg, &port);
  }
  std::map<size_t, const frt::HostStream*> ports;
  std::vector<std::shared_ptr<void>> substitutes;
};

// Each top parameter owns any array cursor. Binding to the device and
// recording the top body each start at the first lane of the same view.
template <typename Param, typename Arg>
struct top_argument {
  using View = std::decay_t<Param>;
  using Object = std::decay_t<Arg>;
  using Input = std::conditional_t<stream_port<View>::array, Object, Arg&&>;

  template <typename Actual>
  static decltype(auto) from_start(Actual&& arg) {
    if constexpr (stream_port<View>::array)
      return accessor<Param, Actual>::from_start(std::forward<Actual>(arg));
    else
      return std::forward<Actual>(arg);  // retain buffer access tags
  }

  template <bool Start = true, typename Actual>
  static decltype(auto) host(Actual&& arg) {
    if constexpr (stream_port<View>::value) {
      Param port = from_start(std::forward<Actual>(arg));
      // A recorded body shares the current transaction.
      if constexpr (Start) stream_access::begin_software(port);
      return port;
    } else if constexpr (is_memory_handle<View>) {
      return accessor<Param, Actual&>::access(arg);
    } else {
      return forward_scalar<Param>(std::forward<Actual>(arg));
    }
  }

  // Record from an lvalue with the caller's qualifiers, even when Input
  // is a private copy of a stream array.
  static Param recorded(size_t index, plio_bindings& plios, Arg& arg) {
    if constexpr (is_tapa_stream<Object>::value) {
      if (plios.ports.count(index)) {
        auto substitute = std::make_shared<Object>();
        stream_access::queues<View>(*substitute, [&](const auto& queue) {
          queue->set_name(plios.ports.at(index++)->name);
        });
        plios.substitutes.push_back(substitute);
        return *substitute;
      }
    }
    return host<false>(arg);
  }
};

template <typename F>
struct invoker {
  using FuncType = std::decay_t<F>;
  using Params = typename task_signature<std::remove_reference_t<F>>::params;

  template <size_t I>
  using param = std::tuple_element_t<I, Params>;

  // `invoking` is the function whose body invokes, `name` the invoke's own
  // name ("" if it has none); they place the new instance (see
  // `instance_path`).
  template <size_t... Is, typename... Args>
  static void invoke(InvokeMode mode, const char* invoking,
                     const std::string& name, std::index_sequence<Is...>, F&& f,
                     Args&&... args) {
    auto* recording = current_recording();
    const invoke_slot slot =
        recording ? invoke_slot{}
                  : next_invoke_slot(invoking, task_key(f), name);
    const bool detach = mode == InvokeMode::kDetach;
    auto bind = [&] {
      // Only accessors run in the binding scope (see binding_log_prefix).
      const binding_scope scope;
      // Braces sequence array slices and seq counters left to right.
      return typename call<Is...>::Values{
          (set_binding(recording ? nullptr : &slot, static_cast<int>(Is)),
           accessor<param<Is>, Args>::access(std::forward<Args>(args)))...};
    };
    call<Is...>{bind(), FuncType(f)}.dispatch(detach, slot, recording);
  }

  template <size_t I, typename Arg>
  using top = top_argument<param<I>, Arg>;

  template <typename... Args, size_t... Is>
  static int64_t invoke_top(F&& f, const std::string& bitstream,
                            std::index_sequence<Is...> indices,
                            typename top<Is, Args>::Input... args) {
    if (bitstream.empty()) {
      LOG(INFO) << "running software simulation with TAPA library";
      const auto tic = std::chrono::steady_clock::now();
      f(top<Is, Args>::host(std::forward<Args>(args))...);
      const auto toc = std::chrono::steady_clock::now();
      return std::chrono::duration_cast<std::chrono::nanoseconds>(toc - tic)
          .count();
    }

    frt::Instance instance(bitstream);
    scoped_frt_sigint_handler sigint_handler(instance);

    const auto offsets =
        set_fpga_args(instance, indices,
                      top<Is, Args>::from_start(std::forward<Args>(args))...);
    plio_bindings plios(instance);
    if (!hybrid_run(instance, offsets.back(), [&] {
          f(top<Is, Args>::recorded(offsets[Is], plios, args)...);
        })) {
      instance.WriteToDevice();
      instance.Exec();
      instance.ReadFromDevice();
      instance.Finish();
    }

    return instance.ComputeTimeNanoSeconds();
  }

  // Bind in declaration order. Return each parameter's first argument
  // index and the total at the end. A stream array consumes one per lane.
  template <size_t... Is, typename... CapturedArgs>
  static std::array<int, sizeof...(Is) + 1> set_fpga_args(
      frt::Instance& instance, std::index_sequence<Is...>,
      CapturedArgs&&... args) {
    int idx = 0;
    return {0, (accessor<param<Is>, CapturedArgs>::access(
                    instance, idx, std::forward<CapturedArgs>(args)),
                idx)...};
  }

 private:
  // Different argument types can supply the same task ports. Once bound,
  // only the signature and the number of supplied arguments matter.
  template <size_t... Is>
  struct call {
    using Values = std::tuple<std::decay_t<param<Is>>...>;
    Values values;
    FuncType func;

    void operator()() { std::apply(func, values); }

    void dispatch(bool detach, const invoke_slot& slot,
                  std::vector<recorded_invoke>* recording) && {
      if (!recording) return submit(detach, std::move(*this), &slot);
      recorded_invoke invoke{detach, {}, {}, {}};
      invoke.uses.reserve(
          (size_t{} + ... + stream_port<std::decay_t<param<Is>>>::lanes));
      (invoke.record_stream(std::get<Is>(values)), ...);
      if constexpr ((is_async_mmap<std::decay_t<param<Is>>> || ...)) {
        auto owner = std::make_shared<memory_call<Is...>>(std::move(*this));
        invoke.memories = owner;
        invoke.functor = [owner] { (*owner)(); };
      } else {
        invoke.functor = std::move(*this);
      }
      recording->push_back(std::move(invoke));
    }
  };

  // Bind and run the same arguments. Slots point to code, never into the
  // tuple, so moving a recorded invoke cannot invalidate them.
  template <size_t... Is>
  struct memory_call final : call<Is...>, recorded_invoke::memory_bindings {
    explicit memory_call(call<Is...>&& body) : call<Is...>(std::move(body)) {}
    using Slot = bool (*)(memory_call&, const memory_crossing*);
    std::array<Slot, sizeof...(Is)> slots{[]() -> Slot {
      if constexpr (is_async_mmap<std::decay_t<param<Is>>>) {
        return [](memory_call& task, const memory_crossing* crossing) {
          auto& mem = std::get<Is>(task.values);
          if (crossing) return crossing->bind(mem);
          mem.serve();
          return true;
        };
      }
      return nullptr;
    }()...};

    bool bind(const memory_crossing& crossing) override {
      const auto i = crossing.port.param;
      auto slot = i < slots.size() ? std::exchange(slots[i], nullptr) : nullptr;
      return slot && slot(*this, &crossing);
    }
    void serve() override {
      for (auto slot : slots)
        if (slot) slot(*this, nullptr);
    }
  };

  // Number the parent's invokes by the function or functor's own address.
  // The key is never dereferenced, even for a volatile functor.
  static const void* task_key(F& f) {
    return const_cast<const void*>(
        reinterpret_cast<const volatile void*>(std::addressof(f)));
  }
};

}  // namespace internal

/// Overrides the executable target for @c tapa::task::invoke.
class executable {
 public:
  explicit executable(std::string path) : path_(std::move(path)) {}

  // Not copyable or movable.
  executable(const executable& other) = delete;
  executable& operator=(const executable& other) = delete;

 private:
  friend struct task;
  const std::string path_;
};

/// Parent task that instantiates and joins/detaches child task instances.
struct task {
  /// @p function is the body making this task's invokes, which places the
  /// instances it makes in the design (see the stream log names).
  explicit task(const char* function = __builtin_FUNCTION());
  ~task();

  task(const task&) = delete;
  task& operator=(const task&) = delete;

#include "tapa/base/invoke.inc"

  /// Host-only invoke with @c executable to override execution target.
  /// Must be called before any direct @c tapa::stream reader/writer.
  template <typename Func, typename... Args>
  task& invoke(Func&& func, executable exe, Args&&... args) {
    if (exe.path_.empty()) {
      return invoke(std::forward<Func>(func), std::forward<Args>(args)...);
    }

    auto instance = std::make_shared<internal::frt::Instance>(exe.path_);
    internal::invoker<Func>::set_fpga_args(*instance,
                                           std::index_sequence_for<Args...>{},
                                           std::forward<Args>(args)...);
    internal::schedule_frt_instance(std::move(instance));
    return *this;
  }

 private:
  template <internal::InvokeMode mode, typename Func, typename... Args>
  task& invoke_as(std::string name, int replica, Func&& func, Args&&... args) {
    if (replica >= 0) name += "_" + std::to_string(replica);
    internal::invoker<Func>::invoke(
        mode, function_, name, std::index_sequence_for<Args...>{},
        std::forward<Func>(func), std::forward<Args>(args)...);
    return *this;
  }

  const char* function_;
};

}  // namespace tapa
