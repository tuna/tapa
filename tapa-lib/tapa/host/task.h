// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/invoke.h"

#include "tapa/host/coroutine.h"
#include "tapa/host/logging.h"

#include <array>
#include <atomic>
#include <chrono>
#include <functional>
#include <memory>
#include <optional>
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

template <typename Param, typename Arg, typename>
struct accessor {
  static Param access(Arg&& arg) { return forward_scalar<Param>(arg); }
  static void access(frt::Instance& instance, int& idx, Arg&& arg) {
    static_assert(!stream_port<std::decay_t<Param>>::value,
                  "a kernel's stream parameter must be a non-volatile port "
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

void* allocate_aligned(size_t length, size_t alignment);
void deallocate(void* addr, size_t length);

// Suppress stall warnings for the lifetime of the scheduled work. Copies
// can wait in the queue, and a detached parent can end the wait at yield.
struct device_wait {
  explicit device_wait(std::function<void()> cleanup = {});
  device_wait(const device_wait&) : device_wait() {}
  ~device_wait();
};

// Replay starts before producers can fill its queues. The simulator
// receives their final data before it can begin readback.
template <typename InstancePtr>
void schedule_frt_instance(InstancePtr instance, bool replaying = false) {
  auto cleanup = [instance] { instance->Kill(); };
  submit(/*detach=*/false,
         [instance, replaying, wait = device_wait{std::move(cleanup)}] {
           if (!replaying) {
             instance->WriteToDevice();
             instance->Exec();
             instance->ReadFromDevice();
           }
           while (!instance->IsFinished())
             yield(replaying ? "the AI Engine simulator is running"
                             : "frt::Instance() is not finished");
           if (replaying) instance->ReadFromDevice();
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
  const std::shared_ptr<std::atomic<bool>>& done;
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
  // Each direction sends requests to its mover. Read data or optional
  // write acknowledgements travel back over a second channel.
  template <bool Write, typename T>
  void connect(const async_mmap<T>& mem) const {
    const auto& name = Write ? port.write_requests : port.read_requests;
    if (name.empty()) return;
    using Memory = async_mmap<T>;
    using Request =
        std::conditional_t<Write, typename Memory::WriteBeat, burst>;
    using Reply = std::conditional_t<Write, uint32_t, typename Memory::Wire>;
    stream<Request, 64> requests;
    requests.set_name(name);
    std::optional<stream<Reply, 64>> replies;
    if (!Write || !port.write_responses.empty())
      replies.emplace().set_name(Write ? port.write_responses : port.read_data);
    auto add = [&](bool reads_requests, std::function<void()> run) {
      std::vector<stream_use> uses(replies ? 2 : 1);
      uses[0] = stream_access::use(requests, reads_requests);
      if (replies) uses[1] = stream_access::use(*replies, !reads_requests);
      out.push_back({false, std::move(run), std::move(uses), {}});
    };
    if (done) {
      add(false, [task = mem, requests, replies, done = done]() mutable {
        auto returned = [&] { return done->load(std::memory_order_acquire); };
        if constexpr (Write) {
          task.relay_writes(requests, replies ? &*replies : nullptr, returned);
        } else {
          task.relay_reads(requests, *replies, returned);
        }
      });
    }
    if (mover) {
      add(true, [buffer = mem.buffer_, requests, replies]() mutable {
        auto server = Memory::unscheduled(buffer);
        server.serve_while([&](Memory& memory) {
          if constexpr (!Write) {
            serve_reads(memory, requests, *replies);
          } else if (replies) {
            serve_writes(memory, requests, *replies);
          } else {
            serve_writes(memory, requests);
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

// The device, host-ring views and replay inputs belong to the launch.
struct kernel_launch {
  explicit kernel_launch(const std::string& path) : instance(path) {}
  frt::Instance instance;
  plio_ports data_ports;
  std::vector<type_erased_queue::Queue> originals;

  // Hybrid cosimulation runs AI Engine calls against the PL kernel. Live
  // simulation runs PL calls against the AI Engine simulator. Replay runs
  // both in software and sends copies of the streams to the simulator.
  void execute(int bound_args, const std::function<void()>& top_body,
               std::shared_ptr<frt::Instance> scheduled = {});
};

// A synchronous call owns the device while its SIGINT handler is installed.
struct kernel_run : kernel_launch {
  explicit kernel_run(const std::string& bitstream);
  ~kernel_run();

 private:
  void (*previous_sigint_)(int);
};

// A call owns a private memory view. Hand it to the task once, so a
// by-value mmaps does not allocate and copy its regions a second time.
template <typename View, typename Stored>
decltype(auto) task_value(Stored& value) {
  if constexpr (is_memory_handle<View>)
    return std::move(value);
  else
    return (value);
}

// A top-level array owns a private directional view. Binding the device
// and recording the top body each start at its first lane.
template <typename Param, typename Arg, bool Scheduled = false>
struct top_argument {
  using View = std::decay_t<Param>;
  using Port = stream_port<View>;
  using Input = std::conditional_t<!Scheduled && Port::array, View, Arg&&>;

  static decltype(auto) from_start(Input& arg) {
    if constexpr (Port::array)
      return accessor<Param, Input&>::from_start(arg);
    else
      return std::forward<Arg>(arg);  // retain buffer access tags
  }

  // A scheduled call owns every argument. A synchronous call borrows
  // references, unchanged scalars and conversions that need copy elision.
  static constexpr bool own =
      Scheduled || is_memory_handle<View> ||
      (!std::is_reference_v<Param> && std::is_copy_constructible_v<View> &&
       std::is_move_constructible_v<View> &&
       !std::is_same_v<View, std::decay_t<Arg>>);
  using Captured =
      std::conditional_t<own, View,
                         std::conditional_t<Port::value, Param, Input>>;
  static Captured capture(Input& arg) {
    if constexpr (own)
      return accessor<Param, Arg>::access(std::forward<Arg>(arg));
    else
      return from_start(arg);
  }

  static decltype(auto) software(Captured& value) {
    if constexpr (Port::value)
      stream_access::queues(
          value, [](const auto& q) { q->reset_completion(); },
          /*required=*/false);
    return std::forward<Captured>(value);
  }

  explicit top_argument(Captured arg) : input(std::forward<Captured>(arg)) {}
  Captured input;
  std::conditional_t<!own && Port::lanes != 0, std::optional<View>,
                     std::false_type>
      replacement;

  // Memory keeps the caller's access tag. Bind a selected stream array as
  // the exact slice so the device cannot consume its cursor.
  void bind(frt::Instance& instance, int& idx) {
    using Formal = std::conditional_t<Port::array, const View&, Param>;
    using Actual = std::conditional_t<is_memory_handle<View>, Arg, Captured&>;
    accessor<Formal, Actual>::access(instance, idx, input);
  }

  Param recorded(size_t index, const plio_ports& ports) {
    if constexpr (Port::lanes != 0) {
      if (ports.count(index)) {
        if constexpr (own)
          return stream_access::substitute(input, ports, index);
        else
          return stream_access::substitute(replacement.emplace(input), ports,
                                           index);
      }
    }
    return task_value<View>(input);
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
    auto& current = current_invoke();
    auto* recording = current.recording;
    const invoke_slot slot =
        recording ? invoke_slot{}
                  : next_invoke_slot(invoking, task_key(f), name);
    const bool detach = mode == InvokeMode::kDetach;
    auto bind = [&] {
      // Only accessors run in the binding scope (see binding_log_prefix).
      const invoke_scope scope({recording, recording ? nullptr : &slot});
      // Braces sequence array slices and seq counters left to right.
      return typename call<Is...>::Values{
          (current.select_param(Is),
           accessor<param<Is>, Args>::access(std::forward<Args>(args)))...};
    };
    call<Is...>{bind(), FuncType(f)}.dispatch(detach, slot, recording);
  }

  template <size_t I, typename Arg, bool Scheduled = false>
  using top = top_argument<param<I>, Arg, Scheduled>;

  template <typename... Args, size_t... Is>
  static int64_t invoke_top(F&& f, const std::string& bitstream,
                            std::index_sequence<Is...> indices,
                            typename top<Is, Args>::Input... args) {
    if (bitstream.empty()) {
      LOG(INFO) << "running software simulation with TAPA library";
      const auto tic = std::chrono::steady_clock::now();
      // Bind adapters and sequences left to right, as for a device launch.
      std::tuple<typename top<Is, Args>::Captured...> values{
          top<Is, Args>::capture(args)...};
      f(top<Is, Args>::software(std::get<Is>(values))...);
      const auto toc = std::chrono::steady_clock::now();
      return std::chrono::duration_cast<std::chrono::nanoseconds>(toc - tic)
          .count();
    }

    kernel_run kernel(bitstream);
    if (kernel.instance.HostTasks().empty()) {
      plain(kernel, {}, indices, top<Is, Args>::from_start(args)...);
    } else {
      std::tuple<top<Is, Args>...> values{top<Is, Args>::capture(args)...};
      hybrid(kernel, {}, indices, f, values);
    }
    return kernel.instance.ComputeTimeNanoSeconds();
  }

  template <size_t... Is, typename... Args>
  static void schedule(F&& f, const std::string& path,
                       std::index_sequence<Is...> indices, Args&&... args) {
    kernel_launch kernel(path);
    if (kernel.instance.HostTasks().empty()) {
      auto run = std::make_shared<kernel_launch>(std::move(kernel));
      return plain(*run, {run, &run->instance}, indices,
                   std::forward<Args>(args)...);
    }

    // A hybrid launch owns the callable and its captures alongside the
    // device. Select current array lanes and seq values once, in call order.
    using Values = std::tuple<top<Is, Args, true>...>;
    struct launch : kernel_launch {
      Values values;
      FuncType func;
    };
    auto run = std::make_shared<launch>(
        launch{std::move(kernel), Values{top<Is, Args, true>::capture(args)...},
               FuncType(f)});
    hybrid(*run, {run, &run->instance}, indices, run->func, run->values);
  }

 private:
  template <size_t... Is, typename... Args>
  static void plain(kernel_launch& run, std::shared_ptr<frt::Instance> owner,
                    std::index_sequence<Is...>, Args&&... args) {
    int idx = 0;
    (accessor<param<Is>, Args>::access(run.instance, idx,
                                       std::forward<Args>(args)),
     ...);
    run.execute(idx, {}, std::move(owner));
  }

  template <size_t... Is, typename Func, typename Values>
  static void hybrid(kernel_launch& run, std::shared_ptr<frt::Instance> owner,
                     std::index_sequence<Is...>, Func& f, Values& values) {
    int idx = 0;
    const std::array<int, sizeof...(Is) + 1> offsets{
        0, (std::get<Is>(values).bind(run.instance, idx), idx)...};
    run.execute(
        offsets.back(),
        [&] {
          f(std::get<Is>(values).recorded(offsets[Is], run.data_ports)...);
        },
        std::move(owner));
  }

  // Different argument types can supply the same task ports. Once bound,
  // only the signature and the number of supplied arguments matter.
  template <size_t... Is>
  struct call {
    using Values = std::tuple<std::decay_t<param<Is>>...>;
    Values values;
    FuncType func;

    void operator()() {
      std::invoke(func, task_value<param<Is>>(std::get<Is>(values))...);
    }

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

  // The signature fixes the handlers. Each call needs only one flag per
  // parameter to track which memories still need a host server.
  template <size_t... Is>
  struct memory_call final : call<Is...>, recorded_invoke::memory_bindings {
    explicit memory_call(call<Is...>&& body) : call<Is...>(std::move(body)) {}

    template <size_t I>
    static bool dispatch(memory_call& task, const memory_crossing* crossing) {
      auto& mem = std::get<I>(task.values);
      if (crossing) return crossing->bind(mem);
      mem.serve();
      return true;
    }
    using Slot = bool (*)(memory_call&, const memory_crossing*);
    template <size_t I>
    static constexpr Slot slot() {
      if constexpr (is_async_mmap<std::decay_t<param<I>>>) return &dispatch<I>;
      return nullptr;
    }
    static constexpr auto slots = std::array{slot<Is>()...};
    std::array<bool, sizeof...(Is)> available{(slots[Is] != nullptr)...};

    bool bind(const memory_crossing& crossing) override {
      const auto i = crossing.port.param;
      return i < slots.size() && std::exchange(available[i], false) &&
             slots[i](*this, &crossing);
    }
    void serve() override {
      for (size_t i = 0; i < slots.size(); ++i)
        if (available[i]) slots[i](*this, nullptr);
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

template <typename Func, typename... Args>
inline task& task::invoke(Func&& func, executable::parameter exe,
                          Args&&... args) {
  // While recording, the enclosing package assigns this child to its
  // fabric. Starting a second device here would also skip its plan entry.
  if (exe.path_.empty() || internal::current_recording()) {
    return invoke(std::forward<Func>(func), std::forward<Args>(args)...);
  }

  internal::invoker<Func>::schedule(std::forward<Func>(func), exe.path_,
                                    std::index_sequence_for<Args...>{},
                                    std::forward<Args>(args)...);
  return *this;
}

template <internal::InvokeMode mode, typename Func, typename... Args>
inline void task::invoke_as(const char* function, const char* label,
                            int replica, Func&& func, Args&&... args) {
  std::string name(label);
  if (replica >= 0) name += "_" + std::to_string(replica);
  internal::invoker<Func>::invoke(
      mode, function, name, std::index_sequence_for<Args...>{},
      std::forward<Func>(func), std::forward<Args>(args)...);
}

}  // namespace tapa
